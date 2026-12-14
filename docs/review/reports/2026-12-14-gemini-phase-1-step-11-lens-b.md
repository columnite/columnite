# Phase 1 review, step 11 (`columnitectl check`, the scenario `storage` and the measurement tools), lens B, commit 192deb5

- **Reviewer:** Gemini 4 Carbon, high effort, run by the maintainer (`agy`)
- **Author model:** Claude Opus 5.5
- **Brief:** [step-11-check-and-gate.md](../phase-1/step-11-check-and-gate.md), lens B
- **Verdict:** approve with findings. Most findings repeat those of lens A, fixed before on
  `phase1-close`. All were checked; what was done with each is under [Disposition](#disposition).

The report follows as pasted from the terminal, which wrapped its lines, with the `git diff` of the
reviewer's tests that it printed. Spaces at line ends were removed.

````text
  Independent S4 Review — Phase 1 Step 11 (Lens B)

    1. Verdict
    approve with findings
    No defect falls in the brief's Blocking class: columnitectl check never mutates <DIR>, shares the server's directory flock, runs the engine's own Database::open recovery and checkpoint inside the in-memory overlay before storage::verify, never exits 0 on a damaged
    database, and no overlay defect causes check to pass a database the server would refuse (or vice versa). However, six non-blocking defects and gaps were found — three proven by adversarial tests that fail on the unchanged code.
    ──────
    2. Findings

    Finding 1 (Major — Q6): columnitectl check reports XX001 manifest and truncated-page-file corruption as exit code 1 (Unable) instead of 3 (Damaged)

    • Locations: tools/columnitectl/src/check.rs:78, tools/columnitectl/src/check.rs:113-134, crates/buffer/src/pool.rs:897-911.
    • Scenario:
        1. Both MANIFEST.a and MANIFEST.b suffer bit rot/truncation (ManifestError::NoCopy → SqlState::DATA_CORRUPTED, crates/storage/src/manifests.rs:223), or one is missing and the other has format 0/bad padding/bad anchor (CopyError::sqlstate() → XX001,
        crates/storage/src/manifest.rs:302-308), or both manifests are missing while wal/ and pages/ remain (ManifestError::Lost("the manifest") → XX001, crates/storage/src/manifests.rs:222). Because check_with calls manifest(root).map_err(|e| unable(&e))? before
        Database::open, check exits 1 (error: ...) instead of 3 (status: damaged).
        2. pages/main.db is truncated to 1 or 2 slots (16,384 or 32,768 bytes, with slot 0 intact). Manifests::open checks only slot 0 (crates/storage/src/manifests.rs:582-593), and Database::prepare then reads slot 2 via Pool::read, where EOF in read_all
        (crates/sys/src/io.rs:15-19) becomes PoolError::Io (58030) → exit 1, never reaching verify's < 3 slots XX001 check (crates/storage/src/verify.rs:188-190).
    • Evidence: Test xx001_opening_faults_exit_damaged_not_unable fails on the unchanged code (ExitCode(1) for all three cases instead of ExitCode(3)).
    • Suggested fix: Read manifests through OverlayEnv and let Manifests::open classify missing/corrupt/refused copies by SqlError::sqlstate() (falling back to Geometry::DEFAULT when no valid manifest supplies geometry); in Pool::read (or Manifests::check_page_file),
    classify a short/EOF slot read below the mapped/minimum slot as XX001 rather than device PoolError::Io.

    Finding 2 (Major — Q9): Fuzz target pages caps record bodies at 2,040 bytes, never reaches full lengths, 12 column types, or 16 indexes, and omits read paths
    • Locations: testing/fuzz/fuzz_targets/pages.rs:24-52, testing/fuzz/fuzz_targets/pages.rs:78-94.
    • Scenario:
        1. len is a u8, capping body.len() at 255 * 8 = 2,040 bytes (testing/fuzz/fuzz_targets/pages.rs:78-82). A full-length B+tree INSERT (MAX_ENTRY = 2,048) needs 2,056 bytes (crates/btree/src/node.rs:30, crates/btree/src/node.rs:362-368), a MAX_KEY = 2,040 CUT
        needs 2,056 bytes (crates/btree/src/node.rs:374-382), a REBUILD with two 2,040-byte fences needs 4,104+ bytes (crates/btree/src/node.rs:329-342), and a MAX_VALUE = 2,048 hot-row INSERT/UPDATE needs 2,053+ bytes (crates/hot/src/page.rs:31,
        crates/hot/src/page.rs:536-574). All are unreachable.
        2. Raw unstructured bytes without a seed corpus cannot realistically synthesize 12 valid (type, nullable) column descriptors plus matching row bytes, or 16 sequential 64-bit index IDs 1..=16 (crates/storage/src/system.rs:69-73,
        crates/storage/src/system.rs:136-142).
        3. read() never copies node.bytes(e.value) (testing/fuzz/fuzz_targets/pages.rs:34), never calls node.split_point, calls rows.update_space(slot, &[]) with an empty slice so its loop body never executes (testing/fuzz/fuzz_targets/pages.rs:48,
        crates/hot/src/page.rs:419-425), cannot mutate header type or owner, and breaks on the first failed apply (testing/fuzz/fuzz_targets/pages.rs:91-94), skipping all subsequent code >= 0x80 byte overwrites.
    • Evidence: Code trace plus a 60-second cargo +nightly fuzz run pages (4,465,967 runs, 907 corpus inputs): intact pages reached at most entry = 4 bytes, fence = 126 bytes, 2 of 12 hot column types, and 0 of 16 system-root indexes.
    • Suggested fix: Use a u16 length (up to 32 KiB) or arbitrary-structured record builders alongside raw record decoding, continue applying code >= 0x80 mutations after a failed record (including type and owner), call node.bytes(e.value), node.split_point, and rows.
    update_space with non-empty column updates, and commit a seed corpus covering max-size fences/entries, all 12 DataTypes, and 16 indexes.
    Finding 3 (Medium — Q3): Overlay leaks used blocks on file removal/overwrite, allows rename over directories, skips path/range checks, and has a symlink TOCTOU window
    • Locations: tools/columnitectl/src/check/overlay.rs:115-125, tools/columnitectl/src/check/overlay.rs:231-237, tools/columnitectl/src/check/overlay.rs:281-290, tools/columnitectl/src/check/overlay.rs:355-378, tools/columnitectl/src/check.rs:78.
    • Scenario:
        1. Inode holds no handle to Overlay::used and has no Drop; when a file with written blocks is deleted (remove + close) or replaced via rename, its blocks are freed but used is never decremented (unlike SimDisk::space, crates/sys/src/sim/disk.rs:430-460).
        2. Overlay::rename never checks state.directories.contains(to), so renaming "a" onto "wal" succeeds (whereas SimDisk returns Err(SysError::InvalidInput("is a directory")), crates/sys/src/sim/disk.rs:380-381) and duplicates "wal" in list(""). open/remove on a
        directory return NotFound instead of InvalidInput, Overlay omits check_path/check_dir, and allocate computes unchecked offset + len.
        3. OverlayEnv::new checks symlink_metadata(&path) and then calls File::open(&path) without O_NOFOLLOW (or fstat verification), and manifest(root) later calls std::fs::read directly on disk (tools/columnitectl/src/check.rs:116), allowing an uncooperative
        process to swap in a symlink between the calls.
    • Evidence: Failing tests overlay_subtracts_blocks_of_removed_files and overlay_refuses_rename_over_existing_directory on the unchanged code.
    • Suggested fix: Store used: Rc<Cell<u64>> in Inode and subtract non-zero blocks in Drop for Inode; enforce check_path/check_dir/check_len/check_range and reject directory targets in rename/open/remove; open files relative to directory descriptors with O_NOFOLLOW
    (OpenOptionsExt::custom_flags(libc::O_NOFOLLOW) on Unix) using base.metadata()?.len(), and read manifests from OverlayEnv rather than std::fs::read.
    Finding 4 (Medium — Q6): Several corruption errors omit the file or physical slot, and P1-A13 checksum diagnosis is partial
    • Locations: crates/storage/src/verify.rs:113-132, crates/storage/src/verify.rs:200, crates/storage/src/verify.rs:228, crates/storage/src/verify.rs:275, crates/storage/src/table.rs:167, crates/buffer/src/pool/error.rs:89-102, tools/columnitectl/src/lib.rs:288-291.
    • Scenario:
        1. When storage::check or verify detects structural corruption inside a sealed page (Stopped::Fault, page_lsn > log_end, bad space counters, bad mapping entry), VerifyError prints pages/main.db: page N: ... without the physical slot, so the operator does not
        know which <SLOT> to pass to columnitectl dump-page. During Database::open, TableError::Damaged(1) prints "page 1 is damaged" and PoolError::Mapping prints "mapping page 0x... is damaged", omitting both file and slot.
        2. For P1-A13 checksum diagnosis: verify calls PageCodec::sealed_for over 1..file_slots to diagnose same-database wrong-slot writes, but (a) checksum failures hit first during Database::open (slot 1, slot 2, SYSTEM_ROOT, or pages read in redo) fail in
        Pool::read without calling sealed_for, (b) neither verify nor dump-page diagnoses foreign-database seed fingerprints, and (c) dump-page never calls sealed_for, printing only (damaged, or written by another database or to another slot). (Also, sealed_for re-
        hashes all 16 KiB per candidate slot — O(slots × PAGE_SIZE) — which is slow on multi-million-slot files.)
    • Suggested fix: Include slot in all VerifyError::Fault messages where a page was read from a slot, and include pages/main.db in PoolError::Mapping/TableError::Damaged; run sealed_for when formatting CheckError::Damaged on PoolError::Page checksum errors as well.
    Finding 5 (Low — Q5): Schema-less index check limits are unstated in user-facing output, and no existing test covered an empty index with live rows
    • Locations: tools/columnitectl/src/check.rs:157-180, tools/columnitectl/src/lib.rs:50-53, crates/storage/src/check.rs:153.
    • Scenario: columnitectl check prints indexes: N, rows: M, and status: ok without stating (either in render() when indexes > 0 or in USAGE) that index key values and uniqueness are not checked against row columns because Phase 1 page files store no schema. In
    addition, mutating crates/storage/src/check.rs:153 to if found.entries != 0 && found.entries != live.len passed all 67 existing columnite-storage tests and all 33 columnitectl tests.
    • Evidence: Mutation run on existing test suite (0 failures), caught by new test an_empty_index_with_live_rows_is_rejected.
    • Suggested fix: Add a note: line in render() when tables.indexes > 0 (and mention the schema limit in USAGE), and keep a test for an empty index leaf on a table with live rows.
    Finding 6 (Low — Q11 / Q4 / Q5): Minor header rendering gap in dump-page and unchecked format zero-fields in System::read, mapping, and index entries
    • Locations: tools/columnitectl/src/lib.rs:317-329, crates/storage/src/system.rs:100-127, crates/buffer/src/mapping.rs:91-121, crates/storage/src/check.rs:141-145.
    • Scenario:
        1. For PageError::UnknownFormat { page_type, format }, dump_page matches format: 0 (which is corruption, not a newer release, crates/buffer/src/page.rs:618-624), omits the type: and format: key: value lines, and formats owner in raw hex ({:#x}) rather than
        Owner::kind().
        2. Against docs/format/system.md and docs/format/mapping.md, System::read never checks owner == 0, flags == 0, or zero bytes at 40..64 and free..16320; mapping::counters and mapping::entry never check owner/flags/count/free == 0 or zero bytes 48..16320 of slot
        1; and storage::check never checks that index entries have key.len() > 8 and value.is_empty() (docs/format/hot.md).
    • Suggested fix: Gate dump_page's newer-format header block on *format > PAGE_FORMAT and emit type:, format:, and Owner::kind(); validate reserved zero fields and header fields in System::read, mapping::counters, and storage::check.
    ──────
    3. Answers

    • Q1: yes — OverlayEnv opens real files read-only via File::open and keeps all writes, creations, renames, removals, and set_len in memory (tools/columnitectl/src/check/overlay.rs:41-55, tools/columnitectl/src/check/overlay.rs:124-131,
    tools/columnitectl/src/check/overlay.rs:258-398), while File::open(root) + lock.try_lock() takes the same flock(LOCK_EX | LOCK_NB) on the directory as UringRuntime (tools/columnitectl/src/check.rs:72-75, crates/sys/src/uring/fd.rs:39-59).
    • Q2: yes — open_and_verify runs Database::open (including Store::open redo and Database::prepare), takes an in-memory checkpoint, closes, and runs verify against wal.insert_position() without the pool (tools/columnitectl/src/check.rs:141-155,
    crates/storage/src/database.rs:62-108); neither prepare nor the checkpoint masks recovery damage, and whenever Database::open succeeds without an external file change or transient EIO between tools/columnitectl/src/check.rs:78 and
    crates/storage/src/manifests.rs:528-568, manifest() and Manifests::open select the same highest-sequence copy.
    • Q3: no — Overlay matches SimDisk on EOF/partial-block reads, set_len down/up, open-unlinked files, and allocate growth (tools/columnitectl/src/check/overlay.rs:41-55, tools/columnitectl/src/check/overlay.rs:337-360), and WAL segment deletion/creation at
    checkpoint cannot hit 4 GiB because pre-existing segments use 0 overlay blocks and zero blocks are not counted (tools/columnitectl/src/check/overlay.rs:232-236, crates/wal/src/open.rs:369-386), but used never subtracts removed/overwritten files, rename allows
    overwriting a directory, check_path/check_range are missing, and a symlink can be swapped in between symlink_metadata and File::open (tools/columnitectl/src/check/overlay.rs:115-125, tools/columnitectl/src/check/overlay.rs:366-378).
    • Q4: yes — verify::walk and mapped verify slot 0 and cluster_id, space-page bounds, exact 3-level mapping coverage below next_id and none at/above it, unique use of every slot 1..next_slot and page ID 1..next_id, every page checksum and page_lsn <= log_end, and
    storage::check (crates/storage/src/verify.rs:107-147, crates/storage/src/verify.rs:185-299); failed allocations drop Allocation before Pool::with_new logs or advances counters, leaving no unreachable page (crates/buffer/src/pool/mapping.rs:47-57,
    crates/buffer/src/pool.rs:648-672).
    • Q5: no — storage::check proves the bijection between index entries and live rows (live.contains(row) && rows.insert(row) plus found.entries == live.len, crates/storage/src/check.rs:144-155), verifies contiguous row-page bases starting at FIRST_ROW
    (crates/storage/src/check.rs:113-133), and rejects huge base/index row IDs before resizing Bits (crates/storage/src/check.rs:40-55, crates/storage/src/check.rs:124-130), but delegates duplicate-page tracking to its caller's visit closure
    (crates/storage/src/check.rs:71-72) and never states the missing-schema limit in columnitectl check output or --help (tools/columnitectl/src/check.rs:157-180, tools/columnitectl/src/lib.rs:50-53).
    • Q6: no — First fault stops the check and one unusable manifest is a note (tools/columnitectl/src/check.rs:123-125, tools/columnitectl/src/check.rs:172-177), but manifest(root) and Pool::read EOF map corrupt/missing manifests and short pages/main.db (XX001) to
    exit 1 (tools/columnitectl/src/check.rs:78, crates/buffer/src/pool.rs:897-911), several faults omit file or slot (crates/storage/src/verify.rs:131, crates/storage/src/verify.rs:228, crates/storage/src/table.rs:167), and checksum diagnosis only checks sealed_for
    other slots in verify (not during Database::open, not for foreign databases, and not in dump-page, crates/storage/src/verify.rs:113-127, tools/columnitectl/src/lib.rs:288-291).
    • Q7: yes — oracle::expect and World::explain implement the P1-D12/P1-A23 rules (testing/sim/src/oracle.rs:245-277, testing/sim/src/table.rs:303-347); across 10,000 seeds of storage, 4,115 seeds (41.15%) finish all rounds under Exact (22,965 Exact, 3,312 AnyPrefix,
    and 1,346 Skip opened rounds, with 162 seeds ended by Skip), while table runs 100% of seeds under Exact so step-10 bugs cannot hide unless triggered exclusively by a non-bit-rot page-file fault.
    • Q8: no — Under page-file bit rot alone, every answer is checked under StateCheck::Exact (testing/sim/src/oracle.rs:261, testing/sim/src/table.rs:656-678), but because SimDisk::injected() is never cleared across rounds (crates/sys/src/sim/disk.rs:562), a bit flip
    in slot K that redo already repaired in an earlier round remains in faults and would excuse a later real checksum defect on slot K, and a flip in slot 0 excuses any Corrupt message starting with "pages/main.db" (testing/sim/src/table.rs:329-335).
    • Q9: no — len: u8 * 8 caps record bodies at 2,040 bytes so full-length entries (2,048 B) and fences (2,040 B) cannot be built (testing/fuzz/fuzz_targets/pages.rs:78-82), 4.47M fuzz runs in 60s reached at most 4-byte entries, 126-byte fences, 2 of 12 column types,
    and 0 of 16 indexes, and read() misses node.bytes(e.value), node.split_point, non-empty rows.update_space, and post-failure byte overwrites (testing/fuzz/fuzz_targets/pages.rs:34-48, testing/fuzz/fuzz_targets/pages.rs:91-94).
    • Q10: no — load, commit, and empty measure what P1-D13/P1-A23 specify and propagate all client and checkpointer errors so a run cannot succeed with fewer rows (testing/bench/engine/src/lib.rs:202-209, testing/bench/engine/src/lib.rs:266-285,
    testing/bench/engine/src/lib.rs:377-405), but columnite-bench verify alone does not run storage::verify / columnitectl check over all index/mapping pages and defaults --lookups to 100,000 rather than P1-D13's 1,000,000 (testing/bench/engine/src/lib.rs:104-105,
    testing/bench/engine/src/lib.rs:296-339).
    • Q11: yes — dump_page shows the common header fields (flags, page_lsn, page_id, owner, count, free) for newer type formats without reporting status: ok, handles page types 3, 4, 5, and 7, and reports truncated slots and foreign-database pages with accurate status
    lines (tools/columnitectl/src/lib.rs:252-346, crates/buffer/src/page.rs:84-105).
    ──────
    4. Tests
    1. verify::tests::an_empty_index_with_live_rows_is_rejected (crates/storage/src/verify/tests.rs:206-273)
        • What it tries: Builds a closed 10-row database whose unique index fits in a single leaf page, replaces that index root slot with a valid, properly sealed empty B+tree leaf (count = 0, free = 16320) so no child page is orphaned, and checks that verify rejects
        it with "the index lacks the entry of a row".
        • Unchanged code (cargo test -p columnite-storage verify, exit code 0):
          test verify::tests::an_empty_index_with_live_rows_is_rejected ... ok
          test verify::tests::an_intact_file ... ok
          test verify::tests::every_contradiction_is_named ... ok
      test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 65 filtered out; finished in 0.10s
        • Mutation (crates/storage/src/check.rs:153: if found.entries != 0 && found.entries != live.len, exit code 101, reverted):
          thread 'verify::tests::an_empty_index_with_live_rows_is_rejected' (4348463) panicked at crates/storage/src/verify/tests.rs:267:47:
          called `Result::unwrap_err()` on an `Ok` value: Report { tables: Summary { tables: 1, indexes: 1, rows: 10, pages: 4 }, mapping: 4 }
      test result: FAILED. 2 passed; 1 failed; 0 ignored; 0 measured; 65 filtered out; finished in 0.10s

    2. check::tests::crashed_metadata_lock_exclusion_two_flipped_bits_and_newer_type_headers (tools/columnitectl/src/check/tests.rs:410-530)
        • What it tries: Verifies byte/size/mtime immutability and flock mutual exclusion on a crashed database; flips one bit in a mapping page and one in a hot-row page and checks exit 3 blaming only the mapping slot; and verifies dump_page on types 3, 4, 5, 7 with
        format = 2, a truncated slot, and a foreign database. Also passed on Linux via COLUMNITE_TARGET_VOLUME=columnite-target-review-11 sh docker/test.sh cargo nextest run -p columnite-storage -p columnitectl -p columnite-sim -p columnite-bench (146 passed, exit
        code 0).
        • Unchanged code (cargo test -p columnitectl check, exit code 0):
          test check::tests::crashed_metadata_lock_exclusion_two_flipped_bits_and_newer_type_headers ... ok
          test check::tests::damaged_databases ... ok
      test result: ok. 9 passed; 0 failed; 0 ignored; 0 measured; 25 filtered out; finished in 0.99s
        • Mutation (tools/columnitectl/src/lib.rs:317: UnknownFormat { format: 0, .. }, exit code 101, reverted):
          thread 'check::tests::crashed_metadata_lock_exclusion_two_flipped_bits_and_newer_type_headers' (4350341) panicked at tools/columnitectl/src/check/tests.rs:507:13:
          missing flags: 0x5a
          test result: FAILED. 8 passed; 1 failed; 0 ignored; 0 measured; 25 filtered out; finished in 0.96s
    3. check::tests::xx001_opening_faults_exit_damaged_not_unable (tools/columnitectl/src/check/tests.rs:532-568)
        • What it tries: Corrupts both manifests (NoCopy XX001), removes both manifests leaving wal/ and pages/ (Lost XX001), and truncates pages/main.db to 2 slots (XX001), asserting exit code 3.
        • Fails on unchanged code (cargo test -p columnitectl check, exit code 101):
          thread 'check::tests::xx001_opening_faults_exit_damaged_not_unable' (4353243) panicked at tools/columnitectl/src/check/tests.rs:556:5:
          assertion `left == right` failed
            left: [("corrupt_manifests", ExitCode(unix_exit_status(1))), ("lost_manifests", ExitCode(unix_exit_status(1))), ("truncated_page_file", ExitCode(unix_exit_status(1)))]
           right: [("corrupt_manifests", ExitCode(unix_exit_status(3))), ("lost_manifests", ExitCode(unix_exit_status(3))), ("truncated_page_file", ExitCode(unix_exit_status(3)))]
    4. check::tests::overlay_subtracts_blocks_of_removed_files (tools/columnitectl/src/check/tests.rs:570-597)
        • What it tries: Writes, closes, and removes one 64 KiB file per iteration (4 iterations) under a 128 KiB OverlayEnv limit.
        • Fails on unchanged code (cargo test -p columnitectl check, exit code 101):
          thread 'check::tests::overlay_subtracts_blocks_of_removed_files' (4353240) panicked at tools/columnitectl/src/check/tests.rs:586:17:
          assertion `left == right` failed: iteration 2 failed: Some("the log since the last checkpoint changes more than 0 MiB, the limit of this check")
            left: Err(Io)
           right: Ok(65536)
    5. check::tests::overlay_refuses_rename_over_existing_directory (tools/columnitectl/src/check/tests.rs:599-623)
        • What it tries: Compares SimDisk::rename("m/a", "m/wal") against Overlay::rename("a", "wal") when "wal" is an existing directory.
        • Fails on unchanged code (cargo test -p columnitectl check, exit code 101):
          thread 'check::tests::overlay_refuses_rename_over_existing_directory' (4353239) panicked at tools/columnitectl/src/check/tests.rs:615:13:
          assertion `left == right` failed: SimDisk returned Err(InvalidInput("is a directory")), Overlay returned Ok(()) (list: Ok(["wal", "wal"]))
            left: false
           right: true
          test result: FAILED. 9 passed; 3 failed; 0 ignored; 0 measured; 25 filtered out; finished in 1.01s

    Test git diff
      diff --git a/crates/storage/src/verify/tests.rs b/crates/storage/src/verify/tests.rs
      index ebfd399..fe9368f 100644
      --- a/crates/storage/src/verify/tests.rs
      +++ b/crates/storage/src/verify/tests.rs
      @@ -201,3 +201,73 @@ fn every_contradiction_is_named() {
               assert!(error.to_string().starts_with("read of pages/main.db"));
           });
       }
      +
      +#[test]
      +fn an_empty_index_with_live_rows_is_rejected() {
      +    use crate::system::{SYSTEM_ROOT, System};
      +    use columnite_buffer::page::BODY;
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
      +        create(e.clone(), config.geometry, &config.budget)
      +            .await
      +            .unwrap();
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
      +        for n in 0..10 {
      +            let _ = table.insert(&[Datum::Int8(n)]).await.unwrap();
      +        }
      +        db.checkpoint().await.unwrap();
      +        let id = db.store().log().cluster_id;
      +        let end = db.store().wal().insert_position();
      +        db.close().await.unwrap();
      +
      +        let codec = PageCodec::new(id);
      +        let slot_in = |page: &[u8], idx: u64| entry(Page::from_bytes(page).unwrap(), idx).unwrap();
      +        let middle = slot_in(&read(&e, 2).await, 0).unwrap().get();
      +        let leaf = slot_in(&read(&e, middle).await, 0).unwrap().get();
      +        let mapping = read(&e, leaf).await;
      +
      +        let sys_slot = slot_in(&mapping, SYSTEM_ROOT.get()).unwrap().get();
      +        let sys_bytes = read(&e, sys_slot).await;
      +        let sys = System::read(Page::from_bytes(&sys_bytes).unwrap()).unwrap();
      +        let (index_id, index_root) = sys.tables[0].indexes[0];
      +        let index_slot = slot_in(&mapping, index_root.get()).unwrap();
      +
      +        let mut empty_leaf = vec![0; PAGE_SIZE];
      +        let mut header = PageHeader::new(
      +            PageType::BtreeLeaf,
      +            index_root,
      +            Owner::index(index_id).unwrap(),
      +        );
      +        header.free = u16::try_from(BODY.end).unwrap();
      +        header.write_to(&mut empty_leaf);
      +        codec.seal(index_slot, &mut empty_leaf);
      +        write(&e, index_slot.get(), &empty_leaf).await;
      +
      +        let error = verify(&e, id, end).await.unwrap_err();
      +        assert_eq!(
      +            error,
      +            fault(index_root, "the index lacks the entry of a row")
      +        );
      +    });
      +}
      diff --git a/tools/columnitectl/src/check/tests.rs b/tools/columnitectl/src/check/tests.rs
      index 47ddee0..4b95d02 100644
      --- a/tools/columnitectl/src/check/tests.rs
      +++ b/tools/columnitectl/src/check/tests.rs
      @@ -405,3 +405,219 @@ async fn contents<D: Disk>(disk: &D, file: columnite_sys::FileId) -> Vec<u8> {
           read.unwrap();
           bytes
       }
      +
      +#[test]
      +fn crashed_metadata_lock_exclusion_two_flipped_bits_and_newer_type_headers() {
      +    use columnite_base::id::{PageId, Slot};
      +    use columnite_buffer::page::{Owner, PageHeader, PageType};
      +
      +    // 1. Crashed database check leaves every file's bytes, size and mtime untouched,
      +    //    and shares the exclusive directory flock.
      +    let crashed = database(true);
      +    let snapshot = |dir: &Directory| {
      +        let mut snap = BTreeMap::new();
      +        for sub in ["", "wal", "pages"] {
      +            for entry in std::fs::read_dir(dir.0.join(sub)).unwrap() {
      +                let path = entry.unwrap().path();
      +                if path.is_file() {
      +                    let meta = std::fs::metadata(&path).unwrap();
      +                    let rel = path.strip_prefix(&dir.0).unwrap().display().to_string();
      +                    snap.insert(
      +                        rel,
      +                        (
      +                            meta.len(),
      +                            meta.modified().ok(),
      +                            std::fs::read(&path).unwrap(),
      +                        ),
      +                    );
      +                }
      +            }
      +        }
      +        snap
      +    };
      +    let before = snapshot(&crashed);
      +    let (out, code) = crashed.check();
      +    assert_eq!(code, ExitCode::SUCCESS, "{out}");
      +    assert_eq!(snapshot(&crashed), before);
      +
      +    let held = File::open(&crashed.0).unwrap();
      +    held.try_lock().unwrap();
      +    let (locked_out, locked_code) = crashed.check();
      +    assert_eq!(locked_code, ExitCode::from(1), "{locked_out}");
      +    assert!(
      +        locked_out.contains("a server or another check uses it"),
      +        "{locked_out}"
      +    );
      +    drop(held);
      +    assert_eq!(crashed.check().1, ExitCode::SUCCESS);
      +
      +    // 2. Flip one bit in a mapping page and one in a hot-row page: exit 3,
      +    //    blames the mapping slot's checksum, and does not blame the hot-row slot.
      +    let closed = database(false);
      +    let (mut mapping_slot, mut hot_slot) = (None, None);
      +    closed.edit(PAGE_FILE, |bytes| {
      +        for (slot, page) in (0u64..).zip(bytes.chunks_mut(PAGE_SIZE)).skip(2) {
      +            if page[4] == PageType::Mapping as u8 && mapping_slot.is_none() {
      +                page[200] ^= 0x01;
      +                mapping_slot = Some(slot);
      +            } else if page[4] == PageType::HotRow as u8 && hot_slot.is_none() {
      +                page[400] ^= 0x80;
      +                hot_slot = Some(slot);
      +            }
      +        }
      +    });
      +    let (mapping_slot, hot_slot) = (mapping_slot.unwrap(), hot_slot.unwrap());
      +    let (out, code) = closed.check();
      +    assert_eq!(code, ExitCode::from(3), "{out}");
      +    assert!(out.contains(&format!("slot {mapping_slot}")), "{out}");
      +    assert!(out.contains("checksum mismatch"), "{out}");
      +    assert!(!out.contains(&format!("slot {hot_slot}")), "{out}");
      +    assert!(out.ends_with("status: damaged\n"), "{out}");
      +
      +    // 3. dump-page on newer type format (format = 2) for types 3, 4, 5, 7,
      +    //    plus truncated slot and foreign database status lines.
      +    let codec = PageCodec::new([0x42; 16]);
      +    for (page_type, name) in [
      +        (PageType::BtreeInner, "btree-inner"),
      +        (PageType::BtreeLeaf, "btree-leaf"),
      +        (PageType::HotRow, "hot-row"),
      +        (PageType::SystemRoot, "system-root"),
      +    ] {
      +        let mut page = vec![0u8; PAGE_SIZE];
      +        let mut h = PageHeader::new(page_type, PageId::new(17), Owner::SYSTEM);
      +        h.flags = 0x5a;
      +        h.format = 2;
      +        h.page_lsn = Lsn::new(8192);
      +        h.count = 11;
      +        h.free = 900;
      +        h.write_to(&mut page);
      +        codec.seal(Slot::MIN, &mut page);
      +        let rendered = crate::dump_page(Some(Slot::MIN), &page, &Ok(codec));
      +        assert!(
      +            rendered.contains(&format!("header: unknown {name} page format 2\n")),
      +            "{rendered}"
      +        );
      +        for field in [
      +            "flags: 0x5a\n",
      +            "page_lsn: 8192\n",
      +            "page_id: 17\n",
      +            "count: 11\n",
      +            "free: 900\n",
      +        ] {
      +            assert!(rendered.contains(field), "missing {field} in {rendered}");
      +        }
      +        assert!(
      +            rendered.ends_with(&format!("status: unknown {name} page format 2\n")),
      +            "{rendered}"
      +        );
      +        assert!(!rendered.contains("status: ok"), "{rendered}");
      +    }
      +    let trunc = crate::dump_page(Some(Slot::MIN), &[0xAA; 500], &Ok(codec));
      +    assert!(
      +        trunc.ends_with("status: truncated: 500 of 16384 bytes\n"),
      +        "{trunc}"
      +    );
      +    let mut foreign = vec![0u8; PAGE_SIZE];
      +    PageHeader::new(PageType::HotRow, PageId::new(3), Owner::SYSTEM).write_to(&mut foreign);
      +    codec.seal(Slot::MIN, &mut foreign);
      +    let other_codec = PageCodec::new([0x99; 16]);
      +    let foreign_out = crate::dump_page(Some(Slot::MIN), &foreign, &Ok(other_codec));
      +    assert!(
      +        foreign_out.contains("written by another database or to another slot"),
      +        "{foreign_out}"
      +    );
      +    assert!(!foreign_out.ends_with("status: ok\n"), "{foreign_out}");
      +}
      +
      +#[test]
      +fn xx001_opening_faults_exit_damaged_not_unable() {
      +    let damaged = ExitCode::from(3);
      +
      +    // 1. Both manifest copies corrupted by bit rot: `Manifests::open` classifies
      +    //    `NoCopy([Invalid(..), Invalid(..)])` as `SqlState::DATA_CORRUPTED` (XX001).
      +    let both_corrupt = database(false);
      +    both_corrupt.edit("MANIFEST.a", |bytes| bytes[100] ^= 1);
      +    both_corrupt.edit("MANIFEST.b", |bytes| bytes[100] ^= 1);
      +    let (_, code_corrupt) = both_corrupt.check();
      +
      +    // 2. Both manifests missing while `wal/` and `pages/` exist: `Manifests::open`
      +    //    returns `ManifestError::Lost("the manifest")` (`XX001`).
      +    let lost_manifests = database(false);
      +    std::fs::remove_file(lost_manifests.0.join("MANIFEST.a")).unwrap();
      +    std::fs::remove_file(lost_manifests.0.join("MANIFEST.b")).unwrap();
      +    let (_, code_lost) = lost_manifests.check();
      +
      +    // 3. `pages/main.db` truncated to 2 slots (missing mapping root in slot 2):
      +    //    `verify` classifies `< 3` slots as `XX001` ("the file is too short").
      +    let short_pages = database(false);
      +    short_pages.edit(PAGE_FILE, |bytes| bytes.truncate(2 * PAGE_SIZE));
      +    let (_, code_short) = short_pages.check();
      +
      +    assert_eq!(
      +        [
      +            ("corrupt_manifests", code_corrupt),
      +            ("lost_manifests", code_lost),
      +            ("truncated_page_file", code_short),
      +        ],
      +        [
      +            ("corrupt_manifests", damaged),
      +            ("lost_manifests", damaged),
      +            ("truncated_page_file", damaged),
      +        ]
      +    );
      +}
      +
      +#[test]
      +fn overlay_subtracts_blocks_of_removed_files() {
      +    let directory = Directory::new();
      +    std::fs::create_dir(directory.0.join("wal")).unwrap();
      +    // 128 KiB limit (32 blocks). Writing and removing one 64 KiB file at a time
      +    // never holds more than 64 KiB in memory.
      +    let overlay = OverlayEnv::new(&directory.0, 128 << 10).unwrap();
      +    let o = overlay.clone();
      +    overlay
      +        .run(async move {
      +            let disk = o.disk();
      +            for i in 0..4 {
      +                let path = format!("wal/seg-{i}.tmp");
      +                let file = disk.create(&path).await.unwrap();
      +                let buf = AlignedBuf::from_slice(&vec![0xA5; 64 << 10]);
      +                let (res, _) = disk.write_at(file, 0, buf).await;
      +                assert_eq!(
      +                    res,
      +                    Ok(64 << 10),
      +                    "iteration {i} failed: {:?}",
      +                    o.failure()
      +                );
      +                disk.close(file).await.unwrap();
      +                disk.remove(&path).await.unwrap();
      +            }
      +        })
      +        .unwrap();
      +}
      +
      +#[test]
      +fn overlay_refuses_rename_over_existing_directory() {
      +    let directory = Directory::new();
      +    std::fs::write(directory.0.join("a"), b"hello").unwrap();
      +    std::fs::create_dir(directory.0.join("wal")).unwrap();
      +    let overlay = OverlayEnv::new(&directory.0, 1 << 20).unwrap();
      +    let o = overlay.clone();
      +    overlay
      +        .run(async move {
      +            let (sim, ov) = (o.sim.disk(), o.disk());
      +            sim.create_dir("m").await.unwrap();
      +            sim.create_dir("m/wal").await.unwrap();
      +            copy(sim, "m/a", b"hello").await;
      +
      +            let sim_res = sim.rename("m/a", "m/wal").await;
      +            let ov_res = ov.rename("a", "wal").await;
      +            assert_eq!(
      +                sim_res.is_ok(),
      +                ov_res.is_ok(),
      +                "SimDisk returned {sim_res:?}, Overlay returned {ov_res:?} (list: {:?})",
      +                ov.list("").await
      +            );
      +        })
      +        .unwrap();
      +}
    ──────
    5. Limits

    • Long gate runs not executed: I did not run the one-billion-key load/verify benchmark or the 10-million-seed storage gate run on the ADR 0018 large VM (out of scope per the brief; I ran 10,000 storage seeds, 60 seconds / 4.47M runs of pages under cargo +nightly
    fuzz, and the Linux nextest suite plus small columnite-bench empty/load/verify/commit runs on io_uring via docker/test.sh).
    • Containerized Linux io_uring: Linux tests and columnite-bench ran inside the Docker Linux VM on macOS (aarch64, named ext4 volume columnite-target-review-11), so wall-clock latency numbers do not reflect bare-metal NVMe.
    • Rule 1 confirmation: Confirmed. Throughout this review I read only the code, docs/review/phase-1/step-11-check-and-gate.md, and the design/format documents it names; I did not read docs/review/reports/, docs/review/audits/, commit messages, git log, or git show.

  ─────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────
