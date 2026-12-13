# Phase 1 review, step 1 (simulator faults and checker), lens B, commit 3fe8960

- **Reviewer:** Gemini 4 Carbon, high effort, run by the maintainer (`agy`)
- **Author model:** Claude Opus 5.5
- **Brief:** [step-01-sim-faults-checker.md](../phase-1/step-01-sim-faults-checker.md), lens B
- **Verdict:** reject. All findings were checked; what was done with each is under
  [Disposition](#disposition).

The report follows as pasted from the terminal, which wrapped its lines. The `git diff` of the
reviewer's tests, which the report printed, is reproduced from the checkout the review ran in.

````text
  1. Verdict
  reject — Three blocking defects violate the brief's acceptance criteria for Questions 9, 10, and 11, alongside two major non-blocking findings on CLI panic safety (Question 12) and simulator algorithmic complexity / resource retention (Lens B costs and Question
  4).
  ──────
  2. Findings
  F1 (Blocking, Q9): oracle::expect accepts outcomes forbidden by P1-D12, P1-A18, and P1-A23, and rejects out-of-scope manifest failures
  • Location: testing/sim/src/oracle.rs:248-288, testing/sim/src/oracle.rs:440-444 (and caller testing/sim/src/table.rs:303-318, testing/sim/src/table.rs:655-659).
  • Severity: Blocking ("for 9, an outcome that the design forbids and expect accepts").
  • Concrete scenarios:
      1. Single cross-manifest misdirection (may_refuse: true when forbidden): When SimDisk::misdirect_write("MANIFEST.a", "MANIFEST.b", skip) fires once, expect flattens (f.path, f.kind) and (f.landed_in, f.kind) into manifest_copies = {"MANIFEST.a", "MANIFEST.b"}
      (len == 2) and sets may_refuse = true (even codified as a test at testing/sim/src/oracle.rs:440-442). Both P1-D12 (docs/design/05-phase-1-decisions.md:379) and P1-A18 (docs/design/05-phase-1-decisions.md:833-835, docs/design/05-phase-1-decisions.md:878-880)
      require a single misdirected write between the two manifest files to be tolerated (may_refuse: false, state: Exact), never refused with XX001.
      2. Foreign stray write landing in pages/main.db (StateCheck::Skip when forbidden): When a write meant for MANIFEST.a has landed_in: Some("pages/main.db"), expect classifies the target hit as (FileClass::Pages, FaultKind::MisdirectedWrite) and returns
      StateCheck::Skip (testing/sim/src/oracle.rs:274-277, testing/sim/src/oracle.rs:443-444). Under P1-D12 (docs/design/05-phase-1-decisions.md:374) and P1-A23 (docs/design/05-phase-1-decisions.md:1513-1515), Skip applies only because an intra-file page write
      leaves its intended slot holding a stale valid page (a P1-A7 lost write). A write from MANIFEST.a loses no page write and only overwrites a page slot with foreign bytes, which must be detected (XX001) or repaired by redo (StateCheck::Exact), never returned as
      corrupted data (StateCheck::Skip).
      3. DroppedWrite on both manifest files (may_refuse: true when forbidden): DroppedWrite (crates/sys/src/sim/disk.rs:1138-1144) leaves prior durable bytes intact and is caught immediately on read-back as ManifestError::NotWritten (SqlState::IO_ERROR at
      crates/storage/src/manifests.rs:219, never XX001). Hitting .a and .b with DroppedWrite never destroys both durable copies, yet expect sets may_refuse = true.
      4. Multi-round accumulation (SimDisk::injected is never scoped or rebased after repair): Passing cumulative injected() (crates/sys/src/sim/disk.rs:580-582) to expect excuses XX001 when MANIFEST.a rots in round 1, is repaired to durability by Manifests::open in
      round 2 (docs/design/05-phase-1-decisions.md:888-904), and MANIFEST.b rots after round 2 (where .a is good and must open). Likewise, a single WAL fault in round 1 keeps expect(&faults).state == StateCheck::AnyPrefix for every subsequent fault-free round,
      causing testing/sim/src/table.rs:656-659 to reset self.acked to Lsn::ZERO and excuse lost acknowledged commits after ordinary crashes in later rounds.
      5. Converse false-failure cases (stricter than design): One LostWrite on MANIFEST.a (or MANIFEST.new in creation step 3) followed by an uninjected crash tearing the other copy (or crashing before creation step 4), or one BitRot after a crash tore the other
      copy, legitimately yields NoCopy or SegmentMissing (XX001, out of scope per docs/design/05-phase-1-decisions.md:379), yet expect sees 1 manifest copy and returns may_refuse: false (and testing/sim/src/table.rs:188-191 only workarounds "no valid manifest",
      missing "WAL segment ... is missing" from SegmentMissing at crates/storage/src/manifests.rs:157-160). Also, an unsynced remove on an open file rolled back by crash() records path: None (crates/sys/src/sim/disk.rs:285-300), which expect ignores as
      FileClass::Other.
  • Evidence: Failing test oracle::tests::s4_oracle_rejects_forbidden_outcomes_under_p1_d12_and_a18 on unchanged code.
  • Suggested fix: Distinguish source-loss (f.path) from target-overwrite (f.landed_in): a target overwrite on FileClass::Pages is corruption (BitRot-equivalent: may_refuse = true, state: Exact), not a lost page write (Skip); a single MisdirectedWrite between two
  FileClass::Manifest paths counts as one manifest fault, not two; DroppedWrite on FileClass::Manifest must not increment manifest_copies; scope or clear repaired manifest/WAL faults at successful openings/checkpoints; and allow may_refuse for the P1-D12 out-of-
  scope LostWrite + torn crash manifest case (including SegmentMissing).
  ──────
  F2 (Blocking, Q10): Shrinking and regression recording do not meet Phase 0 D4/A4 and P1-D12 claims
  • Location: testing/sim/src/lib.rs:43-88, testing/sim/src/lib.rs:154-283, testing/sim/src/shrink.rs:36-54, testing/sim/src/cli.rs:46-85, testing/sim/src/cli.rs:149-165.
  • Severity: Blocking ("for 10, a design claim that no code meets and no amendment defers").
  • Concrete scenarios:
      1. Unwired fault-switch shrinking and missing regression parameters: Phase 0 D4 (docs/design/04-phase-0-decisions.md:101-105), A4 (docs/design/04-phase-0-decisions.md:335), and P1-D12 (docs/design/05-phase-1-decisions.md:389) require recording failing seeds
      with full parameters (seed, workload size, fault settings, RNG_VERSION, commit) and shrinking failing seeds in Phase 1 (which testing/sim/src/shrink.rs:5-8 defines over ops and disabled fault switches). However, shrink_failure (testing/sim/src/lib.rs:281)
      hardcodes switches = 0, leaving Case::disabled dead outside unit tests, and Failure / Regression record neither fault settings nor commit. No amendment in Phase 0 or Phase 1 defers this.
      2. Conflation of ops and rounds, and unshrunk crash-durability / per-round operations: rounds_of (testing/sim/src/lib.rs:189-199) returns None for "crash-durability", so crash-durability is never shrunk, run_rounds (testing/sim/src/lib.rs:210) ignores r.ops
      when replaying regressions.txt, and a panicking crash-durability seed in run_seeds (testing/sim/src/lib.rs:158) records ops=0 instead of 24. For round-based scenarios (wal, manifest, pages, tree, table, storage), unshrunk Err(Failure) entries record per-task
      Params.ops (e.g. 12 in testing/sim/regressions.txt:5-6), whereas panics in run_seeds record unshrunk Params.rounds (5 for wal) and shrink_failure overwrites Failure.ops with shrunk rounds (1..=10), never shrinking operations within a round.
      3. No CLI replay of shrunk cases: cli::parse (testing/sim/src/cli.rs:53-82) has no --ops or --rounds flag; Failure::Display (testing/sim/src/lib.rs:68) prints a reproduction command that always runs all rounds unshrunk (run_named -> run_rounds(..., 0)).
  • Evidence: Failing test tests::s4_run_seeds_and_shrink_preserve_ops_and_crash_durability on unchanged code, plus code trace above.
  • Suggested fix: Separate rounds, ops, disabled (fault bitmask), and commit in Failure/Regression; wire Case { ops, disabled, .. } into each scenario's Params (including durability::Params::ops) and pass the scenario's switch count to shrink::shrink; add --rounds,
  --ops, and --disabled CLI flags and include them in Failure::Display.
  ──────
  F3 (Blocking, Q11): durability accepts post-crash phantom writes, unaligned corrupted tail bytes, and short reads, while over-tightening length after errseq
  • Location: testing/sim/src/durability.rs:116-123, testing/sim/src/durability.rs:142-163, testing/sim/src/durability.rs:218-221, testing/sim/src/durability.rs:266-298.
  • Severity: Blocking ("for 11, a version or length that D5 forbids and the checker accepts").
  • Concrete scenarios:
      1. Post-crash phantom writes accepted: durability::run spawns p.files concurrent file_tasks and awaits all handles (testing/sim/src/durability.rs:208-220). Once one task hits crash_after_io (SimDisk::has_crashed() == true at crates/sys/src/sim/disk.rs:626),
      another file_task already in Core::ready is still polled, inserts a new version into m.written[s] and raises m.max_end (testing/sim/src/durability.rs:116-119) before d.write_at immediately rejects the call with SysError::Crashed. check then accepts that post-
      crash version and extended length, even though D5 forbids versions/lengths never submitted before the crash.
      2. Corrupted unaligned tail bytes and short reads accepted: !(lo..=hi).contains(&len) (testing/sim/src/durability.rs:268) accepts non-sector lengths (e.g. 4105 in 4096..=8192). In check (testing/sim/src/durability.rs:276-286), n from read_at is never checked
      against (len - off).min(SECTOR_U64) (a broken disk returning Ok(0) skips all data checks), and let (words, _) = unit.as_chunks::<8>() silently discards 1..=7 trailing bytes (accepting 0xFF garbage at byte 4104, against D5
      docs/design/04-phase-0-decisions.md:140-141), while panicking on words[0] if 1 <= len % 512 < 8 (e.g. len = 4100).
      3. Wrong refusal of errseq lower-bound length: After fail_sync (testing/sim/src/durability.rs:157-163), a subsequent fsync with no intervening writes calls commit_sync (testing/sim/src/durability.rs:151), raising m.synced_len = m.cur_len and contradicting
      testing/sim/src/durability.rs:21-23 ("the length keeps its lower bound. A later successful fsync covers only what was written after the error"); it passes only because crates/sys/src/sim/disk.rs:1254-1255 likewise persists durable_len unconditionally on the
      next fsync.
  • Evidence: Failing test durability::tests::s4_check_rejects_post_crash_writes_and_unaligned_nonzero_tail on unchanged code.
  • Suggested fix: Check if env.sim_disk().has_crashed() { return Err(SysError::Crashed); } before mutating Model in file_task; verify n as u64 == (len - off).min(SECTOR_U64), len % UNIT as u64 == 0 (or check remainder bytes against v.to_le_bytes()), and track a
  len_dirty_since_error flag before advancing synced_len.
  ──────
  F4 (Major, Q12): Uncaught panics in cli::cross_process, trace, and P1-D12's --release gate command lose failure reports and --record entries
  • Location: testing/sim/src/cli.rs:100, testing/sim/src/cli.rs:123-127, testing/sim/src/cli.rs:145-170, Cargo.toml:80-81, docs/design/05-phase-1-decisions.md:388.
  • Severity: Major (non-blocking).
  • Concrete scenario: Running columnite-sim determinism --seeds 10 --cross-process 10 --record regressions.txt: if seed 0 panics inside determinism::trace(0), run_seeds (testing/sim/src/cli.rs:142) catches it into failures, and then cross_process
  (testing/sim/src/cli.rs:146) immediately calls determinism::trace(0) at testing/sim/src/cli.rs:100 outside catch_unwind, unwinding out of execute with exit code 101 before printing FAIL or appending any failure lines to --record. Additionally, P1-D12
  (docs/design/05-phase-1-decisions.md:388) specifies --release (panic = "abort" at Cargo.toml:80-81) rather than --profile sim, which aborts on the first panic without recording. Finally, --record (testing/sim/src/cli.rs:158-166) concatenates onto the last line if
  the existing file lacks a trailing \n, breaking parse_regressions.
  • Evidence: Code trace of testing/sim/src/cli.rs:88-170 and Cargo.toml:80-93.
  • Suggested fix: Wrap determinism::trace in catch_unwind inside cross_process (or skip seeds that already failed in run_seeds), ensure a leading \n when the target --record file is non-empty and does not end with \n, and update P1-D12 to use --profile sim.
  ──────
  F5 (Major, Lens B costs & Q4): SimDisk violates its documented O(sectors touched) / O(dirty sectors) complexity bounds, retains deleted inodes and closed handle slots forever, and records unclipped InjectedFault::sectors on cross-file misdirection

  • Location: crates/sys/src/sim/disk.rs:35-37, crates/sys/src/sim/disk.rs:312-323, crates/sys/src/sim/disk.rs:379-382, crates/sys/src/sim/disk.rs:412-479, crates/sys/src/sim/disk.rs:699-703, crates/sys/src/sim/disk.rs:735-835, crates/sys/src/sim/disk.rs:1146-1161,
  crates/sys/src/sim/disk.rs:1256.
  • Severity: Major (non-blocking).
  • Concrete scenarios:
      1. space on every growth: With capacity: Some(_), every growing write_at, set_len, or allocate calls State::space (crates/sys/src/sim/disk.rs:435), allocating a BTreeSet over names, scanning every historical entry in st.handles (which open_handle only pushes
      to and close/restart never compact or reuse), and scanning each live inode's inflight list—O(F log F + H_{ever} + I_{inflight}) instead of O(sectors touched).
      2. crash, fsync, and leaked removed inodes: Remove (crates/sys/src/sim/disk.rs:379-382) never clears st.inodes[ino].durable or .current, retaining all 4 KiB sector allocations of deleted WAL segments for the lifetime of SimEnv. crash()
      (crates/sys/src/sim/disk.rs:735-833) walks every inode ever created (clean and deleted alike), runs truncate_map and inode.current = inode.durable.clone() (O(S_{total_ever})), scans st.names per inode in path_of (O(I_{ever} · F)), and collects all durable
      sector keys into a Vec<u64> (crates/sys/src/sim/disk.rs:809-814) before checking roll(rng, rot_ppm) on line 815 even when bit_rot_ppm == 0. fsync() also calls truncate_map(&mut inode.durable, len) (crates/sys/src/sim/disk.rs:1256), costing O(S_{durable})
      rather than O(dirty sectors).
      3. Unclipped InjectedFault::sectors on misdirect_write: write_at (crates/sys/src/sim/disk.rs:1147-1158) records the full source sectors count even when land_elsewhere (crates/sys/src/sim/disk.rs:313-314) drops sectors past to.current_len.div_ceil(SECTOR_U64)
      (including writing 0 sectors when to is empty).
  • Evidence: Code trace above and sim::tests::s4_stray_fsync_discards_prior_and_keeps_later_target_writes.
  • Suggested fix: Maintain incremental used_bytes, per-inode link + open-handle refcounts (clearing durable/current when refcount hits 0 after sync_dir/crash), a handle free-list, and a dirty_inodes set; guard the bit-rot loop with if rot_ppm != 0; only call
  truncate_map when length shrinks; and document or separately record landed_sectors on InjectedFault.
  ──────
  3. Answers
  • Q1: yes — A lost write updates inode.current so reads see it across kill() (kill leaves current intact), skips inode.pending (if !lost) so neither its own fsync (cut from pending) nor a stray's fsync (matching Rc::ptr_eq in pending) can persist it, and vanishes
  at crash() where candidates comes only from pending + inflight + durable and overwrites current = durable.clone(), even with a later write pending (crates/sys/src/sim/disk.rs:738-787, crates/sys/src/sim/disk.rs:871-889, crates/sys/src/sim/disk.rs:1170-1176,
  crates/sys/src/sim/disk.rs:1203-1251).
  • Q2: yes — dropped_write_ppm unregisters the write from inflight first and updates only inode.current_len without touching current, pending, or durable, so reads return old contents immediately, neither kill() nor a torn crash() can expose it, and because
  take_misdirect runs before dropped_write_ppm, a due (skip == 0) misdirection fires without delay while skip > 0 is decremented (crates/sys/src/sim/disk.rs:329-342, crates/sys/src/sim/disk.rs:1128-1145).
  • Q3: yes — Non-overlapping intended sectors remain untouched in current/pending/durable (overlapping shifted ranges behave as documented), misdirect_within records first, shortened sectors from self.short, and Some(target), target is drawn from 0..=span - sectors
  (so sector 0 is reachable and target + sectors never exceeds current_len), and landing on an in-flight range does not trip check_overlap (registered on first..first + sectors), which is right since device misdirection is not an engine ordering bug
  (crates/sys/src/sim/disk.rs:88-91, crates/sys/src/sim/disk.rs:841-860, crates/sys/src/sim/disk.rs:1104-1178).
  • Q4: yes — InjectedFault::sectors still records the full source sector count even when land_elsewhere drops sectors past to's length; fsync of the source does not make to's later unsynced versions durable (cut reads only ino.pending, and strays drains ..=at up to
  the stray's Rc::ptr_eq, discarding superseded prior unsynced versions and keeping later ones pending—more adversarial than a device-wide NVMe cache flush, so it does not weaken target-state checks) (crates/sys/src/sim/disk.rs:312-323,
  crates/sys/src/sim/disk.rs:1146-1161, crates/sys/src/sim/disk.rs:1190, crates/sys/src/sim/disk.rs:1232-1252).
  • Q5: yes — Bit rot runs only inside crash() after length truncation and st.names = st.durable_names.clone(), filters to s * SECTOR_U64 < durable_len and bit < in_sector * 8, records the post-restart path_of(ino), XORs the same bit in both durable and current, and
  sector / (PAGE_SIZE / SECTOR) uniquely identifies the 16 KiB page slot (crates/sys/src/sim/disk.rs:785-832, testing/sim/src/table.rs:328-335).
  • Q6: yes — space sums logical high-water marks (current_len.max(inflight)) over named files and open handles (matching real FS refusal for direct writes/allocate and open unlinked files until close, though charging logical set_len sparse extensions unlike
  ext4/xfs), write_at/set_len/allocate run check_space before mutating state, and read_at never checks capacity (crates/sys/src/sim/disk.rs:425-479, crates/sys/src/sim/disk.rs:1038-1111, crates/sys/src/sim/disk.rs:1266-1291).
  • Q7: yes — kill() preserves names, meta_log, current, and pending, independently applies each in-flight name change and write sector (rng.below(2) == 1), clears crash_after_io in restart() only when n <= io_count, leaves unsynced data/names in pending/meta_log so
  a later crash() can lose them, and omitting silent faults on killed in-flight writes does not create a soundness hole in wal or manifest checks (though manifest::TestEnv::is_hit consumes its single Dropped/Lost fault before .await if cut off in flight)
  (crates/sys/src/sim/disk.rs:401-422, crates/sys/src/sim/disk.rs:871-889, testing/sim/src/manifest.rs:223-231).
  • Q8: no — Every fault draws solely from self.core.faults, durable.keys() is sorted (sort_unstable) before RNG/trace use, DiskFull (Tag::Fault, 12) and kill (Tag::Kill) enter the trace hash, and determinism::trace exercises both kill and misdirect_write, but
  disabled Phase 0 faults (io_error_ppm, short_io_ppm, torn_ppm, fsync_error_ppm) call chance_ppm(0) directly and still consume RNG draws via below(1_000_000), unlike the five Phase 1 faults gated by roll (crates/sys/src/rng.rs:41-43,
  crates/sys/src/sim/disk.rs:110-112, crates/sys/src/sim/disk.rs:630-888, testing/sim/src/determinism.rs:55-97).
  • Q9: no — expect handles MANIFEST.new -> "MANIFEST.a" and landed_in, but is weaker than P1-D12/P1-A18/P1-A23 on a single cross-manifest MisdirectedWrite (may_refuse: true), a foreign MisdirectedWrite into pages/main.db (StateCheck::Skip), two manifest
  DroppedWrites (may_refuse: true), and multi-round accumulated injected() faults, while stricter than P1-D12 on a single LostWrite (including MANIFEST.new) + uninjected torn crash (may_refuse: false) and unsynced-unlink rollback (path: None)
  (testing/sim/src/oracle.rs:248-288).
  • Q10: no — History::check finds a valid prefix whenever one exists (including restoring an overwritten key) in O((K + N) log K), but zero scenarios use History; only round-based scenarios use shrink (reachable via CLI for the first 5 failures) with switches = 0
  and only over rounds (crash-durability is unshrunk and ignores ops on replay); panicking seeds record rounds_of(...).unwrap_or(0) (0 for crash-durability, rounds for wal) in ops=; CLI cannot replay shrunk rounds; and regressions.txt omits fault settings and commit,
  failing P1-D12 and Phase 0 D4/A4 (testing/sim/src/oracle.rs:135-180, testing/sim/src/lib.rs:56-61, testing/sim/src/lib.rs:154-283, testing/sim/src/cli.rs:149-151).
  • Q11: no — fail_sync tracks per-sector tainted candidate sets properly, but concurrent file_tasks record post-crash phantom writes/lengths into Model after has_crashed() is true, check ignores short read_at counts and non-8-byte trailing remainder bytes in unit.
  as_chunks::<8>() (allowing D5-forbidden bytes/versions/lengths), and commit_sync wrongly raises synced_len on an empty post-error fsync (testing/sim/src/durability.rs:116-123, testing/sim/src/durability.rs:151, testing/sim/src/durability.rs:266-297).
  • Q12: no — --from near u64::MAX cannot panic (from.wrapping_add(i)), documented exit codes 0/1/2 match cli::execute/cli::main, and single-process --record appends all collected failure lines (unless the file lacks a trailing \n), but panics are not caught in
  cli::cross_process (determinism::trace(seed) at line 100) or trace (line 124)—aborting before printing or recording failures—nor under P1-D12's --release (panic = "abort") command (testing/sim/src/lib.rs:152-167, testing/sim/src/cli.rs:98-190, Cargo.toml:80-81).
  ──────
  4. Tests

  1. oracle::tests::s4_oracle_rejects_forbidden_outcomes_under_p1_d12_and_a18 (testing/sim/src/oracle.rs)
      • What it tries: Feeds expect (a) a single MisdirectedWrite from MANIFEST.a into MANIFEST.b, (b) a MisdirectedWrite from MANIFEST.a into pages/main.db, and (c) DroppedWrite on both MANIFEST.a and MANIFEST.b.
      • Mutation: None — fails on unchanged code (macOS & Linux Docker).
      • Output (unchanged code, exit code 101):
        thread 'oracle::tests::s4_oracle_rejects_forbidden_outcomes_under_p1_d12_and_a18' panicked at testing/sim/src/oracle.rs:516:9:
    expect accepted forbidden outcomes: cross_manifest=Expectation { may_refuse: true, state: Exact }, foreign_into_pages=Expectation { may_refuse: true, state: Skip }, dropped_both_manifests=Expectation { may_refuse: true, state: Exact }
    test result: FAILED. 31 passed; 3 failed; 0 ignored; 0 measured; 13 filtered out
  2. tests::s4_run_seeds_and_shrink_preserve_ops_and_crash_durability (testing/sim/src/lib.rs)
      • What it tries: Checks whether a panicking seed in run_seeds for "crash-durability" and "wal" records the scenario's workload ops (24 and 12) rather than 0 and rounds (5).
      • Mutation: None — fails on unchanged code (macOS & Linux Docker).
      • Output (unchanged code, exit code 101):
        thread 'tests::s4_run_seeds_and_shrink_preserve_ops_and_crash_durability' panicked at testing/sim/src/lib.rs:423:9:
        panicking seeds recorded wrong ops=: crash-durability got 0 (want 24), wal got 5 (rounds, want ops 12)
    test result: FAILED. 31 passed; 3 failed; 0 ignored; 0 measured; 13 filtered out

  3. durability::tests::s4_check_rejects_post_crash_writes_and_unaligned_nonzero_tail (testing/sim/src/durability.rs)
      • What it tries: (a) Checks a post-crash file of unaligned length 4105 in 4096..=8192 containing corrupted byte 0xFF at offset 4104; (b) runs two concurrent file_tasks with crash_after_io: Some(5) and verifies whether a task polled after has_crashed() == true
      records a phantom write into Model that durability::check then accepts.
      • Mutation: None — fails on unchanged code (macOS & Linux Docker).
      • Output (unchanged code, exit code 101):
        thread 'durability::tests::s4_check_rejects_post_crash_writes_and_unaligned_nonzero_tail' panicked at testing/sim/src/durability.rs:524:9:
    checker accepted D5-forbidden state: unaligned_corrupt_tail=Ok(()), post_crash_phantom_write_accepted=true
    test result: FAILED. 31 passed; 3 failed; 0 ignored; 0 measured; 13 filtered out
  4. sim::tests::s4_stray_fsync_discards_prior_and_keeps_later_target_writes (crates/sys/src/sim/tests.rs)
      • What it tries: Writes unsynced 2 to b, misdirects a 2-sector write 3 from a onto 1-sector b, writes unsynced 4 to b, runs fsync(a), and verifies InjectedFault::sectors == 2 and post-crash fates of b sector 0 equal [3, 4] (never 1 or 2).
      • Unchanged code (exit code 0): test sim::tests::s4_stray_fsync_discards_prior_and_keeps_later_target_writes ... ok (72 passed; 0 failed).
      • One-line mutation (reverted): In crates/sys/src/sim/disk.rs:1244, versions.drain(..=at); -> versions.remove(at); (all 71 pre-existing tests passed; only this test caught it).
      • Mutated output (exit code 101):
        thread 'sim::tests::s4_stray_fsync_discards_prior_and_keeps_later_target_writes' panicked at crates/sys/src/sim/tests.rs:2511:5:
        assertion `left == right` failed
        left: [2, 3, 4]
     right: [3, 4]
    test result: FAILED. 71 passed; 1 failed; 0 ignored
  5. oracle::tests::s4_history_check_finds_prefix_when_key_is_restored (testing/sim/src/oracle.rs)
      • What it tries: Rebases History on {1: 10, 2: 20}, acknowledges Put(1, 99) and Delete(2), adds unacknowledged Put(1, 10) restoring key 1 to 10, and verifies History::check rejects stale {1: 10, 2: 20}, accepts {1: 10}, and rebases cleanly.
      • Unchanged code (exit code 0): test oracle::tests::s4_history_check_finds_prefix_when_key_is_restored ... ok.
      • One-line mutation (reverted): In testing/sim/src/oracle.rs:156, let before = differs(op.key(), &model); -> let before = differs(op.key(), &self.base);.
      • Mutated output (exit code 101):
        thread 'oracle::tests::s4_history_check_finds_prefix_when_key_is_restored' panicked at testing/sim/src/oracle.rs:492:35:
        called `Result::unwrap()` on an `Err` value: Mismatch { acknowledged: 2, recorded: 4, first_key: 1, observed: Some(10), expected: Some(99) }
        test result: FAILED. 26 passed; 5 failed; 0 ignored
  6. cli::tests::s4_wraparound_from_near_u64_max_and_exit_codes (testing/sim/src/cli.rs)
      • What it tries: Runs determinism --from 18446744073709551614 --seeds 4 --threads 2 (u64::MAX - 1 wrapping past u64::MAX), appends across two failing runs to one --record file without losing lines, and checks exit codes 0, 1, and 2.
      • Unchanged code (exit code 0): test cli::tests::s4_wraparound_from_near_u64_max_and_exit_codes ... ok.
      • One-line mutation (reverted): In testing/sim/src/lib.rs:152, let seed = from.wrapping_add(i); -> let seed = from + i; (all 30 other tests passed; only this test failed).
      • Mutated output (exit code 101):
        thread '<unnamed>' panicked at testing/sim/src/lib.rs:152:32:
        attempt to add with overflow
        thread 'cli::tests::s4_wraparound_from_near_u64_max_and_exit_codes' panicked at testing/sim/src/lib.rs:144:5:
        a scoped thread panicked
        test result: FAILED. 30 passed; 1 failed; 0 ignored
  (Baseline sweeps on unchanged code also passed: crash-durability --seeds 1000000 -> exit 0, determinism --seeds 100000 --cross-process 1000 -> exit 0; Linux Docker cargo nextest run --no-fail-fast -p columnite-sys -p columnite-sim -> 208/211 passed, failing only
  on tests 1–3 above, exit 100.)
    diff --git a/crates/sys/src/sim/tests.rs b/crates/sys/src/sim/tests.rs
    index bd7ba47..f7d651c 100644
    --- a/crates/sys/src/sim/tests.rs
    +++ b/crates/sys/src/sim/tests.rs
    @@ -2457,3 +2457,56 @@ fn the_disk_matches_a_reference_model() {
             "sectors landed during kill() were never lost by a subsequent crash()"
         );
     }
    +
    +#[test]
    +fn s4_stray_fsync_discards_prior_and_keeps_later_target_writes() {
    +    let mut fates = std::collections::BTreeSet::new();
    +    for seed in 0..60 {
    +        let e = env_with(seed, DiskFaults::default());
    +        let e2 = e.clone();
    +        e.block_on(async move {
    +            let d = e2.disk();
    +            let a = d.create("a").await.unwrap();
    +            let b = d.create("b").await.unwrap();
    +            d.write_at(a, 0, sector(9)).await.0.unwrap();
    +            d.write_at(b, 0, sector(1)).await.0.unwrap();
    +            d.fsync(a).await.unwrap();
    +            d.fsync(b).await.unwrap();
    +            d.sync_dir("").await.unwrap();
    +
    +            // Earlier unsynced write on `b`, superseded when `a`'s stray lands.
    +            d.write_at(b, 0, sector(2)).await.0.unwrap();
    +            e2.sim_disk().misdirect_write("a", "b", 0);
    +            // 2-sector write on `a`: sector 1 lies past `b`'s 1-sector end and is dropped.
    +            let two = AlignedBuf::from_slice(&[3; 2 * ALIGN]);
    +            assert_eq!(d.write_at(a, 0, two).await.0, Ok(2 * ALIGN));
    +            assert_eq!(d.len(b).await, Ok(ALIGN as u64));
    +
    +            // Later unsynced write on `b`, completed before `fsync(a)`: must stay pending.
    +            d.write_at(b, 0, sector(4)).await.0.unwrap();
    +            d.fsync(a).await.unwrap();
    +        })
    +        .unwrap();
    +        assert_eq!(
    +            e.sim_disk().injected(),
    +            [InjectedFault {
    +                kind: FaultKind::MisdirectedWrite,
    +                path: Some("a".into()),
    +                sector: 0,
    +                sectors: 2,
    +                landed: Some(0),
    +                landed_in: Some("b".into()),
    +            }]
    +        );
    +        e.crash();
    +        let e2 = e.clone();
    +        let b0 = e
    +            .block_on(async move {
    +                let b = e2.disk().open("b").await.unwrap();
    +                read_sector(e2.disk(), b, 0).await.1[0]
    +            })
    +            .unwrap();
    +        fates.insert(b0);
    +    }
    +    assert_eq!(fates.into_iter().collect::<Vec<_>>(), [3, 4]);
    +}
    diff --git a/testing/sim/src/cli.rs b/testing/sim/src/cli.rs
    index e9eeef5..2d82309 100644
    --- a/testing/sim/src/cli.rs
    +++ b/testing/sim/src/cli.rs
    @@ -285,4 +285,38 @@ mod tests {
             );
             std::fs::remove_dir_all(&dir).unwrap();
         }
    +
    +    #[test]
    +    fn s4_wraparound_from_near_u64_max_and_exit_codes() {
    +        let start = u64::MAX - 1;
    +        let cmd = format!("determinism --from {start} --seeds 4 --threads 2");
    +        let (code, out) = run(&cmd);
    +        assert_eq!(code, 0, "{out}");
    +        assert!(out.contains(&format!("4 seeds from {start}, 0 failed")));
    +
    +        let dir = std::env::temp_dir().join(format!(
    +            "columnite-sim-wrap-{}",
    +            std::process::id()
    +        ));
    +        std::fs::create_dir_all(&dir).unwrap();
    +        let path = dir.join("reg.txt");
    +        let _ = std::fs::remove_file(&path);
    +        for (from, count) in [(start, 3u64), (10, 2u64)] {
    +            let o = Options {
    +                command: "determinism".into(),
    +                from,
    +                seeds: count,
    +                threads: 2,
    +                cross_process: count,
    +                record: Some(path.to_string_lossy().into_owned()),
    +            };
    +            assert_eq!(execute(&o, &mut Vec::new()), 1);
    +        }
    +        let text = std::fs::read_to_string(&path).unwrap();
    +        let parsed = crate::parse_regressions(&text).unwrap();
    +        let seeds: Vec<u64> = parsed.iter().map(|r| r.seed).collect();
    +        assert_eq!(seeds, vec![u64::MAX - 1, u64::MAX, 0, 10, 11]);
    +        assert_eq!(run("unknown-cmd").0, 2);
    +        std::fs::remove_dir_all(&dir).unwrap();
    +    }
     }
    diff --git a/testing/sim/src/durability.rs b/testing/sim/src/durability.rs
    index 36d31ef..fcb3e08 100644
    --- a/testing/sim/src/durability.rs
    +++ b/testing/sim/src/durability.rs
    @@ -411,4 +411,120 @@ mod tests {
             commit_sync(&mut m);
             assert!(outcome(5, vec![v1, v2], 2 * SECTOR_U64, m).is_err());
         }
    +
    +    fn post_crash_phantom_accepted(seed: u64) -> bool {
    +        let p2 = Params {
    +            seed,
    +            ops: 4,
    +            files: 2,
    +            sectors: 6,
    +            bug: Bug::None,
    +        };
    +        let env = SimEnv::new(
    +            seed,
    +            SimConfig {
    +                disk_faults: DiskFaults {
    +                    crash_after_io: Some(5),
    +                    ..DiskFaults::default()
    +                },
    +                ..SimConfig::default()
    +            },
    +        );
    +        let models: Vec<Rc<RefCell<Model>>> = (0..2).map(|_| Rc::default()).collect();
    +        let (e, ms, p_run) = (env.clone(), models.clone(), p2.clone());
    +        env.block_on(async move {
    +            let d = e.disk();
    +            d.create_dir("db").await.unwrap(); // io 1
    +            d.sync_dir("").await.unwrap(); // io 2
    +            let h0 = e.spawn(file_task(e.clone(), 0, p_run.clone(), Rc::clone(&ms[0])));
    +            let h1 = e.spawn(file_task(e.clone(), 1, p_run, Rc::clone(&ms[1])));
    +            let _ = h0.await;
    +            let _ = h1.await;
    +        })
    +        .unwrap();
    +        for idx in 0..2usize {
    +            let e = env.clone();
    +            let disk_len = env
    +                .block_on(async move {
    +                    let d = e.sim_disk();
    +                    d.set_faults(DiskFaults::default());
    +                    match d.open(&format!("db/f{idx}")).await {
    +                        Ok(f) => d.len(f).await.unwrap_or(0),
    +                        Err(_) => 0,
    +                    }
    +                })
    +                .unwrap();
    +            let recorded = models[idx].borrow().written.clone();
    +            if disk_len == 0
    +                && let Some((&s, versions)) = recorded.iter().next()
    +                && let Some(&v_phantom) = versions.iter().next()
    +            {
    +                let m_taken: Vec<Model> = models.iter().map(|m| m.take()).collect();
    +                let forge = SimEnv::new(seed, SimConfig::default());
    +                let (ef, pf) = (forge.clone(), p2);
    +                return forge
    +                    .block_on(async move {
    +                        let d = ef.disk();
    +                        d.create_dir("db").await.unwrap();
    +                        for j in 0..2 {
    +                            let fj = d.create(&format!("db/f{j}")).await.unwrap();
    +                            if j == idx {
    +                                d.write_at(fj, s * SECTOR_U64, stamp(v_phantom))
    +                                    .await
    +                                    .0
    +                                    .unwrap();
    +                            }
    +                        }
    +                        check(&ef, &m_taken, &pf, true).await
    +                    })
    +                    .unwrap()
    +                    .is_ok();
    +            }
    +        }
    +        false
    +    }
    +
    +    #[test]
    +    fn s4_check_rejects_post_crash_writes_and_unaligned_nonzero_tail() {
    +        let p = Params {
    +            files: 1,
    +            sectors: 4,
    +            ..Params::new(11)
    +        };
    +        let (v1, v2) = (0x1111_0001_u64, 0x2222_0001_u64);
    +        let mut m = Model {
    +            created: true,
    +            name_synced: true,
    +            cur_len: SECTOR_U64,
    +            ..Model::default()
    +        };
    +        m.written.entry(0).or_default().insert(v1);
    +        commit_sync(&mut m);
    +        m.written.entry(1).or_default().insert(v2);
    +        m.cur_len = 2 * SECTOR_U64;
    +        m.max_end = 2 * SECTOR_U64;
    +
    +        let env = SimEnv::new(1, SimConfig::default());
    +        let (e, p_tail) = (env.clone(), p);
    +        let tail_res = env
    +            .block_on(async move {
    +                let d = e.disk();
    +                d.create_dir("db").await.unwrap();
    +                let f = d.create("db/f0").await.unwrap();
    +                d.write_at(f, 0, stamp(v1)).await.0.unwrap();
    +                let mut corrupted = AlignedBuf::zeroed(SECTOR);
    +                corrupted[8] = 0xFF;
    +                d.write_at(f, SECTOR_U64, corrupted).await.0.unwrap();
    +                d.set_len(f, SECTOR_U64 + 9).await.unwrap();
    +                check(&e, &[m], &p_tail, true).await
    +            })
    +            .unwrap();
    +
    +        let post_crash_accepted = (0..40).any(post_crash_phantom_accepted);
    +        assert!(
    +            tail_res.is_err() && !post_crash_accepted,
    +            "checker accepted D5-forbidden state: unaligned_corrupt_tail={tail_res:?}, \
    +             post_crash_phantom_write_accepted={post_crash_accepted}"
    +        );
    +    }
     }
    diff --git a/testing/sim/src/lib.rs b/testing/sim/src/lib.rs
    index 9e36d35..fd01f39 100644
    --- a/testing/sim/src/lib.rs
    +++ b/testing/sim/src/lib.rs
    @@ -413,4 +413,17 @@ mod tests {
             assert!(run_named("determinism", 1).is_ok());
             assert_eq!(run_named("nope", 1).unwrap_err().scenario, "unknown");
         }
    +
    +    #[test]
    +    fn s4_run_seeds_and_shrink_preserve_ops_and_crash_durability() {
    +        let want_dur_ops = durability::Params::new(7).ops;
    +        let dur_panic_ops = run_seeds("crash-durability", 7, 1, 1, |_| panic!("boom"))[0].ops;
    +        let want_wal_ops = wal::Params::new(1).ops;
    +        let wal_panic_ops = run_seeds("wal", 1, 1, 1, |_| panic!("boom"))[0].ops;
    +        assert!(
    +            dur_panic_ops == want_dur_ops && wal_panic_ops == want_wal_ops,
    +            "panicking seeds recorded wrong ops=: crash-durability got {dur_panic_ops} \
    +             (want {want_dur_ops}), wal got {wal_panic_ops} (rounds, want ops {want_wal_ops})"
    +        );
    +    }
     }
    diff --git a/testing/sim/src/oracle.rs b/testing/sim/src/oracle.rs
    index 5713122..ea8d05f 100644
    --- a/testing/sim/src/oracle.rs
    +++ b/testing/sim/src/oracle.rs
    @@ -463,4 +463,63 @@ mod tests {
             assert_eq!(file_class(Some("tmp/x")), FileClass::Other);
             assert_eq!(file_class(None), FileClass::Other);
         }
    +
    +    #[test]
    +    fn s4_history_check_finds_prefix_when_key_is_restored() {
    +        let mut h = History::new();
    +        let a = h.commit(Op::Put(1, 10));
    +        let b = h.commit(Op::Put(2, 20));
    +        h.acknowledge(a);
    +        h.acknowledge(b);
    +        h.check(&map(&[(1, 10), (2, 20)])).unwrap();
    +
    +        // Round 2: overwrite key 1, delete key 2 (both acknowledged), then
    +        // unacknowledged op writes key 1 back to its original value 10.
    +        let c0 = h.commit(Op::Put(1, 99));
    +        let c1 = h.commit(Op::Delete(2));
    +        let _c2 = h.commit(Op::Put(1, 10));
    +        let _c3 = h.commit(Op::Put(3, 30));
    +        h.acknowledge(c0);
    +        h.acknowledge(c1);
    +
    +        // Stale base state (before Delete(2)) must be rejected.
    +        let err = h.check(&map(&[(1, 10), (2, 20)])).unwrap_err();
    +        assert_eq!(
    +            (err.first_key, err.observed, err.expected),
    +            (1, Some(10), Some(99))
    +        );
    +        // Prefix 0..=2 restores key 1 to 10 after Delete(2) and must be found.
    +        h.check(&map(&[(1, 10)])).unwrap();
    +        // Rebasing on {1: 10} must carry into Round 3.
    +        let d0 = h.commit(Op::Put(4, 40));
    +        h.acknowledge(d0);
    +        h.check(&map(&[(1, 10), (4, 40)])).unwrap();
    +    }
    +
    +    #[test]
    +    fn s4_oracle_rejects_forbidden_outcomes_under_p1_d12_and_a18() {
    +        let mut manifest_misdirect = fault(FaultKind::MisdirectedWrite, "MANIFEST.a");
    +        manifest_misdirect.landed = Some(0);
    +        manifest_misdirect.landed_in = Some("MANIFEST.b".to_owned());
    +        let cross_manifest = expect(&[manifest_misdirect]);
    +
    +        let mut stray_into_pages = fault(FaultKind::MisdirectedWrite, "MANIFEST.a");
    +        stray_into_pages.landed = Some(4);
    +        stray_into_pages.landed_in = Some("pages/main.db".to_owned());
    +        let foreign_into_pages = expect(&[stray_into_pages]);
    +
    +        let dropped_both_manifests = expect(&[
    +            fault(FaultKind::DroppedWrite, "MANIFEST.a"),
    +            fault(FaultKind::DroppedWrite, "MANIFEST.b"),
    +        ]);
    +
    +        assert!(
    +            !cross_manifest.may_refuse
    +                && foreign_into_pages.state == StateCheck::Exact
    +                && !dropped_both_manifests.may_refuse,
    +            "expect accepted forbidden outcomes: cross_manifest={cross_manifest:?}, \
    +             foreign_into_pages={foreign_into_pages:?}, \
    +             dropped_both_manifests={dropped_both_manifests:?}"
    +        );
    +    }
     }
  ──────
  5. Limits

  • Out-of-scope scenario checkers: Per the brief, scenarios wal, manifest, pages, tree, table, and storage were inspected only for how they consume expect, InjectedFault, History, and shrink; their internal domain models and format invariants were not audited here.
  • Real-kernel cross-validation: I could not verify SimDisk's errseq and crash-length transitions against a physical kernel fault harness (LazyFS / dm-log-writes, mentioned in D5 for nightly runs) because no such harness is included in this checkout.
  • Wall-clock cost of 10M-seed gate: I did not run the 10-million-seed storage gate from P1-D12 locally, so the wall-clock slowdown from F5's O(S_{total_ever}) per-crash map clones and leaked removed WAL segment inodes was established by code trace rather than a
  multi-hour benchmark.
  • Rule 1 confirmation: I confirm that I followed Rule 1 strictly: before and during this review, I read only the brief, the design documents named by the brief (docs/design/04-phase-0-decisions.md, docs/design/05-phase-1-decisions.md), and the workspace
  source/config files; I did not read docs/review/reports/, docs/review/audits/, commit messages, git log, or git show.
