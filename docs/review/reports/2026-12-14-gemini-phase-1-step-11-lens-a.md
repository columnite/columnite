# Phase 1 review, step 11 (`columnitectl check`, the scenario `storage` and the measurement tools), lens A, commit 192deb5

- **Reviewer:** Gemini 4 Carbon, high effort, run by the maintainer (`agy`)
- **Author model:** Claude Opus 5.5
- **Brief:** [step-11-check-and-gate.md](../phase-1/step-11-check-and-gate.md), lens A
- **Verdict:** reject. All findings were checked; what was done with each is under
  [Disposition](#disposition).

The report follows as pasted from the terminal, which wrapped its lines, with the `git diff` of the
reviewer's tests that it printed. Spaces at line ends were removed.

````text
  Review Report: Phase 1 Step 11 (columnitectl check, storage scenario, measurement tools) — Lens A

    1. Verdict
    reject — Four blocking defects under the brief's blocking rules (Q2/Q4/Q6 overlay checkpoint masks page_lsn > log_end damage that the server refuses with XX001; Q7/Q8 World::explain accepts wrong-slot checksum errors, single-copy manifest refusals, and multi-round
    P1-D12 violations; Q4/Q5 HotPage::problem and storage::check miss aliased variable-value heap slices and non-empty index values), plus non-blocking follow-ups.
    ──────
    2. Findings
    F1 (Blocking — Q2, Q4, Q6): columnitectl check passes post-checkpoint insert_position() as log_end, exiting 0 on pages ahead of the WAL that the server refuses with XX001

    • Location: tools/columnitectl/src/check.rs:147-154, crates/storage/src/store.rs:156, crates/buffer/src/pool.rs:918-931
    • Scenario: A dirty page P (not touched by redo) is flushed to pages/main.db with page_lsn belonging to one or two trailing 4 KiB WAL batches subsequently lost at the tail of the log (E_disk < P.page_lsn). When the server runs Database::open, Opening::start
    (crates/wal/src/open.rs:386) appends the 32-byte open record padded to the next 4 KiB block (E_open). Any page with E_open < P.page_lsn <= E_open + 4096 causes the server's Pool::read (crates/buffer/src/pool.rs:926) to fail immediately with XX001
    (PoolError::AheadOfLog). In columnitectl check, db.checkpoint().await (tools/columnitectl/src/check.rs:147) appends an RM_LOG checkpoint record (modifying no page's page_lsn) padded by another 4 KiB+ (E_ckpt >= E_open + 4096, or up to + 36 KiB across a segment
    end), and line 148 passes end = E_ckpt to verify (and prints that synthetic LSN as log_end at line 166). check reports status: ok (exit 0). Even for E_disk < P.page_lsn <= E_open, Opening::end() (crates/wal/src/open.rs:246) was E_disk, so P violates WAL-before-
    data on disk.
    • Evidence: Test check::tests::page_ahead_of_log_refused_by_server_but_passed_by_check fails on unchanged code (Database::open + table.scan returns XX001, directory.check() exits 0).
    • Suggested fix: Record recovered_end = opening.end() on Store (advancing it only if Database::prepare initializes SYSTEM_ROOT in a brand-new database where next_id == 1), pass recovered_end to verify and render, and in Pool cap AheadOfLog checks for pre-existing
    clean pages (or avoid counting open-record block padding as valid pre-open page_lsn headroom).

    F2 (Blocking — Q7, Q8): World::explain in storage accepts wrong-slot checksum errors, single-copy manifest refusals, and P1-D12 violations across rounds
    • Location: testing/sim/src/table.rs:188-191, testing/sim/src/table.rs:303-346, testing/sim/src/table.rs:655-659, crates/sys/src/sim/disk.rs:562, crates/sys/src/sim/disk.rs:1130-1139
    • Scenario: Four compounding oracle flaws weaken storage below P1-D12 / P1-A23:
        1. Substring slot attribution (Q8): testing/sim/src/table.rs:333 checks e.contains(&format!("slot {slot}")). A bit flip in slot 1 (even after redo repaired slot 1) matches "slot 10", "slot 11".."slot 19", "slot 100", etc.; and a bit flip in slot 0 (e.
        starts_with(PAGE_FILE) at line 332) matches every VerifyError::Fault ("pages/main.db: page 9: ...").
        2. Single-copy manifest tolerance bypassed (Q7/Q8): P1-D12 requires tolerating bit rot, lost/misdirected writes, or read errors in one manifest copy. oracle::expect enforces manifest_copies.len() >= 2 (testing/sim/src/oracle.rs:273), but table.rs:315 overrides
        it with !manifest(&faults, &e) (testing/sim/src/table.rs:188-191), which accepts "no valid manifest..." as soon as any single manifest fault occurred, even with the other copy untouched and no crash during manifest write. Worse, a tolerated single-copy
        manifest fault in round 0 sets others = true (testing/sim/src/table.rs:320-324), which disables !others && !named (line 336) when combined with any later page-file bit rot so any unrelated XX001 error ("page 99 is damaged") is accepted.
        3. Unscoped injected() across rounds and pre-crash LostWrite (Q7): SimDisk::write_at records FaultKind::LostWrite immediately (crates/sys/src/sim/disk.rs:1131) while inode.current still holds the right bytes until a crash, and injected() is never cleared
        across rounds. Thus StateCheck::Skip swallows any Trouble::Wrong(_) (including "a row cannot be read on a full disk", duplicate unique keys, or reused row IDs) even before the lost write crashes, and a round-0 WAL fault sets self.acked.set(Lsn::ZERO)
        (testing/sim/src/table.rs:658) in every subsequent fault-free round. Across 10,000 storage seeds (0..10_000), only 4,115 / 10,000 seeds (41.15%) complete verified under StateCheck::Exact (22,965 Exact, 3,312 AnyPrefix, 1,346 Skip compare calls); injecting a 1-
        line index-skip bug in Table::update (crates/storage/src/table.rs:658) fails 8,051 seeds in table vs 7,530 in storage (521 failing seeds masked).
    • Evidence: Tests table::tests::explain_rejects_wrong_slot_substring_on_bit_rot and table::tests::explain_rejects_single_manifest_bit_rot_refusal both fail on unchanged code, plus 10,000-seed measurement above.
    • Suggested fix: Match exact delimited slot tokens (format!("slot {slot}:") or format!("slot {slot} ")), require slot 0 errors not to carry : page , track active un-repaired faults per sector/round (retiring manifest/WAL faults once Database::open + compare rebase,
    and activating LostWrite only at SimDisk::crash), and allow single-copy "no valid manifest" only when the other copy had an un-synced write at crash/kill.

    F3 (Blocking — Q4, Q5): HotPage::problem, Node::problem, storage::check, System::read, and verify miss overlapping heap slices, non-empty index values, and format zero/header invariants
    • Location: crates/hot/src/page.rs:451-478, crates/btree/src/node.rs:277-306, crates/storage/src/check.rs:141-147, crates/storage/src/system.rs:100-127, crates/buffer/src/mapping.rs:91-121
    • Scenario:
        1. HotPage::problem() (crates/hot/src/page.rs:463) checks live + self.garbage() != END - self.heap without checking that live variable-value slices [at, at + len) in [heap, END) are disjoint (and Node::problem() at crates/btree/src/node.rs:300 does the same
        for fences and entries). When garbage >= len (e.g., after one deleted 5-byte row), aliasing live row 1's (offset, len) onto live row 0's 5-byte slice preserves live + garbage == END - heap; verify and columnitectl check pass (Ok), after which an in-place
        HotPage::update of row 0 (crates/hot/src/page.rs:793-799) silently overwrites row 1!
        2. storage::check (crates/storage/src/check.rs:141-146) discards entry.value on index leaves without enforcing entry.value.is_empty() (docs/format/hot.md:72) or entry.key.len() > 8 (at least 1 encoded key byte before the 8-byte RowId).
        3. Format invariants omitted: System::read (crates/storage/src/system.rs:100-127) ignores owner == 0, flags == 0, reserved zero bytes 40..64, and trailing bytes free..16320 (docs/format/system.md:8-15); counters/entry (crates/buffer/src/mapping.rs:91-121)
        ignore owner == 0, flags == 0, count == 0, free == 0, and space-page zero bytes 48..16320 (docs/format/mapping.md:5-21); HotPage ignores flags == 0, capacity >= 1, states 8-byte padding, and zeroed null/unused array slots (docs/format/hot.md:13-43);
        Node::problem ignores MAX_KEY/MAX_ENTRY and flags == 0.
    • Evidence: Tests verify::tests::overlapping_hot_row_variable_values_are_rejected and verify::tests::index_entry_with_nonempty_value_is_rejected both fail on unchanged code.
    • Suggested fix: Sort or bitmap-mark [at..at + len) slices in [heap, END) inside HotPage::problem and Node::problem to reject overlaps; check entry.value.is_empty() && entry.key.len() > 8 in storage::check; and check header owner/flags/count/free and zero-padding
    ranges per format specs.
    F4 (Major — Q2, Q6): Pre-open manifest(root) turns manifest XX001 corruption into exit 1 and aborts on a single unreadable (EIO) manifest copy

    • Location: tools/columnitectl/src/check.rs:78, tools/columnitectl/src/check.rs:113-134, crates/storage/src/manifests.rs:218-228, crates/storage/src/manifests.rs:487
    • Scenario: When both MANIFEST.a and MANIFEST.b have corrupt checksums/magic/lengths (ManifestError::NoCopy), are missing beside wal/ or pages/ (ManifestError::Lost), or are refused with XX001 (e.g., format 0 or non-zero padding), Database::open returns
    SqlState::DATA_CORRUPTED (exit 3). Because check_with calls manifest(root).map_err(|e| unable(&e))? first, it exits 1 (Unable) instead of 3 (Damaged). Conversely, if one manifest copy fails std::fs::read with EIO while the other copy is valid, Manifests::open
    tolerates Problem::Unreadable and opens from the healthy copy (P1-D12), whereas manifest(root) (tools/columnitectl/src/check.rs:127) aborts with exit 1 (and reads the entire file unbounded instead of MANIFEST_SIZE + 1 bytes).
    • Evidence: Test check::tests::both_manifests_corrupt_must_exit_damaged_like_engine fails on unchanged code (Database::open returns XX001, check exits 1).
    • Suggested fix: Read at most MANIFEST_SIZE + 1 bytes from OverlayEnv only to discover a valid Geometry (falling back to Geometry::DEFAULT when neither copy decodes), let Database::open classify all manifest errors via SqlError::sqlstate(), and read repair notes
    from db.store().repaired() (crates/storage/src/store.rs:217).

    F5 (Minor — Q3): Overlay never reclaims used blocks on remove/close or rename-overwrite, allows rename onto a directory, and opens files without O_NOFOLLOW
    • Location: tools/columnitectl/src/check/overlay.rs:115-125, tools/columnitectl/src/check/overlay.rs:286-290, tools/columnitectl/src/check/overlay.rs:366-378
    • Scenario: Overlay::remove, Overlay::close, and Overlay::rename overwriting an existing destination file drop Inodes without subtracting their non-zero blocks from self.used, so creating and removing temporary files hits self.limit even when live memory is tiny.
    Overlay::rename also omits !state.directories.contains(to) (diverging from SimDisk at crates/sys/src/sim/disk.rs:379), and OverlayEnv::new separates symlink_metadata from File::open without O_NOFOLLOW.
    • Evidence: Test check::tests::overlay_remove_must_reclaim_used_blocks_below_limit fails on unchanged code at iteration 4 (16 KiB live <= 64 KiB limit).
    • Suggested fix: Store used: Rc<Cell<u64>> in Inode and subtract self.blocks.values().flatten().count() as u64 in Drop for Inode; reject state.directories.contains(to) in Overlay::rename; and on Unix open files with OpenOptionsExt::custom_flags(libc::O_NOFOLLOW)
    and inspect base.metadata() on the open handle.

    F6 (Minor — Q5, Q6, Q9): User-facing check output/help omits the schema-less index-verification limit, several fault messages omit slot numbers, and fuzz/test gaps exist

    • Location: tools/columnitectl/src/check.rs:157-180, tools/columnitectl/src/lib.rs:51-53, crates/storage/src/verify.rs:130-132, crates/storage/src/verify.rs:228, testing/fuzz/fuzz_targets/pages.rs:82
    • Scenario: Neither render() nor USAGE tells the user that columnitectl check cannot verify index key values against row columns or unique-index key uniqueness (only the internal rustdoc on crates/storage/src/check.rs:66-67 states it). Also, mutating
    crates/storage/src/check.rs:153 to found.entries != 0 && found.entries != live.len passed all 67 existing columnite-storage tests and all 8 columnitectl tests; verify.rs:131 and 228 omit slot from AheadOfLog and storage::check fault messages; and pages.rs:82 caps
    fuzz record bodies at 255 * 8 = 2,040 bytes, never reaching MAX_KEY (2,040 plus header) or MAX_ENTRY / MAX_VALUE (2,048) via records.
    • Evidence: Test verify::tests::empty_index_on_nonempty_table_is_rejected (catches the line-153 mutation that existing tests missed) and code trace.
    • Suggested fix: Add a note in USAGE and/or render() stating index keys are not compared against row values without catalog schemas; include slot in verify.rs:131, 228; widen fuzz record length to u16 up to 32 KiB and call Node::split_point / non-empty
    HotPage::update_space.
    ──────
    3. Answers
    Q1: yes — OverlayEnv and check open real files only via std::fs::File::open/read_dir/symlink_metadata/read/seek/read_exact with zero write/create/rename/remove/truncate syscalls on every path (tools/columnitectl/src/check.rs:72-78,116;
    tools/columnitectl/src/check/overlay.rs:51-52,103-125), and lock.try_lock() acquires the same exclusive non-blocking flock(LOCK_EX | LOCK_NB) on the directory inode as UringRuntime::new (tools/columnitectl/src/check.rs:72-75; crates/sys/src/uring/fd.rs:39-41;
    crates/sys/src/uring/mod.rs:667-672).
    Q2: no — check's overlay checkpoint advances wal().insert_position() by >=4 KiB before verify, hiding page_lsn > log_end corruption that the server refuses with XX001 (tools/columnitectl/src/check.rs:147-153; crates/buffer/src/pool.rs:918-931), and pre-open
    manifest() aborts on a single EIO manifest copy that Manifests::open tolerates via fallback (tools/columnitectl/src/check.rs:127; crates/storage/src/manifests.rs:487,526).

    Q3: no — partial-block reads, set_len down/up, open-while-removed files, allocate, and initial symlink/special-file refusal match SimDisk (tools/columnitectl/src/check/overlay.rs:41-55,115-134,306-369), and check's single checkpoint does not hit 4 GiB because disk
    WAL segments have 0 overlay blocks and zero blocks are uncounted (crates/wal/src/open.rs:369-378; tools/columnitectl/src/check/overlay.rs:233-236), but remove/close/rename-overwrite never subtract used blocks, rename allows overwriting a directory name, and
    symlink_metadata -> File::open lacks O_NOFOLLOW (tools/columnitectl/src/check/overlay.rs:115-124,286-290,366-378).
    Q4: no — "nothing refers to it" holds for 1..next_id even after failed allocations because dropped Allocation values log nothing and committed allocations link pages in the same atomic WAL group (crates/buffer/src/pool/mapping.rs:48-57;
    crates/buffer/src/pool.rs:648-655; crates/storage/src/table.rs:800-826; crates/btree/src/tree.rs:411-430), but check's inflated log_end misses page_lsn > log_end, HotPage/Node miss overlapping heap slices, and System/Space/Mapping checks miss header and zero-
    padding rules (tools/columnitectl/src/check.rs:148; crates/hot/src/page.rs:463; crates/storage/src/system.rs:100-127; crates/buffer/src/mapping.rs:91-121).

    Q5: no — row-ID continuity and memory bounds hold even for huge corrupt RowIds because hot.base() == base == next is checked from 1 before Bits::insert and live.contains(row) short-circuits before rows.insert(row) (crates/storage/src/check.rs:113,124-133,144), and
    page uniqueness holds, but index checks ignore non-empty entry.value and 8-byte key-less entries (crates/storage/src/check.rs:141-146), and the schema-less index-key limit is absent from check's user output and --help (tools/columnitectl/src/check.rs:157-180;
    tools/columnitectl/src/lib.rs:51-53).
    Q6: no — when manifest() fails because both manifests are corrupt/lost/refused with XX001, check exits 1 instead of 3 (tools/columnitectl/src/check.rs:78,113-133; crates/storage/src/manifests.rs:221-227); AheadOfLog and storage::check errors in verify omit the
    slot (crates/storage/src/verify.rs:131,228); and verify::Reader::read diagnoses wrong-slot checksums via sealed_for without diagnosing another database, while dump_page only prints a generic "another database or to another slot" message
    (crates/storage/src/verify.rs:114-126; tools/columnitectl/src/lib.rs:288-292).

    Q7: no — unscoped injected() across rounds plus pre-crash LostWrite recording and single-copy manifest() override let storage accept single-copy manifest refusals, read failures on full disks under Skip, and lost acknowledged commits in later rounds under
    AnyPrefix, leaving only 4,115 / 10,000 seeds verified under Exact and hiding 521 / 8,051 failing seeds of a 1-line Table::update bug (testing/sim/src/oracle.rs:251-276; testing/sim/src/table.rs:188-191,310-317,655-659; crates/sys/src/sim/disk.rs:562,1130-1139).
    Q8: no — World::explain uses substring matching ("slot 1" matches "slot 10".."slot 19", and slot 0 starts_with("pages/main.db") matches any VerifyError::Fault), never clears repaired bit-rot faults across rounds, and sets others = true after a tolerated single-
    copy manifest fault so unrelated XX001 defects pass (testing/sim/src/table.rs:320-338).
    Q9: no — pages.rs caps record bodies at u8::MAX * 8 = 2,040 bytes, which can build a 12-type HotPage (44-byte INIT) and 16-index SystemRoot (272-byte ADD) and checks read accessors after problem().is_none(), but can never build a Node with full 2,040-byte
    fences/keys or 2,048-byte entries/values via records and skips Node::split_point and non-empty HotPage::update_space (testing/fuzz/fuzz_targets/pages.rs:27-51,78-90; crates/btree/src/node.rs:28-30,330-342).
    Q10: no — client and checkpoint task errors are properly propagated in load and commit so runs cannot end "ok" early (testing/bench/engine/src/lib.rs:202-208,283-285,396-405), and bench verify checks full-scan count, exact row values, and random index lookups, but
    defaults --lookups to 100,000 rather than 1,000,000 and does not run columnitectl check / storage::verify on unvisited tree/mapping pages (testing/bench/engine/src/lib.rs:105,296-339).

    Q11: yes — dump_page shows the common header fields via Page::from_bytes on PageError::UnknownFormat without reporting status: ok, handles page types 1–5 and 7, truncated/past-EOF slots, and foreign-cluster-ID headers/pages with distinct status lines
    (tools/columnitectl/src/lib.rs:252-345; crates/buffer/src/page.rs:83-105).
    ──────
    4. Tests

    Summary of adversarial tests and runs
    1. check::tests::page_ahead_of_log_refused_by_server_but_passed_by_check (tools/columnitectl/src/check/tests.rs)
        • What it tries: Sets a hot-row page's page_lsn to server_open_end + 8 and reseals it; verifies Database::open + table.scan refuses with XX001, then runs columnitectl check.
        • Mutation: None — fails on unchanged code (proves F1).
        • Output (cargo test -p columnitectl check, exit code 101):
          assertion `left == right` failed: server refused database with XX001 (page 4 in slot 8 of pages/main.db was changed at 1736712, after the end of the WAL), yet check returned ExitCode(unix_exit_status(0)):
          ...
          status: ok
            left: ExitCode(unix_exit_status(0))
           right: ExitCode(unix_exit_status(3))

    2. check::tests::both_manifests_corrupt_must_exit_damaged_like_engine (tools/columnitectl/src/check/tests.rs)
        • What it tries: Corrupts one byte in both MANIFEST.a and MANIFEST.b; verifies Database::open fails with XX001, then asserts columnitectl check exits 3.
        • Mutation: None — fails on unchanged code (proves F4).
        • Output (cargo test -p columnitectl check, exit code 101):
          assertion `left == right` failed: engine opening failed with XX001 (no valid manifest: ...), yet check exited ExitCode(unix_exit_status(1)):
            left: ExitCode(unix_exit_status(1))
           right: ExitCode(unix_exit_status(3))

    3. check::tests::overlay_remove_must_reclaim_used_blocks_below_limit (tools/columnitectl/src/check/tests.rs)
        • What it tries: Writes, closes, and removes a 16 KiB file 10 times inside an OverlayEnv with a 64 KiB limit (at most 16 KiB live at any time).
        • Mutation: None — fails on unchanged code (proves F5).
        • Output (cargo test -p columnitectl check, exit code 101):
          assertion `left == right` failed: iteration 4: live overlay data is 16 KiB (<= 64 KiB limit), failed with Some("the log since the last checkpoint changes more than 0 MiB, the limit of this check")
            left: Err(Io)
           right: Ok(16384)
    4. check::tests::readonly_files_unchanged_and_flock_excludes_concurrent_holder (tools/columnitectl/src/check/tests.rs)
        • What it tries: Marks every file of a crashed database 0o444 read-only, runs check, verifies identical metadata/bytes, and verifies exclusion while a directory flock (and on Linux UringRuntime::new) holds the directory.
        • Mutation: 1-line change in tools/columnitectl/src/check.rs:74: replace lock.try_lock() with let _ = &lock; Ok::<(), std::io::Error>(()) (reverted after run).
        • Unchanged output (macOS & Linux docker/test.sh, exit code 0):
          test check::tests::readonly_files_unchanged_and_flock_excludes_concurrent_holder ... ok
          test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 35 filtered out; finished in 0.16s

        • Mutated output (exit code 101):
          assertion `left == right` failed: ... status: ok
            left: ExitCode(unix_exit_status(0))
           right: ExitCode(unix_exit_status(1))
          test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 35 filtered out; finished in 0.17s
    5. verify::tests::index_entry_with_nonempty_value_is_rejected (crates/storage/src/verify/tests.rs)
        • What it tries: Writes non-empty value bytes (b"nonempty") into a live row's index leaf entry, checkpoints, closes, and runs storage::verify.
        • Mutation: None — fails on unchanged code (proves F3).
        • Output (cargo test -p columnite-storage verify, exit code 101):
          verify accepted an index entry with a non-empty value: Ok(Report { tables: Summary { tables: 1, indexes: 1, rows: 1, pages: 4 }, mapping: 4 })
    6. verify::tests::overlapping_hot_row_variable_values_are_rejected (crates/storage/src/verify/tests.rs)
        • What it tries: Inserts three 5-byte Text rows, deletes the third (garbage == 5), aliases live row 1's (offset, len) onto live row 0's 5-byte slice (live + garbage == 15 == END - heap), reseals the slot, and runs storage::verify.
        • Mutation: None — fails on unchanged code (proves F3).
        • Output (cargo test -p columnite-storage verify, exit code 101):
          verify accepted a hot-row page where two live rows share variable-value bytes: Ok(Report { tables: Summary { tables: 1, indexes: 0, rows: 2, pages: 3 }, mapping: 4 })
          test result: FAILED. 3 passed; 2 failed; 0 ignored; 0 measured; 65 filtered out; finished in 0.10s
    7. verify::tests::empty_index_on_nonempty_table_is_rejected (crates/storage/src/verify/tests.rs)
        • What it tries: Deletes the sole index entry of a 1-row table (found.entries == 0, live.len == 1) and runs storage::verify.
        • Mutation: 1-line change in crates/storage/src/check.rs:153: if found.entries != 0 && found.entries != live.len { (reverted after run; all 67 pre-existing columnite-storage tests passed under this mutation).
        • Unchanged output (exit code 0):
          test verify::tests::empty_index_on_nonempty_table_is_rejected ... ok
          test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 69 filtered out; finished in 0.01s
        • Mutated output (exit code 101):
          called `Result::unwrap_err()` on an `Ok` value: Report { tables: Summary { tables: 1, indexes: 1, rows: 1, pages: 4 }, mapping: 4 }
          test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 69 filtered out; finished in 0.03s

    8. table::tests::explain_rejects_wrong_slot_substring_on_bit_rot and table::tests::explain_rejects_single_manifest_bit_rot_refusal (testing/sim/src/table.rs)
        • What they try: (a) Injects BitRot in pages/main.db slot 1 and checks world.explain rejects a checksum refusal naming untouched slot 10; (b) injects BitRot in MANIFEST.a alone (MANIFEST.b durable and untouched) and checks world.explain rejects "no valid
        manifest...".
        • Mutation: None — both fail on unchanged code (proves F2).
        • Output (cargo test -p columnite-sim table::tests::explain_, exit code 101):
          bit rot in slot 1 falsely excused checksum failure in untouched slot 10
          explain accepted refusal of the database when only one manifest copy had bit rot
          test result: FAILED. 0 passed; 2 failed; 0 ignored; 0 measured; 41 filtered out; finished in 0.01s


    Full test git diff
      diff --git a/crates/storage/src/verify/tests.rs b/crates/storage/src/verify/tests.rs
      index ebfd399..e767794 100644
      --- a/crates/storage/src/verify/tests.rs
      +++ b/crates/storage/src/verify/tests.rs
      @@ -201,3 +201,176 @@ fn every_contradiction_is_named() {
               assert!(error.to_string().starts_with("read of pages/main.db"));
           });
       }
      +
      +#[test]
      +fn empty_index_on_nonempty_table_is_rejected() {
      +    use columnite_btree::tree::Tree;
      +
      +    run(|e| async move {
      +        let config = Config {
      +            geometry: Geometry::new(1 << 20).unwrap(),
      +            log_buffer: MIN_LOG_BUFFER,
      +            budget: MemoryBudget::root("test", Limit::Unlimited),
      +            max_frames: MAX_PINS,
      +            grow_by: 1 << 18,
      +            apply: |_, _| false,
      +            checkpoints: crate::store::Checkpoints::DEFAULT,
      +        };
      +        create(e.clone(), config.geometry, &config.budget).await.unwrap();
      +        let db = Database::open(e.clone(), config).await.unwrap();
      +        let schema = Schema {
      +            version: 1,
      +            columns: vec![Column {
      +                data_type: DataType::Int8,
      +                nullable: false,
      +            }],
      +            indexes: vec![IndexSchema {
      +                columns: vec![(0, false)],
      +                unique: true,
      +            }],
      +        };
      +        let table = db.create_table(schema).await.unwrap();
      +        let ins = table.insert(&[Datum::Int8(42)]).await.unwrap();
      +        table.confirm(ins).await.unwrap();
      +
      +        // Remove the sole entry from the index tree so `found.entries == 0` while `live.len == 1`.
      +        let key = table.scan_index(0, &[]).await.unwrap().peek().entries[0].0.clone();
      +        let roots = db.tables().await.unwrap().remove(0);
      +        let (idx_id, idx_root) = roots.indexes[0];
      +        let pool = db.store().pool();
      +        let tree = Tree::new(pool.clone(), idx_root, Owner::index(idx_id).unwrap());
      +        let permit = pool.permit(1).await.unwrap();
      +        assert!(tree.delete(&permit, &key).await.unwrap().0);
      +        drop(permit);
      +
      +        db.checkpoint().await.unwrap();
      +        let id = db.store().log().cluster_id;
      +        let end = db.store().wal().insert_position();
      +        db.close().await.unwrap();
      +
      +        let err = verify(&e, id, end).await.unwrap_err();
      +        assert!(err.to_string().contains("the index lacks the entry of a row"), "{err}");
      +    });
      +}
      +
      +#[test]
      +fn index_entry_with_nonempty_value_is_rejected() {
      +    use columnite_btree::tree::{SPLIT_PINS, Tree};
      +
      +    run(|e| async move {
      +        let config = Config {
      +            geometry: Geometry::new(1 << 20).unwrap(),
      +            log_buffer: MIN_LOG_BUFFER,
      +            budget: MemoryBudget::root("test", Limit::Unlimited),
      +            max_frames: MAX_PINS,
      +            grow_by: 1 << 18,
      +            apply: |_, _| false,
      +            checkpoints: crate::store::Checkpoints::DEFAULT,
      +        };
      +        create(e.clone(), config.geometry, &config.budget).await.unwrap();
      +        let db = Database::open(e.clone(), config).await.unwrap();
      +        let schema = Schema {
      +            version: 1,
      +            columns: vec![Column {
      +                data_type: DataType::Int8,
      +                nullable: false,
      +            }],
      +            indexes: vec![IndexSchema {
      +                columns: vec![(0, false)],
      +                unique: true,
      +            }],
      +        };
      +        let table = db.create_table(schema).await.unwrap();
      +        let ins = table.insert(&[Datum::Int8(7)]).await.unwrap();
      +        table.confirm(ins).await.unwrap();
      +
      +        // Replace the index entry's empty value with non-empty bytes (violating `docs/format/hot.md`).
      +        let key = table.scan_index(0, &[]).await.unwrap().peek().entries[0].0.clone();
      +        let roots = db.tables().await.unwrap().remove(0);
      +        let (idx_id, idx_root) = roots.indexes[0];
      +        let pool = db.store().pool();
      +        let tree = Tree::new(pool.clone(), idx_root, Owner::index(idx_id).unwrap());
      +        let permit = pool.permit(SPLIT_PINS).await.unwrap();
      +        assert!(tree.delete(&permit, &key).await.unwrap().0);
      +        tree.put(&permit, &key, b"nonempty").await.unwrap();
      +        drop(permit);
      +
      +        db.checkpoint().await.unwrap();
      +        let id = db.store().log().cluster_id;
      +        let end = db.store().wal().insert_position();
      +        db.close().await.unwrap();
      +
      +        let res = verify(&e, id, end).await;
      +        assert!(
      +            res.is_err(),
      +            "verify accepted an index entry with a non-empty value: {res:?}"
      +        );
      +    });
      +}
      +
      +#[test]
      +fn overlapping_hot_row_variable_values_are_rejected() {
      +    use std::borrow::Cow;
      +
      +    run(|e| async move {
      +        let config = Config {
      +            geometry: Geometry::new(1 << 20).unwrap(),
      +            log_buffer: MIN_LOG_BUFFER,
      +            budget: MemoryBudget::root("test", Limit::Unlimited),
      +            max_frames: MAX_PINS,
      +            grow_by: 1 << 18,
      +            apply: |_, _| false,
      +            checkpoints: crate::store::Checkpoints::DEFAULT,
      +        };
      +        create(e.clone(), config.geometry, &config.budget).await.unwrap();
      +        let db = Database::open(e.clone(), config).await.unwrap();
      +        let schema = Schema {
      +            version: 1,
      +            columns: vec![Column {
      +                data_type: DataType::Text,
      +                nullable: false,
      +            }],
      +            indexes: vec![],
      +        };
      +        let table = db.create_table(schema.clone()).await.unwrap();
      +        let r0 = table.insert(&[Datum::Text(Cow::Borrowed("alpha"))]).await.unwrap();
      +        let r1 = table.insert(&[Datum::Text(Cow::Borrowed("bravo"))]).await.unwrap();
      +        let r2 = table.insert(&[Datum::Text(Cow::Borrowed("charl"))]).await.unwrap();
      +        table.confirm(r0.clone()).await.unwrap();
      +        table.confirm(r1.clone()).await.unwrap();
      +        let id2 = table.confirm(r2).await.unwrap();
      +        // Delete row 3 so `END - heap == 15` and `garbage == 5`.
      +        let del = table.delete(id2).await.unwrap();
      +        table.confirm(del).await.unwrap();
      +        db.checkpoint().await.unwrap();
      +        let id = db.store().log().cluster_id;
      +        let end = db.store().wal().insert_position();
      +        db.close().await.unwrap();
      +
      +        let codec = PageCodec::new(id);
      +        let space = read(&e, 1).await;
      +        let (_, next_slot) = counters(Page::from_bytes(&space).unwrap()).unwrap();
      +        let mut aliased = false;
      +        for slot in 3..next_slot {
      +            let mut page = read(&e, slot).await;
      +            if page[4] == PageType::HotRow as u8 {
      +                // Column 0's values array offset is stored at `64 + 6..64 + 8`.
      +                let values_at = usize::from(u16::from_le_bytes([page[70], page[71]]));
      +                let ref0 = page[values_at..values_at + 4].to_vec();
      +                // Alias live row 1 onto live row 0's slice; `live (10) + garbage (5) == 15` still holds!
      +                page[values_at + 4..values_at + 8].copy_from_slice(&ref0);
      +                codec.seal(Slot::new(slot).unwrap(), &mut page);
      +                write(&e, slot, &page).await;
      +                aliased = true;
      +                break;
      +            }
      +        }
      +        assert!(aliased, "expected hot-row page");
      +
      +        let res = verify(&e, id, end).await;
      +        assert!(
      +            res.is_err(),
      +            "verify accepted a hot-row page where two live rows share variable-value bytes: {res:?}"
      +        );
      +    });
      +}
      diff --git a/testing/sim/src/table.rs b/testing/sim/src/table.rs
      index 0fe07c6..ad5e802 100644
      --- a/testing/sim/src/table.rs
      +++ b/testing/sim/src/table.rs
      @@ -912,4 +912,92 @@ mod tests {
               assert!(sum.refused > 1000 && sum.moved > 150, "{sum:?}");
               assert!(sum.pages > 3000 && sum.verified == 150, "{sum:?}");
           }
      +
      +    fn test_world(seed: u64) -> World {
      +        let env = SimEnv::new(seed, SimConfig::default());
      +        let geometry = Geometry::new(1 << 20).unwrap();
      +        let budget = MemoryBudget::root("test", Limit::Unlimited);
      +        let e = env.clone();
      +        let b = budget.clone();
      +        env.block_on(async move { create(e, geometry, &b).await.unwrap() })
      +            .unwrap();
      +        World {
      +            env: env.clone(),
      +            config: Config {
      +                geometry,
      +                log_buffer: MIN_LOG_BUFFER,
      +                budget,
      +                max_frames: MAX_PINS + 8,
      +                grow_by: 16 * PAGE_SIZE as u64,
      +                apply: |_, _| false,
      +                checkpoints: crate::checkpoints(&env),
      +            },
      +            schema: schema(&env),
      +            now: RefCell::default(),
      +            base: RefCell::default(),
      +            since: RefCell::default(),
      +            acked: Cell::new(Lsn::ZERO),
      +            highest: Cell::new(RowId::ZERO),
      +            silent: true,
      +            corrupt: Cell::new(false),
      +            coverage: Cell::default(),
      +        }
      +    }
      +
      +    #[test]
      +    fn explain_rejects_wrong_slot_substring_on_bit_rot() {
      +        // Seed until `BitRot` hits slot 1 or slot 2 of `pages/main.db`.
      +        for seed in 0..50 {
      +            let world = test_world(seed);
      +            world.env.sim_disk().set_faults(DiskFaults {
      +                bit_rot_ppm: 1_000_000,
      +                bit_rot_in: PAGE_FILE,
      +                ..DiskFaults::default()
      +            });
      +            world.env.crash();
      +            let faults = world.env.sim_disk().injected();
      +            let per_slot = (PAGE_SIZE / SECTOR) as u64;
      +            if let Some(f) = faults.first()
      +                && f.sector / per_slot >= 1
      +            {
      +                let flipped_slot = f.sector / per_slot;
      +                let untouched_slot = flipped_slot * 10;
      +                let unrelated = format!(
      +                    "page 99 in slot {untouched_slot} of pages/main.db: \
      +                     checksum mismatch: stored 0x1, computed 0x2"
      +                );
      +                let res = world.explain(Trouble::Corrupt(unrelated), true);
      +                assert!(
      +                    res.is_err(),
      +                    "bit rot in slot {flipped_slot} falsely excused checksum failure in untouched slot {untouched_slot}"
      +                );
      +                return;
      +            }
      +        }
      +        panic!("expected a seed hitting slot >= 1");
      +    }
      +
      +    #[test]
      +    fn explain_rejects_single_manifest_bit_rot_refusal() {
      +        let world = test_world(1);
      +        // Both `MANIFEST.a` and `MANIFEST.b` are durable and untouched; inject bit rot in `.a` only.
      +        world.env.sim_disk().set_faults(DiskFaults {
      +            bit_rot_ppm: 1_000_000,
      +            bit_rot_in: "MANIFEST.a",
      +            ..DiskFaults::default()
      +        });
      +        world.env.crash();
      +        let faults = world.env.sim_disk().injected();
      +        assert_eq!(faults.len(), 1);
      +        assert!(!expect(&faults).may_refuse, "P1-D12 requires tolerating one damaged manifest copy");
      +
      +        let res = world.explain(
      +            Trouble::Corrupt("no valid manifest: MANIFEST.a: bad; MANIFEST.b: bad".into()),
      +            true,
      +        );
      +        assert!(
      +            res.is_err(),
      +            "explain accepted refusal of the database when only one manifest copy had bit rot"
      +        );
      +    }
       }
      diff --git a/tools/columnitectl/src/check/tests.rs b/tools/columnitectl/src/check/tests.rs
      index 47ddee0..c2d2f85 100644
      --- a/tools/columnitectl/src/check/tests.rs
      +++ b/tools/columnitectl/src/check/tests.rs
      @@ -405,3 +405,223 @@ async fn contents<D: Disk>(disk: &D, file: columnite_sys::FileId) -> Vec<u8> {
           read.unwrap();
           bytes
       }
      +
      +#[test]
      +fn readonly_files_unchanged_and_flock_excludes_concurrent_holder() {
      +    let directory = database(true);
      +    let snapshot = || {
      +        let mut meta = BTreeMap::new();
      +        for sub in ["", "wal", "pages"] {
      +            for entry in std::fs::read_dir(directory.0.join(sub)).unwrap() {
      +                let path = entry.unwrap().path();
      +                if path.is_file() {
      +                    let rel = path.strip_prefix(&directory.0).unwrap().display().to_string();
      +                    let m = std::fs::metadata(&path).unwrap();
      +                    meta.insert(rel, (m.len(), m.modified().ok(), std::fs::read(&path).unwrap()));
      +                }
      +            }
      +        }
      +        meta
      +    };
      +    let before = snapshot();
      +    // Make every real file 0o444 read-only so the OS itself forbids any write open.
      +    for rel in before.keys() {
      +        let path = directory.0.join(rel);
      +        let mut perms = std::fs::metadata(&path).unwrap().permissions();
      +        perms.set_readonly(true);
      +        std::fs::set_permissions(&path, perms).unwrap();
      +    }
      +    let (out, code) = directory.check();
      +    let after = snapshot();
      +    // Restore write permissions before assertions so Drop can clean up.
      +    for rel in before.keys() {
      +        let path = directory.0.join(rel);
      +        let mut perms = std::fs::metadata(&path).unwrap().permissions();
      +        #[allow(clippy::permissions_set_readonly_false)]
      +        perms.set_readonly(false);
      +        let _ = std::fs::set_permissions(&path, perms);
      +    }
      +    assert_eq!(code, ExitCode::SUCCESS, "{out}");
      +    assert_eq!(before, after, "check modified file metadata or contents");
      +
      +    // While an exclusive flock is held on the directory, check must refuse with exit 1.
      +    let lock = File::open(&directory.0).unwrap();
      +    lock.try_lock().unwrap();
      +    let (locked_out, locked_code) = directory.check();
      +    assert_eq!(locked_code, ExitCode::from(1), "{locked_out}");
      +    assert!(
      +        locked_out.contains("a server or another check uses it"),
      +        "{locked_out}"
      +    );
      +    drop(lock);
      +
      +    // On Linux, also prove mutual exclusion against the server's real `UringRuntime` lock.
      +    #[cfg(target_os = "linux")]
      +    {
      +        let rt = columnite_sys::uring::UringRuntime::new(&directory.0).unwrap();
      +        let (rt_out, rt_code) = directory.check();
      +        assert_eq!(rt_code, ExitCode::from(1), "{rt_out}");
      +        assert!(
      +            rt_out.contains("a server or another check uses it"),
      +            "{rt_out}"
      +        );
      +        drop(rt);
      +        assert_eq!(directory.check().1, ExitCode::SUCCESS);
      +    }
      +}
      +
      +#[test]
      +fn page_ahead_of_log_refused_by_server_but_passed_by_check() {
      +    use columnite_storage::table::FIRST_ROW;
      +
      +    let directory = database(false);
      +    let (manifest, _) = super::manifest(&directory.0).unwrap();
      +    let codec = PageCodec::new(manifest.log.cluster_id);
      +
      +    // Measure the exact WAL insert position right after `Database::open` (as on a starting server).
      +    let probe_env = OverlayEnv::new(&directory.0, MAX_OVERLAY).unwrap();
      +    let probe_cfg = Config {
      +        geometry: manifest.log.geometry,
      +        log_buffer: MIN_LOG_BUFFER,
      +        budget: MemoryBudget::root("probe", Limit::Unlimited),
      +        max_frames: FRAMES,
      +        grow_by: 1 << 20,
      +        apply: |_, _| false,
      +        checkpoints: Checkpoints::OFF,
      +    };
      +    let server_open_end = probe_env
      +        .run({
      +            let e = probe_env.clone();
      +            async move {
      +                let db = Database::open(e, probe_cfg).await.unwrap();
      +                let pos = db.store().wal().insert_position();
      +                db.close().await.unwrap();
      +                pos
      +            }
      +        })
      +        .unwrap();
      +
      +    // Stamp a hot-row page (`type == 5`) with `page_lsn = server_open_end + 8` and reseal it.
      +    let future_lsn = server_open_end.get() + 8;
      +    let mut patched = false;
      +    directory.edit(PAGE_FILE, |bytes| {
      +        for (slot, page) in (0u64..).zip(bytes.chunks_mut(PAGE_SIZE)).skip(3) {
      +            if page[4] == 5 && !patched {
      +                page[8..16].copy_from_slice(&future_lsn.to_le_bytes());
      +                codec.seal(columnite_base::id::Slot::new(slot).unwrap(), page);
      +                patched = true;
      +            }
      +        }
      +    });
      +    assert!(patched, "expected at least one hot-row page");
      +
      +    // 1. The engine itself (`Database::open` + `table.scan`) refuses this page with `XX001`.
      +    let srv_env = OverlayEnv::new(&directory.0, MAX_OVERLAY).unwrap();
      +    let srv_cfg = Config {
      +        geometry: manifest.log.geometry,
      +        log_buffer: MIN_LOG_BUFFER,
      +        budget: MemoryBudget::root("srv", Limit::Unlimited),
      +        max_frames: FRAMES,
      +        grow_by: 1 << 20,
      +        apply: |_, _| false,
      +        checkpoints: Checkpoints::DEFAULT,
      +    };
      +    let schema = Schema {
      +        version: 1,
      +        columns: vec![Column {
      +            data_type: DataType::Int8,
      +            nullable: false,
      +        }],
      +        indexes: vec![IndexSchema {
      +            columns: vec![(0, false)],
      +            unique: true,
      +        }],
      +    };
      +    let srv_state = srv_env
      +        .run({
      +            let e = srv_env.clone();
      +            async move {
      +                let db = Database::open(e, srv_cfg).await.unwrap();
      +                let roots = db.tables().await.unwrap().remove(0);
      +                let table = db.table(roots.table, &schema).await?;
      +                let mut from = Some(FIRST_ROW);
      +                while let Some(next) = from {
      +                    let batch = table.scan(next).await?;
      +                    from = batch.peek().next;
      +                }
      +                Ok::<_, columnite_storage::table::TableError>(())
      +            }
      +        })
      +        .unwrap()
      +        .unwrap_err();
      +    assert_eq!(srv_state.sqlstate(), SqlState::DATA_CORRUPTED, "{srv_state}");
      +
      +    // 2. `columnitectl check` must therefore also report the database as damaged (exit 3).
      +    let (out, code) = directory.check();
      +    assert_eq!(
      +        code,
      +        ExitCode::from(3),
      +        "server refused database with XX001 ({srv_state}), yet check returned {code:?}:\n{out}"
      +    );
      +}
      +
      +#[test]
      +fn both_manifests_corrupt_must_exit_damaged_like_engine() {
      +    let directory = database(false);
      +    let (manifest, _) = super::manifest(&directory.0).unwrap();
      +    directory.edit("MANIFEST.a", |bytes| bytes[100] ^= 1);
      +    directory.edit("MANIFEST.b", |bytes| bytes[100] ^= 2);
      +
      +    // Engine classifies two corrupt (readable) manifests as `XX001` (`DATA_CORRUPTED`).
      +    let env = OverlayEnv::new(&directory.0, MAX_OVERLAY).unwrap();
      +    let cfg = Config {
      +        geometry: manifest.log.geometry,
      +        log_buffer: MIN_LOG_BUFFER,
      +        budget: MemoryBudget::root("m", Limit::Unlimited),
      +        max_frames: FRAMES,
      +        grow_by: 1 << 20,
      +        apply: |_, _| false,
      +        checkpoints: Checkpoints::OFF,
      +    };
      +    let err = env
      +        .run({
      +            let e = env.clone();
      +            async move { Database::open(e, cfg).await.err().unwrap() }
      +        })
      +        .unwrap();
      +    assert_eq!(err.sqlstate(), SqlState::DATA_CORRUPTED, "{err}");
      +
      +    let (out, code) = directory.check();
      +    assert_eq!(
      +        code,
      +        ExitCode::from(3),
      +        "engine opening failed with XX001 ({err}), yet check exited {code:?}:\n{out}"
      +    );
      +}
      +
      +#[test]
      +fn overlay_remove_must_reclaim_used_blocks_below_limit() {
      +    let directory = Directory::new();
      +    std::fs::create_dir(directory.0.join("wal")).unwrap();
      +    // 64 KiB limit (16 blocks); each iteration keeps at most 16 KiB (4 blocks) live at once.
      +    let overlay = OverlayEnv::new(&directory.0, 64 << 10).unwrap();
      +    let o = overlay.clone();
      +    overlay
      +        .run(async move {
      +            let disk = o.disk();
      +            for i in 0..10 {
      +                let f = disk.create("wal/seg.tmp").await.unwrap();
      +                let buf = AlignedBuf::from_slice(&[0xAB; 16 << 10]);
      +                let (res, _) = disk.write_at(f, 0, buf).await;
      +                assert_eq!(
      +                    res,
      +                    Ok(16 << 10),
      +                    "iteration {i}: live overlay data is 16 KiB (<= 64 KiB limit), failed with {:?}",
      +                    o.failure()
      +                );
      +                disk.close(f).await.unwrap();
      +                disk.remove("wal/seg.tmp").await.unwrap();
      +            }
      +        })
      +        .unwrap();
      +}
    ──────
    5. Limits

    • Not executed: I did not run cargo +nightly fuzz run ... pages (Q9 was audited statically from testing/fuzz/fuzz_targets/pages.rs), nor the 10-million-seed storage or 1-billion-row columnite-bench gate runs (out of scope per brief line 38).
    • Kill-in-flight lock timing: Mutual exclusion between UringRuntime::new and columnitectl check was verified live on Linux via docker/test.sh, whereas post-kill -9 kernel ring drainage relies on step 4's register_files design (crates/sys/src/uring/mod.rs:307-311)
    rather than a delayed-block-device kill -9 harness here.
    • Rule 1 confirmation: Confirmed — I read only the code, docs/review/phase-1/step-11-check-and-gate.md, and the documents it names (s4-review-prompt.md, 05-phase-1-decisions.md, page.md, mapping.md, hot.md, system.md), and did not read docs/review/reports/,
    docs/review/audits/, commit messages, or git history (git log, git show). Production files remain untouched and uncommitted.