````

## Disposition

On `phase1-close` the reviewer's five tests pass, four of them unchanged: the exit codes, the overlay and the
lock were fixed by lens A (`8bc53e5`); the test of an empty index only had to ask for the slot that faults
name since then. Fixes in `0dfd065`.

| Finding | Outcome | Commit |
| --- | --- | --- |
| F1 a damaged manifest or a short page file exits 1 | Fixed in 11A: the manifest is read only for a note, and the opening classifies; the reviewer's test passes. | `8bc53e5` (11A) |
| F2 the pages fuzz target never reaches full sizes, all types or 16 indexes, stops at the first refusal, and misses read paths | Lengths of up to 32 KiB came in 11A. Now the first byte picks a page to begin with: a leaf with a fence of `MAX_KEY` and two entries of `MAX_ENTRY`, a page of rows with all twelve types (nullable and not) and values of 2,048 bytes, or a system root with a table of 16 indexes. After a refused record of rows or of the system root the page must be as it was, and the program goes on; reads copy entry values and ask `update_space` with the row's values. 865,000 runs in three minutes found nothing. A refused B+tree record may leave its page half changed (the first run found that within seconds, in REBUILD); only the hot format promises otherwise, and neither redo, which stops, nor a writer, which panics, uses such a page, so there the program still stops. No corpus is committed: the corpus directory is ignored on purpose, and the pages to begin with do its work. | `0dfd065` |
| F3 the overlay: blocks of removed files, renames onto directories, a replaced file | Fixed in 11A; the reviewer's two tests pass. | `8bc53e5` (11A) |
| F4 faults without file or slot; checksum diagnosis only in `verify` | Faults of `storage::check` and of `page_lsn` name the slot since 11A, and a bad checksum met while opening names its slot (the reviewer's test asserts it). Not changed: "page N is damaged" from the table and the mapping while opening gives the page, not the slot, and `dump-page` does not search for the slot a page was sealed for, which hashes 16 KiB per slot. Both are items for the tooling of Phase 2. | |
| F5 the output is silent on the limit of index checks; no test of an empty index | Help and output state the limit since 11A. The reviewer's test of an empty index on a table with rows is kept. | `8bc53e5` (11A) |
| F6 `dump-page` and format 0; zero fields of the system root, the mapping and index entries | The zero fields were fixed in 10A and 11A. `dump-page` now shows type, format and the owner by kind for any unknown page format, and says "damaged" for format 0, which was never issued. | `0dfd065` |
| Q8 faults are kept across rounds | Fixed in 11A for the manifest. Page faults stay "may refuse" for the rest of a seed, as P1-D12 says. | `8bc53e5` (11A) |
| Q10 `columnite-bench verify` does 100,000 lookups by default | Now one million, as P1-D13 says. `verify` of the bench compares a scan and lookups; `columnitectl check` stays its own step of the gate. | `0dfd065` |

The reviewer's tests are kept (`49f805d`). Changes: the test of an empty index asks for the slot in the
message; the test of the crashed database and of the headers of newer page formats is split in two, for
clippy's limit on the length of a function.