````

## Disposition

The reviewer's three failing tests failed again on `9a49b29`. The fixes are on `phase1-close`.

| Finding | Outcome | Commit |
| --- | --- | --- |
| F1.1 one write from copy a into copy b | Fixed: the file it landed in holds a valid copy, so it is one copy hit. Review 1A's fix (`ecabd9f`) had counted it as two. | `1bedcf9` |
| F1.2 another file's write in the page file | Fixed: detected, so the state is checked exactly; only the slot a page write was meant for is out of scope. | `1bedcf9` |
| F1.3 dropped manifest writes | Fixed: noticed when the copy is read back, so they destroy no copy. | `1bedcf9` |
| F1.4 faults of earlier rounds | Fixed: `expect` takes the count of faults at the last successful opening. Manifest faults before it no longer count (that opening made both copies good), nor do log faults for acknowledged records (what it found was the end of the log, and later records overwrite what lay beyond). Faults in the page file, and refusals of the log, still count: that damage can be read later. | `1bedcf9` |
| F1.5 out-of-scope manifest cases | Fixed: the table scenario excuses a missing manifest only after a lost or rotten copy since the last opening, and a missing segment only after a lost copy. Not changed: a lost write into a removed file whose removal a crash undoes. No scenario writes to a file after removing it. | `1bedcf9` |
| F2 shrinking and the record | Fixed in part: a line records `rounds=` (what the replay runs, 0 for all) and the commit; the replay and the new `--rounds` option run that many rounds; the reproduction command names them. The workload size and fault settings follow from seed, generator version and commit. Deferred to Phase 2 (P1-A27): shrinking the operations inside a round and switching faults off. The reviewer's test asked for the per-task size in `ops=`; it now checks that a panicking seed replays whole and a shrunk one its rounds. | `b5a70a1` |
| F3.1 writes after the crash | Fixed: a task records an I/O only if it is issued before the crash point. That also leaves out the write that reaches the point, which does nothing. The reviewer's check could not tell such a write from one lost at the crash, so a test now counts recorded I/Os against those issued before the point; it fails without the fix. | `f776d80` |
| F3.2 lengths and short reads | Fixed: a length that is not whole sectors, or a short read, fails. | `f776d80` |
| F3.3 length after an fsync error | Not a defect of the checker: it agrees with the simulated disk, whose next fsync makes the length durable. D5 does not say otherwise. The module comment said so wrongly; corrected. | `f776d80` |
| F4 panics and the record | Fixed: the cross-process check skips seeds that already failed and catches panics; a record whose last line has no end gets one first; P1-D12's gate command uses the `sim` profile and `--record`. The `trace` command stays uncaught: it runs one seed for a person or the parent process, which reports a mismatch. | `b5a70a1` |
| F5 simulator costs | Fixed in part: the cost notes now say what the code does; the rot loop is skipped without rot; `InjectedFault::sectors` says it counts the write's sectors. Not done: running counts, free lists and freeing removed files. The cost is bounded by one seed's workload. | `bdec0d6` |
| Q8 Phase 0 faults draw while off | Deferred with the fault switches (P1-A27): changing it changes every trace, and it matters only when faults are switched off. | `b5a70a1` |

The reviewer's tests are kept under plain names.