````

## Disposition

All six findings were confirmed by reading the code and by the reviewer's tests; the fixes are on `phase1-close`, and P1-A23
states them under "Review 11A". The decisions on the log end, the manifest and the oracle went through an EGM review
(`egm-design`, `egm-inventive-catalyst`, `egm-zoom-out`), which chose the server's own rule for the log end over the end that
recovery found, and simpler evidence in the oracle than the draft proposed; P1-A23 records the outcome and what was deferred.

| Finding | Outcome | Commit |
| --- | --- | --- |
| F1 `check` compares `page_lsn` with the log end after its own checkpoint | Fixed: it uses the position right after the opening, which is what the server compares a page with when it reads it, and prints it as `log_end`. Not adopted: the recovered end, since the design review showed that pages may lie above it after a fault in the last batch of the log, and the server serves them. Deferred to Phase 3: a refusal in the pool of a page between the recovered end and the position after the opening, and a bit per slot for pages written since the opening. | `8bc53e5` |
| F2 the oracle matches slots by substring, excuses a refused manifest after one hit copy, keeps faults across rounds, counts lost writes before the crash | Fixed: a flipped bit explains only an error naming its own slot (`in slot 1 of`, `: slot 1:`), slot 0 only an error of the file header. One hit copy excuses a refusal only if the other copy cannot be decoded on the disk (`SimDisk::contents`, new). Manifest faults before the last opening, which repaired them, no longer excuse anything. A lost write counts from the next crash, in the oracle; `SimDisk` keeps recording it at write time, which the scenarios `wal` and `manifest` rely on. Page faults stay "may refuse" for the rest of a seed, as P1-D12 says. | `8bc53e5` |
| F3 overlapping values, non-empty index values, format invariants | Overlapping values were already fixed by 10A. Fixed: an index entry needs an empty value and a key longer than the row ID; mapping and space pages need owner, flags, count and free 0; pages of rows need flags 0 and zeros in the states, values and null bits of slots not used yet and in all padding. `System::read` was fixed by 10A; trees already checked flags, `MAX_KEY` and `MAX_ENTRY`. | `8bc53e5`, `1496cbc` |
| F4 manifest read before the opening exits 1 for damage and for one unreadable copy | Fixed: a copy that cannot be read or decoded is a note, the default geometry is used if none decodes, and the opening classifies (both damaged: exit 3). Reads stop at the copy's size and one byte. | `8bc53e5` |
| F5 the overlay never frees blocks, renames onto directories, and follows a file replaced after the look | Fixed: an inode returns its blocks to the count when it is dropped (removed, renamed over, closed after that); a rename onto a directory is refused; a file is refused if the opened handle is not the file that was looked at (device and inode), which does the work of `O_NOFOLLOW` without a new dependency. | `8bc53e5` |
| F6 help and output silent on the index limit; slots missing in messages; fuzz record lengths | Fixed: help and output say that index keys are not compared with the rows' values, nor unique indexes for doubles; faults found by `storage::check` and `page_lsn` beyond the log name the slot; fuzzed records take a 12-bit length, up to 32 KiB. The fuzz target builds; it was not run here. | `8bc53e5` |

The reviewer's nine tests are kept (`5936939`). Changes: the checker's tests set the fields that the checker has on
`phase1-close` (`opened`, `kept`, and the new `crashed`) and call `expect` with the count at the last opening; the tests of
`check` take the optional copy that the manifest helper now returns; the test of an empty index also asks for the slot in the
message. Before the fixes, four of them failed as in the report (the log end, both copies, the overlay, the index value), three
passed (one by 10A's fix); the two tests of the oracle were adapted after the fixes and not run before them; the report shows
them failing. On `5936939` all pass. Mutation testing found two checks no test caught, a key of only the row ID and padded states;
`1496cbc` adds tests for both. 10,000 seeds each of `storage`, `table`, `manifest` and `pages` pass.
