# S4 review, lens B: log files, opening and the writer, commit 7c7cb51

- **Reviewer:** Gemini 4 Carbon, high effort, run by the maintainer
- **Author model:** Claude Opus 5.5

The report follows as pasted from the terminal, which wrapped its lines.

````text
Independent S4 Review — WAL Files, Opening and Writer (Lens B)
  1. Verdict
  reject — Five blocking defects were confirmed (four in columnite-wal across Q6, Q7, Q8, Q9 and Q11, and one cluster of oracle blind spots in columnite-sim under Q12), each reproduced by an adversarial test that fails on the unchanged code.
  ──────
  2. Findings
  F1. Wal::remove_below deletes the active segment and enters a non-yielding infinite loop at a segment boundary
  • Location: crates/wal/src/writer.rs:80-82, crates/wal/src/writer.rs:99-101, crates/wal/src/writer.rs:325-328, crates/wal/src/writer.rs:464-503, crates/wal/src/files.rs:257-259.
  • Severity: Blocking (violates Q7 and both halves of Q9; interface hazard for Step 6).
  • Scenario: Opening::start writes an open record into the last 4 KiB block of segment N (ready == N), advancing buffer.durable() to segment_start(N + 1) without creating segment N + 1 (crates/wal/src/open.rs:361-365)—or Wal::flush completes a batch ending at
  segment_start(N + 1) while the disk is full or before manage_segments creates segment N + 1. A caller then invokes wal.remove_below(lsn) with lsn >= segment_start(N + 1) (relying on remove_below's clamp lsn.min(state.buffer.durable()), explicitly tested as "never
  the segment in use" at crates/wal/src/writer.rs:1044-1046). remove_to becomes N + 1 > ready. manage_segments unlinks all existing segments ..=N, leaving wal/ empty (so a crash leaves an unopenable MissingSegment database). Once state.segments is empty,
  State::oldest() returns 0, keeping wants_removal() (0 < N + 1) permanently true. poll_segment_work repeatedly emits Work::Remove(vec![]), and remove_segments(disk, &[]) returns Ok(()) synchronously without yielding, spinning the single-threaded worker at 100% CPU
  forever so remove_below and Wal::close never return.
  • Evidence: Test writer::tests::s4_remove_below_at_segment_end_keeps_last_existing_segment (fails on unchanged code).
  • Suggested fix: Clamp remove_to to existing segments (let number = state.geometry.locate(lsn).0.min(state.ready()); at crates/wal/src/writer.rs:327) and make State::oldest() return u64::MAX when self.segments is empty (crates/wal/src/writer.rs:80-82).
  F2. Opening::replay does not yield the exact groups of the first read or reject extra chained tail groups
  • Location: crates/wal/src/open.rs:247-251, crates/wal/src/open.rs:326, crates/wal/src/open.rs:365, crates/wal/src/open.rs:469-472, crates/wal/src/open.rs:487-493.
  • Severity: Blocking (violates Q6; Step 6 redo hazard).
  • Scenario:
      1. In Opening::start, analysis visits complete groups in [R, E) before Step 7 appends the new open record (rm = 0, kind = 1, group_end = true) at E (crates/wal/src/open.rs:326 vs crates/wal/src/open.rs:365). Opening::replay anchors at self.durable() and sets
      Groups.end = scanner.progress().end, emitting that newly written open group on every opening (masked in unit and sim tests because both filter records at crates/wal/src/open.rs:582 and testing/sim/src/wal.rs:275).
      2. Worse, LogScanner::read_chain continues reading past anchor.end (crates/wal/src/scan.rs:259-264), and Replay::next discards the LogEnd from LogScanner::finish via .map(|_| None) (crates/wal/src/open.rs:470-471). If a valid complete user group (rm != 0)
      chains onto crc at opening.durable() in the final segment (via post-open write/fault or a 2⁻³² prev_crc collision on leftover tail bytes), replay silently yields the extra user group and succeeds with Ok(None).
  • Evidence: Test open::tests::s4_second_read_matches_first_read_groups_and_rejects_extra_tail (fails on unchanged code).
  • Suggested fix: In Replay::next, check if scanner.progress().end > opening.durable() (and on LogScanner::finish, verify end.end == opening.durable()), returning Err(WalError::Corrupt(...)) otherwise; cap Groups.end at scanner.progress().end.min(opening.end()) so
  replay yields the exact groups [R, E) seen by analysis, and require callers to drain Replay (or provide an explicit finish()).
  F3. File handles leak on Disk::close failure during multi-segment removal and on dropped Opening/Wal

  • Location: crates/wal/src/writer.rs:465-468, crates/wal/src/writer.rs:567-576, crates/wal/src/open.rs:166-176, testing/sim/src/wal.rs:565-575.
  • Severity: Blocking (violates Q8; proven Step 4–6 misuse hazard).
  • Scenario:
      1. poll_segment_work extracts all Option<FileId>s in ..state.remove_to via file.take() into Work::Remove(old), leaving None in state.segments. Inside remove (crates/wal/src/writer.rs:568-573), if disk.close(f1) fails on the first segment, ? aborts immediately
      without closing f2, f3, .... Subsequent wal.close().await runs close_all(&mut segments), which sees only None for those segments—permanently leaking f2, f3, ....
      2. Neither Opening<E> nor Wal<E> has #[must_use] or a Drop assertion verifying closure. Dropping Opening without .close().await silently leaks every open FileId—a mistake already present in the author's own simulator at testing/sim/src/wal.rs:565 and
      testing/sim/src/wal.rs:571-575.
  • Evidence: Test writer::tests::s4_failed_close_on_removal_still_closes_remaining_handles (fails on unchanged code: FileId(2) remains open after Wal::close).
  • Suggested fix: In remove, attempt disk.close(file).await on every entry in old before returning the first close error. Add #[must_use] (and a non-panicking-unwind debug_assert! in Drop when open handles remain outside crash teardown) to Opening and Wal, and call
  opening.close().await on all error arms in testing/sim/src/wal.rs:564-576.
  F4. Simulation checker misses look-ahead proofs, accepts false Corrupt rejections, and over-explains sector damage
  • Location: testing/sim/src/wal.rs:274-277, testing/sim/src/wal.rs:412-463, testing/sim/src/wal.rs:486-496, testing/sim/src/wal.rs:531-546.
  • Severity: Blocking (violates Q12 across Q4, Q5 and Q6).
  • Scenario:
      1. World::judge (testing/sim/src/wal.rs:422-441, testing/sim/src/wal.rs:461-462) walks only the latest prev_crc-linked chain in BugDisk::written. If an interrupted opening overwrote an unsynced block in BugDisk::written and crashed while an earlier durable
      record R_old remains intact on disk behind that block with durable_claim > verdict.end, judge breaks out of its loop at the broken prev_crc link and sets verdict.proof = false. If LogScanner::look_ahead had a bug and failed to detect R_old (violating Q5),
      World::open and World::check would silently accept the loss of acknowledged groups.
      2. World::open (testing/sim/src/wal.rs:541) accepts Err(WalError::Corrupt(_)) whenever verdict.damaged() is true—even when !verdict.header && !verdict.proof (last-batch damage indistinguishable from a torn tail, which docs/format/wal.md:216 and Q5 require to
      open cleanly) and without checking sqlstate() == SqlState::DATA_CORRUPTED (XX001 vs 0A000).
      3. World::open (testing/sim/src/wal.rs:535-538) lowers m.durable after Stopped/DiskFull without checking !verdict.header (a corrupt log that Q4 forbids Opening::start from modifying).
      4. World::explain (testing/sim/src/wal.rs:489) checks from as u64 <= first + sectors instead of < for half-open intervals [from, to) and [first, first + sectors), allowing a fault on sector s to "explain" writer-caused damage in sector s + 1. World::judge also
      omits file.len() != segment_size checks (testing/sim/src/wal.rs:413-415) and explains only the first damaged record (testing/sim/src/wal.rs:445-451).
      5. Reader::record (testing/sim/src/wal.rs:275-277) drops all open records, hiding F2 (Q6).
  • Evidence: Test wal::tests::s4_checker_detects_stale_lookahead_proof_and_adjacent_sector_damage (fails on unchanged code: adjacent_explained=true, verdict.proof=false while Opening::start itself returns LogError::Lost).
  • Suggested fix: Scan on_disk at every 8-byte offset past verdict.end for valid records claiming > verdict.end when computing verdict.proof; accept WalError::Corrupt at line 541 only when (verdict.header || verdict.proof) && e.sqlstate() ==
  SqlState::DATA_CORRUPTED; guard line 535 with !verdict.header; change <= to < at line 489 and explain every damaged sector/length mismatch.
  F5. Incomplete, double-counted, and unreturned MemoryBudget reservations
  • Location: crates/wal/src/open.rs:326-339, crates/wal/src/open.rs:447, crates/wal/src/open.rs:476-486, crates/wal/src/scan.rs:84, crates/wal/src/scan.rs:178-180, crates/wal/src/files.rs:138, crates/wal/src/writer.rs:399-406.
  • Severity: Blocking (violates Q11 and rule M6).
  • Scenario:
      1. 3-segment double-count: In Replay::next (crates/wal/src/open.rs:478-485), when a group spans segments 1, 2, and 3 without ending in segment 2, carried is empty on segment 2 while scanner.held() holds S1 + S2, so self.fixed + before + scanner.held() charges
      2 * S1 + S2 and spuriously fails with OutOfMemory.
      2. Uncounted request/log-dependent allocations & post-allocation checks: LogScanner::held() returns only self.bytes.len(), omitting scanner.group: Vec<(Lsn, Range<usize>)> (24 B per record—up to 100% of record bytes for 24 B records) and Replay::carried:
      Vec<(Lsn, Vec<u8>)> (32 B per record—up to 133% of record bytes). Both open and Replay::next allocate record copies before calling memory.try_resize, and when a large group finishes they shrink memory immediately while kept.bytes, scanner.bytes, scanner.group,
      and Replay::carried retain multi-megabyte Vec capacities (clear/drain/truncate do not free heap memory).
      3. Unreserved 1 MiB buffer & unreturned memory after Wal::close: create_segment (crates/wal/src/files.rs:138) allocates up to PIECE (1 MiB > 64 KiB, rule M6) without reserving from budget during Wal::manage_segments and open::create. Finally, Wal::close
      (crates/wal/src/writer.rs:399-406) neither releases state.buffer (bytes/spare) capacities nor shrinks state.memory to 0, pinning up to PIECE + 3 * L while any Wal<E> clone lives.
  • Evidence: Test open::tests::s4_replay_does_not_double_count_three_segment_group_memory (fails on unchanged code) and code trace above.
  • Suggested fix: Track actual carried byte + element-capacity usage instead of before; include group and carried element capacities in held() / reservations and call shrink_to_fit() before shrinking MemoryReservation; reserve PIECE.min(segment_size) for
  manage_segments (or pass a pre-reserved AlignedBuf); and free state.buffer buffers and state.memory.shrink(state.memory.size()) inside Wal::close.
  F6. Specification status drift and Step 5/6 synchronization hazards

  • Location: docs/format/wal.md:3-4, crates/wal/src/writer.rs:201-202, crates/wal/src/writer.rs:268-270.
  • Severity: Non-blocking (documentation / Step 5–6 interface hardening).
  • Scenario: docs/format/wal.md:3-4 still claims "the writer's I/O is not yet" implemented. In Wal, insert_position() returns a bare Lsn with no checkpoint-epoch check on WalGroup::finish(), so if Step 5 ever decides full-page-imaging before insert_position() is
  sampled and calls finish() afterwards (e.g., if an yield creeps in or in Phase 3 multi-worker), torn-page protection silently breaks. Likewise, re-entrant wal.credit() / wal.checkpoint() while holding a WalCredit deadlocks the single worker with no debug assertion.
  • Suggested fix: Update docs/format/wal.md:3-4; consider stamping WalCredit/WalGroup with a checkpoint epoch or documenting the synchronous invariant on insert_position and begin.
  ──────
  3. Answers

  • Q1: yes — A durable LSN is published only by Opening::start (crates/wal/src/open.rs:304, crates/wal/src/open.rs:351-367) or Wal::flush (crates/wal/src/writer.rs:445-451) after create_segment/clean synced wal/ (crates/wal/src/files.rs:158-163,
  crates/wal/src/files.rs:185), write_all retried short writes on 4 KiB block boundaries (crates/wal/src/files.rs:46-79), and write_batch/rewrite fsynced every touched segment (crates/wal/src/open.rs:78-96, crates/wal/src/open.rs:394-399).
  • Q2: no — Any write_at, fsync, or sync_dir error aborts via ? (crates/wal/src/open.rs:87, crates/wal/src/open.rs:94; crates/wal/src/files.rs:162), records state.error without calling buffer.complete (crates/wal/src/writer.rs:446-455), blocks further piece I/O in
  Wal::file (crates/wal/src/writer.rs:412-414), and exits poll_batch (crates/wal/src/writer.rs:426-428).
  • Q3: yes — Opening::start unconditionally calls sync_dir("wal") in clean (crates/wal/src/files.rs:185), rewrites verified blocks from block_start(max(end.durable, anchor.end)) to end.end and fsyncs every opened segment (crates/wal/src/open.rs:328-351,
  crates/wal/src/open.rs:372-401), then writes and separately fsyncs the open-record batch before returning (crates/wal/src/open.rs:365, crates/wal/src/open.rs:403-425).
  • Q4: no — Prior to scanner.finish() (crates/wal/src/open.rs:347), Opening::start removes only <number>.tmp files (crates/wal/src/files.rs:177-183); afterwards it removes only segments < locate(keep).0.min(first) (crates/wal/src/open.rs:355-358) and overwrites
  only unacknowledged bytes >= end.end (crates/wal/src/open.rs:411-423).
  • Q5: yes — Header verification order and format-0 vs newer-format handling match the spec (crates/wal/src/files.rs:217-246; crates/wal/src/segment.rs:214-276), chain/rule checks and 8-byte look-ahead across all remaining segments catch every specified corruption
  (crates/wal/src/scan.rs:101-118, crates/wal/src/scan.rs:237-365), and unacknowledged torn tails truncate cleanly (crates/wal/src/scan.rs:246-256).
  • Q6: no — Opening::replay anchors at self.durable() (crates/wal/src/open.rs:247-251), sets Groups.end = scanner.progress().end (crates/wal/src/open.rs:492), and discards LogScanner::finish's LogEnd (crates/wal/src/open.rs:470-471), always emitting an extra
  trailing open group absent from analysis and silently yielding any valid chained groups past opening.durable() in the last segment.
  • Q7: yes — Although crash/kill during create_segment or valid-K remove_segments leaves no gap or permanent orphan (crates/wal/src/files.rs:98-118, crates/wal/src/files.rs:251-261), calling Wal::remove_below when durable() == segment_start(ready + 1) before
  segment ready + 1 exists sets remove_to = ready + 1 (crates/wal/src/writer.rs:326-328) and removes segment ready, leaving wal/ empty so a crash cannot reopen.
  • Q8: no — Cancellable Wal futures clean up on drop and all disk I/Os run in background tasks (crates/wal/src/writer.rs:440-506, crates/wal/src/writer.rs:608-652), but poll_segment_work takes all FileIds out of state.segments (crates/wal/src/writer.rs:465-468) and
  remove returns early on the first disk.close error (crates/wal/src/writer.rs:568-573), leaking remaining FileIds even after Wal::close.
  • Q9: no — First question: no (remove_below waiters never wake once state.segments becomes empty because oldest() returns 0 < remove_to at crates/wal/src/writer.rs:80-82, crates/wal/src/writer.rs:99-101); second question: yes (Wal::close never returns with I/O in
  flight at crates/wal/src/writer.rs:396-404, but waits forever when manage_segments enters the synchronous Work::Remove(vec![]) spin at crates/wal/src/writer.rs:464-503).
  • Q10: yes — First question: yes, RESERVE (144 KiB) covers two checkpoints plus 25+ openings and remove closes files before unlinking so appends resume (crates/wal/src/credit.rs:23, crates/wal/src/writer.rs:494-500, crates/wal/src/writer.rs:567-576); second
  question: no, creation_failed prevents repeated attempts until a new space-short request or removal (crates/wal/src/credit.rs:197-235, crates/wal/src/credit.rs:323-338).
  • Q11: no — LogScanner::held and Replay::next omit scanner.group and Replay::carried metadata (crates/wal/src/scan.rs:84, crates/wal/src/open.rs:447), double-count before + scanner.held() across ≥ 3-segment groups (crates/wal/src/open.rs:485), shrink reservations
  without freeing Vec capacities (crates/wal/src/open.rs:146-149, crates/wal/src/scan.rs:311), allocate an unreserved 1 MiB buffer in create_segment (crates/wal/src/files.rs:138), and keep state.memory after Wal::close (crates/wal/src/writer.rs:399-406).
  • Q12: yes — World::judge misses intact look-ahead proofs outside BugDisk::written's latest chain (testing/sim/src/wal.rs:422-441, testing/sim/src/wal.rs:461-462), World::open accepts false Corrupt errors when !verdict.proof && !verdict.header
  (testing/sim/src/wal.rs:541) and lowers m.durable when verdict.header is true (testing/sim/src/wal.rs:535-538), World::explain uses <= instead of < (testing/sim/src/wal.rs:489), and Reader::record skips open records (testing/sim/src/wal.rs:275-277).
  • Q13: yes — Every panic enforces an internal caller or format invariant under rule C4 (crates/wal/src/credit.rs:35, crates/wal/src/credit.rs:157, crates/wal/src/credit.rs:269, crates/wal/src/credit.rs:294; crates/wal/src/buffer.rs:115,
  crates/wal/src/buffer.rs:178, crates/wal/src/buffer.rs:245, crates/wal/src/buffer.rs:302; crates/wal/src/record.rs:172, crates/wal/src/record.rs:205; crates/wal/src/writer.rs:250, crates/wal/src/writer.rs:294, crates/wal/src/writer.rs:313,
  crates/wal/src/writer.rs:418, crates/wal/src/writer.rs:598, crates/wal/src/writer.rs:723), and every SQLSTATE mapping is right (crates/wal/src/error.rs:92-105; crates/wal/src/scan.rs:445-452).
  ──────
  4. Tests

  Baseline runs on unchanged code before adding tests:
  • cargo test -p columnite-wal -p columnite-sim → 30 passed; 0 failed (columnite-sim), 121 passed; 0 failed; 1 ignored (columnite-wal), exit code 0.
  • cargo run -q -p columnite-sim --profile sim -- wal --from 0 --seeds 100000 → wal: 100000 seeds from 0, 0 failed, exit code 0.
  Adversarial tests added:
  1. writer::tests::s4_remove_below_at_segment_end_keeps_last_existing_segment (crates/wal/src/writer.rs)
      • Tries: Fills segment 1 to 124 KiB, caps disk capacity at 1 segment, reopens so the open record advances durable() to segment_start(2) with only segment 1 present, and calls wal.remove_below(Lsn::new(u64::MAX)) (aborting sync_dir once wal/ is emptied to
      prevent the subsequent synchronous spin from hanging the runner).
      • Mutation: None needed — fails on unchanged code (exit code 101):
        assertion `left == right` failed: remove_below deleted the only existing WAL segment
          left: []
         right: ["0000000000000001.wal"]
    test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 125 filtered out; finished in 0.00s
  2. writer::tests::s4_failed_close_on_removal_still_closes_remaining_handles (crates/wal/src/writer.rs)
      • Tries: Writes 4 segments, fails Disk::close on segment 1 during remove_below of segments 1..=3, awaits wal.close(), and checks disk.len(handle) on all three handles.
      • Mutation: None needed — fails on unchanged code (exit code 101):
        assertion `left == right` failed: segment 2 handle FileId(2) leaked open after Wal::close
          left: Ok(131072)
         right: Err(BadHandle)
        test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 125 filtered out; finished in 0.01s
  3. open::tests::s4_second_read_matches_first_read_groups_and_rejects_extra_tail (crates/wal/src/open.rs)
      • Tries: Compares all groups from Opening::start (analysis) against Opening::replay, and writes a valid chained user group (rm = 9) at opening.durable() in segment 1 to verify replay rejects or excludes it.
      • Mutation: None needed — fails on unchanged code (exit code 101):
        replay silently yielded an extra user group past opening.durable(): [[[171, ...]], [[205, 205, 205, 205, 205, 205, 205, 205]]]
        test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 125 filtered out; finished in 0.01s
  4. open::tests::s4_replay_does_not_double_count_three_segment_group_memory (crates/wal/src/open.rs)
      • Tries: Replays a single 250 KB group spanning 3 segments under a budget of PIECE + fixed + 265_000.
      • Mutation: None needed — fails on unchanged code (exit code 101):
        replay double-counted multi-segment group memory: OutOfMemory(OutOfBudget { budget: "wal", requested: 225000, limit: 2493224, used: 2328224 })
        test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 126 filtered out; finished in 0.01s
  5. wal::tests::s4_checker_detects_stale_lookahead_proof_and_adjacent_sector_damage (testing/sim/src/wal.rs)
      • Tries: Produces a disk state where Opening::start returns LogError::Lost via look-ahead on an intact record surviving behind an interrupted opening's overwrite, then checks World::explain on an untouched adjacent sector and World::judge's verdict.proof.
      • Mutation: None needed — fails on unchanged code (exit code 101):
        checker blind spots: adjacent_explained=true (expected false), verdict=Verdict { header: false, first: Some(Lsn(135168)), end: Lsn(135168), proof: false } (expected proof=true)
        test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 30 filtered out; finished in 0.01s
  6. writer::tests::s4_drop_at_every_poll_and_recover_full_disk_after_25_openings (crates/wal/src/writer.rs)
      • Tries: Drops Wal::checkpoint at its second .await (after record placement) followed immediately by another checkpoint in the same batch, drops space_short and remove_below after polling, and recovers a full 5-segment disk after 25 crash/kill openings in a
      row.
      • Unchanged code: passes (exit code 0):
        test writer::tests::s4_drop_at_every_poll_and_recover_full_disk_after_25_openings ... ok
        test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 126 filtered out; finished in 0.05s
      • Mutation (reverted after run): Changed checkpoints.last() to checkpoints.first() at crates/wal/src/writer.rs:451 — failed (exit code 101):
        thread 'writer::tests::s4_drop_at_every_poll_and_recover_full_disk_after_25_openings' panicked at crates/wal/src/writer.rs:313:21:
        the checkpoint record at Lsn(135248) was not reported
        test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 126 filtered out; finished in 0.00s
  Full test diff

    diff --git a/crates/wal/src/open.rs b/crates/wal/src/open.rs
    index e19db12..e563e03 100644
    --- a/crates/wal/src/open.rs
    +++ b/crates/wal/src/open.rs
    @@ -965,4 +965,137 @@ mod tests {
                 assert_eq!(budget.used(), 0);
             });
         }
    +
    +    /// Adversarial test (Q6): `Opening::replay` must report the exact same
    +    /// complete groups as `Opening::start` (`analysis`), or fail if the
    +    /// segment on disk now contains extra chained groups after the opening.
    +    #[test]
    +    fn s4_second_read_matches_first_read_groups_and_rejects_extra_tail() {
    +        run(&new_env(8), |e| async move {
    +            let (mut opening, _) = start(&e, new_log(), new_log().redo).await;
    +            write(&e, &mut opening, &[vec![vec![0xAB; 16]]])
    +                .await
    +                .unwrap();
    +            opening.close().await;
    +
    +            // Collect every complete group reported by the first read (`analysis`).
    +            let mut first: Vec<Vec<(u8, u8, Vec<u8>)>> = Vec::new();
    +            let mut cur: Vec<(u8, u8, Vec<u8>)> = Vec::new();
    +            let opening = Opening::start(
    +                e.clone(),
    +                config(1 << 30),
    +                new_log(),
    +                new_log().redo,
    +                &mut |r| {
    +                    cur.push((r.header().rm, r.header().kind, r.body().to_vec()));
    +                    if r.header().group_end {
    +                        first.push(std::mem::take(&mut cur));
    +                    }
    +                },
    +            )
    +            .await
    +            .unwrap();
    +
    +            // 1. Even on an untouched disk, compare all groups of `replay` vs `analysis`.
    +            let mut second_untouched: Vec<Vec<(u8, u8, Vec<u8>)>> = Vec::new();
    +            let mut replay = opening.replay().unwrap();
    +            while let Some(groups) = replay.next().await.unwrap() {
    +                for r in groups.records() {
    +                    cur.push((r.header().rm, r.header().kind, r.body().to_vec()));
    +                    if r.header().group_end {
    +                        second_untouched.push(std::mem::take(&mut cur));
    +                    }
    +                }
    +            }
    +            drop(replay);
    +
    +            // 2. Now place a valid chained user group (`rm = 9`) on disk right at
    +            // `opening.durable()` in segment 1 (e.g. post-open disk modification or
    +            // 1-in-2^32 CRC collision on leftover tail bytes) and run `replay` again.
    +            let tail_at = opening.durable();
    +            let (seg_no, offset) = SMALL.locate(tail_at);
    +            assert_eq!(seg_no, 1);
    +            let prev_crc = opening.buffer.prev_crc().unwrap();
    +            let mut extra = Vec::new();
    +            let h = RecordHeader {
    +                group_end: true,
    +                ..HEADER
    +            };
    +            h.append_to(&[0xCD; 8], &mut extra).unwrap();
    +            crate::record::stamp(
    +                crate::record::Seed::new(&LOG),
    +                &mut extra,
    +                tail_at,
    +                prev_crc,
    +                tail_at,
    +            );
    +            let mut block = vec![0u8; BLOCK];
    +            block[..extra.len()].copy_from_slice(&extra);
    +            let file = open_file(&opening.segments, 1).unwrap();
    +            let (res, _) = write_all(
    +                e.disk(),
    +                file,
    +                offset as u64,
    +                AlignedBuf::from_slice(&block),
    +            )
    +            .await;
    +            res.unwrap();
    +
    +            let mut second_user_only = Seen::default();
    +            let mut replay = opening.replay().unwrap();
    +            let mut tail_result = Ok(());
    +            while let Some(step) = replay.next().await.transpose() {
    +                match step {
    +                    Ok(groups) => groups.records().for_each(|r| second_user_only.record(&r)),
    +                    Err(err) => {
    +                        tail_result = Err(err);
    +                        break;
    +                    }
    +                }
    +            }
    +            drop(replay);
    +            opening.close().await;
    +
    +            assert!(
    +                tail_result.is_err() || second_user_only.0.len() == 1,
    +                "replay silently yielded an extra user group past opening.durable(): {:?}",
    +                second_user_only.0
    +            );
    +            assert_eq!(
    +                second_untouched, first,
    +                "replay yielded groups that the first read (`analysis`) never reported"
    +            );
    +        });
    +    }
    +
    +    /// Adversarial test (Q11): when a group spans three segments without ending
    +    /// in the middle segment, `Replay::next` holds zero bytes in `carried` and
    +    /// `S1 + S2` bytes in `scanner.held()`, so it must not double-count `S1`
    +    /// via `before + scanner.held()` and spuriously fail with `OutOfMemory`.
    +    #[test]
    +    fn s4_replay_does_not_double_count_three_segment_group_memory() {
    +        run(&new_env(9), |e| async move {
    +            let (mut opening, _) = start(&e, new_log(), new_log().redo).await;
    +            // 10 records of 25 KB = 250 KB in one group: 4 in seg 1, 5 in seg 2, 1 in seg 3.
    +            let one_big_group = vec![vec![5u8; 25_000 - RECORD_HEADER]; 10];
    +            write(&e, &mut opening, &[one_big_group]).await.unwrap();
    +            assert!(opening.segments.keys().max().copied().unwrap() >= 3);
    +            opening.close().await;
    +
    +            let (opening, _) = start(&e, new_log(), new_log().redo).await;
    +            // `Opening` holds `PIECE`; `Replay` needs `fixed` (`segment_size + PIECE`)
    +            // plus at most one copy of the 250 KB group (`265 KB` headroom).
    +            let allow = PIECE + (SMALL.segment_size() + PIECE) + 265_000;
    +            opening.config.budget.set_limit(Limit::Bytes(allow));
    +
    +            let mut replay = opening.replay().unwrap();
    +            while let Some(_groups) = replay
    +                .next()
    +                .await
    +                .expect("replay double-counted multi-segment group memory")
    +            {}
    +            drop(replay);
    +            opening.close().await;
    +        });
    +    }
     }
    diff --git a/crates/wal/src/writer.rs b/crates/wal/src/writer.rs
    index 8c39933..c974461 100644
    --- a/crates/wal/src/writer.rs
    +++ b/crates/wal/src/writer.rs
    @@ -1173,4 +1173,365 @@ mod tests {
                 assert_eq!(e.disk().len(file).await, Err(SysError::BadHandle));
             });
         }
    +
    +    #[derive(Clone)]
    +    struct FaultEnv {
    +        sim: SimEnv,
    +        disk: FaultDisk,
    +    }
    +
    +    #[derive(Clone)]
    +    struct FaultDisk {
    +        sim: SimEnv,
    +        fail_next_close: Rc<std::cell::Cell<bool>>,
    +        fail_sync_if_empty: Rc<std::cell::Cell<bool>>,
    +    }
    +
    +    impl FaultEnv {
    +        fn new(seed: u64) -> Self {
    +            let sim = new_env(seed);
    +            Self {
    +                sim: sim.clone(),
    +                disk: FaultDisk {
    +                    sim,
    +                    fail_next_close: Rc::default(),
    +                    fail_sync_if_empty: Rc::default(),
    +                },
    +            }
    +        }
    +    }
    +
    +    impl Rng for FaultEnv {
    +        fn next_u64(&self) -> u64 {
    +            self.sim.next_u64()
    +        }
    +    }
    +
    +    impl Env for FaultEnv {
    +        type Disk = FaultDisk;
    +        type Net = <SimEnv as Env>::Net;
    +
    +        fn disk(&self) -> &FaultDisk {
    +            &self.disk
    +        }
    +        fn net(&self) -> &Self::Net {
    +            self.sim.net()
    +        }
    +        fn now(&self) -> columnite_sys::time::Instant {
    +            self.sim.now()
    +        }
    +        fn sleep(&self, d: Duration) -> impl Future<Output = ()> + 'static {
    +            self.sim.sleep(d)
    +        }
    +        fn spawn<F>(&self, fut: F) -> JoinHandle<F::Output>
    +        where
    +            F: Future + 'static,
    +            F::Output: 'static,
    +        {
    +            self.sim.spawn(fut)
    +        }
    +    }
    +
    +    impl Disk for FaultDisk {
    +        async fn create_dir(&self, path: &str) -> columnite_sys::Result<()> {
    +            self.sim.disk().create_dir(path).await
    +        }
    +        async fn create(&self, path: &str) -> columnite_sys::Result<FileId> {
    +            self.sim.disk().create(path).await
    +        }
    +        async fn open(&self, path: &str) -> columnite_sys::Result<FileId> {
    +            self.sim.disk().open(path).await
    +        }
    +        async fn close(&self, file: FileId) -> columnite_sys::Result<()> {
    +            let res = self.sim.disk().close(file).await;
    +            if self.fail_next_close.replace(false) {
    +                return Err(SysError::Io);
    +            }
    +            res
    +        }
    +        async fn read_at(
    +            &self,
    +            file: FileId,
    +            offset: u64,
    +            buf: AlignedBuf,
    +        ) -> (columnite_sys::Result<usize>, AlignedBuf) {
    +            self.sim.disk().read_at(file, offset, buf).await
    +        }
    +        async fn write_at(
    +            &self,
    +            file: FileId,
    +            offset: u64,
    +            buf: AlignedBuf,
    +        ) -> (columnite_sys::Result<usize>, AlignedBuf) {
    +            self.sim.disk().write_at(file, offset, buf).await
    +        }
    +        async fn fsync(&self, file: FileId) -> columnite_sys::Result<()> {
    +            self.sim.disk().fsync(file).await
    +        }
    +        async fn set_len(&self, file: FileId, len: u64) -> columnite_sys::Result<()> {
    +            self.sim.disk().set_len(file, len).await
    +        }
    +        async fn allocate(&self, file: FileId, offset: u64, len: u64) -> columnite_sys::Result<()> {
    +            self.sim.disk().allocate(file, offset, len).await
    +        }
    +        async fn len(&self, file: FileId) -> columnite_sys::Result<u64> {
    +            self.sim.disk().len(file).await
    +        }
    +        async fn remove(&self, path: &str) -> columnite_sys::Result<()> {
    +            self.sim.disk().remove(path).await
    +        }
    +        async fn rename(&self, from: &str, to: &str) -> columnite_sys::Result<()> {
    +            self.sim.disk().rename(from, to).await
    +        }
    +        async fn list(&self, dir: &str) -> columnite_sys::Result<Vec<String>> {
    +            self.sim.disk().list(dir).await
    +        }
    +        async fn sync_dir(&self, dir: &str) -> columnite_sys::Result<()> {
    +            if self.fail_sync_if_empty.get()
    +                && dir == DIR
    +                && self.sim.disk().list(DIR).await?.is_empty()
    +            {
    +                return Err(SysError::Io);
    +            }
    +            self.sim.disk().sync_dir(dir).await
    +        }
    +    }
    +
    +    /// Adversarial test (Q8): when `Disk::close` fails on the first segment
    +    /// in a multi-segment removal, the remaining `FileId` handles taken out
    +    /// of `state.segments` must still be closed before or during `Wal::close`.
    +    #[test]
    +    fn s4_failed_close_on_removal_still_closes_remaining_handles() {
    +        let fenv = FaultEnv::new(10);
    +        let sim = fenv.sim.clone();
    +        sim.block_on(async move {
    +            let opening = Opening::start(
    +                fenv.clone(),
    +                config(1 << 30),
    +                new_log(),
    +                new_log().redo,
    +                &mut |_| {},
    +            )
    +            .await
    +            .unwrap();
    +            let wal = opening.into_wal();
    +            for id in 0..16u64 {
    +                let credit = wal
    +                    .credit(HEADER.record_len(30_000).unwrap())
    +                    .await
    +                    .unwrap();
    +                let mut group = wal.begin(credit).unwrap();
    +                let mut body = vec![0; 30_000];
    +                body[..8].copy_from_slice(&id.to_le_bytes());
    +                group.append(&HEADER, &body).unwrap();
    +                let end = group.finish().last();
    +                wal.wait_durable(end).await.unwrap();
    +            }
    +            let redo = wal.insert_position();
    +            assert!(SMALL.locate(redo).0 >= 4);
    +            let handles: Vec<FileId> = (1..=3).map(|n| wal.file(n).unwrap()).collect();
    +
    +            fenv.disk.fail_next_close.set(true);
    +            let err = wal.remove_below(redo).await;
    +            assert!(matches!(err, Err(WalError::Stopped { .. })));
    +            let _ = wal.close().await;
    +
    +            for (idx, handle) in handles.into_iter().enumerate() {
    +                assert_eq!(
    +                    fenv.disk().len(handle).await,
    +                    Err(SysError::BadHandle),
    +                    "segment {} handle {handle:?} leaked open after Wal::close",
    +                    idx + 1
    +                );
    +            }
    +        })
    +        .unwrap();
    +    }
    +
    +    /// Adversarial test (Q7, Q9): when `durable()` reaches `segment_start(ready + 1)`
    +    /// before segment `ready + 1` exists (e.g. on a full disk after opening in the
    +    /// last block of segment `ready`), `remove_below` must not delete segment `ready`
    +    /// (leaving `wal/` empty and spinning in `manage_segments` with `oldest() == 0`).
    +    #[test]
    +    fn s4_remove_below_at_segment_end_keeps_last_existing_segment() {
    +        let fenv = FaultEnv::new(11);
    +        let sim = fenv.sim.clone();
    +        sim.block_on(async move {
    +            // Fill segment 1 up to its last 4 KiB block (offset 124 KiB).
    +            let wal = open_new(&fenv.sim).await;
    +            for id in 0..29u64 {
    +                let end = append(&wal, id, 4096 - 24).await.unwrap();
    +                wal.wait_durable(end).await.unwrap();
    +            }
    +            assert_eq!(
    +                wal.durable().get(),
    +                SMALL.segment_start(2).unwrap().get() - 4096
    +            );
    +            wal.close().await.unwrap();
    +
    +            // Remove preallocated spare segments >= 2 and cap disk at 1 segment.
    +            let spares: Vec<u64> = fenv
    +                .disk()
    +                .list(DIR)
    +                .await
    +                .unwrap()
    +                .iter()
    +                .filter_map(|n| crate::segment::parse_file_name(n))
    +                .filter(|&n| n > 1)
    +                .collect();
    +            crate::files::remove_segments(fenv.disk(), &spares)
    +                .await
    +                .unwrap();
    +            fenv.sim.sim_disk().set_faults(DiskFaults {
    +                capacity: Some(SMALL.segment_size() as u64),
    +                ..DiskFaults::default()
    +            });
    +
    +            // Reopen: the open record fills the last 4 KiB block of segment 1,
    +            // so `durable() == segment_start(2)` while only segment 1 exists.
    +            let opening = Opening::start(
    +                fenv.clone(),
    +                config(1 << 30),
    +                new_log(),
    +                new_log().redo,
    +                &mut |_| {},
    +            )
    +            .await
    +            .unwrap();
    +            assert_eq!(opening.durable(), SMALL.segment_start(2).unwrap());
    +            let wal = opening.into_wal();
    +
    +            // Abort `sync_dir` if `wal/` becomes empty so the subsequent
    +            // synchronous `Work::Remove(vec![])` spin loop cannot hang the test.
    +            fenv.disk.fail_sync_if_empty.set(true);
    +            let _ = wal.remove_below(Lsn::new(u64::MAX)).await;
    +            let _ = wal.close().await;
    +
    +            let remaining = fenv.disk().list(DIR).await.unwrap();
    +            assert_eq!(
    +                remaining,
    +                vec![crate::segment::file_name(1)],
    +                "remove_below deleted the only existing WAL segment"
    +            );
    +        })
    +        .unwrap();
    +    }
    +
    +    /// Adversarial test (Q8, Q9, Q10, Q11): drops every cancellable future at
    +    /// each poll stage (including `Wal::checkpoint` at its second `.await`
    +    /// while its record is already buffered, followed by another checkpoint in
    +    /// the same batch) and recovers a full disk after 25 consecutive openings.
    +    #[test]
    +    fn s4_drop_at_every_poll_and_recover_full_disk_after_25_openings() {
    +        let env = new_env(12);
    +        let budget = MemoryBudget::root("wal", Limit::Bytes(1 << 30));
    +        let cfg = Config {
    +            log: LOG,
    +            buffer_limit: LIMIT,
    +            budget: budget.clone(),
    +        };
    +        run(&env, {
    +            let cfg = cfg.clone();
    +            move |e| async move {
    +                let opening =
    +                    Opening::start(e.clone(), cfg, new_log(), new_log().redo, &mut |_| {})
    +                        .await
    +                        .unwrap();
    +                let wal = opening.into_wal();
    +                e.sleep(Duration::from_millis(50)).await;
    +
    +                // Put batch 1 in flight so a placed checkpoint waits at await #2.
    +                let first = append(&wal, 1, 100).await.unwrap();
    +                e.sleep(Duration::from_nanos(1)).await;
    +                let mut ck1 = Box::pin(wal.checkpoint(|| vec![1; 16]));
    +                assert!(poll_once(&mut ck1).is_pending());
    +                // `ck1` already placed its record and is now waiting in `durable`.
    +                assert!(!wal.with(|s| s.durable.is_empty()));
    +                drop(ck1);
    +                assert!(wal.with(|s| !s.checkpointing && s.durable.is_empty()));
    +
    +                // A second checkpoint placed right away shares the next batch with `ck1`.
    +                let ck2 = wal.checkpoint(|| vec![2; 16]).await.unwrap();
    +                assert!(ck2.end > first && wal.durable() >= ck2.end);
    +
    +                // Drop `space_short` and `remove_below` futures after polling.
    +                let mut sp = Box::pin(wal.space_short());
    +                assert!(poll_once(&mut sp).is_pending());
    +                drop(sp);
    +                let mut rm = Box::pin(wal.remove_below(Lsn::ZERO));
    +                let _ = poll_once(&mut rm);
    +                drop(rm);
    +                assert_eq!(wal.with(|s| s.credit.outstanding()), 0);
    +                wal.close().await.unwrap();
    +            }
    +        });
    +        assert_eq!(budget.used(), 0);
    +
    +        // Fill a 5-segment disk, reopen 25 times in a row, then free via 2 checkpoints.
    +        env.sim_disk().set_faults(DiskFaults {
    +            capacity: Some(5 * SMALL.segment_size() as u64),
    +            ..DiskFaults::default()
    +        });
    +        let state = run(&env, {
    +            let cfg = cfg.clone();
    +            move |e| async move {
    +                let opening =
    +                    Opening::start(e.clone(), cfg, new_log(), new_log().redo, &mut |_| {})
    +                        .await
    +                        .unwrap();
    +                let wal = opening.into_wal();
    +                let mut id = 100u64;
    +                loop {
    +                    match append(&wal, id, 20_000).await {
    +                        Ok(end) => {
    +                            wal.wait_durable(end).await.unwrap();
    +                            id += 1;
    +                        }
    +                        Err(WalError::DiskFull) => break,
    +                        Err(other) => panic!("unexpected error: {other}"),
    +                    }
    +                }
    +                wal.close().await.unwrap();
    +                new_log()
    +            }
    +        });
    +        for round in 0..25 {
    +            run(&env, {
    +                let cfg = cfg.clone();
    +                move |e| async move {
    +                    let opening = Opening::start(e, cfg, state, state.redo, &mut |_| {})
    +                        .await
    +                        .unwrap_or_else(|err| panic!("opening {round} failed: {err}"));
    +                    opening.close().await;
    +                }
    +            });
    +            if round % 2 == 0 {
    +                env.crash();
    +            } else {
    +                env.kill();
    +            }
    +        }
    +        run(&env, {
    +            let cfg = cfg.clone();
    +            move |e| async move {
    +                let opening = Opening::start(e, cfg, state, state.redo, &mut |_| {})
    +                    .await
    +                    .unwrap();
    +                let wal = opening.into_wal();
    +                // `space_short` must resolve right after opening without new append calls.
    +                wal.space_short().await.unwrap();
    +                let mut older = state.redo;
    +                for _ in 0..2 {
    +                    let redo = wal.insert_position();
    +                    wal.checkpoint(|| vec![0; MAX_CHECKPOINT]).await.unwrap();
    +                    wal.remove_below(older).await.unwrap();
    +                    older = redo;
    +                }
    +                let end = append(&wal, 999, 8000).await.unwrap();
    +                wal.wait_durable(end).await.unwrap();
    +                wal.close().await.unwrap();
    +            }
    +        });
    +        assert_eq!(budget.used(), 0);
    +    }
     }
    diff --git a/testing/sim/src/wal.rs b/testing/sim/src/wal.rs
    index a7bacd5..3e59274 100644
    --- a/testing/sim/src/wal.rs
    +++ b/testing/sim/src/wal.rs
    @@ -1137,4 +1137,191 @@ mod tests {
                 assert!(caught >= least, "{bug:?}: caught {caught}");
             }
         }
    +
    +    async fn seed_three_batches(world: Rc<World>, env: BugEnv, log: LogId) {
    +        env.sim.disk().create_dir("wal").await.unwrap();
    +        env.sim.disk().sync_dir("").await.unwrap();
    +        create(&env, &log).await.unwrap();
    +        let Opened::Log(wal) = world.open(false).await.unwrap() else {
    +            panic!("expected open log");
    +        };
    +        let header = RecordHeader {
    +            rm: 9,
    +            kind: 1,
    +            ..RecordHeader::OPEN
    +        };
    +        // g1: durable without faults.
    +        let c1 = wal.credit(header.record_len(100).unwrap()).await.unwrap();
    +        let mut grp1 = wal.begin(c1).unwrap();
    +        grp1.append(&header, &[1; 100]).unwrap();
    +        let e1 = grp1.finish().last();
    +        wal.wait_durable(e1).await.unwrap();
    +        world.model.borrow_mut().groups.push(Group {
    +            end: e1,
    +            records: vec![(9, padded(vec![1; 100]))],
    +        });
    +        world.acknowledge(e1);
    +
    +        // g2: acknowledged, but its write suffers a LostWrite (visible in OS
    +        // cache across `kill`, lost upon a later `crash`).
    +        env.sim.sim_disk().set_faults(DiskFaults {
    +            lost_write_ppm: 1_000_000,
    +            ..DiskFaults::default()
    +        });
    +        let c2 = wal.credit(header.record_len(100).unwrap()).await.unwrap();
    +        let mut grp2 = wal.begin(c2).unwrap();
    +        grp2.append(&header, &[2; 100]).unwrap();
    +        let e2 = grp2.finish().last();
    +        wal.wait_durable(e2).await.unwrap();
    +        world.model.borrow_mut().groups.push(Group {
    +            end: e2,
    +            records: vec![(9, padded(vec![2; 100]))],
    +        });
    +        world.acknowledge(e2);
    +
    +        // g3: unacknowledged to `world.model`, 2 records of 4096 bytes each;
    +        // both claim `e2`! Durable on disk (`lost_write_ppm = 0`).
    +        env.sim.sim_disk().set_faults(DiskFaults::default());
    +        let body = vec![3; 4096 - 24];
    +        let c3 = wal
    +            .credit(2 * header.record_len(body.len()).unwrap())
    +            .await
    +            .unwrap();
    +        let mut grp3 = wal.begin(c3).unwrap();
    +        grp3.append(&header, &body).unwrap();
    +        grp3.append(&header, &body).unwrap();
    +        let e3 = grp3.finish().last();
    +        wal.wait_durable(e3).await.unwrap();
    +    }
    +
    +    /// Adversarial test (Q12): checks two blind spots in `World::judge` and
    +    /// `World::explain`:
    +    /// 1. `World::explain` uses `<=` instead of `<` on half-open sector ranges,
    +    ///    falsely explaining damage in sector `s + 1` from a 1-sector fault on `s`.
    +    /// 2. `World::judge` only walks the latest `prev_crc`-linked chain in
    +    ///    `BugDisk::written`, missing intact look-ahead proof records left on
    +    ///    disk after an interrupted opening overwrote an earlier unsynced block.
    +    #[test]
    +    fn s4_checker_detects_stale_lookahead_proof_and_adjacent_sector_damage() {
    +        let sim = SimEnv::new(99, SimConfig::default());
    +        let env = BugEnv {
    +            sim: sim.clone(),
    +            disk: BugDisk {
    +                sim: sim.clone(),
    +                bug: Bug::None,
    +                fsyncs: Rc::default(),
    +                written: Rc::default(),
    +            },
    +        };
    +        let geometry = Geometry::new(SEGMENT).unwrap();
    +        let log = LogId {
    +            cluster_id: [0x5A; 16],
    +            timeline: 1,
    +            geometry,
    +        };
    +        let start = geometry.segment_start(1).unwrap();
    +        let world = Rc::new(World {
    +            env: env.clone(),
    +            log,
    +            silent: true,
    +            model: RefCell::new(Model {
    +                groups: Vec::new(),
    +                durable: start,
    +                anchor: Anchor::new_log(start),
    +                keep: start,
    +            }),
    +            coverage: Cell::default(),
    +        });
    +
    +        sim.block_on(seed_three_batches(Rc::clone(&world), env.clone(), log))
    +            .unwrap();
    +
    +        // Process is killed (OS cache keeps g2 at file offset 12288..16384, sector 3).
    +        // Tear the first block of g3 (file offset 16384..20480, sector 4), leaving
    +        // g3's second record `R_old` intact at file offset 20480..24576 (sector 5)
    +        // claiming `e2`.
    +        sim.kill();
    +        let seg1 = format!("wal/{}", file_name(1));
    +        assert!(sim.sim_disk().corrupt(&seg1, 16_384, 0));
    +
    +        // Count segments so `crash_after_io` hits Step 7's `fsync` right after
    +        // Step 7's `write_at` overwrites `BugDisk::written` at file offset 16384:
    +        // 1=sync_dir, N*read_at, 1=rewrite write_at, N*rewrite fsync,
    +        // 1=open record write_at, 1=open record fsync (crash here = 2*N + 4).
    +        let n_segs = sim
    +            .block_on({
    +                let env = env.clone();
    +                async move { env.sim.disk().list("wal").await.unwrap().len() as u64 }
    +            })
    +            .unwrap();
    +        sim.sim_disk().set_faults(DiskFaults {
    +            lost_write_ppm: 1_000_000,
    +            crash_after_io: Some(sim.sim_disk().io_count() + 2 * n_segs + 4),
    +            ..DiskFaults::default()
    +        });
    +        sim.block_on({
    +            let env = env.clone();
    +            let anchor = world.model.borrow().anchor;
    +            async move {
    +                let cfg = Config {
    +                    log,
    +                    buffer_limit: 64 << 10,
    +                    budget: MemoryBudget::root("wal", Limit::Unlimited),
    +                };
    +                let res = Opening::start(env, cfg, anchor, anchor.redo, &mut |_| {}).await;
    +                assert!(matches!(res, Err(WalError::Stopped { .. })));
    +            }
    +        })
    +        .unwrap();
    +
    +        // Power loss (`crash`): g2's LostWrite (sector 3 = file offset 12288..16384)
    +        // and the unsynced open record (sector 4 = 16384..20480) revert on disk,
    +        // while `R_old` at sector 5 (file offset 20480..24576) remains intact on disk
    +        // with `durable_claim == e2 > e1`, proving that g2 was durable!
    +        sim.sim_disk().set_faults(DiskFaults::default());
    +        sim.crash();
    +
    +        // Confirm `Opening::start` itself detects the corruption via `look_ahead`.
    +        sim.block_on({
    +            let env = env.clone();
    +            let anchor = world.model.borrow().anchor;
    +            async move {
    +                let cfg = Config {
    +                    log,
    +                    buffer_limit: 64 << 10,
    +                    budget: MemoryBudget::root("wal", Limit::Unlimited),
    +                };
    +                let err = Opening::start(env, cfg, anchor, anchor.redo, &mut |_| {})
    +                    .await
    +                    .err();
    +                assert!(
    +                    matches!(
    +                        err,
    +                        Some(WalError::Corrupt(
    +                            columnite_wal::scan::LogError::Lost { .. }
    +                        ))
    +                    ),
    +                    "expected LogError::Lost from look-ahead, got {err:?}"
    +                );
    +            }
    +        })
    +        .unwrap();
    +
    +        // Check 1: before the interrupted opening's LostWrite on sector 4, test
    +        // `World::explain` on sector 6 (`[6, 7)`), or here after faults on sectors 3
    +        // and 4 (`[3, 4)` and `[4, 5)`), `World::explain` must NOT explain damage in
    +        // adjacent sector 5 (`[5, 6)`), where no fault was ever injected!
    +        let adjacent_explained = world.explain(1, 5, 6).is_ok();
    +
    +        // Check 2: `World::judge` must report `verdict.proof == true` so the
    +        // checker rejects any broken `look_ahead` that would open and lose g2.
    +        let verdict = sim
    +            .block_on(async move { world.judge().await })
    +            .unwrap()
    +            .unwrap();
    +        assert!(
    +            !adjacent_explained && verdict.proof,
    +            "checker blind spots: adjacent_explained={adjacent_explained} (expected false), verdict={verdict:?} (expected proof=true)"
    +        );
    +    }
     }
  ──────
  5. Limits

  • Linux io_uring / O_DIRECT backend not executed directly: Tests ran natively on macOS against SimEnv (crates/sys/src/uring compiles only on Linux). Real Linux kernel edge cases—such as ext4/xfs ENOSPC on rename, kernel errseq_t behavior across fresh file
  descriptors, and cross-process lingering ring I/O after SIGKILL (a Step 4 duty)—were checked only against SimDisk and code traces.
  • Downstream callers absent: Steps 4, 5, and 6 (manifest, buffer manager, recovery/checkpointer) do not yet exist in the workspace, so cross-step duties (never mixing manifest copies, draining dead-process I/O before Opening::start, and synchronous with_write →
  finish ordering) could only be audited as interface contracts.
  • Rule 1 confirmation: Confirmed. Before and while writing these findings, I read only the brief, the specification and design documents named by the brief, and the codebase; I did not read docs/review/reports/, docs/review/audits/, commit messages, or git history
  diffs (git log, git show).
````
