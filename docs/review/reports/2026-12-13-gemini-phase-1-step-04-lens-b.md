# Phase 1 review, step 4 (manifest, creation and the directory lock), lens B, commit 9a49b29

- **Reviewer:** Gemini 4 Carbon, high effort, run by the maintainer (`agy`)
- **Author model:** Claude Opus 5.5
- **Brief:** [step-04-manifest.md](../phase-1/step-04-manifest.md), lens B
- **Verdict:** reject. All findings were checked; what was done with each is under
  [Disposition](#disposition).

The report follows as pasted from the terminal, which wrapped its lines, with the `git diff` of the
reviewer's tests that it printed. Spaces at line ends were removed.

````text
  1. Verdict

  reject — The unsafe io_uring / flock / openat2 implementation in columnite-sys and the manifest codec and two-file state machine in columnite-storage are sound, but there are blocking defects under Questions 11 and 4:
  1. The simulation oracle in testing/sim/src/manifest.rs:451-555 (World::open and World::explain) silently accepts multiple durability and keep() violations that it claims to detect (proven by two tests failing on unchanged code).
  2. Resumed creation in crates/storage/src/create.rs:248-259 and crates/storage/src/create.rs:335-347 writes to the data directory before refusing a directory named wal/0000000000000001.tmp, deletes a newer-format (0A000) wal/0000000000000001.tmp, and overwrites an
  intact pages/main.db that has an unsupported page size (0A000) or foreign magic (proven by a test failing on unchanged code).
  ──────
  2. Findings

  F1 (Blocking, Q11) — World::explain excuses Problem::Unreadable with zero faults and excuses keep() violations (SegmentMissing) with two untorn copies under Trouble::Lost
  • Location: testing/sim/src/manifest.rs:506-535 (testing/sim/src/manifest.rs:506-535), testing/sim/src/manifest.rs:470 (testing/sim/src/manifest.rs:470)
  • Scenario:
      1. World::explain checks ManifestError::Io { .. } => may_fail at line 512, but at line 513 checks ManifestError::NoCopy(problems) => problems.contains(&Problem::Unreadable) without checking faults.io_error_ppm > 0 (or even may_fail). Likewise, World::open at
      line 470 sets let unreadable = problem == Some(Problem::Unreadable) from m.repaired() without checking faults.io_error_ppm > 0, letting a buggy Manifests::open claim Problem::Unreadable in a fault-free round (including last_round) to bypass both used !=
      newest.anchor (line 479) and used.end < acked.end (line 488).
      2. World::explain calls if self.out_of_scope(truth) at line 506 before inspecting e. out_of_scope (lines 527–535) checks only self.trouble == Trouble::Lost && self.was_hit() && !truth.copies.iter().flatten().any(|m| self.has_log(truth, m)). Per P1-A18, the
      out-of-scope exception is update n lost, then n + 1 torn (which leaves at least one copy torn/None). Because out_of_scope neither requires a torn copy (None) nor checks e, once any earlier LostWrite has been survived in a Trouble::Lost seed, a keep() bug that
      prematurely deletes the segments of two intact, untorn copies ([Some(c2), Some(c3)]), or an unexpected Contradiction / Refused error, sets excused = true, skips last_round, and passes.
  • Evidence: Test manifest::tests::explain_rejects_unreadable_without_io_faults_and_untorn_lost_keep_violations fails on unchanged code.
  • Suggested fix: Pass can_fail_read = faults.io_error_ppm > 0 into World::open and World::explain; gate unreadable and NoCopy on can_fail_read; and in out_of_scope, require truth.copies.iter().any(Option::is_none) and matches!(e, ManifestError::NoCopy(_) |
  ManifestError::SegmentMissing { other: Some(Problem::Invalid(_)), .. }).
  F2 (Blocking, Q11) — World::open excuses unbounded multi-checkpoint rollbacks via gave_up and hit_since
  • Location: testing/sim/src/manifest.rs:465 (testing/sim/src/manifest.rs:465), testing/sim/src/manifest.rs:487-491 (testing/sim/src/manifest.rs:487-491), testing/sim/src/manifest.rs:551-555 (testing/sim/src/manifest.rs:551-555)
  • Scenario:
      1. In World::open line 465, any Err from Manifests::open sets self.gave_up.set(self.trouble == Trouble::Io) — even when the round had io_error_ppm == 0 or aborted at I/O #1 via crash_after_io before any read error or repair occurred. On the next successful
      open, gave_up == true completely disables used.end < acked.end (line 488) with no lower bound and resets self.acked to used (line 491), excusing a rollback across any number of durable checkpoints back to sequence 1.
      2. World::hit_since(used) (lines 551–555) checks whether faults_so_far() exceeds the fault count recorded when used was acknowledged. After three fault-free acknowledged checkpoints C1, C2, C3 (so C2 and C3 occupy both files on disk and sequence 1 is gone), a
      single fault (e.g. BitRot on one file) can at most force fallback by one checkpoint (to C2), never across three checkpoints to sequence 1. Because sequence 1 was acked at fault count 0 and faults_so_far() is now 1, hit_since(start) returns true and excuses
      losing all three checkpoints.
  • Evidence: Test manifest::tests::open_rejects_multi_checkpoint_rollbacks_after_crash_or_single_fault fails on unchanged code.
  • Suggested fix: Arm gave_up only when faults.io_error_ppm > 0 and track the minimum legal fallback anchor (the older durable copy's anchor before the failed open / single fault, i.e. at most the previous entry in self.acks), refusing used.end < min_fallback.end
  even when gave_up or hit_since holds.
  F3 (Blocking, Q4 / Q5) — create mutates the directory before refusing a directory wal/0000000000000001.tmp, and overwrites newer-format .tmp or unsupported-page-size / foreign pages/main.db
  • Location: crates/storage/src/create.rs:152-161 (crates/storage/src/create.rs:152-161), crates/storage/src/create.rs:248-259 (crates/storage/src/create.rs:248-259), crates/storage/src/create.rs:335-347 (crates/storage/src/create.rs:335-347)
  • Scenario:
      1. When MANIFEST.new exists and wal/0000000000000001.tmp is a directory (and pages/ does not exist yet), check_unused (create.rs:256) skips name == unfinished without inspecting it and returns Ok(()). create then creates pages/ and syncs "" (create.rs:155-161)
      — writing to disk before all checks have passed — before wal::open::create (crates/wal/src/files.rs:146) fails on remove("wal/0000000000000001.tmp") with WalError::Stopped (58030 instead of CreateError::NotEmpty 55000).
      2. If wal/0000000000000001.tmp is a regular file containing a Format 2 SegmentHeader (from an interrupted creation of a newer release) or non-zero records after its header, check_unused ignores it and wal::open::create deletes it and overwrites the directory.
      (On Linux UringDisk, if 0000000000000001.tmp is a symlink, clean silently unlinkats it without reporting SysError::Foreign.)
      3. page_file_unused (create.rs:343-346) rejects <= 3 * PAGE_SIZE files only on Err(PageError::UnknownFileFormat(_)). An intact Format 1 pages/main.db with another valid power-of-two page size (PageError::PageSize(8192), which PageError::is_unsupported() in
      crates/buffer/src/page.rs:634-639 classifies as 0A000 unsupported format) or a <= 48 KiB non-Columnite file (e.g., an SQLite main.db, PageError::BadMagic) returns Ok(true) and is deleted and overwritten by create_page_file (create.rs:354). Because
      create_page_file always writes a fresh file whose slot 0 has zeros in 36..16384, an interrupted creation can only leave Ok(_), NeverWritten, or WrongSize(_).
  • Evidence: Test create::tests::unfinished_creation_checks_all_entries_before_writing_and_preserves_foreign_hint fails on unchanged code.
  • Suggested fix: Run is_unused(disk, &path) on unfinished (0000000000000001.tmp) as well as first, map SysError::InvalidInput(_) on 0000000000000001.wal, 0000000000000001.tmp, and pages/main.db to CreateError::NotEmpty(path), and change page_file_unused (create.
  rs:343-346) to Ok(matches!(FileHeader::decode(slot), Ok(_) | Err(PageError::NeverWritten | PageError::WrongSize(_)))).
  F4 (Major, Q10) — create::check_unused swallows SysError::Foreign on MANIFEST.new
  • Location: crates/storage/src/create.rs:236-238 (crates/storage/src/create.rs:236-238)
  • Scenario: If MANIFEST.new is a symbolic link or file bind-mount, read_prefix(disk, MARK, ...) fails in UringDisk::open with Err(SysError::Foreign). Line 236 matches Err(SysError::InvalidInput(_) | SysError::Foreign) and returns CreateError::NotEmpty("MANIFEST.
  new") (SQLSTATE 55000, hint "choose an empty directory"), discarding SysError::Foreign and its P1-A24 hint.
  • Evidence: Sub-case 3 of create::tests::unfinished_creation_checks_all_entries_before_writing_and_preserves_foreign_hint fails on unchanged code.
  • Suggested fix: Remove | SysError::Foreign from create.rs:236 so it falls through to Err(e) => return Err(failed("read", MARK)(e).into()), preserving SysError::Foreign.hint().
  F5 (Minor, Q11) — Additional gaps in testing/sim/src/manifest.rs and links_and_mounts_are_not_followed
  • Location: testing/sim/src/manifest.rs:216-220 (testing/sim/src/manifest.rs:216-220), testing/sim/src/manifest.rs:658-660 (testing/sim/src/manifest.rs:658-660), testing/sim/src/manifest.rs:805-824 (testing/sim/src/manifest.rs:805-824), crates/sys/src/uring/tests.
  rs:2743-2796 (crates/sys/src/uring/tests.rs:2743-2796)
  • Scenario:
      1. World::arm never runs before World::create, and TestEnv::opened tracks only FILES (MANIFEST.a, MANIFEST.b), never MANIFEST.new; silent faults (Dropped, Lost, Misdirected) never reach create in the scenario (covered only by directed tests in create/tests.rs).
      2. World::open never checks post-open m.keep() <= copy.anchor.redo for both copies on disk, and World::arm for Rot/Moved (line 658) requires has_log on both copies before injecting rot/removal — skipping fault injection if a bug already deleted the fallback's
      segment.
      3. Empirically, uring::tests::links_and_mounts_are_not_followed passes when both RESOLVE_BENEATH and RESOLVE_NO_MAGICLINKS are removed from RESOLVE (only every_resolve_flag_is_set fails), because RESOLVE_NO_SYMLINKS implies LOOKUP_NO_MAGICLINKS in Linux
      fs/open.c and no concurrent directory move out of data_dir is exercised.
  • Suggested fix: Check post-open truth (copies both Some, m.keep() <= c.anchor.redo) at the end of World::open; track MARK in TestEnv::opened; and gate Rot/Moved on c.is_some() after a clean open rather than has_log.
  F6 (Minor, Q10) — Device-error hint on MANIFEST.{a,b} relies on dump-manifest without mentioning WAL segment presence
  • Location: crates/storage/src/manifests.rs:255-268 (crates/storage/src/manifests.rs:255-268), tools/columnitectl/src/manifest.rs:49-53 (tools/columnitectl/src/manifest.rs:49-53)
  • Scenario: If FILES[own] fails fsync/write with SysError::Io when FILES[other] holds an older syntactically valid copy whose WAL segment was already deleted (Problem::LogGone, possible after an earlier misdirected update), the hint says: "if this file keeps
  failing and columnitectl dump-manifest shows that the other copy is valid, move this one out of the data directory and start again". dump-manifest prints status: ok without checking wal/ (moving rather than deleting avoids data loss, and dump-manifest prints a
  note: redo starts in wal/... line, so the file can be moved back).
  • Suggested fix: Clarify the hint to "shows status: ok and the WAL segment it names still exists".
  ──────
  3. Answers
  • Q1: yes — Manifest::encode_unchecked and Manifest::decode match every offset, size, little-endian integer, zero padding, and dual CRC32C of manifest.md (crates/storage/src/manifest.rs:83-168); format != 1 is checked at manifest.rs:122 before length (manifest.
  rs:125), CopyError::is_refused (manifest.rs:243-251) and choose (crates/storage/src/manifests.rs:517-525) refuse every non-crash state before any write, and copy selection uses sequence/contents alone (manifests.rs:533-545, tools/columnitectl/src/manifest.rs:30-
  54).
  • Q2: yes — Every overwrite in make_good (crates/storage/src/manifests.rs:608-634), Manifests::update (manifests.rs:399-406), and create (crates/storage/src/create.rs:183-192) first ensures the other copy is durable with its log; when a fallback exists, make_good
  explicitly opens and fsyncs FILES[other] (manifests.rs:619-620) as well as fsyncing and rewriting+fsyncing FILES[own] (manifests.rs:614-615, 628) before reading both back (manifests.rs:630-631).
  • Q3: yes — Except for the out-of-scope double-faults documented in P1-D12 (LostWrite hidden until power loss followed by a torn write, or rot while the other copy is torn), choose selects the newest valid readable copy (crates/storage/src/manifests.rs:527-570)
  and keep() is set to oldest.anchor.redo at open (manifests.rs:632-633) and last.redo only after next is durable in update (manifests.rs:406-407).
  • Q4: no (first and third sub-questions fail; second passes) — Manifests::open performs only directory syncs and reads before make_good (crates/storage/src/manifests.rs:325-336) and refuses no crash/1-fault state, but create creates and syncs pages/ before failing
  on a directory wal/0000000000000001.tmp (crates/storage/src/create.rs:155-161, 256), and accepts/overwrites a Format 2 wal/0000000000000001.tmp (create.rs:256) and an intact <= 48 KiB pages/main.db with unsupported PageSize (0A000) or foreign magic (create.rs:343-
  346).
  • Q5: no (table/overwrite sub-question fails for .tmp and page_file_unused; commit-point, is_unused, and durability sub-questions pass) — disk.rename(MARK, FILES[0]) is the sole commit point (crates/storage/src/create.rs:187), is_unused properly handles empty,
  short, and foreign-cluster segment 1 files by scanning all bytes past the header (create.rs:297-330), and create returns Ok only after Manifests::open makes everything durable (create.rs:191-193), but check_unused skips wal/0000000000000001.tmp (create.rs:256) and
  page_file_unused misses PageError::PageSize (0A000) and BadMagic (create.rs:343-346).
  • Q6: yes (no overlap, no early release, no permanent leak) — UringRuntime::new verifies a known local mount via /proc/self/fdinfo + mountinfo (crates/sys/src/uring/mod.rs:142-198, 658-664), opens a separate O_CLOEXEC file description dir_lock (uring/mod.rs:209-
  217, 667), acquires flock(LOCK_EX | LOCK_NB) (uring/fd.rs:39-41), unlocks on setup failure (uring/mod.rs:687-691), registers dir_lock in io_uring so the kernel holds flock until all in-flight/worker requests finish after kill -9 or a failed drain (uring/mod.
  rs:307-311, uring/ring.rs:594-599, 687-690), and sets closed = true before draining so pre-6.9 ftruncate cannot run after unlock (uring/mod.rs:799, uring/disk.rs:338-340).
  • Q7: yes (no UringDisk operation follows a link/mount or leaves data_dir, and dropped multi-step futures are no-ops; see caveats on error codes) — check_path/check_dir forbid /, ., .. (crates/sys/src/path.rs:19-45); open_at uses OpenAt2 with all four RESOLVE_*
  flags (crates/sys/src/uring/disk.rs:37-40, 116-144); directory_of opens parent directories that way with O_PATH | O_DIRECTORY while mkdirat/unlinkat/renameat/statx(AT_SYMLINK_NOFOLLOW) receive single-component names and do not follow trailing symlinks or cross
  mountpoints (disk.rs:150-158, 265-273, 370-398); list reads entries from the already-resolved fd (disk.rs:403-424); dropping before the final SQE only closes O_PATH fds / statx buffers (disk.rs:134, 190); ELOOP/EXDEV from openat2 always indicate a link, mount, or
  RESOLVE_BENEATH escape, though O_CREAT | O_EXCL, mkdirat, and renameat/unlinkat on a trailing link or mountpoint yield EEXIST (AlreadyExists) or EBUSY (Os(16)) rather than Foreign (disk.rs:141, 268, 278, 373, 388).
  • Q8: yes — Every unsafe block in uring/mod.rs (212, 484, 512, 677), uring/fd.rs (54, 70, 81), uring/ring.rs (282, 442, 529, 549, 569), and uring/disk.rs (112, 129, 171, 185, 231, 239, 255, 272, 342, 375, 397) is sound: SQE pointers reference Vec or AlignedBuf
  heap allocations owned by Slot::owned (no Box/CString move-retagging, leaked via mem::forget if drain fails at ring.rs:597), Slot::fds holds Rc<Fd> clones until CQE completion (ring.rs:209, 457, 653-658), libc::statx is 256 bytes / 8-byte aligned all-integer
  #[repr(C)] matching Linux struct statx (disk.rs:171-178), Fd::close uses mem::forget(self) so Fd::drop never double-closes (fd.rs:65-82), and Abandon::CloseResult closes unobserved OpenAt2 fds (ring.rs:161, 603-608).
  • Q9: yes — Every opened FileId in manifests.rs (466-477, 581-594, 614-621, 660-683) and create.rs (145-146, 277-286, 311-327, 352-370) is closed on both Ok and Err paths with every disk future .awaited, and Manifests::update sets self.stopped = true before its
  first I/O (manifests.rs:397), blocking all subsequent updates after any I/O error or dropped future (manifests.rs:379).
  • Q10: no — SQLSTATEs and SysError::Foreign propagation from Manifests::open, wal::WalError, and prepared wal//pages/ directories in create are right (crates/sys/src/error.rs:79-101, crates/wal/src/error.rs:107-121, crates/storage/src/manifests.rs:207-278, 429-432,
  crates/storage/src/create.rs:212-218), except create::check_unused turns SysError::Foreign on MANIFEST.new into CreateError::NotEmpty (55000, losing the Foreign hint, create.rs:236-238), reports 58030 Io instead of 55000 NotEmpty on directory wal/0000000000000001.
  tmp (create.rs:256), and ManifestError::hint on SysError::Io/NotWritten (manifests.rs:255-268) should note checking WAL segment existence alongside dump-manifest.
  • Q11: yes (blocking: the checker misses violations it claims to detect, and links_and_mounts_are_not_followed passes without two RESOLVE flags) — World::explain accepts Problem::Unreadable when may_fail == false (testing/sim/src/manifest.rs:513) and excuses
  SegmentMissing with two untorn copies under Trouble::Lost (manifest.rs:506, 527-535), World::open excuses unbounded multi-checkpoint rollbacks via gave_up and hit_since (manifest.rs:465, 488, 551-555), silent faults never reach create/MARK (manifest.rs:216-220,
  805-819), and on Linux links_and_mounts_are_not_followed (crates/sys/src/uring/tests.rs:2743-2796) passes if RESOLVE_BENEATH or RESOLVE_NO_MAGICLINKS is removed (covered only by every_resolve_flag_is_set at tests.rs:2731 and forgotten_operations_and_swapped_links
  at tests.rs:2799).
  • Q12: no (cannot panic or overflow; dump-manifest read is bounded) — Manifest::decode uses bounds-checked slicing (crates/storage/src/manifest.rs:113, 125) and checked/saturating arithmetic in Geometry and Anchor::is_possible (crates/wal/src/segment.rs:64-124,
  crates/wal/src/scan.rs:66-80); dump_manifest (tools/columnitectl/src/manifest.rs:30-54) and all error Display impls cannot panic or overflow; and columnitectl dump-manifest bounds its file read to MANIFEST_SIZE + 1 = 4,097 bytes via f.take(len as u64)
  (tools/columnitectl/src/lib.rs:478, 545-555).
  ──────
  4. Tests
  Brief's three deliberate bugs (verified empirically and reverted)
  1. Drop RESOLVE_NO_XDEV from RESOLVE (crates/sys/src/uring/disk.rs:40): Failed uring::tests::every_resolve_flag_is_set and uring::tests::links_and_mounts_are_not_followed (list("proc") succeeded on "/"), exit code 100. Dropping both RESOLVE_BENEATH and
  RESOLVE_NO_MAGICLINKS failed every_resolve_flag_is_set while links_and_mounts_are_not_followed passed.
  2. Skip first sync_and_close of FILES[own] in make_good (crates/storage/src/manifests.rs:615): Failed manifests::tests::a_kill_then_a_misdirected_rewrite_then_a_power_failure (seed 22 rolled back to copy 3) and
  manifests::tests::exhaustive::one_fault_anywhere_and_any_crashes (16 states do not open), exit code 101.
  3. Remove sync("").await? after creating MARK in create (crates/storage/src/create.rs:151): Failed create::tests::cut_off_at_every_io and columnite-sim's manifest::tests::the_manifest_survives_and_every_case_is_reached (seed=95: creation: the manifest is missing
  from the data directory), exit code 101.
  New adversarial tests
  1. manifest::tests::explain_rejects_unreadable_without_io_faults_and_untorn_lost_keep_violations (testing/sim/src/manifest.rs)
      • What it tries: Feeds World::explain (a) NoCopy([Unreadable, Missing]) in a zero-fault round (may_fail == false), and (b) SegmentMissing with two intact, untorn copies on disk under Trouble::Lost after an earlier survived LostWrite.
      • Mutation: None — fails on unchanged code (blocking Finding F1).
      • Output (exit code 101):
        thread 'manifest::tests::explain_rejects_unreadable_without_io_faults_and_untorn_lost_keep_violations' panicked at testing/sim/src/manifest.rs:1135:9:
        World::explain accepted violations: [
            "explain accepted Problem::Unreadable with may_fail == false",
            "explain excused SegmentMissing with two untorn copies under Trouble::Lost",
    ]
    test result: FAILED. 0 passed; 2 failed; 0 ignored; 0 measured; 44 filtered out; finished in 0.00s
  2. manifest::tests::open_rejects_multi_checkpoint_rollbacks_after_crash_or_single_fault (testing/sim/src/manifest.rs)
      • What it tries: Tests World::open when both files on disk are rolled back across 3 durable checkpoints to sequence 1 after (a) a crash-cut opening with io_error_ppm == 0 under Trouble::Io, and (b) a single BitRot fault on one copy after 3 fault-free
      checkpoints.
      • Mutation: None — fails on unchanged code (blocking Finding F2).
      • Output (exit code 101):
    thread 'manifest::tests::open_rejects_multi_checkpoint_rollbacks_after_crash_or_single_fault' panicked at testing/sim/src/manifest.rs:1247:9:
    World::open accepted violations: [
        "World::open excused losing 3 durable checkpoints after a crash-cut opening with 0 read errors",
        "World::open excused losing 3 previously durable checkpoints from a single later fault",
    ]
        test result: FAILED. 0 passed; 2 failed; 0 ignored; 0 measured; 44 filtered out; finished in 0.00s
  3. create::tests::unfinished_creation_checks_all_entries_before_writing_and_preserves_foreign_hint (crates/storage/src/create/tests.rs)
      • What it tries: Exercises resumed create (MANIFEST.new present) against (a) a directory wal/0000000000000001.tmp, (b) a Format 2 wal/0000000000000001.tmp, (c) pages/main.db (<= 48 KiB) with PageSize(8192) (0A000) and SQLite magic, and (d) SysError::Foreign on
      MANIFEST.new.
      • Mutation: None — fails on unchanged code (Findings F3 and F4).
      • Output (exit code 101):
        thread 'create::tests::unfinished_creation_checks_all_entries_before_writing_and_preserves_foreign_hint' panicked at crates/storage/src/create/tests.rs:688:5:
    [
        "create wrote to the data directory before refusing directory wal/0000000000000001.tmp: before=[\"MANIFEST.new\", \"wal\"], after=[\"MANIFEST.new\", \"pages\", \"wal\"]",
            "directory wal/0000000000000001.tmp returned Err(Log(Stopped { operation: \"remove\", file: \"wal/0000000000000001.tmp\", cause: InvalidInput(\"is a directory\") })) instead of NotEmpty",
        "create deleted Format 2 wal/0000000000000001.tmp and overwrote directory",
        "create deleted and overwrote pages/main.db (unsupported-8k-page-size)",
        "create deleted and overwrote pages/main.db (foreign-sqlite-main-db)",
        "SysError::Foreign on MANIFEST.new lost its hint: got err=NotEmpty(\"MANIFEST.new\"), hint=Some(\"choose an empty directory\")",
    ]
    test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 73 filtered out; finished in 0.00s

  4. uring::tests::broken_symlinks_and_dropped_multi_step_path_operations (crates/sys/src/uring/tests.rs, Linux Docker)
      • What it tries: Verifies that dangling relative and absolute symlinks at MANIFEST.a, MANIFEST.b, and broken_wal return SysError::Foreign (never NotFound) across open, list, sync_dir, create, create_dir, remove, and rename, and that dropping multi-request
      create_dir, remove, and rename futures after polling once mutates nothing and leaks zero descriptors.
      • Unchanged run (exit code 0):
            PASS [   0.021s] (1/1) columnite-sys uring::tests::broken_symlinks_and_dropped_multi_step_path_operations
         Summary [   0.021s] 1 test run: 1 passed, 170 skipped

      • 1-line mutation (removed | libc::RESOLVE_NO_SYMLINKS at crates/sys/src/uring/disk.rs:38, then reverted; exit code 100):
        thread 'uring::tests::broken_symlinks_and_dropped_multi_step_path_operations' (338) panicked at crates/sys/src/uring/tests.rs:2916:9:
    assertion `left == right` failed
      left: Err(NotFound)
     right: Err(Foreign)
         Summary [   0.010s] 1 test run: 0 passed, 1 failed, 170 skipped
  Full test diff (git diff)
    diff --git a/crates/storage/src/create/tests.rs b/crates/storage/src/create/tests.rs
    index a70b2d7..a0406b8 100644
    --- a/crates/storage/src/create/tests.rs
    +++ b/crates/storage/src/create/tests.rs
    @@ -465,3 +465,225 @@ fn a_mark_that_is_a_directory_changes_nothing() {
             "create wrote directories and data files before checking MANIFEST.new: {left:?}"
         );
     }
    +
    +#[derive(Clone)]
    +struct ForeignMark(SimEnv);
    +
    +impl Rng for ForeignMark {
    +    fn next_u64(&self) -> u64 {
    +        self.0.next_u64()
    +    }
    +}
    +
    +impl Env for ForeignMark {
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
    +impl Disk for ForeignMark {
    +    async fn create_dir(&self, p: &str) -> columnite_sys::Result<()> {
    +        self.0.disk().create_dir(p).await
    +    }
    +    async fn create(&self, p: &str) -> columnite_sys::Result<columnite_sys::FileId> {
    +        self.0.disk().create(p).await
    +    }
    +    async fn open(&self, p: &str) -> columnite_sys::Result<columnite_sys::FileId> {
    +        if p == MARK {
    +            return Err(SysError::Foreign);
    +        }
    +        self.0.disk().open(p).await
    +    }
    +    async fn close(&self, f: columnite_sys::FileId) -> columnite_sys::Result<()> {
    +        self.0.disk().close(f).await
    +    }
    +    async fn read_at(
    +        &self,
    +        f: columnite_sys::FileId,
    +        off: u64,
    +        buf: AlignedBuf,
    +    ) -> (columnite_sys::Result<usize>, AlignedBuf) {
    +        self.0.disk().read_at(f, off, buf).await
    +    }
    +    async fn write_at(
    +        &self,
    +        f: columnite_sys::FileId,
    +        off: u64,
    +        buf: AlignedBuf,
    +    ) -> (columnite_sys::Result<usize>, AlignedBuf) {
    +        self.0.disk().write_at(f, off, buf).await
    +    }
    +    async fn fsync(&self, f: columnite_sys::FileId) -> columnite_sys::Result<()> {
    +        self.0.disk().fsync(f).await
    +    }
    +    async fn set_len(&self, f: columnite_sys::FileId, len: u64) -> columnite_sys::Result<()> {
    +        self.0.disk().set_len(f, len).await
    +    }
    +    async fn allocate(
    +        &self,
    +        f: columnite_sys::FileId,
    +        off: u64,
    +        len: u64,
    +    ) -> columnite_sys::Result<()> {
    +        self.0.disk().allocate(f, off, len).await
    +    }
    +    async fn len(&self, f: columnite_sys::FileId) -> columnite_sys::Result<u64> {
    +        self.0.disk().len(f).await
    +    }
    +    async fn remove(&self, p: &str) -> columnite_sys::Result<()> {
    +        self.0.disk().remove(p).await
    +    }
    +    async fn rename(&self, from: &str, to: &str) -> columnite_sys::Result<()> {
    +        self.0.disk().rename(from, to).await
    +    }
    +    async fn list(&self, dir: &str) -> columnite_sys::Result<Vec<String>> {
    +        self.0.disk().list(dir).await
    +    }
    +    async fn sync_dir(&self, dir: &str) -> columnite_sys::Result<()> {
    +        self.0.disk().sync_dir(dir).await
    +    }
    +}
    +
    +#[test]
    +fn unfinished_creation_checks_all_entries_before_writing_and_preserves_foreign_hint() {
    +    let mut bugs = Vec::new();
    +
    +    // 1. `wal/0000000000000001.tmp` is a directory beside `MANIFEST.new` (with no
    +    // `pages/` directory yet). `create` must refuse it as `NotEmpty` (`55000`)
    +    // BEFORE creating `pages/` on disk.
    +    {
    +        let env = fresh(10);
    +        run(&env, |e| async move {
    +            put(&e, MARK, 0, &[]).await;
    +            e.disk().create_dir(segment::DIRECTORY).await.unwrap();
    +            e.disk()
    +                .create_dir("wal/0000000000000001.tmp")
    +                .await
    +                .unwrap();
    +        });
    +        let before = run(&env, |e| async move { e.disk().list("").await.unwrap() });
    +        let res = try_create(&env);
    +        let after = run(&env, |e| async move { e.disk().list("").await.unwrap() });
    +        if after != before {
    +            bugs.push(format!(
    +                "create wrote to the data directory before refusing directory wal/0000000000000001.tmp: before={before:?}, after={after:?}"
    +            ));
    +        }
    +        if res != Err(CreateError::NotEmpty("wal/0000000000000001.tmp".into())) {
    +            bugs.push(format!(
    +                "directory wal/0000000000000001.tmp returned {res:?} instead of NotEmpty"
    +            ));
    +        }
    +    }
    +
    +    // 1b. `wal/0000000000000001.tmp` holds a Format 2 WAL segment header (left by an
    +    // interrupted creation of a newer Columnite release). `create` must not silently
    +    // delete it and overwrite the directory with a Format 1 database.
    +    {
    +        let mut newer_tmp = SegmentHeader::new(
    +            LogId {
    +                cluster_id: [0x22; 16],
    +                timeline: TIMELINE,
    +                geometry: G,
    +            },
    +            1,
    +        )
    +        .unwrap()
    +        .encode();
    +        newer_tmp[8..12].copy_from_slice(&2u32.to_le_bytes());
    +        let crc = columnite_base::crc32c::crc32c(&newer_tmp[..56]);
    +        newer_tmp[56..60].copy_from_slice(&crc.to_le_bytes());
    +        newer_tmp.resize(G.segment_size(), 0);
    +
    +        let env = fresh(13);
    +        run(&env, |e| async move {
    +            put(&e, MARK, 0, &[]).await;
    +            e.disk().create_dir(segment::DIRECTORY).await.unwrap();
    +            put(&e, "wal/0000000000000001.tmp", 0, &newer_tmp).await;
    +        });
    +        if try_create(&env).is_ok() {
    +            bugs.push(
    +                "create deleted Format 2 wal/0000000000000001.tmp and overwrote directory".into(),
    +            );
    +        }
    +    }
    +
    +    // 2. `pages/main.db` (`<= 3 * PAGE_SIZE`) holds an intact Format 1 header with
    +    // an unsupported 8192-byte page size (`PageError::PageSize(8192)`, `0A000`) or
    +    // a foreign non-Columnite file (`SQLite format 3\0`). `create` must not
    +    // delete and overwrite it when `MANIFEST.new` is present.
    +    {
    +        let mut unsupported_hdr = FileHeader {
    +            cluster_id: [0x55; 16],
    +        }
    +        .encode();
    +        unsupported_hdr[12..16].copy_from_slice(&8192u32.to_le_bytes());
    +        let crc = columnite_base::crc32c::crc32c(&unsupported_hdr[..32]);
    +        unsupported_hdr[32..36].copy_from_slice(&crc.to_le_bytes());
    +        assert!(
    +            FileHeader::decode(&unsupported_hdr)
    +                .unwrap_err()
    +                .is_unsupported()
    +        );
    +
    +        let mut foreign_sqlite = vec![0u8; PAGE_SIZE];
    +        foreign_sqlite[..16].copy_from_slice(b"SQLite format 3\0");
    +
    +        for (label, payload) in [
    +            ("unsupported-8k-page-size", unsupported_hdr),
    +            ("foreign-sqlite-main-db", foreign_sqlite),
    +        ] {
    +            let env = fresh(11);
    +            run(&env, |e| async move {
    +                put(&e, MARK, 0, &[]).await;
    +                e.disk().create_dir(PAGES).await.unwrap();
    +                put(&e, PAGE_FILE, 0, &payload).await;
    +            });
    +            if try_create(&env).is_ok() {
    +                bugs.push(format!(
    +                    "create deleted and overwrote pages/main.db ({label})"
    +                ));
    +            }
    +        }
    +    }
    +
    +    // 3. `MANIFEST.new` is a symbolic link or mount (`open(MARK)` returns
    +    // `SysError::Foreign`). `create` must pass on `SysError::Foreign` and its hint
    +    // rather than swallowing it into `CreateError::NotEmpty` ("choose an empty directory").
    +    {
    +        let env = fresh(12);
    +        let err = run(&env, |e| async move {
    +            put(&e, MARK, 0, &[]).await;
    +            let foreign = ForeignMark(e);
    +            let budget = MemoryBudget::root("test", Limit::Bytes(64 << 20));
    +            create(foreign, G, &budget).await.unwrap_err()
    +        });
    +        if err.hint() != SysError::Foreign.hint() {
    +            bugs.push(format!(
    +                "SysError::Foreign on MANIFEST.new lost its hint: got err={err:?}, hint={:?}",
    +                err.hint()
    +            ));
    +        }
    +    }
    +
    +    assert!(bugs.is_empty(), "{bugs:#?}");
    +}
    diff --git a/crates/sys/src/uring/tests.rs b/crates/sys/src/uring/tests.rs
    index dbc427b..55cd703 100644
    --- a/crates/sys/src/uring/tests.rs
    +++ b/crates/sys/src/uring/tests.rs
    @@ -2890,3 +2890,91 @@ fn forgotten_operations_and_swapped_links() {
         assert_eq!(snapshot(&dir.0), at_lock);
         drop((next, env));
     }
    +
    +#[test]
    +fn broken_symlinks_and_dropped_multi_step_path_operations() {
    +    use std::os::unix::fs::symlink;
    +
    +    let before_fds = open_fds();
    +    let (rt, dir) = runtime();
    +    let env = rt.env();
    +
    +    // 1. Broken symlinks (both relative inside `data_dir` and absolute, whose
    +    // targets do not exist) must still fail with `SysError::Foreign` (`ELOOP`
    +    // from `RESOLVE_NO_SYMLINKS`), never `NotFound`.
    +    symlink("missing-inside-wal", dir.0.join("broken_wal")).unwrap();
    +    symlink("missing-inside-manifest", dir.0.join("MANIFEST.b")).unwrap();
    +    symlink(dir.0.join("missing-abs-manifest"), dir.0.join("MANIFEST.a")).unwrap();
    +    let e1 = env.clone();
    +    rt.block_on(async move {
    +        let d = e1.disk();
    +        assert_eq!(d.open("MANIFEST.a").await, Err(SysError::Foreign));
    +        assert_eq!(d.open("MANIFEST.b").await, Err(SysError::Foreign));
    +        assert_eq!(d.list("broken_wal").await, Err(SysError::Foreign));
    +        assert_eq!(d.sync_dir("broken_wal").await, Err(SysError::Foreign));
    +        assert_eq!(d.create("broken_wal/1.wal").await, Err(SysError::Foreign));
    +        assert_eq!(d.create_dir("broken_wal/sub").await, Err(SysError::Foreign));
    +        assert_eq!(d.remove("broken_wal/1.wal").await, Err(SysError::Foreign));
    +        let real = d.create("real_src").await.unwrap();
    +        d.close(real).await.unwrap();
    +        assert_eq!(
    +            d.rename("real_src", "broken_wal/1.wal").await,
    +            Err(SysError::Foreign)
    +        );
    +        assert_eq!(
    +            d.rename("broken_wal/1.wal", "real_dst").await,
    +            Err(SysError::Foreign)
    +        );
    +        d.remove("real_src").await.unwrap();
    +        d.remove("MANIFEST.a").await.unwrap();
    +        d.remove("MANIFEST.b").await.unwrap();
    +        d.remove("broken_wal").await.unwrap();
    +    })
    +    .unwrap();
    +
    +    // 2. Dropping multi-request futures (`create_dir`, `remove`, `rename` inside a
    +    // subdirectory) after polling once (before the final mutating SQE is submitted)
    +    // must be a complete filesystem no-op and leak zero descriptors.
    +    let e2 = env.clone();
    +    rt.block_on(async move {
    +        let d = e2.disk();
    +        d.create_dir("sub").await.unwrap();
    +        let f = d.create("sub/keep").await.unwrap();
    +        let (n, _) = d
    +            .write_at(f, 0, AlignedBuf::from_slice(&[0x5A; ALIGN]))
    +            .await;
    +        assert_eq!(n, Ok(ALIGN));
    +        d.close(f).await.unwrap();
    +    })
    +    .unwrap();
    +
    +    let sub_path = dir.0.join("sub");
    +    let before_sub = snapshot(&sub_path);
    +    {
    +        let d = env.disk();
    +        let mut mkdir_fut = pin!(d.create_dir("sub/new_dir"));
    +        assert!(poll_once(mkdir_fut.as_mut()).is_pending());
    +        let mut rm_fut = pin!(d.remove("sub/keep"));
    +        assert!(poll_once(rm_fut.as_mut()).is_pending());
    +        let mut mv_fut = pin!(d.rename("sub/keep", "sub/moved"));
    +        assert!(poll_once(mv_fut.as_mut()).is_pending());
    +        // All three futures drop here while `directory_of("sub")` is in flight.
    +    }
    +    let e3 = env.clone();
    +    rt.block_on(async move {
    +        e3.sleep(Duration::from_millis(15)).await;
    +    })
    +    .unwrap();
    +    assert_eq!(
    +        snapshot(&sub_path),
    +        before_sub,
    +        "dropped multi-step path operation mutated the subdirectory"
    +    );
    +
    +    drop((rt, env, dir));
    +    assert_eq!(
    +        open_fds(),
    +        before_fds,
    +        "descriptors leaked by dropped multi-step path operations"
    +    );
    +}
    diff --git a/testing/sim/src/manifest.rs b/testing/sim/src/manifest.rs
    index 2e73e2a..eb0623f 100644
    --- a/testing/sim/src/manifest.rs
    +++ b/testing/sim/src/manifest.rs
    @@ -1023,4 +1023,230 @@ mod tests {
                 "World::explain excused a keep() violation (SegmentMissing) under Trouble::Io"
             );
         }
    +
    +    fn test_world(
    +        seed: u64,
    +        trouble: Trouble,
    +        bug: Bug,
    +        fault_in: Option<(u32, Trouble)>,
    +    ) -> (SimEnv, Geometry, Rc<World>) {
    +        let sim = SimEnv::new(seed, SimConfig::default());
    +        let geometry = Geometry::new(SEGMENT).unwrap();
    +        let start = geometry.segment_start(1).unwrap();
    +        let env = TestEnv(Rc::new(Shared {
    +            sim: sim.clone(),
    +            bug,
    +            phase: Cell::new(Phase::Other),
    +            open: RefCell::default(),
    +            written: RefCell::default(),
    +            fault_in: Cell::new(fault_in),
    +            in_updates: Cell::new(fault_in.is_some()),
    +        }));
    +        let world = Rc::new(World {
    +            env,
    +            geometry,
    +            acked: Cell::new(Anchor::new_log(start)),
    +            segments: Cell::new(1),
    +            trouble,
    +            crashes: Cell::new(false),
    +            armed: Cell::new(true),
    +            damaged: Cell::new(false),
    +            gave_up: Cell::new(false),
    +            excused: Cell::new(false),
    +            acks: RefCell::default(),
    +            coverage: Cell::default(),
    +        });
    +        (sim, geometry, world)
    +    }
    +
    +    #[test]
    +    fn explain_rejects_unreadable_without_io_faults_and_untorn_lost_keep_violations() {
    +        let mut bugs = Vec::new();
    +
    +        // 1. In a round with zero faults (`Trouble::None`, `may_fail == false`),
    +        // `ManifestError::NoCopy([Problem::Unreadable, Problem::Missing])` cannot
    +        // happen honestly and must be rejected by `World::explain`.
    +        let (sim, _, calm_world) = test_world(21, Trouble::None, Bug::None, None);
    +        let w1 = Rc::clone(&calm_world);
    +        let calm_truth = sim
    +            .block_on(async move {
    +                assert!(w1.create(DiskFaults::default()).await.unwrap());
    +                w1.truth().await.unwrap()
    +            })
    +            .unwrap();
    +        let fake_unreadable = ManifestError::NoCopy([Problem::Unreadable, Problem::Missing]);
    +        if calm_world
    +            .explain(&fake_unreadable, &calm_truth, false, false)
    +            .is_ok()
    +        {
    +            bugs.push("explain accepted Problem::Unreadable with may_fail == false");
    +        }
    +
    +        // 2. Under `Trouble::Lost`, after one earlier `LostWrite` that was already
    +        // survived, `Bug::KeepTooLittle` deletes the segments of two intact,
    +        // untorn copies on disk (`[Some(c2), Some(c3)]`, zero torn writes).
    +        // `World::explain` must not excuse `SegmentMissing` as out of scope.
    +        let (sim2, geometry, lost_world) = test_world(
    +            22,
    +            Trouble::Lost,
    +            Bug::KeepTooLittle,
    +            Some((0, Trouble::Lost)),
    +        );
    +        let w2 = Rc::clone(&lost_world);
    +        let (untorn_truth, seg_err) = sim2
    +            .block_on(async move {
    +                assert!(w2.create(DiskFaults::default()).await.unwrap());
    +                let mut m = w2.open(DiskFaults::default()).await.unwrap().unwrap();
    +                assert!(w2.checkpoint(&mut m).await);
    +                for seg in [6u64, 7] {
    +                    let path = segment_path(seg);
    +                    if let Ok(f) = w2.env.create(&path).await {
    +                        w2.env.close(f).await.unwrap();
    +                    }
    +                    let redo = geometry.segment_start(seg).unwrap();
    +                    m.update(Anchor {
    +                        redo,
    +                        end: Lsn::new(redo.get() + 64),
    +                        crc: u32::try_from(seg).unwrap(),
    +                    })
    +                    .await
    +                    .unwrap();
    +                }
    +                w2.remove_log(geometry.segment_start(8).unwrap())
    +                    .await
    +                    .unwrap();
    +                let truth = w2.truth().await.unwrap();
    +                assert!(truth.copies.iter().all(Option::is_some));
    +                let err = Manifests::open(w2.env.clone(), geometry)
    +                    .await
    +                    .err()
    +                    .unwrap();
    +                (truth, err)
    +            })
    +            .unwrap();
    +        assert!(matches!(seg_err, ManifestError::SegmentMissing { .. }));
    +        if lost_world
    +            .explain(&seg_err, &untorn_truth, false, false)
    +            .is_ok()
    +        {
    +            bugs.push("explain excused SegmentMissing with two untorn copies under Trouble::Lost");
    +        }
    +
    +        assert!(
    +            bugs.is_empty(),
    +            "World::explain accepted violations: {bugs:#?}"
    +        );
    +    }
    +
    +    #[test]
    +    fn open_rejects_multi_checkpoint_rollbacks_after_crash_or_single_fault() {
    +        let mut bugs = Vec::new();
    +
    +        // 1. Under `Trouble::Io`, an opening cut off at I/O #1 by `crash_after_io`
    +        // (with `io_error_ppm == 0`, so zero read errors occurred and no repair ran)
    +        // must not arm `gave_up` to excuse rolling back across 3 durable checkpoints.
    +        {
    +            let (sim, _, world) = test_world(31, Trouble::Io, Bug::None, None);
    +            let w = Rc::clone(&world);
    +            let initial_copy = sim
    +                .block_on(async move {
    +                    assert!(w.create(DiskFaults::default()).await.unwrap());
    +                    let f = w.env.sim_disk().open(FILES[0]).await.unwrap();
    +                    let (_, initial_copy) = w
    +                        .env
    +                        .sim_disk()
    +                        .read_at(f, 0, AlignedBuf::zeroed(4096))
    +                        .await;
    +                    w.env.sim_disk().close(f).await.unwrap();
    +                    let mut m = w.open(DiskFaults::default()).await.unwrap().unwrap();
    +                    for i in 1..=3u32 {
    +                        let prev = m.anchor();
    +                        let next = Anchor {
    +                            redo: prev.end,
    +                            end: Lsn::new(prev.end.get() + 64),
    +                            crc: i,
    +                        };
    +                        m.update(next).await.unwrap();
    +                        w.ack(next);
    +                    }
    +                    let cut = DiskFaults {
    +                        crash_after_io: Some(w.env.sim_disk().io_count() + 3),
    +                        ..DiskFaults::default()
    +                    };
    +                    assert!(w.open(cut).await.unwrap().is_none());
    +                    initial_copy
    +                })
    +                .unwrap();
    +            world.end_round(true);
    +            let w = Rc::clone(&world);
    +            let res = sim
    +                .block_on(async move {
    +                    for name in FILES {
    +                        let f = w.env.sim_disk().open(name).await.unwrap();
    +                        let buf = AlignedBuf::from_slice(&initial_copy);
    +                        w.env.sim_disk().write_at(f, 0, buf).await.0.unwrap();
    +                        w.env.sim_disk().fsync(f).await.unwrap();
    +                        w.env.sim_disk().close(f).await.unwrap();
    +                    }
    +                    w.open(DiskFaults::default()).await
    +                })
    +                .unwrap();
    +            if res.is_ok() {
    +                bugs.push(
    +                    "World::open excused losing 3 durable checkpoints after a crash-cut opening with 0 read errors",
    +                );
    +            }
    +        }
    +
    +        // 2. After 3 fault-free acknowledged checkpoints (so sequence 1 is gone from
    +        // both files on disk), 1 single bit-rot fault on one copy can at most lose
    +        // the newest checkpoint (falling back to checkpoint 2), never all 3 back to sequence 1.
    +        {
    +            let (sim, _, world) = test_world(32, Trouble::Rot, Bug::None, None);
    +            let w = Rc::clone(&world);
    +            let res = sim
    +                .block_on(async move {
    +                    assert!(w.create(DiskFaults::default()).await.unwrap());
    +                    let f = w.env.sim_disk().open(FILES[0]).await.unwrap();
    +                    let (_, initial_copy) = w
    +                        .env
    +                        .sim_disk()
    +                        .read_at(f, 0, AlignedBuf::zeroed(4096))
    +                        .await;
    +                    w.env.sim_disk().close(f).await.unwrap();
    +                    let mut m = w.open(DiskFaults::default()).await.unwrap().unwrap();
    +                    for i in 1..=3u32 {
    +                        let prev = m.anchor();
    +                        let next = Anchor {
    +                            redo: prev.end,
    +                            end: Lsn::new(prev.end.get() + 64),
    +                            crc: i,
    +                        };
    +                        m.update(next).await.unwrap();
    +                        w.ack(next);
    +                    }
    +                    assert!(w.env.sim_disk().corrupt(FILES[0], 0, 0));
    +                    w.damaged.set(true);
    +                    for name in FILES {
    +                        let f = w.env.sim_disk().open(name).await.unwrap();
    +                        let buf = AlignedBuf::from_slice(&initial_copy);
    +                        w.env.sim_disk().write_at(f, 0, buf).await.0.unwrap();
    +                        w.env.sim_disk().fsync(f).await.unwrap();
    +                        w.env.sim_disk().close(f).await.unwrap();
    +                    }
    +                    w.open(DiskFaults::default()).await
    +                })
    +                .unwrap();
    +            if res.is_ok() {
    +                bugs.push(
    +                    "World::open excused losing 3 previously durable checkpoints from a single later fault",
    +                );
    +            }
    +        }
    +
    +        assert!(
    +            bugs.is_empty(),
    +            "World::open accepted violations: {bugs:#?}"
    +        );
    +    }
     }
  ──────
  5. Limits

  • Kernel and file-system environments not directly executed: Linux tests and docker/lock-test.sh ran inside Docker on the container's ext4 /data volume (aarch64 Linux); I did not run on XFS, Btrfs (specifically Btrfs subvolumes inside data_dir or Btrfs CoW ENOSPC
  on in-place manifest writes), or Linux kernels 6.1–6.8 without IORING_OP_FTRUNCATE (though the pre-6.9 fallback branch is exercised via ring_ftruncate.set(false)).
  • Mount creation and block-device DMA window: The non-privileged Docker test container (seccomp-columnite.json, without CAP_SYS_ADMIN) cannot mount new tmpfs/bind-mounts inside a test directory, so mount-crossing refusal was verified via /proc beneath / rather
  than a custom bind-mount on pages/; and as noted in P1-A18, cgroup blkio write throttling holds requests above the block driver rather than stretching in-device DMA after io_uring fixed-file release.
  • Fuzzing: I did not run cargo +nightly fuzz during this session; Manifest::decode and testing/fuzz/fuzz_targets/manifest.rs were audited line-by-line and covered by exhaustive sector-mix, byte-tear, and check-order tests.
  • Rule 1 confirmation: Confirmed. I read only the code, the brief, the sub-briefs it linked, and the format/design documents it named (docs/format/{README,manifest,wal,page}.md and docs/design/05-phase-1-decisions.md), and did not read docs/review/reports/,
  docs/review/audits/, commit messages, git log, or git show.
