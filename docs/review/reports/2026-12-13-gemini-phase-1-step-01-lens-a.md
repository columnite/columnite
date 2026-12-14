# Phase 1 review, step 1 (simulator faults and checker), lens A, commit 192deb5

- **Reviewer:** Gemini 4 Carbon, high effort, run by the maintainer (`agy`)
- **Author model:** Claude Opus 5.5
- **Brief:** [step-01-sim-faults-checker.md](../phase-1/step-01-sim-faults-checker.md), lens A
- **Verdict:** reject. All findings were checked; what was done with each is under
  [Disposition](#disposition).

The report follows as pasted from the terminal, which wrapped its lines. The `git diff` of the
reviewer's tests is reproduced from the checkout the review ran in.

````text
 S4 Independent Review: Phase 1 Step 1 — Simulator Faults and Checker Skeleton (Lens A)
  1. Verdict
  reject — Multiple blocking defects exist under docs/review/phase-1/step-01-sim-faults-checker.md:85-88: durability::check accepts file lengths and sector versions that Phase 0 D5 forbids after an fsync error (Q11), and several SimDisk faults (misdirect_write +
  fsync/kill, bit_rot_ppm on deleted files, multi-sector misdirected_write_ppm, dropped_write_ppm vs misdirect_write, zero-length writes, and capacity on non-growing writes/truncations) violate what crates/sys/src/sim/disk.rs documents (Q1–Q7).
  ──────
  2. Findings

  F1 (Blocking, Q11): durability::check accepts D5-forbidden file lengths and sector versions on tainted files

  • Location: testing/sim/src/durability.rs:142-156, testing/sim/src/durability.rs:259-263, testing/sim/src/durability.rs:271-276
  • Severity: Blocking ("for 11, a version or length that D5 forbids and the checker accepts").
  • Scenario & Evidence: Once any fsync on a file returns Err(SysError::Io) (m.tainted = true, line 131), durability breaks D5 (docs/design/04-phase-0-decisions.md:113-122, 137-143) in three ways, all demonstrated by failing test
  s4_tainted_checker_rejects_d5_forbidden_length_and_zeroed_synced_sector:
      1. Length unchecked (line 261): if !m.tainted && !(lo..=hi).contains(&len) skips length verification completely. If a file had synced_len = 4096 from a prior successful fsync and max_end = 8192, check accepts len = 0 or len = 40960. Because durability never
      shrinks files, [m.synced_len, m.max_end] remains the exact D5-allowed length interval even after failed fsyncs.
      2. Durable sectors allowed to revert to 0 (lines 273-276): if m.tainted { allowed.insert(0); } unconditionally adds version 0 to every sector. When m.synced.get(&s) is None, line 272 (unwrap_or(0)) already inserted 0; when m.synced.get(&s) is Some(v1) (durable
      from a completed fsync before any error), D5 forbids 0 (and tears with 0), yet check accepts an all-zero sector.
      3. Post-error rewrites + successful fsync ignored (lines 142-145): commit_sync returns early whenever m.tainted is true. Under Linux errseq and D5 (relied on by P1-A15 line 491 and P1-A18 line 900), a bare fsync after a failed one proves nothing for earlier
      dirty pages, but rewriting sector s with v2 after the failed fsync and getting Ok(()) from a subsequent fsync makes v2 durable and forbids stale v1.
  • Suggested fix: Track durable: BTreeMap<u64, BTreeSet<u64>> (default {0} per sector) and pending: BTreeMap<u64, BTreeSet<u64>>, plus min_durable_len: u64. On Ok(()) from fsync, for each (s, vers) drained from pending, set durable[s] = { *vers.iter().max() },
  leaving un-rewritten sectors' durable[s] sets untouched, and advance min_durable_len = cur_len; max_end = cur_len. On Err(SysError::Io), drain pending and union each vers into durable[s] without advancing min_durable_len. Always check (min_durable_len..=max_end).
  contains(&len) and allowed = durable[s] ∪ pending[s].
  F2 (Blocking, Q4 & Q7): Cross-file misdirect_write makes target's own unsynced writes durable on fsync(source) and loses strays when fsync(source) is killed in flight
  • Location: crates/sys/src/sim/disk.rs:205, crates/sys/src/sim/disk.rs:309-316, crates/sys/src/sim/disk.rs:1154-1194
  • Severity: Blocking (violates crates/sys/src/sim/disk.rs:7-8 and 568-569).
  • Scenario & Evidence:
      1. strays stores only (to, s). When a strays V2 onto (b, 0) and b then completes its own unsynced write V4 to (b, 0) before fsync(a) is submitted, cut (crates/sys/src/sim/disk.rs:1163-1166) captures inodes[b].pending[&0].len() (2), and fsync(a) drains [V2, V4]
      and sets inodes[b].durable[0] = V4—making b's unsynced write 100% durable without fsync(b) (and if fsync(a) fails, draining V4 from b.pending so a later fsync(b) silently loses it). Existing test a_stray_write_does_not_sync_the_other_file
      (crates/sys/src/sim/tests.rs:1135-1140) missed this because e2.spawn(write_at(b, ...)) did not run before d.fsync(a) synchronously computed cut. Proven by failing test s4_stray_fsync_does_not_sync_targets_later_unsynced_write.
      2. At crates/sys/src/sim/disk.rs:1154, fsync runs std::mem::take(&mut st.inodes[ino].strays) before self.latency().await (line 1174). If SimEnv::kill() destroys tasks while fsync(a) is in flight, cut is dropped without persisting the stray, and inodes[a].
      strays is empty—so a subsequent completed fsync(a) fails to make the stray durable. Proven by failing test s4_killed_in_flight_fsync_preserves_stray_for_next_fsync.
  • Suggested fix: Store (to, s, Sector) (or Rc::as_ptr identity) in strays, and keep strays in inodes[ino] until fsync completes (slicing by pre-submission count as pending does). On completion, find the stray Sector in inodes[to].pending[&s]: if persisted (!fail ||
  below(2) == 1), drain through that stray entry (leaving later writes of to in pending) and insert that stray Sector into inodes[to].durable; if lost on fail, remove only the stray entry from inodes[to].pending[&s].

  F3 (Blocking, Q5): crash() injects and records BitRot with path: None on deleted files
  • Location: crates/sys/src/sim/disk.rs:783-812
  • Severity: Blocking (violates crates/sys/src/sim/disk.rs:90-91 and 780-782, and weakens storage checking).
  • Scenario & Evidence: st.inodes never drops removed inodes. At crates/sys/src/sim/disk.rs:784-787, when bit_rot_in is "" (default, used in testing/sim/src/determinism.rs:37 and testing/sim/src/table.rs:720), crash() skips checking st.path_of(ino).is_some().
  Unlinked files (e.g., deleted WAL segments) draw from core.faults, flip dead bytes, emit (Tag::Fault, 8, s), and record InjectedFault { kind: BitRot, path: None, .. }. In testing/sim/src/table.rs:320-324, (BitRot, file_class(None)) (FileClass::Other) sets others =
  true, disabling the P1-A23 check that corruption after page-file bit rot must name a flipped slot. Proven by failing test s4_bit_rot_skips_removed_files.
  • Suggested fix: Guard line 785 with let Some(path) = st.path_of(ino) else { continue; }; if !rot_in.is_empty() && !path.starts_with(rot_in) { continue; }. Also check offset < inode.durable_len in SimDisk::corrupt (crates/sys/src/sim/disk.rs:848-864).
  F4 (Blocking, Q1, Q2, Q3): Overlapping multi-sector intra-file misdirection, dropped_write_ppm delaying misdirect_write, and 0-byte write_at faults
  • Location: crates/sys/src/sim/disk.rs:1087-1141
  • Severity: Blocking (faults behave contrary to crates/sys/src/sim/disk.rs:87-89, 137-138, 566-569).
  • Scenario & Evidence:
      1. Partial self-overwrite (lines 1116-1119): other != first allows |other - first| < sectors when sectors > 1 (e.g., a 4-sector 16 KiB page write to 1..5 landing on 2..6), overwriting intended sectors 2..5 with shifted buffer data instead of leaving intended
      sectors with their old contents. Proven by failing test s4_multi_sector_misdirected_write_keeps_intended_sectors.
      2. Dropped write skips take_misdirect (lines 1088-1095): dropped_write_ppm returns Ok(n * SECTOR) before calling st.take_misdirect(ino), neither decrementing armed.skip nor consuming misdirect, contradicting "the first one that completes after skip others"
      (line 567).
      3. Zero-length writes (lines 1087-1111): Only misdirected_write_ppm guards sectors > 0 (line 1113). A 0-byte write_at rolls LostWrite / DroppedWrite (recording sectors: 0, which in oracle::expect triggers StateCheck::Skip on pages/main.db!) and consumes
      misdirect_write; furthermore, lost is rolled at line 1087 even when dropped_write_ppm or take_misdirect takes precedence (and if combined with misdirected_write_ppm, records LostWrite at first while transient bytes land at target). Both (2) and (3) are proven
      by failing test s4_dropped_write_counts_toward_armed_misdirect_and_zero_write_injects_no_fault.
  • Suggested fix: Guard all write faults with if sectors > 0; choose non-overlapping other (other + sectors <= first || first + sectors <= other) when span >= 2 * sectors; run take_misdirect (or decrement armed.skip) on completed dropped writes; and make fault
  selection mutually exclusive so lost_write_ppm is rolled only when neither dropped_write_ppm nor misdirection applies.
  F5 (Blocking / Major, Q6): check_space refuses in-place overwrites and file-shrinking set_len when used() > capacity, and space() differs from real filesystem block accounting
  • Location: crates/sys/src/sim/disk.rs:95-97, crates/sys/src/sim/disk.rs:418-460, crates/sys/src/sim/disk.rs:1208-1220
  • Severity: Blocking against crates/sys/src/sim/disk.rs:95-97 ("Growing a file beyond it fails with SysError::NoSpace").
  • Scenario & Evidence: check_space(ino, new_len) never checks whether new_len grows ino, and space(Some((ino, new_len))) takes len.max(new_len) (line 455). Whenever used() > cap—either after set_faults lowers capacity, or after a crash under strict_dir_sync rolls
  back an unsynced remove("a") whose freed quota was already used by a synced file "d/b"—in-place overwrites (such as Manifests::update overwriting 4 KiB MANIFEST.a to free WAL space) and set_len truncations fail with NoSpace. Proven by failing test
  s4_overwriting_or_shrinking_when_over_capacity_is_not_refused. Additionally, space() sums logical current_len via .sum::<u64>() (line 459, which can overflow u64 across sparse MAX_FILE_LEN files) rather than allocated 4 KiB blocks (so sparse set_len can hit
  NoSpace unlike ext4/XFS ftruncate, whereas create/rename never check space).
  • Suggested fix: In check_space(ino, new_len), compute the inode's current effective length cur = n.current_len.max(inflight) and return Ok(()) immediately when new_len <= cur; use saturating_add instead of .sum().

  F6 (Medium, Q8): DiskFull refusals are omitted from the trace hash, and determinism::trace skips kill, misdirect_write, and capacity

  • Location: crates/sys/src/sim/disk.rs:418-427, testing/sim/src/determinism.rs:25-96
  • Severity: Non-blocking (no nondeterminism found, but weakens D4 trace verification).
  • Scenario & Evidence: Every other fault records Tag::Fault (1..=11) in self.core.trace, and kill records Tag::Kill (line 842), but check_space emits no trace event. Because set_len and allocate (crates/sys/src/sim/disk.rs:1208-1233) also emit no Tag::DiskDone, a
  set_len refused with NoSpace produces the exact same trace_hash() and trace_len() as one that succeeded (proven by failing test s4_disk_full_refusal_is_recorded_in_trace_hash). Moreover, determinism::trace leaves capacity: None and never calls SimEnv::kill or
  SimDisk::misdirect_write.
  • Suggested fix: Record (Tag::Fault, 12, new_len) on NoSpace in SimDisk and exercise capacity, misdirect_write, and kill in determinism::trace (bumping golden digests with RNG_VERSION / note).
  F7 (Minor, Q5, Q7 & Test Gaps): fsync_error_ppm never produces its documented tears, and existing simulator unit tests miss durable-skipping bit rot and durable-inserting kill

  • Location: crates/sys/src/sim/disk.rs:69-71, crates/sys/src/sim/disk.rs:805-809, crates/sys/src/sim/disk.rs:835, crates/sys/src/sim/disk.rs:1189-1194
  • Severity: Non-blocking.
  • Scenario & Evidence: DiskFaults::fsync_error_ppm (lines 69–71) documents that unsynced sectors become "independently lost, persisted or torn", yet fsync (lines 1185–1193) drains all pending versions and persists synced.last() whole or drops it—never tearing. In
  crates/sys/src/sim/tests.rs, mutating bit rot (line 805) to flip only inode.current or mutating kill (line 835) to insert in-flight sectors into inode.durable passes all 62 existing sim unit tests; our new tests catch both mutations.
  ──────
  3. Answers
  • Q1: no — for non-empty non-misdirected writes, lost writes stay in current across kill (crates/sys/src/sim/disk.rs:825-840, 1137), skip pending so neither own nor stray fsync persists them (crates/sys/src/sim/disk.rs:1138-1140, 1158-1194), and vanish at crash
  even behind a later pending write (crates/sys/src/sim/disk.rs:719-769), but 0-byte writes record a 0-sector LostWrite and simultaneous misdirected_write_ppm records LostWrite at first while current is updated at target (crates/sys/src/sim/disk.rs:1087, 1113-1139).
  • Q2: no — reads return old contents at once with only current_len updated (crates/sys/src/sim/disk.rs:1088-1093), and once unregistered (crates/sys/src/sim/disk.rs:1082) a dropped write cannot reach disk via kill or crash (in-flight writes cut short before
  completion never roll dropped_write_ppm), but early return at line 1093 skips take_misdirect (crates/sys/src/sim/disk.rs:322-335, 1095), delaying an armed misdirect_write instead of using up skip.
  • Q3: no — multi-sector writes (sectors > 1) only require other != first (crates/sys/src/sim/disk.rs:1118) and can overlap and overwrite intended sectors (crates/sys/src/sim/disk.rs:1135-1140); sector, post-short sectors and landed are recorded accurately
  (crates/sys/src/sim/disk.rs:1058, 1120-1126), target can be 0 and never exceeds EOF (crates/sys/src/sim/disk.rs:1116-1117, 1143), and landing on an in-flight range does not fire check_overlap (crates/sys/src/sim/disk.rs:691, 1082), which is desirable since
  check_overlap checks engine ordering bugs rather than device faults.
  • Q4: no — land_elsewhere drops sectors past to's end while InjectedFault::sectors keeps the full count (crates/sys/src/sim/disk.rs:310-315, 1096-1102), and fsync(source) snapshots inodes[to].pending[&s].len() (crates/sys/src/sim/disk.rs:1163-1166, 1184-1193),
  making to's own unsynced writes durable (weakening target-durability checks; a real device's cache-wide FLUSH could flush O_DIRECT device-cache writes, not OS page-cache writes or errseq state), while killing an in-flight fsync(source) loses strays taken at
  submission (crates/sys/src/sim/disk.rs:1154, 1174).
  • Q5: no — for live files, crash bit rot flips only durable bytes inside durable_len (crates/sys/src/sim/disk.rs:788-803), flips durable and current alike via Rc::make_mut (crates/sys/src/sim/disk.rs:805-809), records post-restart names (crates/sys/src/sim/disk.
  rs:779, 811), and sector / 4 names the 16 KiB page slot (testing/sim/src/table.rs:328-335), but when bit_rot_in is empty it rots deleted inodes and records path: None (crates/sys/src/sim/disk.rs:784-787), disabling slot checks in testing/sim/src/table.rs:320-324.
  • Q6: no — failed growth in write_at, set_len and allocate leaves no partial file state and lets reads continue (crates/sys/src/sim/disk.rs:1003-1039, 1059-1065, 1214-1232), and an open removed file keeps its space via handles until closed
  (crates/sys/src/sim/disk.rs:441, 995-998), but space() charges logical lengths (refusing sparse set_len unlike ext4/XFS, never charging create/rename, freeing unlinked files before sync_dir, and risking u64 overflow in .sum() at line 459) and check_space refuses
  in-place overwrites and shrinking set_len when used() > capacity (crates/sys/src/sim/disk.rs:418-425, 455).
  • Q7: yes — kill preserves names and completed writes, independently lands or drops each sector of in-flight writes into current and pending, clears crash_after_io in restart() only when n <= io_count, and leaves unsynced data/names vulnerable to a later crash
  (crates/sys/src/sim/disk.rs:395-415, 825-843); omitting silent faults on kill-shortened writes is not a gap wal or manifest checks depend on (a 1-sector manifest write landed at kill matches one completed just before kill, and neither oracle expects unrecorded
  faults, apart from F2's killed-fsync strays loss at line 1154).
  • Q8: no — every new fault draws only from core.faults (crates/sys/src/sim/disk.rs:621, 713, 828, 1087-1117), FxHashMap sector keys are sorted before RNG/trace use (crates/sys/src/sim/disk.rs:798), and kill records Tag::Kill (crates/sys/src/sim/disk.rs:842), but
  four Phase 0 faults call chance_ppm directly and draw when 0 (crates/sys/src/rng.rs:41-43, crates/sys/src/sim/disk.rs:611, 648, 741, 1178), DiskFull emits no trace event (crates/sys/src/sim/disk.rs:418-427), and determinism::trace exercises neither kill,
  misdirect_write nor capacity (testing/sim/src/determinism.rs:25-96).
  • Q9: no — expect ignores landed_in (false failure when MANIFEST.a misdirects into pages/main.db or MANIFEST.b), leaves "MANIFEST.new" distinct under trim_end_matches(".tmp") (false len >= 2 excuse with one copy fault), and evaluates SimDisk::injected()
  accumulated across rounds without clearing repaired faults (testing/sim/src/oracle.rs:245-277, crates/sys/src/sim/disk.rs:562, testing/sim/src/table.rs:304, 655).
  • Q10: no — History::check finds any valid prefix including write-backs via exact incremental diff maintenance in O((K + ops) log K) (testing/sim/src/oracle.rs:135-180), cli::execute shrinks the first 5 failures (testing/sim/src/cli.rs:149-151), and regressions
  replay r.ops as rounds (testing/sim/src/lib.rs:212-256, 319), but no scenario uses History, shrink_failure passes switches = 0 so fault-switch and intra-round ops shrinking are unused (testing/sim/src/lib.rs:194-204, 286), and panics record ops=0 or lose their
  panic message to "panicked" when shrunk (testing/sim/src/lib.rs:163, 274-278).
  • Q11: no — on tainted files, durability::check skips the length check (testing/sim/src/durability.rs:261), inserts version 0 even when m.synced holds a prior durable non-zero version (testing/sim/src/durability.rs:273-276), and ignores post-error sector rewrites
  covered by a later successful fsync (testing/sim/src/durability.rs:143-145), wrongly allowing D5-forbidden lengths and versions (it never wrongly refuses a D5-valid version).
  • Q12: no — run_seeds catches all panic payloads (testing/sim/src/lib.rs:154-166), --from near u64::MAX uses wrapping_add without panicking (testing/sim/src/lib.rs:152, testing/sim/src/cli.rs:98), and exit codes 0/1/2 match documentation (testing/sim/src/cli.
  rs:121, 139, 177, 186), but trace and cross_process's parent trace run outside catch_unwind (testing/sim/src/cli.rs:100, 124), shrink_failure erases caught panic messages (testing/sim/src/lib.rs:276), and OpenOptions::new().append(true) omits .create(true),
  failing if --record names a non-existent file (testing/sim/src/cli.rs:162-165).
  ──────
  4. Tests
  Ran on macOS and in Linux Docker (COLUMNITE_TARGET_VOLUME=columnite-target-review-01 sh docker/test.sh ...):

  1. durability::tests::s4_tainted_checker_rejects_d5_forbidden_length_and_zeroed_synced_sector (testing/sim/src/durability.rs:348): feeds durability::check a tainted Model with D5-forbidden length 40960, a zeroed previously fsynced sector 0, and a stale pre-rewrite
  version after a post-taint rewrite + commit_sync.
      • Mutation: none — fails on unchanged code (cargo test -p columnite-sim --lib -- oracle shrink cli durability determinism regression run_seeds run_named, exit code 101):
        tainted checker accepted D5-forbidden states: len_40960=Ok(()), zeroed_durable_s0=Ok(()), stale_after_rewrite=Ok(())
        test result: FAILED. 28 passed; 1 failed; 0 ignored; 0 measured; 13 filtered out; finished in 0.17s
  2. sim::tests::s4_stray_fsync_does_not_sync_targets_later_unsynced_write (crates/sys/src/sim/tests.rs:1781): a strays 2 into b, b completes unsynced write 4, fsync(a) completes, then crash() over 60 seeds.
      • Mutation: none — fails on unchanged code (cargo test -p columnite-sys sim, exit code 101):
        fsync(a) made b's own unsynced write 4 durable on every seed: {4}
  3. sim::tests::s4_killed_in_flight_fsync_preserves_stray_for_next_fsync (crates/sys/src/sim/tests.rs:1822): cuts an in-flight fsync(a) short with SimEnv::kill(), then runs fsync(a) to completion and crash().
      • Mutation: none — fails on unchanged code (exit code 101):
        assertion `left == right` failed: seed 5: completed fsync(a) after killed fsync(a) did not make stray durable
          left: 1
         right: 5
  4. sim::tests::s4_bit_rot_skips_removed_files (crates/sys/src/sim/tests.rs:1872): creates, syncs, closes, removes, and sync_dirs "gone", then crashes with bit_rot_ppm: 1_000_000.
      • Mutation: none — fails on unchanged code (exit code 101):
        bit rot fired on a deleted file: [InjectedFault { kind: BitRot, path: None, sector: 0, sectors: 1, landed: None, landed_in: None }]
  5. sim::tests::s4_multi_sector_misdirected_write_keeps_intended_sectors (crates/sys/src/sim/tests.rs:1903): misdirects a 4-sector write at sectors 1..5 of a 6-sector file and checks sectors 1..5.
      • Mutation: none — fails on unchanged code (exit code 101):
        seed 0: misdirected write overwrote intended sector 2 with byte 9: [InjectedFault { kind: MisdirectedWrite, path: Some("f"), sector: 1, sectors: 4, landed: Some(2), landed_in: None }]
  6. sim::tests::s4_dropped_write_counts_toward_armed_misdirect_and_zero_write_injects_no_fault (crates/sys/src/sim/tests.rs:1943): tests a 0-byte write_at under lost_write_ppm: 1_000_000 and a completed dropped write against misdirect_write("a", "b", 1).
      • Mutation: none — fails on unchanged code (exit code 101):
        zero_write_faults=[InjectedFault { kind: LostWrite, path: Some("a"), sector: 0, sectors: 0, landed: None, landed_in: None }], target_byte_after_dropped_skip=1 (expected 3)
  7. sim::tests::s4_overwriting_or_shrinking_when_over_capacity_is_not_refused (crates/sys/src/sim/tests.rs:1981): lowers capacity below current file size and runs in-place write_at and shrinking set_len.
      • Mutation: none — fails on unchanged code (exit code 101):
        assertion `left == right` failed: non-growing overwrite or shrinking set_len refused when used() > capacity
          left: (Err(NoSpace), Err(NoSpace))
         right: (Ok(4096), Ok(()))
  8. sim::tests::s4_disk_full_refusal_is_recorded_in_trace_hash (crates/sys/src/sim/tests.rs:2012): compares (trace_hash(), trace_len()) between a succeeding set_len and one refused by capacity.
      • Mutation: none — fails on unchanged code (exit code 101):
        assertion `left != right` failed: DiskFull refusal left trace hash and event count unchanged
          left: (2078242657983937858, 8)
         right: (2078242657983937858, 8)
  9. sim::tests::s4_bit_rot_persists_across_second_crash_and_unlinked_open_file_holds_space (crates/sys/src/sim/tests.rs:2046): verifies bit rot across a second crash, lost writes across kill + pending overwrite + torn crash, and open unlinked handle space
  accounting.
      • Unchanged code: test result: ok. 1 passed; 0 failed (exit code 0).
      • Mutation (reverted): crates/sys/src/sim/disk.rs:805 for map in [&mut inode.durable, &mut inode.current] → for map in [&mut inode.current] (note: all 62 pre-existing sim tests passed with exit code 0; this test failed with exit code 101):
        bit rot vanished after a second crash: durable map was not flipped
    test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 95 filtered out; finished in 0.00s
  10. sim::tests::s4_sector_reference_model_matches_sim_disk_under_random_ops_kills_and_crashes (crates/sys/src/sim/tests.rs:2343): drives SimDisk alongside an external sector-level D5 reference model across 60 seeds × 4 rounds of random writes, short I/O,
  lost/dropped writes, fsync errors, kill, and torn crash.
      • Unchanged code: test result: ok. 1 passed; 0 failed (exit code 0).
      • Mutation (reverted): crates/sys/src/sim/disk.rs:835 inode.pending.entry(s).or_default().push(sec); → inode.durable.insert(s, sec); in SimDisk::kill (all 62 pre-existing sim tests passed with exit code 0; this test failed with exit code 101):
        sectors landed during kill() were never lost by a subsequent crash()

    diff --git a/crates/sys/src/sim/tests.rs b/crates/sys/src/sim/tests.rs
    index 5cf91d6..0686b70 100644
    --- a/crates/sys/src/sim/tests.rs
    +++ b/crates/sys/src/sim/tests.rs
    @@ -1772,3 +1772,672 @@ fn kill_clears_only_a_reached_crash_point() {
         })
         .unwrap();
     }
    +
    +// ---- S4 review (Lens A) adversarial tests -------------------------------------
    +
    +/// `fsync(a)` after a stray write from `a` into `b` must make the stray
    +/// durable, not `b`'s own unsynced write completed after the stray.
    +#[test]
    +fn s4_stray_fsync_does_not_sync_targets_later_unsynced_write() {
    +    let mut fates = std::collections::BTreeSet::new();
    +    for seed in 0..60 {
    +        let e = env_with(seed, DiskFaults::default());
    +        let e2 = e.clone();
    +        e.block_on(async move {
    +            let d = e2.disk();
    +            let a = d.create("a").await.unwrap();
    +            let b = d.create("b").await.unwrap();
    +            for f in [a, b] {
    +                d.write_at(f, 0, sector(1)).await.0.unwrap();
    +                d.fsync(f).await.unwrap();
    +            }
    +            d.sync_dir("").await.unwrap();
    +            e2.sim_disk().misdirect_write("a", "b", 0);
    +            d.write_at(a, 0, sector(2)).await.0.unwrap();
    +            // `b` completes its own unsynced write before `fsync(a)` starts;
    +            // `fsync(b)` is never called.
    +            d.write_at(b, 0, sector(4)).await.0.unwrap();
    +            d.fsync(a).await.unwrap();
    +        })
    +        .unwrap();
    +        e.crash();
    +        let e2 = e.clone();
    +        let after = e
    +            .block_on(async move {
    +                let b = e2.disk().open("b").await.unwrap();
    +                read_sector(e2.disk(), b, 0).await.1[0]
    +            })
    +            .unwrap();
    +        fates.insert(after);
    +    }
    +    assert!(
    +        fates.contains(&2),
    +        "fsync(a) made b's own unsynced write 4 durable on every seed: {fates:?}"
    +    );
    +}
    +
    +/// If `fsync(a)` is cut off in flight by `kill()`, a subsequent completed
    +/// `fsync(a)` must still make `a`'s earlier stray write into `b` durable.
    +#[test]
    +fn s4_killed_in_flight_fsync_preserves_stray_for_next_fsync() {
    +    for seed in 0..60 {
    +        let e = env_with(
    +            seed,
    +            DiskFaults {
    +                slow_io_ppm: 1_000_000,
    +                ..DiskFaults::default()
    +            },
    +        );
    +        let e2 = e.clone();
    +        e.block_on(async move {
    +            let d = e2.disk();
    +            let a = d.create("a").await.unwrap();
    +            let b = d.create("b").await.unwrap();
    +            for f in [a, b] {
    +                d.write_at(f, 0, sector(1)).await.0.unwrap();
    +                d.fsync(f).await.unwrap();
    +            }
    +            d.sync_dir("").await.unwrap();
    +            e2.sim_disk().misdirect_write("a", "b", 0);
    +            d.write_at(a, 0, sector(5)).await.0.unwrap();
    +        })
    +        .unwrap();
    +        cut_off(&e, SimEnv::kill, |e| async move {
    +            let a = e.disk().open("a").await.unwrap();
    +            let _ = e.disk().fsync(a).await;
    +        });
    +        let e2 = e.clone();
    +        e.block_on(async move {
    +            let a = e2.disk().open("a").await.unwrap();
    +            e2.disk().fsync(a).await.unwrap();
    +        })
    +        .unwrap();
    +        e.crash();
    +        let e2 = e.clone();
    +        let b0 = e
    +            .block_on(async move {
    +                let b = e2.disk().open("b").await.unwrap();
    +                read_sector(e2.disk(), b, 0).await.1[0]
    +            })
    +            .unwrap();
    +        assert_eq!(
    +            b0, 5,
    +            "seed {seed}: completed fsync(a) after killed fsync(a) did not make stray durable"
    +        );
    +    }
    +}
    +
    +/// A removed file does not exist on disk and must not suffer or record bit rot.
    +#[test]
    +fn s4_bit_rot_skips_removed_files() {
    +    let e = env_with(
    +        1,
    +        DiskFaults {
    +            bit_rot_ppm: 1_000_000,
    +            bit_rot_in: "",
    +            ..DiskFaults::default()
    +        },
    +    );
    +    let e2 = e.clone();
    +    e.block_on(async move {
    +        let d = e2.disk();
    +        let f = d.create("gone").await.unwrap();
    +        d.write_at(f, 0, sector(7)).await.0.unwrap();
    +        d.fsync(f).await.unwrap();
    +        d.close(f).await.unwrap();
    +        d.remove("gone").await.unwrap();
    +        d.sync_dir("").await.unwrap();
    +    })
    +    .unwrap();
    +    e.crash();
    +    assert!(
    +        e.sim_disk().injected().is_empty(),
    +        "bit rot fired on a deleted file: {:?}",
    +        e.sim_disk().injected()
    +    );
    +}
    +
    +/// When a multi-sector write is misdirected inside a file, all intended
    +/// sectors must keep their old contents instead of being partially overwritten.
    +#[test]
    +fn s4_multi_sector_misdirected_write_keeps_intended_sectors() {
    +    for seed in 0..40 {
    +        let e = env_with(seed, DiskFaults::default());
    +        let e2 = e.clone();
    +        e.block_on(async move {
    +            let d = e2.disk();
    +            let f = d.create("f").await.unwrap();
    +            d.write_at(f, 0, AlignedBuf::from_slice(&vec![1; 6 * ALIGN]))
    +                .await
    +                .0
    +                .unwrap();
    +            d.fsync(f).await.unwrap();
    +            e2.sim_disk().set_faults(DiskFaults {
    +                misdirected_write_ppm: 1_000_000,
    +                ..DiskFaults::default()
    +            });
    +            d.write_at(f, ALIGN as u64, AlignedBuf::from_slice(&vec![9; 4 * ALIGN]))
    +                .await
    +                .0
    +                .unwrap();
    +            if !e2.sim_disk().injected().is_empty() {
    +                for s in 1..5 {
    +                    let got = read_sector(d, f, s).await.1;
    +                    assert!(
    +                        got.iter().all(|&b| b == 1),
    +                        "seed {seed}: misdirected write overwrote intended sector {s} \
    +                         with byte {}: {:?}",
    +                        got[0],
    +                        e2.sim_disk().injected()
    +                    );
    +                }
    +            }
    +        })
    +        .unwrap();
    +    }
    +}
    +
    +/// Zero-length writes inject no faults, and a completed dropped write counts
    +/// toward `skip` of an armed `misdirect_write`.
    +#[test]
    +fn s4_dropped_write_counts_toward_armed_misdirect_and_zero_write_injects_no_fault() {
    +    let e = env_with(1, DiskFaults::default());
    +    let e2 = e.clone();
    +    let (zero_faults, target_byte) = e
    +        .block_on(async move {
    +            let d = e2.disk();
    +            let a = d.create("a").await.unwrap();
    +            let b = d.create("b").await.unwrap();
    +            d.write_at(b, 0, sector(1)).await.0.unwrap();
    +            e2.sim_disk().set_faults(DiskFaults {
    +                lost_write_ppm: 1_000_000,
    +                ..DiskFaults::default()
    +            });
    +            assert_eq!(d.write_at(a, 0, AlignedBuf::zeroed(0)).await.0, Ok(0));
    +            let zero_faults = e2.sim_disk().injected();
    +
    +            e2.sim_disk().misdirect_write("a", "b", 1);
    +            e2.sim_disk().set_faults(DiskFaults {
    +                dropped_write_ppm: 1_000_000,
    +                ..DiskFaults::default()
    +            });
    +            // First completed write of `a` (dropped): should satisfy `skip = 1`.
    +            d.write_at(a, 0, sector(2)).await.0.unwrap();
    +            e2.sim_disk().set_faults(DiskFaults::default());
    +            // Second completed write of `a`: should now be misdirected into `b`.
    +            d.write_at(a, 0, sector(3)).await.0.unwrap();
    +            (zero_faults, read_sector(d, b, 0).await.1[0])
    +        })
    +        .unwrap();
    +    assert!(
    +        zero_faults.is_empty() && target_byte == 3,
    +        "zero_write_faults={zero_faults:?}, target_byte_after_dropped_skip={target_byte} (expected 3)"
    +    );
    +}
    +
    +/// Overwriting existing bytes or shrinking a file does not grow it, so
    +/// `capacity` must not refuse either with `NoSpace`.
    +#[test]
    +fn s4_overwriting_or_shrinking_when_over_capacity_is_not_refused() {
    +    let e = env_with(1, DiskFaults::default());
    +    let e2 = e.clone();
    +    let (overwrite, shrink) = e
    +        .block_on(async move {
    +            let d = e2.disk();
    +            let f = d.create("f").await.unwrap();
    +            d.write_at(f, 0, AlignedBuf::from_slice(&[1; 2 * ALIGN]))
    +                .await
    +                .0
    +                .unwrap();
    +            e2.sim_disk().set_faults(DiskFaults {
    +                capacity: Some(ALIGN as u64),
    +                ..DiskFaults::default()
    +            });
    +            (
    +                d.write_at(f, 0, sector(7)).await.0,
    +                d.set_len(f, ALIGN as u64).await,
    +            )
    +        })
    +        .unwrap();
    +    assert_eq!(
    +        (overwrite, shrink),
    +        (Ok(ALIGN), Ok(())),
    +        "non-growing overwrite or shrinking set_len refused when used() > capacity"
    +    );
    +}
    +
    +/// Every injected fault must enter the canonical trace hash (decision D4), so a
    +/// `DiskFull` refusal cannot share its trace with a succeeding operation.
    +#[test]
    +fn s4_disk_full_refusal_is_recorded_in_trace_hash() {
    +    let trace_for = |capacity| {
    +        let e = env_with(
    +            11,
    +            DiskFaults {
    +                capacity,
    +                ..DiskFaults::default()
    +            },
    +        );
    +        let e2 = e.clone();
    +        let res = e
    +            .block_on(async move {
    +                let f = e2.disk().create("f").await.unwrap();
    +                e2.disk().set_len(f, 2 * ALIGN as u64).await
    +            })
    +            .unwrap();
    +        (res, e.sim_disk().injected().len(), e.trace_hash(), e.trace_len())
    +    };
    +    let ok = trace_for(None);
    +    let full = trace_for(Some(ALIGN as u64));
    +    assert_eq!((ok.0, ok.1), (Ok(()), 0));
    +    assert_eq!((full.0, full.1), (Err(SysError::NoSpace), 1));
    +    assert_ne!(
    +        (ok.2, ok.3),
    +        (full.2, full.3),
    +        "DiskFull refusal left trace hash and event count unchanged"
    +    );
    +}
    +
    +/// Bit rot updates `durable` (not just `current`) so it survives a second
    +/// crash; a lost write stays visible across `kill()` and vanishes behind a
    +/// later pending write at `crash()`; and an unlinked file keeps its space
    +/// until its open handle is closed.
    +#[test]
    +fn s4_bit_rot_persists_across_second_crash_and_unlinked_open_file_holds_space() {
    +    // 1. Bit rot must persist in `durable` across a second crash without rot.
    +    let e = env_with(
    +        3,
    +        DiskFaults {
    +            bit_rot_ppm: 1_000_000,
    +            ..DiskFaults::default()
    +        },
    +    );
    +    let after_first = write_sync_crash(&e, 0);
    +    assert_eq!(after_first.iter().map(|b| b.count_ones()).sum::<u32>(), 1);
    +    e.sim_disk().set_faults(DiskFaults::default());
    +    e.crash();
    +    let e2 = e.clone();
    +    let after_second = e
    +        .block_on(async move {
    +            let f = e2.disk().open("f").await.unwrap();
    +            read_sector(e2.disk(), f, 0).await.1
    +        })
    +        .unwrap();
    +    assert!(
    +        after_second == after_first,
    +        "bit rot vanished after a second crash: durable map was not flipped"
    +    );
    +
    +    // 2. Lost write stays visible across `kill()`, is not synced by `fsync`,
    +    // and never appears (even in a torn sector) when a later write is pending.
    +    for seed in 0..80 {
    +        let e = env_with(seed, DiskFaults::default());
    +        let e2 = e.clone();
    +        e.block_on(async move {
    +            let d = e2.disk();
    +            let f = d.create("f").await.unwrap();
    +            d.write_at(f, 0, sector(1)).await.0.unwrap();
    +            d.fsync(f).await.unwrap();
    +            d.sync_dir("").await.unwrap();
    +            e2.sim_disk().set_faults(DiskFaults {
    +                lost_write_ppm: 1_000_000,
    +                ..DiskFaults::default()
    +            });
    +            d.write_at(f, 0, sector(2)).await.0.unwrap();
    +            d.fsync(f).await.unwrap();
    +        })
    +        .unwrap();
    +        e.kill();
    +        let e2 = e.clone();
    +        e.block_on(async move {
    +            let d = e2.disk();
    +            let f = d.open("f").await.unwrap();
    +            assert_eq!(read_sector(d, f, 0).await.1, vec![2; ALIGN]);
    +            e2.sim_disk().set_faults(DiskFaults {
    +                torn_ppm: 500_000,
    +                ..DiskFaults::default()
    +            });
    +            d.write_at(f, 0, sector(3)).await.0.unwrap();
    +        })
    +        .unwrap();
    +        e.crash();
    +        let e2 = e.clone();
    +        let s0 = e
    +            .block_on(async move {
    +                let f = e2.disk().open("f").await.unwrap();
    +                read_sector(e2.disk(), f, 0).await.1
    +            })
    +            .unwrap();
    +        for unit in s0.chunks(512) {
    +            assert!(
    +                [1, 3].contains(&unit[0]) && unit.iter().all(|&b| b == unit[0]),
    +                "lost write 2 survived crash: {:?}",
    +                &unit[..8]
    +            );
    +        }
    +    }
    +
    +    // 3. An unlinked file that is still open holds its space until closed.
    +    let e = env_with(
    +        9,
    +        DiskFaults {
    +            capacity: Some(2 * ALIGN as u64),
    +            ..DiskFaults::default()
    +        },
    +    );
    +    let e2 = e.clone();
    +    e.block_on(async move {
    +        let d = e2.disk();
    +        let a = d.create("a").await.unwrap();
    +        d.write_at(a, 0, AlignedBuf::zeroed(2 * ALIGN))
    +            .await
    +            .0
    +            .unwrap();
    +        d.remove("a").await.unwrap();
    +        let b = d.create("b").await.unwrap();
    +        assert_eq!(
    +            d.write_at(b, 0, sector(1)).await.0,
    +            Err(SysError::NoSpace),
    +            "open unlinked file freed space prematurely"
    +        );
    +        d.close(a).await.unwrap();
    +        assert_eq!(d.write_at(b, 0, sector(1)).await.0, Ok(ALIGN));
    +    })
    +    .unwrap();
    +}
    +
    +fn read_all_sectors(e: &SimEnv, path: &'static str) -> (u64, Vec<Vec<u8>>) {
    +    let e2 = e.clone();
    +    e.block_on(async move {
    +        let d = e2.disk();
    +        let f = d.open(path).await.unwrap();
    +        let len = d.len(f).await.unwrap();
    +        let count = usize::try_from(len / ALIGN as u64).unwrap_or(0);
    +        let mut out = Vec::with_capacity(count);
    +        for s in 0..count {
    +            out.push(read_sector(d, f, s as u64).await.1);
    +        }
    +        d.close(f).await.unwrap();
    +        (len, out)
    +    })
    +    .unwrap()
    +}
    +
    +struct RefModel<const N: usize> {
    +    current: [u8; N],
    +    current_len: usize,
    +    durable: [std::collections::BTreeSet<u8>; N],
    +    pending: [Vec<u8>; N],
    +    min_durable_len: usize,
    +    max_written_len: usize,
    +    stamp: u8,
    +}
    +
    +impl<const N: usize> RefModel<N> {
    +    fn new() -> Self {
    +        Self {
    +            current: [0u8; N],
    +            current_len: 0,
    +            durable: std::array::from_fn(|_| std::collections::BTreeSet::from([0u8])),
    +            pending: std::array::from_fn(|_| Vec::new()),
    +            min_durable_len: 0,
    +            max_written_len: 0,
    +            stamp: 1,
    +        }
    +    }
    +
    +    fn next_stamp(&mut self) -> u8 {
    +        let v = self.stamp;
    +        self.stamp = if self.stamp == 250 { 1 } else { self.stamp + 1 };
    +        v
    +    }
    +
    +    fn run_step(&mut self, e: &SimEnv, seed: u64, round: u64, step: u64) {
    +        let pick = (seed
    +            .wrapping_mul(31)
    +            .wrapping_add(round * 7)
    +            .wrapping_add(step))
    +            % 5;
    +        if pick < 3 {
    +            let first = usize::try_from((seed + round + step) % N as u64).unwrap_or(0);
    +            let rem = (N - first) as u64;
    +            let cnt = 1 + usize::try_from(((seed >> 2) + step) % rem).unwrap_or(0);
    +            let v = self.next_stamp();
    +            let before_inj = e.sim_disk().injected().len();
    +            let e2 = e.clone();
    +            let n = e
    +                .block_on(async move {
    +                    let d = e2.disk();
    +                    let f = d.open("f").await.unwrap();
    +                    let buf = AlignedBuf::from_slice(&vec![v; cnt * ALIGN]);
    +                    let n = d.write_at(f, (first * ALIGN) as u64, buf).await.0.unwrap();
    +                    d.close(f).await.unwrap();
    +                    n
    +                })
    +                .unwrap();
    +            let written = n / ALIGN;
    +            let inj = e.sim_disk().injected();
    +            let new_faults = &inj[before_inj..];
    +            let dropped = new_faults.iter().any(|x| x.kind == FaultKind::DroppedWrite);
    +            let lost = new_faults.iter().any(|x| x.kind == FaultKind::LostWrite);
    +            self.current_len = self.current_len.max(first + written);
    +            self.max_written_len = self.max_written_len.max(self.current_len);
    +            if !dropped {
    +                for i in 0..written {
    +                    self.current[first + i] = v;
    +                    if !lost {
    +                        self.pending[first + i].push(v);
    +                    }
    +                }
    +            }
    +        } else {
    +            let e2 = e.clone();
    +            let res = e
    +                .block_on(async move {
    +                    let d = e2.disk();
    +                    let f = d.open("f").await.unwrap();
    +                    let r = d.fsync(f).await;
    +                    d.close(f).await.unwrap();
    +                    r
    +                })
    +                .unwrap();
    +            match res {
    +                Ok(()) => {
    +                    for s in 0..N {
    +                        if let Some(&last) = self.pending[s].last() {
    +                            self.durable[s] = std::collections::BTreeSet::from([last]);
    +                        }
    +                        self.pending[s].clear();
    +                    }
    +                    self.min_durable_len = self.current_len;
    +                    self.max_written_len = self.current_len;
    +                }
    +                Err(SysError::Io) => {
    +                    for s in 0..N {
    +                        if let Some(&last) = self.pending[s].last() {
    +                            self.durable[s].insert(last);
    +                        }
    +                        self.pending[s].clear();
    +                    }
    +                }
    +                Err(other) => panic!("unexpected fsync error: {other:?}"),
    +            }
    +        }
    +        let (disk_len, sectors_now) = read_all_sectors(e, "f");
    +        assert_eq!(disk_len, (self.current_len * ALIGN) as u64);
    +        for (s, bytes) in sectors_now.iter().enumerate() {
    +            assert_eq!(bytes, &vec![self.current[s]; ALIGN], "seed {seed} sector {s}");
    +        }
    +    }
    +
    +    fn verify_post_crash(&mut self, e: &SimEnv, seed: u64, kill_landed: [Option<u8>; N]) -> bool {
    +        let (crash_len, post_crash) = read_all_sectors(e, "f");
    +        assert_eq!(crash_len % ALIGN as u64, 0);
    +        let actual_sectors = usize::try_from(crash_len / ALIGN as u64).unwrap_or(0);
    +        assert!(
    +            (self.min_durable_len..=self.max_written_len).contains(&actual_sectors),
    +            "seed {seed}: post-crash sectors {actual_sectors} outside [{}, {}]",
    +            self.min_durable_len,
    +            self.max_written_len
    +        );
    +        let mut lost_kill = false;
    +        for (s, landed_kill) in kill_landed.into_iter().enumerate() {
    +            let mut candidates = self.durable[s].clone();
    +            candidates.extend(self.pending[s].iter().copied());
    +            self.pending[s].clear();
    +            if s < actual_sectors {
    +                let mut unit_versions = std::collections::BTreeSet::new();
    +                for unit in post_crash[s].chunks(512) {
    +                    assert!(unit.iter().all(|&b| b == unit[0]));
    +                    assert!(
    +                        candidates.contains(&unit[0]),
    +                        "seed {seed} sector {s}: unit version {} not in {candidates:?}",
    +                        unit[0]
    +                    );
    +                    unit_versions.insert(unit[0]);
    +                }
    +                assert!(unit_versions.len() <= 2, "{unit_versions:?}");
    +                if let Some(kv) = landed_kill
    +                    && !unit_versions.contains(&kv)
    +                {
    +                    lost_kill = true;
    +                }
    +                if unit_versions.len() == 1 {
    +                    let only = *unit_versions.iter().next().unwrap();
    +                    self.durable[s] = std::collections::BTreeSet::from([only]);
    +                    self.current[s] = only;
    +                } else {
    +                    let heal = self.next_stamp();
    +                    let e2 = e.clone();
    +                    e.block_on(async move {
    +                        let d = e2.disk();
    +                        let f = d.open("f").await.unwrap();
    +                        d.write_at(f, (s * ALIGN) as u64, sector(heal))
    +                            .await
    +                            .0
    +                            .unwrap();
    +                        d.fsync(f).await.unwrap();
    +                        d.close(f).await.unwrap();
    +                    })
    +                    .unwrap();
    +                    self.durable[s] = std::collections::BTreeSet::from([heal]);
    +                    self.current[s] = heal;
    +                }
    +            } else {
    +                lost_kill |= landed_kill.is_some();
    +                self.durable[s] = std::collections::BTreeSet::from([0]);
    +                self.current[s] = 0;
    +            }
    +        }
    +        self.current_len = actual_sectors;
    +        self.min_durable_len = actual_sectors;
    +        self.max_written_len = actual_sectors;
    +        lost_kill
    +    }
    +}
    +
    +/// Differential check: drives `SimDisk` alongside an independent external
    +/// sector-level D5 reference model across random writes, short I/O, lost and
    +/// dropped writes, fsync errors, process kills and torn crashes.
    +#[test]
    +fn s4_sector_reference_model_matches_sim_disk_under_random_ops_kills_and_crashes() {
    +    const SECTORS: usize = 5;
    +    let mut kill_sector_lost_on_later_crash = false;
    +    for seed in 0..60 {
    +        let e = env(seed);
    +        let e2 = e.clone();
    +        e.block_on(async move {
    +            let d = e2.disk();
    +            let f = d.create("f").await.unwrap();
    +            d.close(f).await.unwrap();
    +            d.sync_dir("").await.unwrap();
    +        })
    +        .unwrap();
    +        let mut m = RefModel::<SECTORS>::new();
    +        for round in 0..4u64 {
    +            e.sim_disk().set_faults(DiskFaults {
    +                short_io_ppm: 250_000,
    +                lost_write_ppm: 150_000,
    +                dropped_write_ppm: 150_000,
    +                fsync_error_ppm: if round == 0 { 0 } else { 150_000 },
    +                torn_ppm: 400_000,
    +                ..DiskFaults::default()
    +            });
    +            for step in 0..6u64 {
    +                m.run_step(&e, seed, round, step);
    +            }
    +            if round == 0 {
    +                e.sim_disk().set_faults(DiskFaults::default());
    +                let base = m.next_stamp();
    +                let e2 = e.clone();
    +                e.block_on(async move {
    +                    let d = e2.disk();
    +                    let f = d.open("f").await.unwrap();
    +                    let buf = AlignedBuf::from_slice(&[base; 2 * ALIGN]);
    +                    d.write_at(f, 0, buf).await.0.unwrap();
    +                    d.fsync(f).await.unwrap();
    +                    d.close(f).await.unwrap();
    +                })
    +                .unwrap();
    +                for s in 0..SECTORS {
    +                    if let Some(&last) = m.pending[s].last() {
    +                        m.durable[s] = std::collections::BTreeSet::from([last]);
    +                    }
    +                    m.pending[s].clear();
    +                }
    +                for s in 0..2 {
    +                    m.current[s] = base;
    +                    m.durable[s] = std::collections::BTreeSet::from([base]);
    +                }
    +                m.current_len = m.current_len.max(2);
    +                m.min_durable_len = m.current_len;
    +                m.max_written_len = m.current_len;
    +            }
    +            let mut kill_landed = [None; SECTORS];
    +            if (seed + round).is_multiple_of(2) {
    +                let v = m.next_stamp();
    +                let first = if round == 0 {
    +                    0
    +                } else {
    +                    usize::try_from(round % (SECTORS - 1) as u64).unwrap_or(0)
    +                };
    +                e.sim_disk().set_faults(DiskFaults {
    +                    slow_io_ppm: 1_000_000,
    +                    ..DiskFaults::default()
    +                });
    +                cut_off(&e, SimEnv::kill, move |e| async move {
    +                    let f = e.disk().open("f").await.unwrap();
    +                    let buf = AlignedBuf::from_slice(&[v; 2 * ALIGN]);
    +                    let _ = e.disk().write_at(f, (first * ALIGN) as u64, buf).await;
    +                });
    +                let (disk_len, after_kill) = read_all_sectors(&e, "f");
    +                for i in 0..2 {
    +                    let s = first + i;
    +                    if s < after_kill.len() && after_kill[s] == vec![v; ALIGN] {
    +                        m.current[s] = v;
    +                        m.pending[s].push(v);
    +                        if round == 0 {
    +                            kill_landed[s] = Some(v);
    +                        }
    +                        m.current_len = m.current_len.max(s + 1);
    +                        m.max_written_len = m.max_written_len.max(m.current_len);
    +                    } else if s < after_kill.len() {
    +                        assert_eq!(after_kill[s], vec![m.current[s]; ALIGN]);
    +                    }
    +                }
    +                assert_eq!(disk_len, (m.current_len * ALIGN) as u64);
    +            }
    +            e.sim_disk().set_faults(DiskFaults {
    +                torn_ppm: 400_000,
    +                ..DiskFaults::default()
    +            });
    +            e.crash();
    +            e.sim_disk().set_faults(DiskFaults::default());
    +            kill_sector_lost_on_later_crash |= m.verify_post_crash(&e, seed, kill_landed);
    +        }
    +    }
    +    assert!(
    +        kill_sector_lost_on_later_crash,
    +        "sectors landed during kill() were never lost by a subsequent crash()"
    +    );
    +}
    diff --git a/testing/sim/src/durability.rs b/testing/sim/src/durability.rs
    index 6c28821..4dd0856 100644
    --- a/testing/sim/src/durability.rs
    +++ b/testing/sim/src/durability.rs
    @@ -344,4 +344,105 @@ mod tests {
             commit_sync(&mut m);
             assert!(m.synced.is_empty());
         }
    +
    +    #[test]
    +    fn s4_tainted_checker_rejects_d5_forbidden_length_and_zeroed_synced_sector() {
    +        let p = Params {
    +            files: 1,
    +            sectors: 4,
    +            ..Params::new(7)
    +        };
    +        let (v1, v2) = (0x1111_0001_u64, 0x2222_0001_u64);
    +        let tainted_model = || {
    +            let mut m = Model {
    +                created: true,
    +                name_synced: true,
    +                tainted: true,
    +                synced_len: SECTOR_U64,
    +                cur_len: 2 * SECTOR_U64,
    +                max_end: 2 * SECTOR_U64,
    +                ..Model::default()
    +            };
    +            m.synced.insert(0, v1);
    +            m.written.entry(1).or_default().insert(v2);
    +            m
    +        };
    +
    +        // Case 1: length 10 * 4096 lies outside D5's allowed [4096, 8192].
    +        let env = SimEnv::new(7, SimConfig::default());
    +        let e = env.clone();
    +        env.block_on(async move {
    +            let d = e.disk();
    +            d.create_dir("db").await.unwrap();
    +            let f = d.create("db/f0").await.unwrap();
    +            d.write_at(f, 0, stamp(v1)).await.0.unwrap();
    +            d.write_at(f, SECTOR_U64, stamp(v2)).await.0.unwrap();
    +            d.set_len(f, 10 * SECTOR_U64).await.unwrap();
    +            d.fsync(f).await.unwrap();
    +            d.sync_dir("db").await.unwrap();
    +            d.sync_dir("").await.unwrap();
    +        })
    +        .unwrap();
    +        let (e, p2, m) = (env.clone(), p.clone(), tainted_model());
    +        let bad_len = env
    +            .block_on(async move { check(&e, &[m], &p2, true).await })
    +            .unwrap();
    +
    +        // Case 2: previously fsynced sector 0 reverted to 0 (forbidden by D5).
    +        let env = SimEnv::new(8, SimConfig::default());
    +        let e = env.clone();
    +        env.block_on(async move {
    +            let d = e.disk();
    +            d.create_dir("db").await.unwrap();
    +            let f = d.create("db/f0").await.unwrap();
    +            d.write_at(f, 0, AlignedBuf::zeroed(SECTOR))
    +                .await
    +                .0
    +                .unwrap();
    +            d.write_at(f, SECTOR_U64, stamp(v2)).await.0.unwrap();
    +            d.fsync(f).await.unwrap();
    +            d.sync_dir("db").await.unwrap();
    +            d.sync_dir("").await.unwrap();
    +        })
    +        .unwrap();
    +        let (e, p2, m) = (env.clone(), p.clone(), tainted_model());
    +        let zeroed_durable = env
    +            .block_on(async move { check(&e, &[m], &p2, true).await })
    +            .unwrap();
    +
    +        // Case 3: post-taint rewrite `v2` + successful fsync must forbid stale `v1`.
    +        let mut m_rewritten = Model {
    +            created: true,
    +            name_synced: true,
    +            tainted: true,
    +            synced_len: SECTOR_U64,
    +            cur_len: SECTOR_U64,
    +            max_end: SECTOR_U64,
    +            ..Model::default()
    +        };
    +        m_rewritten.written.entry(0).or_default().extend([v1, v2]);
    +        commit_sync(&mut m_rewritten);
    +        let env = SimEnv::new(9, SimConfig::default());
    +        let e = env.clone();
    +        env.block_on(async move {
    +            let d = e.disk();
    +            d.create_dir("db").await.unwrap();
    +            let f = d.create("db/f0").await.unwrap();
    +            d.write_at(f, 0, stamp(v1)).await.0.unwrap();
    +            d.fsync(f).await.unwrap();
    +            d.sync_dir("db").await.unwrap();
    +            d.sync_dir("").await.unwrap();
    +        })
    +        .unwrap();
    +        let e = env.clone();
    +        let stale_after_rewrite = env
    +            .block_on(async move { check(&e, &[m_rewritten], &p, true).await })
    +            .unwrap();
    +
    +        assert!(
    +            bad_len.is_err() && zeroed_durable.is_err() && stale_after_rewrite.is_err(),
    +            "tainted checker accepted D5-forbidden states: len_40960={bad_len:?}, \
    +             zeroed_durable_s0={zeroed_durable:?}, stale_after_rewrite={stale_after_rewrite:?}"
    +        );
    +    }
     }
  ──────
  5. Limits

  • Cross-architecture x86-64 trace equality: I verified GOLDEN_SEED_1, GOLDEN_DIGEST_1000, 1,000,000 crash-durability seeds, and 100,000 determinism seeds (1,000 cross-process) on macOS arm64 and in Docker Linux arm64 (aarch64), but could not run on a native x86_64
  host to empirically compare cross-ISA digests (code inspection of crates/sys/src/rng.rs and crates/base/src/hash.rs shows fixed-width little-endian arithmetic with no usize-dependent hash inputs in SimDisk).
  • Kernel cross-validation: Nightly LazyFS / dm-log-writes cross-validation mentioned in D5 is outside this repository test run; real-device comparisons rely on Linux VFS/ext4/XFS/NVMe semantics.
  • Out-of-scope scenarios: Higher-level scenario checkers (wal, manifest, pages, tree, table/storage) were read only to inspect how expect, InjectedFault, kill, and misdirect_write are consumed, not audited in full.
  • Rule 1 confirmation: Confirmed. Before and while writing these findings, I read only the brief, the documents it names (docs/review/s4-review-prompt.md, docs/design/04-phase-0-decisions.md, docs/design/05-phase-1-decisions.md), and the source code in scope; I
  did not read docs/review/reports/, docs/review/audits/, commit messages, or commit diffs (git log, git show), and all non-test edits were reverted without committing.
