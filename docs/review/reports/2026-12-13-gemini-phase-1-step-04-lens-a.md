# Phase 1 review, step 4 (manifest), lens A, commit 192deb5

- **Reviewer:** Gemini 4 Carbon, high effort, run by the maintainer (`agy`)
- **Author model:** Claude Opus 5.5
- **Brief:** [step-04-manifest.md](../phase-1/step-04-manifest.md), lens A
- **Verdict:** reject. All findings were checked; what was done with each is under
  [Disposition](#disposition).

The report follows as pasted from the terminal, which wrapped its lines. The `git diff` of the
reviewer's tests is reproduced from the checkout the review ran in.

````text
  1. Verdict

  reject — Blocking defects in create (Q4, Q5) allow a restarted creation (MANIFEST.new present) to overwrite a used, foreign, corrupt, or newer-format wal/0000000000000001.wal and pages/main.db, and allow create to write directories and data files before checking
  MANIFEST.new. Additional blocking defects in the simulation oracle manifest (Q11) allow it to miss lost acknowledged checkpoints after an earlier fault and to excuse keep() violations (SegmentMissing) under Trouble::Io.
  ──────
  2. Findings
  F1. Restarted create overwrites used, short, empty, foreign, or newer-format 0000000000000001.wal and used pages/main.db
  • Location: crates/storage/src/create.rs:226-285
  • Severity: Blocking (Q4 second question; Q5 second and third questions)
  • Scenario:
      1. is_unused (crates/storage/src/create.rs:259-275) reads at most SEGMENT_HEADER + FIRST_BLOCK (8,192 bytes) and evaluates bytes.iter().skip(SEGMENT_HEADER).all(|&b| b == 0).
          • If 0000000000000001.wal has len <= 4096 (including 0), .skip(4096) is empty and vacuously returns Ok(true). wal::files::create_segment (crates/wal/src/files.rs:48-76) writes and fsyncs the full segment under .tmp before renaming to .wal, so an unfinished
          creation never leaves a short, empty, or headerless .wal.
          • is_unused ignores bytes 0..4096 (SegmentHeader) and total file length, so it returns Ok(true) for a segment of a newer WAL format (format = 2, which must be refused with 0A000), another database's segment size, wrong segment number, or non-WAL data.
      • is_unused never reads past offset 8,192: if MANIFEST.new is present (e.g., lost root-directory block after creation, or prepared mark) and block 4096..8192 of 0000000000000001.wal is zero (e.g., lost write) while later blocks hold committed records,
      create deletes and overwrites both the WAL (crates/storage/src/create.rs:169) and pages/main.db.
      2. check_unused (crates/storage/src/create.rs:249-254) only checks path != "pages/main.db" and never stats or reads pages/main.db. If pages/main.db grew beyond 3 * PAGE_SIZE or holds committed pages (page_lsn > 0, counters != (1, 3), or newer FileHeader
      format) while wal/ has no .wal file, create_page_file (crates/storage/src/create.rs:280-285) unlinks and destroys pages/main.db.
  • Evidence: Adversarial tests used_segment_1_with_zero_first_block_is_not_overwritten, short_empty_foreign_or_newer_segment_1_is_not_overwritten, and used_page_file_beside_mark_is_not_overwritten in crates/storage/src/create/tests.rs:359-440 all fail on the
  unchanged code.
  • Suggested fix: Pass geometry into check_unused/is_unused. Decode 0..4096 with SegmentHeader::decode, refusing UnknownFormat(v > 1) (0A000) and rejecting (XX001) any file whose length != geometry.segment_size(), h.log.geometry != geometry, h.number != 1, or h.
  log.timeline != TIMELINE; then stream-read 4096..segment_size in aligned chunks to verify every byte after the header is 0. In check_unused, if pages/main.db exists, verify its length is 0 or 3 * PAGE_SIZE (or torn prefix <= 3 * PAGE_SIZE with no newer format, no
  page_lsn > 0, and no counters != (1, 3)).
  F2. create writes wal/, pages/, segment 1, and pages/main.db before checking MANIFEST.new
  • Location: crates/storage/src/create.rs:140-185, crates/storage/src/create.rs:198-256
  • Severity: Blocking (Q4 first question)
  • Scenario: If MANIFEST.new is a subdirectory (or a file > MANIFEST_SIZE / non-manifest user file), check_empty sees "MANIFEST.new" in disk.list("") and returns Ok(true), and check_unused never inspects MANIFEST.new. create then creates wal/ and pages/, allocates
  and writes the full 64 MiB wal/0000000000000001.wal, and writes pages/main.db (crates/storage/src/create.rs:153-172) before write_file(disk, MARK, ...) fails to open MANIFEST.new at crates/storage/src/create.rs:181.
  • Evidence: Test mark_as_a_directory_writes_nothing in crates/storage/src/create/tests.rs:442-455 fails on the unchanged code (left: ["MANIFEST.new", "pages", "wal"]).
  • Suggested fix: In check_unused (before create_dir, wal::open::create, or create_page_file), open MANIFEST.new via disk.open(MARK) (rejecting directories/links before any writes) and verify len <= MANIFEST_SIZE, refusing any intact newer-format manifest (0A000)
  or non-mark file (NotEmpty).
  F3. Simulation checker manifest accepts lost acknowledged checkpoints after any fault and excuses keep() violations under Trouble::Io
  • Location: testing/sim/src/manifest.rs:481-508
  • Severity: Blocking (Q11)
  • Scenario:
      1. In World::open (testing/sim/src/manifest.rs:483), the check if used.end < acked.end && !unreadable && !gave_up && !self.was_hit() uses self.was_hit() (testing/sim/src/manifest.rs:523-525), which becomes true on the first silent fault and never resets. Once
      one fault occurs in round 1, every subsequent round silently accepts arbitrary rollback of newly acknowledged checkpoints.
      2. In World::explain (testing/sim/src/manifest.rs:497-499), ManifestError::SegmentMissing { other, .. } => other == &Some(Problem::Unreadable) excuses a missing segment whenever the other copy is Unreadable. In manifest.rs, Unreadable occurs only under
      Trouble::Io, where zero silent write faults exist, so every valid copy on disk must have its redo segment; SegmentMissing there proves keep() was violated (Bug::KeepTooLittle). Line 497 also allows any ManifestError::Io unconditionally even when faults ==
      DiskFaults::default().
      3. Coverage gaps: World::faults (testing/sim/src/manifest.rs:640-653) never sets strict_dir_sync: true, arm never runs during create, and removing sync("").await?; after creating MANIFEST.new (crates/storage/src/create.rs:149) fails no test or scenario because
      SimDisk::crash (crates/sys/src/sim/disk.rs:772-775) always commits prefixes of meta_log in FIFO order. Also, links_and_mounts_are_not_followed (crates/sys/src/uring/tests.rs:2728-2781) passes when both RESOLVE_BENEATH and RESOLVE_NO_MAGICLINKS are removed from
      RESOLVE.
  • Evidence: oracle_catches_lost_acknowledged_checkpoint_after_an_earlier_fault and oracle_catches_missing_segment_under_io_trouble (testing/sim/src/manifest.rs:859-984) both fail on unchanged code; removing sync("").await?; at crates/storage/src/create.rs:149
  exited 0 across all create tests and 100,000 manifest seeds; removing RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS at crates/sys/src/uring/disk.rs:37-39 exited 0 on links_and_mounts_are_not_followed.
  • Suggested fix: Track fault count delta (unaccounted_fault) and consume the excuse once when self.acked adjusts after that fault (Misdirected never excuses losing acked); remove the SegmentMissing arm from World::explain; allow ManifestError::Io only when crashes
  or I/O/fsync faults are active in that call; verify m.keep() and post-open durability in World::open; enable strict_dir_sync in manifest.rs; and assert RESOLVE bitmask flags directly alongside a magic-link/escape test.
  F4. Manifests::open reports a prepared wal or pages link/mount as "the manifest is missing" (XX001) instead of SysError::Foreign
  • Location: crates/storage/src/manifests.rs:416-434 (and crates/storage/src/create.rs:108)
  • Severity: Moderate / Non-blocking (Q10)
  • Scenario: When an operator prepares wal or pages as a symlink or separate mount in an uninitialized data directory and starts the server (Manifests::open), disk.list("") returns ["wal"] via getdents without opening "wal". check_names
  (crates/storage/src/manifests.rs:428-433) immediately returns ManifestError::Lost("the manifest") (XX001, hint: "restore the database from a backup") instead of probing disk.list(part) as check_empty does in crates/storage/src/create.rs:210-216. Additionally,
  CreateError::Incomplete(_) (crates/storage/src/create.rs:108) drops SysError::Foreign.hint() if Manifests::open fails at the end of create.
  • Evidence: Test prepared_link_or_mount_is_reported_as_foreign_not_lost_manifest in crates/storage/src/manifests/tests.rs:881-902 fails on the unchanged code.
  • Suggested fix: In check_names (crates/storage/src/manifests.rs:428-433), iterate for part in parts.into_iter().filter(|p| there(p)) and call disk.list(part).await.map_err(failed("list", part))?; before returning ManifestError::Lost("the manifest"); in
  CreateError::hint (crates/storage/src/create.rs:108), forward e.hint() when e wraps SysError::Foreign.
  ──────
  3. Answers

  • Q1: yes — Every field is encoded and decoded little-endian at the exact offsets and sizes of docs/format/manifest.md:25-39 (crates/storage/src/manifest.rs:83-99, crates/storage/src/manifest.rs:112-167); format is checked before file length so every intact non-
  crash copy this version cannot use is is_refused() == true and aborts opening (crates/storage/src/manifest.rs:121-155, crates/storage/src/manifest.rs:243-251, crates/storage/src/manifests.rs:513-522, crates/storage/src/manifests.rs:542-545); and decoded contents
  alone, never the file name, choose the copy even when swapped or copied (crates/storage/src/manifests.rs:523-541).
  • Q2: yes — Neither Manifests::open, Manifests::update, nor create overwrites a manifest copy unless the other file holds a durable copy with its log (except P1-D12's out-of-scope silent LostWrite hidden from reads until power failure): make_good fsyncs FILES[own]
  first (crates/storage/src/manifests.rs:610-611), explicitly opens and fsyncs FILES[other] when a fallback exists rather than merely reading it back from cache (crates/storage/src/manifests.rs:612-617), rewrites and fsyncs FILES[own]
  (crates/storage/src/manifests.rs:624), and verifies both (crates/storage/src/manifests.rs:626-627); update reads FILES[self.at] back and rewrites + fsyncs + re-verifies it before writing FILES[1 - self.at] (crates/storage/src/manifests.rs:401-406); create refuses
  if either manifest exists (crates/storage/src/create.rs:202-208).
  • Q3: yes — Outside P1-D12's two documented limits (LostWrite hidden until crash followed by a torn next write, and damage to the sole good copy while the other is torn before opening completes), the database always opens with the newest valid readable copy
  (retrying one SysError::Io per read at crates/storage/src/manifests.rs:453-458), and keep() is always <= the redo LSN of every copy a later opening may use (crates/storage/src/manifests.rs:407, crates/storage/src/manifests.rs:548-557,
  crates/storage/src/manifests.rs:628-629).
  • Q4: yes — First question: yes (Manifests::open only calls sync_dir before checks at crates/storage/src/manifests.rs:326-335, but when MANIFEST.new is a directory, create creates wal/, pages/, segment 1, and pages/main.db at crates/storage/src/create.rs:153-172
  before failing on MANIFEST.new at crates/storage/src/create.rs:181, F2); second question: yes (Manifests::open refuses all required invalid states at crates/storage/src/manifests.rs:420-425 and crates/storage/src/manifests.rs:513-598, and refuses no single-
  fault/crash state, but create beside MANIFEST.new accepts and overwrites newer-format, foreign-geometry, corrupt/short segment 1 files and used/foreign/newer-format pages/main.db at crates/storage/src/create.rs:234-285, F1).
  • Q5: no — check_empty (crates/storage/src/create.rs:198-223) matches P1-A18's table; (1) rename of MANIFEST.new -> MANIFEST.a is the sole commit point: yes (crates/storage/src/create.rs:185); (2) restarted create can overwrite a used log or main.db: yes, if
  segment 1's first data block 4096..8192 is zero while 8192.. has records, or pages/main.db is used while wal/ has no segments (crates/storage/src/create.rs:249-285, F1); (3) is_unused right for short, empty, or other-database segment 1: no, len <= 4096 is
  vacuously true and 0..4096 + length are unchecked (crates/storage/src/create.rs:263-274, F1); (4) can create return Ok before durable: no (crates/storage/src/create.rs:169-191, crates/storage/src/manifests.rs:329-335, crates/storage/src/manifests.rs:604-630).
  • Q6: no — (1) Two runtimes cannot use one directory on accepted local filesystems: open_again creates an independent open file description for flock(LOCK_EX | LOCK_NB) (crates/sys/src/uring/mod.rs:142-155, crates/sys/src/uring/mod.rs:209-250,
  crates/sys/src/uring/mod.rs:658-672); (2) lock cannot be free in user space while I/O lands across clean end, panic, kill -9, failed drain, or pre-6.9 ftruncate (dir_lock is registered in the ring at crates/sys/src/uring/mod.rs:307-311, closed is set before
  draining at crates/sys/src/uring/mod.rs:799-802 blocking pre-6.9 ftruncate at crates/sys/src/uring/disk.rs:338-342, and Ring::drop unlocks only when in_flight == 0 at crates/sys/src/uring/ring.rs:673-695; see Section 5 for kernel-level limits); (3) lock cannot
  stay held forever on failed start or via execed children (unlock() on create_ring error at crates/sys/src/uring/mod.rs:687-691, separate dir_lock not stored in leaked slots, O_CLOEXEC on all fds at crates/sys/src/uring/mod.rs:210 and
  crates/sys/src/uring/disk.rs:120).
  • Q7: no — (1) No UringDisk operation can follow a symlink, magic link, or mount below data_dir or leave it: check_path/check_dir forbid /, ., .. (crates/sys/src/path.rs:19-45), open_at passes all four RESOLVE_* flags (crates/sys/src/uring/disk.rs:37-40,
  crates/sys/src/uring/disk.rs:116-144), mkdirat/unlinkat/renameat operate on a single component inside an open_at-verified O_PATH | O_DIRECTORY fd without following trailing links or mounts (crates/sys/src/uring/disk.rs:150-158, crates/sys/src/uring/disk.rs:265-273,
  crates/sys/src/uring/disk.rs:370-398; note a directory swapped in between rename's statx and RenameAt can be renamed inside data_dir), and list reads /proc/self/fd/N of the verified fd (crates/sys/src/uring/disk.rs:403-424); (2) EXDEV/ELOOP from openat2 is never
  anything else (crates/sys/src/uring/disk.rs:140-141), yes other errnos hide trailing links/mounts (EEXIST on create/create_dir over a symlink at crates/sys/src/uring/disk.rs:268-281, EBUSY on remove/rename of a mountpoint); (3) a dropped future before the last
  request is a disk no-op: yes (crates/sys/src/uring/disk.rs:134, crates/sys/src/uring/disk.rs:380-397).
  • Q8: yes — Every unsafe block in scope is sound: SQE pointers point into Vec or AlignedBuf heap storage (no Box retag) kept with Rc<Fd>s in Ring::slots until CQE processing or leaked if drain fails (crates/sys/src/uring/ring.rs:76-94,
  crates/sys/src/uring/ring.rs:415-461, crates/sys/src/uring/ring.rs:498-522, crates/sys/src/uring/ring.rs:594-599, crates/sys/src/uring/disk.rs:116-258); libc::statx is 256 bytes matching Linux UAPI struct statx (crates/sys/src/uring/disk.rs:171-179); and every Fd
  is valid while used and closed exactly once via Fd::close (mem::forget) or Drop (crates/sys/src/uring/fd.rs:52-82, crates/sys/src/uring/mod.rs:212, crates/sys/src/uring/mod.rs:677).
  • Q9: yes — Every file handle is closed on every success and error path and every operation is awaited to completion in manifests.rs and create.rs (crates/storage/src/manifests.rs:461-474, crates/storage/src/manifests.rs:576-591,
  crates/storage/src/manifests.rs:610-616, crates/storage/src/manifests.rs:636-682, crates/storage/src/create.rs:143-145, crates/storage/src/create.rs:260-299), and no, a later update call cannot do harm because self.stopped = true is set before the first .await and
  cleared only on success (crates/storage/src/manifests.rs:379-411).
  • Q10: no — SQLSTATEs, error texts, and non-destructive hints match P1-A18 (crates/storage/src/manifest.rs:302-318, crates/storage/src/manifests.rs:207-279, crates/storage/src/create.rs:88-111), and SysError::Foreign reaches the operator with its hint from create
  (crates/storage/src/create.rs:210-216) and WalError (crates/wal/src/error.rs:109-112), but not from Manifests::open when wal or pages is a prepared symlink/mount without a manifest: check_names returns ManifestError::Lost("the manifest") (XX001) instead
  (crates/storage/src/manifests.rs:428-433, F4; CreateError::Incomplete at crates/storage/src/create.rs:108 also drops e.hint()).
  • Q11: yes — World::open disables the lost-acknowledged-update check permanently after any fault (!self.was_hit() at testing/sim/src/manifest.rs:483) and never checks m.keep() directly; World::explain excuses SegmentMissing { other: Some(Unreadable) } under
  Trouble::Io and any ManifestError::Io under calm faults (testing/sim/src/manifest.rs:497-499); strict_dir_sync and creation silent faults are never enabled (testing/sim/src/manifest.rs:640-653); P1-A24 on Linux is covered by links_and_mounts_are_not_followed
  (crates/sys/src/uring/tests.rs:2728-2781) and what_cannot_be_checked (tools/columnitectl/src/check/overlay.rs:115-134), and yes, links_and_mounts_are_not_followed passes when both RESOLVE_BENEATH and RESOLVE_NO_MAGICLINKS are removed
  (crates/sys/src/uring/disk.rs:37-39, F3).
  • Q12: no — Neither Manifest::decode (crates/storage/src/manifest.rs:112-167, crates/wal/src/scan.rs:67-80), dump_manifest (tools/columnitectl/src/manifest.rs:30-54), nor error Display implementations (crates/storage/src/manifest.rs:265-298,
  crates/storage/src/manifests.rs:121-194, crates/storage/src/create.rs:54-76) can panic or overflow on any input, and yes, dump-manifest bounds its read to MANIFEST_SIZE + 1 (4,097 bytes) via f.take(len as u64) (tools/columnitectl/src/lib.rs:472,
  tools/columnitectl/src/lib.rs:540-550).
  ──────
  4. Tests

  Brief's three deliberate bugs checked first (all reverted):

  1. Drop RESOLVE_NO_XDEV (crates/sys/src/uring/disk.rs:40): caught by uring::tests::links_and_mounts_are_not_followed (exit code 100).
  2. Skip first sync_and_close of FILES[own] in make_good (crates/storage/src/manifests.rs:611): caught by manifests::tests::a_kill_then_a_misdirected_rewrite_then_a_power_failure on seed 22 (exit code 101).
  3. Remove sync("").await?; after creating MANIFEST.new (crates/storage/src/create.rs:149): caught by no test and no manifest scenario seed (cargo test -p columnite-storage create, cargo test -p columnite-sim manifest, and 100,000 seeds of manifest all exited 0,
  F3).

  Baseline runs on unchanged code: docker/test.sh cargo nextest run -p columnite-sys -p columnite-storage -p columnitectl (254 passed, exit 0), docker/lock-test.sh (2 passed, exit 0), and columnite-sim --profile sim -- manifest --from 0 --seeds 1000000 (1,000,000
  seeds, 0 failed, exit 0).
  Adversarial tests added

  1. create::tests::used_segment_1_with_zero_first_block_is_not_overwritten (crates/storage/src/create/tests.rs:359-371)
      • Tries: Calls create with MANIFEST.new beside a wal/0000000000000001.wal whose first 4 KiB block after the header is zero while offset 8,192 holds a record.
      • Mutation: Fails on unchanged code (F1).
      • Output (cargo test -p columnite-storage create, exit code 101):
    thread 'create::tests::used_segment_1_with_zero_first_block_is_not_overwritten' panicked at crates/storage/src/create/tests.rs:368:5:
    create overwrote a used segment 1 whose records lay after offset 8192
  2. create::tests::short_empty_foreign_or_newer_segment_1_is_not_overwritten (crates/storage/src/create/tests.rs:373-426)
      • Tries: Calls create with MANIFEST.new beside empty (0 B), short (4096 B), zero-header (128 KiB), format-2 (0A000), and 256 KiB-geometry 0000000000000001.wal files.
      • Mutation: Fails on unchanged code (F1).
      • Output (cargo test -p columnite-storage create, exit code 101):
        thread 'create::tests::short_empty_foreign_or_newer_segment_1_is_not_overwritten' panicked at crates/storage/src/create/tests.rs:423:5:
    create overwrote non-unfinished segment 1 cases: ["empty", "short-4k", "all-zero", "format-2", "other-geometry"]
  3. create::tests::used_page_file_beside_mark_is_not_overwritten (crates/storage/src/create/tests.rs:428-441)
      • Tries: Calls create with MANIFEST.new beside a pages/main.db grown to 4 slots with user data and no WAL segments.
      • Mutation: Fails on unchanged code (F1).
      • Output (cargo test -p columnite-storage create, exit code 101):
        thread 'create::tests::used_page_file_beside_mark_is_not_overwritten' panicked at crates/storage/src/create/tests.rs:438:5:
        create deleted and overwrote a used pages/main.db
  4. create::tests::mark_as_a_directory_writes_nothing (crates/storage/src/create/tests.rs:443-456)
      • Tries: Creates MANIFEST.new as a directory and verifies create fails without writing directories or data files.
      • Mutation: Fails on unchanged code (F2).
      • Output (cargo test -p columnite-storage create, exit code 101):
        assertion `left == right` failed: create wrote directories and data files before checking MANIFEST.new: ["MANIFEST.new", "pages", "wal"]
        test result: FAILED. 9 passed; 4 failed; 0 ignored; 0 measured; 58 filtered out; finished in 1.50s

  5. manifests::tests::prepared_link_or_mount_is_reported_as_foreign_not_lost_manifest (crates/storage/src/manifests/tests.rs:881-902)
      • Tries: Runs create and Manifests::open on a Disk where wal appears in list("") and returns SysError::Foreign when listed/synced.
      • Mutation: Fails on unchanged code (F4).
      • Output (cargo test -p columnite-storage prepared_link_or_mount, exit code 101):
        assertion `left == right` failed: open reported Lost("the manifest") instead of SysError::Foreign
        test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 72 filtered out; finished in 0.00s
  6. manifests::tests::fallback_from_killed_process_is_fsynced_and_lost_write_across_open_keeps_a_durable_copy (crates/storage/src/manifests/tests.rs:904-963)
      • Tries: Verifies (1) an unsynced fallback copy left in page cache by a killed process over torn durable bytes is fsynced by make_good so it survives power failure + bit rot of the newer copy, and (2) a hidden LostWrite on copy 4 across update 5, kill, reopen,
      segment removal, and power failure preserves durable copy 5.
      • Unchanged code (cargo test -p columnite-storage fallback_from_killed_process, exit code 0):
        test manifests::tests::fallback_from_killed_process_is_fsynced_and_lost_write_across_open_keeps_a_durable_copy ... ok
        test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 72 filtered out; finished in 0.02s

      • Mutation (reverted): One-line change at crates/storage/src/manifests.rs:616 replacing sync_and_close(disk, FILES[other], file).await?; with disk.close(file).await.map_err(failed("close", FILES[other]))?;.
      • Mutated output (exit code 101):
        fallback in MANIFEST.a was not fsynced: NoCopy([Invalid(BadMagic), Invalid(Checksum { stored: 400434140, computed: 3641831071 })])
        test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 72 filtered out; finished in 0.00s
  7. uring::tests::lock_holds_for_forgotten_disk_ops_and_racing_link_swaps_stay_inside (crates/sys/src/uring/tests.rs:2783-2877)
      • Tries: On Linux io_uring, checks size_of::<libc::statx>() == 256, renames a file onto a symlink pointing to an outside directory, races a background thread swapping wal between a real directory and an outside symlink during
      create/write_at/fsync/rename/remove/list, and leaks (mem::forget) kernel-submitted write_at + fsync futures before drop(rt) to verify clean drain before lock release.
      • Unchanged code (docker/test.sh cargo nextest run -p columnite-sys lock_holds_for_forgotten_disk_ops, exit code 0):
        PASS [   0.127s] (1/1) columnite-sys uring::tests::lock_holds_for_forgotten_disk_ops_and_racing_link_swaps_stay_inside
        Summary [   0.130s] 1 test run: 1 passed, 159 skipped
      • Mutation (reverted): One-line change at crates/sys/src/uring/ring.rs:675 replacing self.drain() with ().
      • Mutated output (exit code 100):
        lock must be free after clean drain: SetupError { step: "lock data directory", io_uring: false, source: Custom { kind: WouldBlock, ... } }
        Summary [   0.069s] 1 test run: 0 passed, 1 failed, 159 skipped
  8. manifest::tests::oracle_catches_lost_acknowledged_checkpoint_after_an_earlier_fault & oracle_catches_missing_segment_under_io_trouble (testing/sim/src/manifest.rs:859-984)
      • Tries: Tests World::open after surviving one fault and acknowledging a new checkpoint that is subsequently rolled back without a fault, and tests World::explain when Bug::KeepTooLittle causes SegmentMissing { other: Some(Unreadable) } under Trouble::Io.
      • Mutation: Both fail on unchanged code (F3).
      • Output (cargo test -p columnite-sim oracle_catches, exit code 101):
        failures:
            manifest::tests::oracle_catches_lost_acknowledged_checkpoint_after_an_earlier_fault
            manifest::tests::oracle_catches_missing_segment_under_io_trouble
        test result: FAILED. 0 passed; 2 failed; 0 ignored; 0 measured; 41 filtered out; finished in 0.00s

  Full test diff (git diff)

    diff --git a/crates/storage/src/create/tests.rs b/crates/storage/src/create/tests.rs
    index a413ded..fb9a77b 100644
    --- a/crates/storage/src/create/tests.rs
    +++ b/crates/storage/src/create/tests.rs
    @@ -355,3 +355,103 @@ fn texts_hints_and_sources() {
         }
         assert!(Problem::Missing.to_string().contains("not exist"));
     }
    +
    +#[test]
    +fn used_segment_1_with_zero_first_block_is_not_overwritten() {
    +    let first = "wal/0000000000000001.wal";
    +    let env = almost(1);
    +    run(&env, |e| async move {
    +        let mut block = vec![0; 4096];
    +        block[0] = 0x20;
    +        put(&e, first, (SEGMENT_HEADER + FIRST_BLOCK) as u64, &block).await;
    +    });
    +    assert!(
    +        try_create(&env).is_err(),
    +        "create overwrote a used segment 1 whose records lay after offset 8192"
    +    );
    +}
    +
    +#[test]
    +fn short_empty_foreign_or_newer_segment_1_is_not_overwritten() {
    +    let first = "wal/0000000000000001.wal";
    +    let other_g = Geometry::new(256 << 10).unwrap();
    +    let other_log = LogId {
    +        cluster_id: [9; 16],
    +        timeline: TIMELINE,
    +        geometry: other_g,
    +    };
    +    let mut other_seg = SegmentHeader::new(other_log, 1).unwrap().encode();
    +    other_seg.resize(other_g.segment_size(), 0);
    +    let mut newer_seg = SegmentHeader::new(
    +        LogId {
    +            geometry: G,
    +            ..other_log
    +        },
    +        1,
    +    )
    +    .unwrap()
    +    .encode();
    +    newer_seg[8..12].copy_from_slice(&2u32.to_le_bytes());
    +    let crc = columnite_base::crc32c::crc32c(&newer_seg[..56]);
    +    newer_seg[56..60].copy_from_slice(&crc.to_le_bytes());
    +    newer_seg.resize(G.segment_size(), 0);
    +
    +    let mut overwritten = Vec::new();
    +    for (label, raw) in [
    +        ("empty", vec![]),
    +        ("short-4k", newer_seg[..SEGMENT_HEADER].to_vec()),
    +        ("all-zero", vec![0; G.segment_size()]),
    +        ("format-2", newer_seg),
    +        ("other-geometry", other_seg),
    +    ] {
    +        let env = fresh(7);
    +        run(&env, |e| async move {
    +            e.disk().create_dir(segment::DIRECTORY).await.unwrap();
    +            put(&e, MARK, 0, &[]).await;
    +            let f = e.disk().create(first).await.unwrap();
    +            if !raw.is_empty() {
    +                let buf = AlignedBuf::from_slice(&raw);
    +                e.disk().write_at(f, 0, buf).await.0.unwrap();
    +            }
    +            e.disk().fsync(f).await.unwrap();
    +            e.disk().close(f).await.unwrap();
    +        });
    +        if try_create(&env).is_ok() {
    +            overwritten.push(label);
    +        }
    +    }
    +    assert!(
    +        overwritten.is_empty(),
    +        "create overwrote non-unfinished segment 1 cases: {overwritten:?}"
    +    );
    +}
    +
    +#[test]
    +fn used_page_file_beside_mark_is_not_overwritten() {
    +    let env = almost(2);
    +    run(&env, |e| async move {
    +        e.disk().remove("wal/0000000000000001.wal").await.unwrap();
    +        // Grow `pages/main.db` beyond the 3-slot initial file with user data.
    +        let user_page = vec![0xCD; 16 * 1024];
    +        put(&e, PAGE_FILE, 3 * 16 * 1024, &user_page).await;
    +    });
    +    assert!(
    +        try_create(&env).is_err(),
    +        "create deleted and overwrote a used pages/main.db"
    +    );
    +}
    +
    +#[test]
    +fn mark_as_a_directory_writes_nothing() {
    +    let env = fresh(3);
    +    run(&env, |e| async move {
    +        e.disk().create_dir(MARK).await.unwrap();
    +    });
    +    assert!(try_create(&env).is_err());
    +    let left = run(&env, |e| async move { e.disk().list("").await.unwrap() });
    +    assert_eq!(
    +        left,
    +        vec![MARK.to_owned()],
    +        "create wrote directories and data files before checking MANIFEST.new: {left:?}"
    +    );
    +}
    diff --git a/crates/storage/src/manifests/tests.rs b/crates/storage/src/manifests/tests.rs
    index 693f786..f74abba 100644
    --- a/crates/storage/src/manifests/tests.rs
    +++ b/crates/storage/src/manifests/tests.rs
    @@ -779,3 +779,186 @@ fn a_newer_copy_with_a_lower_checkpoint_end() {
         let error = run(&env, |e| async move { open(&e).await.map(|m| m.anchor()) });
         assert!(error.is_err(), "opened with {error:?}");
     }
    +
    +#[derive(Clone)]
    +struct ForeignSubdir(SimEnv);
    +
    +impl columnite_sys::rng::Rng for ForeignSubdir {
    +    fn next_u64(&self) -> u64 {
    +        self.0.next_u64()
    +    }
    +}
    +
    +impl Env for ForeignSubdir {
    +    type Disk = Self;
    +    type Net = <SimEnv as Env>::Net;
    +    fn disk(&self) -> &Self {
    +        self
    +    }
    +    fn net(&self) -> &Self::Net {
    +        self.0.net()
    +    }
    +    fn now(&self) -> columnite_sys::time::Instant {
    +        self.0.now()
    +    }
    +    fn sleep(&self, d: std::time::Duration) -> impl Future<Output = ()> + 'static {
    +        self.0.sleep(d)
    +    }
    +    fn spawn<F>(&self, f: F) -> columnite_sys::JoinHandle<F::Output>
    +    where
    +        F: Future + 'static,
    +        F::Output: 'static,
    +    {
    +        self.0.spawn(f)
    +    }
    +}
    +
    +#[allow(clippy::unused_async_trait_impl)]
    +impl Disk for ForeignSubdir {
    +    async fn create_dir(&self, p: &str) -> columnite_sys::Result<()> {
    +        self.0.disk().create_dir(p).await
    +    }
    +    async fn create(&self, p: &str) -> columnite_sys::Result<FileId> {
    +        self.0.disk().create(p).await
    +    }
    +    async fn open(&self, p: &str) -> columnite_sys::Result<FileId> {
    +        self.0.disk().open(p).await
    +    }
    +    async fn close(&self, f: FileId) -> columnite_sys::Result<()> {
    +        self.0.disk().close(f).await
    +    }
    +    async fn read_at(
    +        &self,
    +        f: FileId,
    +        off: u64,
    +        buf: AlignedBuf,
    +    ) -> (columnite_sys::Result<usize>, AlignedBuf) {
    +        self.0.disk().read_at(f, off, buf).await
    +    }
    +    async fn write_at(
    +        &self,
    +        f: FileId,
    +        off: u64,
    +        buf: AlignedBuf,
    +    ) -> (columnite_sys::Result<usize>, AlignedBuf) {
    +        self.0.disk().write_at(f, off, buf).await
    +    }
    +    async fn fsync(&self, f: FileId) -> columnite_sys::Result<()> {
    +        self.0.disk().fsync(f).await
    +    }
    +    async fn set_len(&self, f: FileId, len: u64) -> columnite_sys::Result<()> {
    +        self.0.disk().set_len(f, len).await
    +    }
    +    async fn allocate(&self, f: FileId, off: u64, len: u64) -> columnite_sys::Result<()> {
    +        self.0.disk().allocate(f, off, len).await
    +    }
    +    async fn len(&self, f: FileId) -> columnite_sys::Result<u64> {
    +        self.0.disk().len(f).await
    +    }
    +    async fn remove(&self, p: &str) -> columnite_sys::Result<()> {
    +        self.0.disk().remove(p).await
    +    }
    +    async fn rename(&self, from: &str, to: &str) -> columnite_sys::Result<()> {
    +        self.0.disk().rename(from, to).await
    +    }
    +    async fn list(&self, dir: &str) -> columnite_sys::Result<Vec<String>> {
    +        if dir == segment::DIRECTORY {
    +            return Err(SysError::Foreign);
    +        }
    +        self.0.disk().list(dir).await
    +    }
    +    async fn sync_dir(&self, dir: &str) -> columnite_sys::Result<()> {
    +        if dir == segment::DIRECTORY {
    +            return Err(SysError::Foreign);
    +        }
    +        self.0.disk().sync_dir(dir).await
    +    }
    +}
    +
    +/// An empty directory where an operator prepared `wal` (or `pages`) as a
    +/// symbolic link or separate mount has `wal` in `list("")` while opening or
    +/// listing `wal` fails with `SysError::Foreign` (P1-A24). `Manifests::open`
    +/// must report `SysError::Foreign` with its hint, not "the manifest is missing".
    +#[test]
    +fn prepared_link_or_mount_is_reported_as_foreign_not_lost_manifest() {
    +    let env = SimEnv::new(1, SimConfig::default());
    +    let err = run(&env, |e| async move {
    +        e.disk().create_dir(segment::DIRECTORY).await.unwrap();
    +        let foreign = ForeignSubdir(e);
    +        let budget = columnite_base::memory::MemoryBudget::root(
    +            "t",
    +            columnite_base::memory::Limit::Unlimited,
    +        );
    +        let c_err = crate::create::create(foreign.clone(), G, &budget)
    +            .await
    +            .unwrap_err();
    +        assert_eq!(c_err.hint(), SysError::Foreign.hint(), "{c_err}");
    +        Manifests::open(foreign, G).await.err().unwrap()
    +    });
    +    assert_eq!(
    +        err.hint(),
    +        SysError::Foreign.hint(),
    +        "open reported {err:?} instead of SysError::Foreign"
    +    );
    +}
    +
    +#[test]
    +fn fallback_from_killed_process_is_fsynced_and_lost_write_across_open_keeps_a_durable_copy() {
    +    // Part 1 (Q2): fallback copy 4 sits unsynced in the page cache of a killed
    +    // process over torn durable bytes while copy 5 is durable in `.b`. After
    +    // `Manifests::open` returns `Ok`, BOTH files must be durable on disk so
    +    // a power failure followed by bit rot in `.b` still opens from `.a`.
    +    for seed in 0..20 {
    +        let env = database(seed, Some(vec![0; MANIFEST_SIZE]), Some(copy(5).encode()));
    +        run(&env, |e| async move {
    +            let f = e.disk().open(FILES[0]).await.unwrap();
    +            let buf = AlignedBuf::from_slice(&copy(4).encode());
    +            e.disk().write_at(f, 0, buf).await.0.unwrap();
    +            e.disk().close(f).await.unwrap();
    +        });
    +        env.kill();
    +        run(&env, |e| async move {
    +            let m = open(&e).await.unwrap();
    +            assert_eq!((m.anchor(), m.keep()), (anchor(5), anchor(4).redo));
    +        });
    +        env.crash();
    +        assert!(env.sim_disk().corrupt(FILES[1], 100, 0));
    +        run(&env, |e| async move {
    +            let m = open(&e)
    +                .await
    +                .expect("fallback in MANIFEST.a was not fsynced");
    +            assert_eq!(m.anchor(), anchor(4));
    +        });
    +    }
    +
    +    // Part 2 (Q3): a silent `LostWrite` on update 4 (visible to reads until
    +    // power failure), followed by durable update 5, segment removal below
    +    // `keep`, a clean reopen that sees copy 4 as fallback, and a power failure
    +    // that reverts `.a` to copy 2 (whose segment 2 is gone): `.b` holds durable
    +    // copy 5 and the database opens cleanly.
    +    let env = pair(7, 2, 3);
    +    run(&env, |e| async move {
    +        let mut m = open(&e).await.unwrap();
    +        e.sim_disk().set_faults(DiskFaults {
    +            lost_write_ppm: 1_000_000,
    +            ..DiskFaults::default()
    +        });
    +        m.update(anchor(4)).await.unwrap();
    +        e.sim_disk().set_faults(DiskFaults::default());
    +        remove_below(&e, m.keep()).await;
    +        m.update(anchor(5)).await.unwrap();
    +        remove_below(&e, m.keep()).await;
    +    });
    +    env.kill();
    +    run(&env, |e| async move {
    +        let m = open(&e).await.unwrap();
    +        assert_eq!((m.anchor(), m.keep()), (anchor(5), anchor(4).redo));
    +        remove_below(&e, m.keep()).await;
    +    });
    +    env.crash();
    +    run(&env, |e| async move {
    +        let m = open(&e).await.unwrap();
    +        assert_eq!((m.anchor(), m.keep()), (anchor(5), anchor(5).redo));
    +        assert_eq!(m.repaired(), Some((FILES[0], &Problem::LogGone(2))));
    +    });
    +}
    diff --git a/crates/sys/src/uring/tests.rs b/crates/sys/src/uring/tests.rs
    index c1a8433..c715f5d 100644
    --- a/crates/sys/src/uring/tests.rs
    +++ b/crates/sys/src/uring/tests.rs
    @@ -2779,3 +2779,99 @@ fn links_and_mounts_are_not_followed() {
         })
         .unwrap();
     }
    +
    +#[test]
    +fn lock_holds_for_forgotten_disk_ops_and_racing_link_swaps_stay_inside() {
    +    use std::os::unix::fs::symlink;
    +    use std::sync::atomic::AtomicBool;
    +
    +    assert_eq!(std::mem::size_of::<libc::statx>(), 256);
    +    let outside = TestDir::new();
    +    let untouched = vec![("sentinel".into(), b"untouched".to_vec())];
    +    std::fs::write(outside.0.join("sentinel"), b"untouched").unwrap();
    +    let (rt, dir) = runtime();
    +    let env = rt.env();
    +
    +    // 1. Rename onto a symlink to an outside directory replaces the symlink.
    +    symlink(&outside.0, dir.0.join("dir_link")).unwrap();
    +    let e1 = env.clone();
    +    rt.block_on(async move {
    +        let d = e1.disk();
    +        let f = d.create("src_file").await.unwrap();
    +        d.close(f).await.unwrap();
    +        d.rename("src_file", "dir_link").await.unwrap();
    +    })
    +    .unwrap();
    +    assert!(!dir.0.join("dir_link").is_symlink() && dir.0.join("dir_link").is_file());
    +    assert_eq!(snapshot(&outside.0), untouched);
    +
    +    // 2. Concurrent thread swapping `wal` between a directory and a symlink.
    +    let stop = std::sync::Arc::new(AtomicBool::new(false));
    +    let (stop_bg, wal_path, out_path) = (stop.clone(), dir.0.join("wal"), outside.0.clone());
    +    let swapper = std::thread::spawn(move || {
    +        while !stop_bg.load(Ordering::Relaxed) {
    +            let _ = std::fs::remove_dir_all(&wal_path);
    +            let _ = std::fs::remove_file(&wal_path);
    +            let _ = symlink(&out_path, &wal_path);
    +            std::thread::yield_now();
    +            let _ = std::fs::remove_file(&wal_path);
    +            let _ = std::fs::create_dir(&wal_path);
    +            std::thread::yield_now();
    +        }
    +    });
    +    let e2 = env.clone();
    +    let saw_foreign = rt
    +        .block_on(async move {
    +            let (d, mut hits) = (e2.disk(), 0u32);
    +            for i in 0..80 {
    +                let (tmp, dst) = (format!("wal/{i}.tmp"), format!("wal/{i}.wal"));
    +                match d.create(&tmp).await {
    +                    Ok(f) => {
    +                        let _ = d.write_at(f, 0, AlignedBuf::zeroed(ALIGN)).await.0;
    +                        let _ = d.fsync(f).await;
    +                        let _ = d.close(f).await;
    +                        hits += u32::from(d.rename(&tmp, &dst).await == Err(SysError::Foreign));
    +                        let _ = d.remove(&dst).await;
    +                    }
    +                    Err(SysError::Foreign) => hits += 1,
    +                    Err(_) => {}
    +                }
    +                hits += u32::from(d.list("wal").await == Err(SysError::Foreign));
    +            }
    +            hits
    +        })
    +        .unwrap();
    +    stop.store(true, Ordering::Relaxed);
    +    swapper.join().unwrap();
    +    assert!(saw_foreign > 0 && snapshot(&outside.0) == untouched);
    +
    +    // 3. Forgotten (`mem::forget`) disk write and fsync drain before unlock.
    +    let _ = std::fs::remove_file(dir.0.join("wal"));
    +    let _ = std::fs::remove_dir_all(dir.0.join("wal"));
    +    let e3 = env.clone();
    +    let f = rt
    +        .block_on(async move { e3.disk().create("forgotten.dat").await.unwrap() })
    +        .unwrap();
    +    let mut payload = AlignedBuf::zeroed(64 * ALIGN);
    +    payload.fill(0xEE);
    +    let mut w_fut = Box::pin(env.disk().write_at(f, 0, payload));
    +    assert!(poll_once(w_fut.as_mut()).is_pending());
    +    let mut s_fut = Box::pin(env.disk().fsync(f));
    +    assert!(poll_once(s_fut.as_mut()).is_pending());
    +    rt.rt
    +        .ring
    +        .borrow_mut()
    +        .as_mut()
    +        .unwrap()
    +        .enter(0, None)
    +        .unwrap();
    +    std::mem::forget((w_fut, s_fut));
    +    drop(rt);
    +
    +    lock_wait(Duration::ZERO);
    +    let next = UringRuntime::new(&dir.0).expect("lock must be free after clean drain");
    +    let at_lock = snapshot(&dir.0);
    +    std::thread::sleep(Duration::from_millis(30));
    +    assert_eq!(snapshot(&dir.0), at_lock);
    +    drop((next, env));
    +}
    diff --git a/testing/sim/src/manifest.rs b/testing/sim/src/manifest.rs
    index fe36bc4..0598619 100644
    --- a/testing/sim/src/manifest.rs
    +++ b/testing/sim/src/manifest.rs
    @@ -854,4 +854,133 @@ mod tests {
                 assert!(noticed >= least, "{bug:?} was noticed {noticed} times");
             }
         }
    +
    +    #[test]
    +    fn oracle_catches_lost_acknowledged_checkpoint_after_an_earlier_fault() {
    +        let sim = SimEnv::new(11, SimConfig::default());
    +        let geometry = Geometry::new(SEGMENT).unwrap();
    +        let start = geometry.segment_start(1).unwrap();
    +        let env = TestEnv(Rc::new(Shared {
    +            sim: sim.clone(),
    +            bug: Bug::None,
    +            phase: Cell::new(Phase::Other),
    +            open: RefCell::default(),
    +            written: RefCell::default(),
    +            fault_in: Cell::new(None),
    +            in_updates: Cell::new(false),
    +        }));
    +        let world = Rc::new(World {
    +            env,
    +            geometry,
    +            acked: Cell::new(Anchor::new_log(start)),
    +            segments: Cell::new(1),
    +            trouble: Trouble::Rot,
    +            crashes: Cell::new(false),
    +            armed: Cell::new(true),
    +            damaged: Cell::new(false),
    +            gave_up: Cell::new(false),
    +            excused: Cell::new(false),
    +            coverage: Cell::default(),
    +        });
    +        let w = Rc::clone(&world);
    +        let res = sim
    +            .block_on(async move {
    +                assert!(w.create(DiskFaults::default()).await.unwrap());
    +                // Survive one single bit-rot fault in round 1.
    +                assert!(w.env.sim_disk().corrupt(FILES[0], 0, 0));
    +                w.damaged.set(true);
    +                let mut m = w.open(DiskFaults::default()).await.unwrap().unwrap();
    +                assert!(w.checkpoint(&mut m).await);
    +                let older_bytes = {
    +                    let f = w.env.sim_disk().open(FILES[0]).await.unwrap();
    +                    let (_, b) = w
    +                        .env
    +                        .sim_disk()
    +                        .read_at(f, 0, AlignedBuf::zeroed(4096))
    +                        .await;
    +                    w.env.sim_disk().close(f).await.unwrap();
    +                    b
    +                };
    +                // Acknowledge a new checkpoint in a fault-free round.
    +                assert!(w.checkpoint(&mut m).await);
    +                let acked_after_fault = w.acked.get();
    +                assert!(acked_after_fault.end > start);
    +                // Simulate an engine bug that rolls both files back to the older copy
    +                // with zero new faults.
    +                for name in FILES {
    +                    let f = w.env.sim_disk().open(name).await.unwrap();
    +                    let buf = AlignedBuf::from_slice(&older_bytes);
    +                    w.env.sim_disk().write_at(f, 0, buf).await.0.unwrap();
    +                    w.env.sim_disk().fsync(f).await.unwrap();
    +                    w.env.sim_disk().close(f).await.unwrap();
    +                }
    +                w.open(DiskFaults::default()).await
    +            })
    +            .unwrap();
    +        assert!(
    +            res.is_err(),
    +            "World::open accepted a lost acknowledged checkpoint after an earlier fault"
    +        );
    +    }
    +
    +    #[test]
    +    fn oracle_catches_missing_segment_under_io_trouble() {
    +        let sim = SimEnv::new(12, SimConfig::default());
    +        let geometry = Geometry::new(SEGMENT).unwrap();
    +        let start = geometry.segment_start(1).unwrap();
    +        let env = TestEnv(Rc::new(Shared {
    +            sim: sim.clone(),
    +            bug: Bug::KeepTooLittle,
    +            phase: Cell::new(Phase::Other),
    +            open: RefCell::default(),
    +            written: RefCell::default(),
    +            fault_in: Cell::new(None),
    +            in_updates: Cell::new(false),
    +        }));
    +        let world = Rc::new(World {
    +            env,
    +            geometry,
    +            acked: Cell::new(Anchor::new_log(start)),
    +            segments: Cell::new(1),
    +            trouble: Trouble::Io,
    +            crashes: Cell::new(false),
    +            armed: Cell::new(false),
    +            damaged: Cell::new(false),
    +            gave_up: Cell::new(false),
    +            excused: Cell::new(false),
    +            coverage: Cell::default(),
    +        });
    +        let w = Rc::clone(&world);
    +        let truth = sim
    +            .block_on(async move {
    +                assert!(w.create(DiskFaults::default()).await.unwrap());
    +                let mut m = w.open(DiskFaults::default()).await.unwrap().unwrap();
    +                let next_seg = geometry.segment_start(2).unwrap();
    +                let f = w.env.create("wal/0000000000000002.wal").await.unwrap();
    +                w.env.close(f).await.unwrap();
    +                m.update(Anchor {
    +                    redo: next_seg,
    +                    end: Lsn::new(next_seg.get() + 64),
    +                    crc: 9,
    +                })
    +                .await
    +                .unwrap();
    +                // Bug::KeepTooLittle deletes segment 1 while fallback copy 1 still needs it.
    +                w.remove_log(next_seg).await.unwrap();
    +                w.truth().await.unwrap()
    +            })
    +            .unwrap();
    +        // Now the newer copy hits transient read errors (`Unreadable`), so
    +        // `Manifests::open` returns `SegmentMissing` on copy 1 with `other: Some(Unreadable)`.
    +        let err = ManifestError::SegmentMissing {
    +            file: FILES[0],
    +            sequence: 1,
    +            segment: 1,
    +            other: Some(Problem::Unreadable),
    +        };
    +        assert!(
    +            world.explain(&err, &truth, false).is_err(),
    +            "World::explain excused a keep() violation (SegmentMissing) under Trouble::Io"
    +        );
    +    }
     }
  ──────
  5. Limits

  • Kernel block-layer & io_uring exit ordering beyond cgroup throttling (Q6): docker/lock-test.sh throttles /dev/vda via --device-write-bps (cgroup blkio throttling above the device driver) on one Linux kernel and filesystem in Docker, and covers O_DIRECT write and
  fsync (plus fast io-wq storms in a_process_killed_among_worker_requests_changes_nothing_later). I could not empirically measure kill -9 during multi-second fallocate or renameat or sub-driver DMA completion across Linux 6.1+ on ext4, XFS, and Btrfs, nor mount a
  fresh nested bind/tmpfs inside the unprivileged container (CAP_SYS_ADMIN is absent in docker/test.sh, so mount crossing is tested only via /proc on /).
  • Btrfs subvolumes and update ENOSPC (P1-A18, P1-A24): I could not test Btrfs CoW out-of-space during in-place manifest update or Btrfs subvolumes below data_dir because the Docker test volume runs on ext4.
  • Rule 1 confirmation: I confirm that I followed Rule 1 strictly: before and while writing these findings, I read only the code, docs/review/phase-1/step-04-manifest.md, and the documents named in it, and I did not read docs/review/reports/, docs/review/audits/,
  commit messages, or git history (git log, git show).