````

## Disposition

On `86a74b7`, the latest code, the reviewer's three tests that failed still failed; its Linux test
passes. The fixes are on `phase1-close`.

| Finding | Outcome | Commit |
| --- | --- | --- |
| F1.1 unreadable without failing reads | Fixed: an unreadable copy, at a failed or a successful opening, needs an opening with failing reads. | `b761351` |
| F1.2 the out-of-scope excuse | Fixed: it is assumed only for a missing copy or segment, after the lost write, with a torn copy. The torn copy may have been repaired by a failed opening since; seed 7349 showed that, so the scenario remembers a torn copy until an opening succeeds. | `b761351` |
| F2.1 a crash taken for a give-up | Fixed: only an opening with failing reads may have given the newer copy up. | `b761351` |
| F2.2 rollbacks without a bound | Fixed: what an unreadable file, such a repair or a single fault excuses goes back at most to the update acknowledged before the last one; only the out-of-scope exception goes further. 30,000 seeds of `manifest`, `storage` and `table` pass. | `b761351` |
| F3.1 a directory named like the first segment's `.tmp` | Fixed: that file is checked like segment 1 before anything is written; a directory there is `NotEmpty`. | `d0b5ac6` |
| F3.2 a `.tmp` with records or of another format | Fixed: refused as used, like segment 1. | `d0b5ac6` |
| F3.3 page files that are not ours | Fixed as suggested: replaced only if the first slot, with a short file read as if zero-filled, holds a header of this format or was never written. The reviewer took another page size in format 1 for a newer format; since review 2B it is damage. Either way the file is kept. P1-D5's restart rule says so. | `d0b5ac6`, `4a46ddf` |
| F4 a linked mark | Fixed as suggested: `Foreign` keeps its error and hint. | `d0b5ac6` |
| F5.1 silent faults at creation in the scenario | Not changed: creation under every fault, at every I/O, is tested in `create::tests`. Arming faults before creation would change what every seed does for a case already covered. | |
| F5.2 checks after an opening | Fixed: after every opening both files must hold valid copies whose log is there and kept. That also catches a bug that removes the other copy's log, which the injection of rot and moves skipped. | `b761351` |
| F5.3 the test of links and mounts | Not changed: `RESOLVE_NO_SYMLINKS` covers magic links, so the test cannot see the other flag go; `every_resolve_flag_is_set`, from review 4A, pins all four. A directory moved out while it is open needs a second thread and is left to the lock tests. | |
| F6 the hint for a failing manifest file | Fixed: it also asks that the WAL segment the other copy names exists. | `d0b5ac6` |

The reviewer's tests are kept under plain names; the case of another page size expects damage
(`PageSize`), not a newer format.