````

## Disposition

Every failing test of the reviewer was run again on `192deb5` by the author and failed as reported
(8 of 10; tests 9 and 10 pass and guard against mutations). The fixes are on `phase1-close`.

| Finding | Outcome | Commit |
| --- | --- | --- |
| F1 checker after an fsync error | Fixed: a failed fsync widens only the sectors written since, the length keeps its lower bound, a later successful fsync narrows a rewritten sector. 200,000 seeds clean. | `5d35e0b` |
| F2 strays | Fixed: a stray covers only itself, found by identity in the target's pending versions; strays stay until an fsync completes, so a killed one loses nothing. | `2d42513` |
| F3 rot of removed files | Fixed: only named files rot. | `2d42513` |
| F4.1 overlap within the file | Kept and documented: a write off by a sector is a real misdirection, and the checkers treat both ranges as hit (`wal.rs`). The test asserts the new rule instead. | `2d42513` |
| F4.2, F4.3 dropped and empty writes | Fixed: an armed misdirection counts every completed write; empty writes get no fault; a misdirected write is not also lost. | `2d42513` |
| F5 full device | Fixed: overwriting or shrinking passes; the sum saturates. Space stays the sum of lengths, as documented. | `2d42513` |
| F6 trace | Fixed: a refusal is fault 12 in the trace; the determinism workload has a full disk, a misdirection and a kill. Golden values updated. | `2d42513` |
| F7 tears on fsync failure | Fixed: a failed fsync loses, persists or tears each sector. | `2d42513` |
| Q9 oracle | Fixed: the file a write went into counts, and `MANIFEST.new` counts as copy a. Faults kept across rounds: accepted, it only makes the oracle more lenient, never a false alarm. | `ecabd9f` |
| Q10 shrinking | Fixed: panics keep their message and rounds. `History` is documented as the generic form for Phase 2. Shrinking of fault switches stays unused. | `ecabd9f`, `fc7a3b7` |
| Q12 command line | Fixed: `--record` creates the file. `trace` outside `catch_unwind`: accepted, a panic there fails the run with exit code 101. | `ecabd9f` |
| Q8 Phase 0 faults that draw at 0 ppm | Accepted: changing them changes every recorded trace for no gain in coverage. | |

The reviewer's tests are kept in `crates/sys/src/sim/tests.rs` under plain names.