````

## Disposition

Seven of the reviewer's eight failing tests failed again on `3fe8960`; the fallback test passed, as the
reviewer reported. The fixes are on `phase1-close`.

| Finding | Outcome | Commit |
| --- | --- | --- |
| F1 what a restarted creation replaces | Fixed, in part differently: segment 1 is replaced only if no record can be in it (every byte after the header zero; the header zero, or that of a first segment of this format), read whole; the page file only if it never grew past three slots and is not of a newer format. Not followed: refusing empty, all-zero or foreign-but-empty files. They hold nothing, and refusing them would leave a creation that a dropped write interrupted unable to finish (seen in `a_dropped_manifest_is_noticed`). The reviewer's test now expects exactly that split. P1-A18 updated. | `755958d` |
| F2 the mark checked first | Fixed: a mark that is a directory or longer than a manifest is refused before anything is written. | `755958d` |
| F3.1 lost acknowledgement after an earlier fault | Fixed: excused only by a fault after the anchor that was found was acknowledged, which is what P1-D12's limit needs. 100,000 manifest seeds clean. | `9b1625d` |
| F3.2 missing segment, I/O errors | Fixed: a missing segment is never excused; an I/O error only when the opening's faults allow one. | `9b1625d` |
| F3.3 creation's root sync, resolve flags | Fixed: the simulator kept a prefix of pending name changes at a crash, against D5. Under strict syncs it now keeps any dependency-closed set; the manifest scenario uses strict syncs, pages in half its seeds. Removing the sync now fails 294 of 20,000 seeds. All other scenarios: 30,000 seeds clean each. A test asserts each resolve flag. | `9b1625d` |
| F4 a prepared link at opening | Fixed: opening lists `wal` and `pages` before it says the manifest is lost; a creation that fails at the end keeps the hint. | `755958d` |
| Q7 note: a directory swapped in between the `statx` and the rename | Accepted: both names stay below the data directory, which the resolve flags guarantee; recorded earlier as triage V. | |

The reviewer's tests are kept under plain names.
