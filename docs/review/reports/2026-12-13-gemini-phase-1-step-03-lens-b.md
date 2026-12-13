# Phase 1 review, step 3 (write-ahead log), lens B, commit 86a74b7

- **Reviewer:** Gemini 4 Carbon, high effort, run by the maintainer (`agy`)
- **Author model:** Claude Opus 5.5
- **Brief:** [step-03-wal.md](../phase-1/step-03-wal.md), lens B
- **Verdict:** reject. All findings were checked; what was done with each is under
  [Disposition](#disposition).

The report follows as pasted from the terminal, which wrapped its lines, with the `git diff` of the
reviewer's tests that it printed. Spaces at line ends were removed.

````text
  Phase 1 Step 3 (WAL) — Independent S4 Code Review (Lens B)
  1. Verdict
  reject — Two blocking defects under the brief's rubric (docs/review/phase-1/step-03-wal.md:89-95):
  1. Q7 (endless segment-creation attempts on a full disk): Credit::space_short ignores ready and checkpoint headroom, reporting is_space_short() == true when zero segments can be freed and driving endless create_segment retries via Credit::settle.
  2. Q12 (checker accepts violations it claims to detect): testing/sim/src/wal.rs drops model.durable and sets model.silent_loss = true on failed Step 6 opening writes before verdict.end is touched (even when SimDisk::write_at writes 0 bytes), permanently excuses
  segments hit by .tmp zero-fill LostWrites, and never checks wal/ for unremoved files.
  ──────
  2. Findings
  Finding 1 — Credit::space_short ignores ready and reserve headroom, causing false space_short and endless create_segment attempts on a full disk

  • Severity: Blocking (Q7: "without attempts that repeat for ever"; P1-A17: "If the log has nothing to free, because something else filled the disk, no checkpoint is taken for space and the reserve is kept").
  • Location: crates/wal/src/credit.rs:347-349, crates/wal/src/writer.rs:105-108, crates/wal/src/credit.rs:200-203 (interacting with crates/storage/src/store/checkpointer.rs:258, crates/storage/src/store/checkpointer.rs:388-451).
  • Scenario:
      1. Only segment 1 exists (oldest == ready == 1), filled to its last 4 KiB block (124 KiB), and another file or capacity cap fills the disk.
      2. Opening::start (crates/wal/src/open.rs:389) writes its 4 KiB open-record batch into [124 KiB, 128 KiB), advancing cut_end to segment_start(2).
      3. After into_wal(), manage_segments fails create_segment(2) with DiskFull, setting credit.full = true.
      4. Credit::space_short evaluates self.full && oldest < locate(cut_end).0 (1 < 2 == true), even though remove_below clamps remove_to to .min(state.ready()) = 1 (crates/wal/src/writer.rs:347) so nothing can ever be freed.
      5. Worse, each wal.checkpoint(...) triggered by space_short / watch hits hopeless && c.ticket > self.failed_at (crates/wal/src/credit.rs:201-202), clears self.full = false, wakes manage_segments for another doomed create_segment(2) on disk, resets self.full =
      true, and leaves is_space_short() == true. In Store's idle checkpointer, this runs fsync(main.db) + create_segment twice every 3 seconds forever. The same endless loop occurs when oldest < ready once >26 crashed openings leave headroom <
      charge(CHECKPOINT_BYTES) (12,328 B).
  • Evidence: Test writer::tests::review_b_space_short_false_and_no_endless_attempts_with_one_segment fails on unchanged code (exit 101).
  • Suggested fix: Pass ready into Credit::space_short:
    pub(crate) fn space_short(&self, cut_end: Lsn, oldest: u64, ready: u64) -> bool {
        self.full
            && oldest < self.geometry.locate(cut_end).0.min(ready)
            && headroom(self.geometry, cut_end, ready) >= charge(CHECKPOINT_BYTES)
    }


  Finding 2 — Simulation checker (testing/sim/src/wal.rs) prematurely drops durable demands, permanently excuses .tmp-faulted segments, and ignores leftover files in wal/

  • Severity: Blocking (Q12: "a violation the scenario is meant to find and accepts").
  • Location: testing/sim/src/wal.rs:229-235, testing/sim/src/wal.rs:531-566, testing/sim/src/wal.rs:616-621.
  • Scenarios:
      • 2A (Premature durable relaxation & disabled false-corruption check): BugDisk::write_at (testing/sim/src/wal.rs:230-233) updates written.files and increments written.writes before self.sim.disk().write_at(...) runs, and World::open
      (testing/sim/src/wal.rs:616-621) sets cut = writes() > before. When an acknowledged group g2 (sector 3) is hidden in SimDisk::current across sim.kill() by an unsynced misdirected write while SimDisk::durable still holds intact g2, and the next opening fails at
      Step 6 (rewrite over [end.durable, verdict.end), strictly below verdict.end) with SysError::Crashed (0 bytes written to SimDisk), World::open drops m.durable below g2 and sets m.silent_loss = true. After sim.crash() restores intact g2, the checker no longer
      requires g2 and m.silent_loss permanently disables testing/sim/src/wal.rs:501's false-corruption check.
      • 2B (Permanent segment fault immunity from .tmp zero-fill): create_segment zero-fills all 128 KiB (sectors 0..32) of <n>.tmp. Under short_io_ppm + lost_write_ppm, a LostWrite on a zero-fill write over zeroed sectors k..32 of <n>.tmp records an InjectedFault
      matching stem <n>. Because World::explain (testing/sim/src/wal.rs:550-559) matches .tmp stems forever, any later writer defect losing acknowledged groups in sectors k..32 of <n>.wal is excused.
      • 2C (Leftover .tmp and < keep .wal files unchecked): World::read_segments (testing/sim/src/wal.rs:534-537) skips non-.wal names and World::open never inspects disk.list("wal"), so unremoved .tmp files or unremoved < keep segments (Q6/Q8) pass unnoticed on
      non-capacity rounds.
  • Evidence: Test wal::tests::review_b_failed_opening_before_step7_does_not_drop_durable_demand fails on unchanged code at seed 33 (exit 101).
  • Suggested fix: (a) Mutate BugDisk::written only after SimDisk::write_at returns Ok(n) (for &buf[..n]), and set cut in World::open only if a completed write overlapped >= verdict.end (Step 7); (b) ignore InjectedFaults on .tmp paths once create_segment renames .
  tmp to .wal (except header sector 0); (c) assert after Opening::start that disk.list("wal") has no .tmp files, no segments < locate(keep).0.min(locate(anchor.redo).0), and contiguous numbering.
  Finding 3 — LogBuffer::spare (and Vec doubling capacity) is omitted from MemoryBudget
  • Severity: Medium (non-blocking) (Q10: memory cost reported with measurement).
  • Location: crates/wal/src/buffer.rs:256, crates/wal/src/buffer.rs:277, crates/wal/src/buffer.rs:309-310, crates/wal/src/credit.rs:245-246, crates/wal/src/writer.rs:121-128.
  • Scenario & Measurement: LogBuffer::complete retains the completed batch Vec in self.spare (clear() keeps capacity), while space.undurable drops to 0. Credit::grant reserves only space.undurable + 2 * outstanding (+ io_memory), omitting self.spare.capacity() and
  Vec::extend_from_slice doubling. After one 48,000 B batch flushes and two groups (48,000 B placed + 12,000 B building) follow under a 64 KiB buffer_limit, live record buffers total 156,000 B (spare = 96,000 B + buffer.bytes = 48,000 B + group = 12,000 B) while
  MemoryBudget reserves only 104,224 B above io_memory (and 0 B above io_memory when idle while retaining up to 2 * buffer_limit = 32 MiB default per buffer, freed only at Wal::close).
  • Evidence: Test writer::tests::review_b_spare_batch_buffer_is_covered_by_memory_budget fails on unchanged code (exit 101).
  • Suggested fix: Include self.buffer.spare.capacity() + self.buffer.bytes.capacity() (taking .max(bytes) in State::update at crates/wal/src/writer.rs:125) or drop/shrink spare when its capacity exceeds what State::memory holds.
  Finding 4 — P1-A25 sparse-read resident-memory saving holds for 64 MiB segments on Linux glibc, disappears for 1 MiB segments after heap reuse, and had no regression test
  • Severity: Low (non-blocking) (Q10).
  • Location: crates/sys/src/io.rs:126-160, crates/wal/src/files.rs:181-185, crates/wal/src/scan.rs:426-438, crates/wal/src/open.rs:349-369.
  • Scenario & Linux Measurement (UringRuntime, /proc/self/status):
      • LogScanner::look_ahead reads 4 bytes every 8 bytes across the whole segment Vec (crates/wal/src/scan.rs:430-435), while kept (crates/wal/src/open.rs:352-367) and carry (crates/wal/src/open.rs:368) stop at keep_until().
      • For 64 MiB segments (> 32 MiB glibc DEFAULT_MMAP_THRESHOLD_MAX), vec![0; 64 << 20] uses anonymous mmap and look_ahead's read-only accesses fault the shared zero page without charging RssAnon: before=(VmRSS=5700 KiB, VmHWM=8608 KiB, RssAnon=432 KiB),
      after_open=(VmRSS=5700 KiB, VmHWM=8612 KiB, RssAnon=432 KiB), during_replay=(VmRSS=8844 KiB, VmHWM=8844 KiB; delta=+3144 KiB). Mutating read_sparse to read_all spikes live VmRSS by +66,576 KiB (VmHWM=73,228 KiB), yet all pre-existing tests passed.
      • For 1 MiB segments after freeing a 4 MiB buffer (raising glibc's dynamic mmap_threshold above 1 MiB), vec![0; 1 << 20] comes from the heap and is memset-zeroed: RssAnon during Replay is 2,488 KiB (+2,056 KiB over 432 KiB baseline = 100% of the 1 MiB segment +
      1 MiB io buffer resident).
  • Evidence: Test open::tests::review_b_p1_a25_sparse_open_resident_memory (passes on unchanged code; fails under read_sparse -> read_all mutation).
  • Suggested fix: Keep the Linux /proc/self/status regression test, and either document the <= 32 MiB glibc mmap-threshold reliance in P1-A25 or back segment buffers with anonymous mmap / skip look_ahead over read_sparse-certified zero blocks.

  Finding 5 — Interface traps for Steps 4–6: Wal::watch silent waker loss, unvalidated LogId.timeline == 0, and dump-wal 2 GiB Vec doubling
  • Severity: Low (non-blocking) (Q8, Q11, Lens B interface audit).
  • Locations & Scenarios:
      1. crates/wal/src/writer.rs:371-385 (Wal::watch): Overwrites state.watch = (at, Some(cx.waker().clone())) without waking a displaced waker or asserting single-waiter (unlike Wal::checkpoint's Checkpointing guard at crates/wal/src/writer.rs:312-316). A
      concurrent second wal.watch(...) on a cloned Wal causes the first caller to hang forever — even across Wal::stop and Wal::close. Fix: Assert state.watch.1.is_none() with a Drop guard, or wake any replaced Waker (or store a Vec<(Lsn, Waker)>).
      2. crates/wal/src/segment.rs:185, crates/wal/src/segment.rs:248, crates/wal/src/scan.rs:161 (timeline == 0): docs/format/wal.md:192 and P1-A15 require timeline >= 1, yet SegmentHeader::{new, decode}, LogScanner::new, open::create, Opening::start, and dump_wal
      accept timeline == 0 silently if Step 4 fails to reject it. Fix: Reject timeline == 0 in SegmentHeader::decode and SegmentHeader::new.
      3. tools/columnitectl/src/lib.rs:41, tools/columnitectl/src/lib.rs:509, tools/columnitectl/src/lib.rs:573-574 (dump-wal): read_at_most(path, (1 << 30) + 1) calls f.take(len).read_to_end(&mut buf) from a 1 MiB initial capacity; on a valid 1 GiB segment, probing
      for byte 1 GiB + 1 doubles buf capacity from 1 GiB to 2 GiB (3 GiB peak during reallocation). Fix: Pre-size from f.metadata() capped at MAX_SEGMENT_FILE or read chunks with a fixed cap.

  ──────
  3. Answers
  • Q1: yes — Every header field (crates/wal/src/segment.rs:198-254) and record field, filler, zero pad, and < 32-byte unused segment tail (crates/wal/src/segment.rs:30, crates/wal/src/segment.rs:117-124, crates/wal/src/record.rs:58-69,
  crates/wal/src/record.rs:134-165, crates/wal/src/record.rs:198-212) matches docs/format/wal.md:1-407 byte-for-byte, suffices for an independent implementation (crates/wal/src/crashsim.rs:94-172), and produces the exact test vector
  (crates/wal/src/record.rs:539-562), modulo leaving timeline >= 1 to the manifest (crates/wal/src/segment.rs:248).
  • Q2: yes — Chained prev_crc + anchor.crc verification (crates/wal/src/scan.rs:336-358), whole-group end advancement (crates/wal/src/scan.rs:397-422), rewriting [durable, E) from verified kept bytes before appending a 16-byte random-nonce open record
  (crates/wal/src/open.rs:375-389, crates/wal/src/open.rs:396-451) ensure LogScanner always succeeds with end >= the last acknowledged group across repeated crashes/kills (crates/wal/src/crashsim.rs:405-483).
  • Q3: yes — Any damage below M fails anchor.crc (crates/wal/src/scan.rs:353-358, crates/wal/src/scan.rs:457-461), and any damage before an intact record of a later batch is caught by group_claim > end (crates/wal/src/scan.rs:342-347,
  crates/wal/src/scan.rs:451-456) or 8-byte look_ahead (crates/wal/src/scan.rs:426-438); no undetected case exists beyond silent loss of the tail durable batch with no later intact claiming record (docs/format/wal.md:241).
  • Q4: yes — Geometry::normalize (crates/wal/src/segment.rs:30, crates/wal/src/segment.rs:117-124) maps 8, 16, and 24 bytes before segment end to the next segment start while keeping 32 bytes normal across buffer, claims, scanner, and credit
  (crates/wal/src/buffer.rs:224-227, crates/wal/src/buffer.rs:338-345, crates/wal/src/scan.rs:329-419, crates/wal/src/credit.rs:58-67), and 8 or 16 bytes before a non-final block end adds BLOCK consistently (crates/wal/src/buffer.rs:321-329,
  crates/wal/src/segment.rs:361-370).
  • Q5: yes (first) / no (second) — create_segment fsyncs .tmp, renames, and calls sync_dir("wal") before adding the segment (crates/wal/src/files.rs:62-68, crates/wal/src/files.rs:118-127), write_batch writes every piece and fsyncs every touched segment before
  complete advances durable (crates/wal/src/open.rs:88-106, crates/wal/src/writer.rs:501-511), and Wal::file checks state.error before each write/short-write retry so any I/O error stops the flusher immediately (crates/sys/src/io.rs:45-50,
  crates/wal/src/writer.rs:466-477).
  • Q6: yes (first) / no (second) / yes (third) — Opening::start calls sync_dir("wal") (crates/wal/src/files.rs:149), scans and verifies all segments (crates/wal/src/open.rs:342-371) before rewriting [durable, E) with fsync (crates/wal/src/open.rs:375,
  crates/wal/src/open.rs:396-427), removes only < locate(keep).0.min(first) (crates/wal/src/open.rs:379-382), then writes and fsyncs the open record (crates/wal/src/open.rs:389, crates/wal/src/open.rs:447); Opening::replay verifies up to opening.durable() against
  open_crc and clips at opening.end (crates/wal/src/open.rs:270-274, crates/wal/src/open.rs:506-523).
  • Q7: no — While headroom and Credit::settle (crates/wal/src/credit.rs:58-67, crates/wal/src/credit.rs:196-236) guarantee granted records and 2 checkpoints + 25 openings fit (for valid multi-segment or >= 276 KiB single-segment capacities) and never lose or
  double-return charges (crates/wal/src/credit.rs:277-297), Credit::space_short (crates/wal/src/credit.rs:347-349, crates/wal/src/writer.rs:105-108) ignores ready and checkpoint headroom, causing endless create_segment retries via crates/wal/src/credit.rs:201-202
  (Finding 1).
  • Q8: no (first) / yes (second) / yes (third, modulo duplicate watch) — .tmp creation/cleanup (crates/wal/src/files.rs:56-75, crates/wal/src/files.rs:135-152) and ascending removal (crates/wal/src/files.rs:199-209, crates/wal/src/writer.rs:626-637) prevent
  unopenable logs, gaps, or leaked files; disk I/O runs only in owned tasks (crates/wal/src/writer.rs:496-562), dropped futures clean up via Drop (crates/wal/src/writer.rs:669-734), and close drains tasks and closes all FileIds (crates/wal/src/writer.rs:434-463),
  except a second concurrent Wal::watch silently drops the first Waker (crates/wal/src/writer.rs:380).
  • Q9: yes (first) / no (second) — read_sparse (crates/sys/src/io.rs:126-160) matches read_all across short reads, intra-block ends, mid-read truncation, and non-zero offset, and clears *into = Vec::new() at entry while assigning *into = out only on full completion.
  • Q10: no (first) / yes (second) / no (third & fourth) — look_ahead, kept, and carry leave untouched zero pages non-anonymous on Linux for 64 MiB segments (VmRSS delta +3,144 KiB, RssAnon +0 KiB at open vs +66,576 KiB with read_all, crates/wal/src/scan.rs:430-435,
  crates/wal/src/open.rs:352-368), yes the saving depends on glibc's <= 32 MiB mmap threshold (1 MiB segment RssAnon +2,056 KiB = 100% resident), LogBuffer::spare is omitted from Wal's MemoryBudget (crates/wal/src/buffer.rs:309, crates/wal/src/credit.rs:245), and no
  prior test caught losing the saving (Findings 3–4).
  • Q11: no — SegmentHeader::decode (crates/wal/src/segment.rs:217-254), Record::decode (crates/wal/src/record.rs:238-245, crates/wal/src/record.rs:337, crates/wal/src/record.rs:399-409), LogScanner (crates/wal/src/scan.rs:274-465), and dump_wal
  (tools/columnitectl/src/wal.rs:31-124, capped at 1 GiB + 1 in tools/columnitectl/src/lib.rs:41) cannot panic, overflow, loop endlessly, or allocate without bound; every writer panic (crates/wal/src/record.rs:172, crates/wal/src/record.rs:205,
  crates/wal/src/buffer.rs:115, crates/wal/src/buffer.rs:178, crates/wal/src/buffer.rs:245, crates/wal/src/buffer.rs:302, crates/wal/src/credit.rs:35, crates/wal/src/credit.rs:157, crates/wal/src/credit.rs:269, crates/wal/src/credit.rs:294,
  crates/wal/src/writer.rs:265, crates/wal/src/writer.rs:312, crates/wal/src/writer.rs:331, crates/wal/src/writer.rs:474, crates/wal/src/writer.rs:659, crates/wal/src/writer.rs:785-791) is justified by rule C4.
  • Q12: yes — Scenario wal can miss violations of Q2/Q5/Q6/Q8 due to premature model.durable relaxation on failed Step 6 writes (testing/sim/src/wal.rs:229-235, testing/sim/src/wal.rs:616-621), permanent .tmp fault immunity in World::explain
  (testing/sim/src/wal.rs:550-559), and unchecked non-.wal/< keep files (testing/sim/src/wal.rs:534-537); all SQLSTATEs (crates/wal/src/error.rs:92-105, crates/wal/src/scan.rs:545-552) match P1-D12, and DiskFull leaves in-memory state unchanged (during
  Opening::start at crates/wal/src/open.rs:375-387 only idempotent cleanup and [durable, E) durability rewrite precede DiskFull).
  ──────
  4. Tests

  Baseline & Deliberate Bug Checks (step-03-wal.md:101-105, 117-119)
  • Baseline suites all passed (exit 0): cargo test -p columnite-sys io::, cargo test -p columnite-wal -p columnitectl, cargo test -p columnite-sim wal, cargo run -q -p columnite-sim --profile sim -- wal --from 0 --seeds 100000 (wal: 100000 seeds from 0, 0 failed),
  and Linux COLUMNITE_TARGET_VOLUME=columnite-target-review-03 sh docker/test.sh cargo nextest run -p columnite-wal -p columnite-sys -p columnite-sim (369 tests run: 369 passed, 6 skipped).
  • Deliberate mutations (all reverted):
      1. crates/sys/src/io.rs:151 (if block[0] != 0): failed io::tests::a_sparse_read_gives_the_same_bytes, short_reads_and_a_file_that_shrinks_while_read, and our review_b_read_sparse_clears_output_on_mid_read_truncation_and_matches_read_all (exit 101).
      2. crates/sys/src/io.rs:152 (let at = i * ALIGN;): failed the same 3 tests in io::tests (exit 101).
      3. crates/wal/src/credit.rs:279 (double self.release(charge) in cancel): failed credit::tests::cancelled_requests_return_everything (WAL credit returned twice, exit 101).

  Adversarial Tests Added

  1. writer::tests::review_b_space_short_false_and_no_endless_attempts_with_one_segment (crates/wal/src/writer.rs:2038)
      • Tries: Reopens a 1-segment full log (oldest == ready == 1) whose open record reaches segment_start(2) and runs 4 idle checkpointer cycles driven by wal.is_space_short().
      • Fails on unchanged code (exit 101):
        single-segment full log falsely reported is_space_short()=true and repeated create_segment 5 times (startup=1)
        test writer::tests::review_b_space_short_false_and_no_endless_attempts_with_one_segment ... FAILED
      test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 154 filtered out; finished in 0.00s
  2. wal::tests::review_b_failed_opening_before_step7_does_not_drop_durable_demand (testing/sim/src/wal.rs:1738)
      • Tries: Acknowledges g1 and g2, hides g2 in SimDisk::current via an unsynced misdirected write + sim.kill(), crashes World::open(true) at Step 6's write_at (0 bytes written to SimDisk), then runs sim.crash() restoring intact g2 on disk.
      • Fails on unchanged code (exit 101):
        seed 33: failed opening wrote 0 bytes to SimDisk and g2 (Lsn(135296)) is intact on disk, yet checker dropped model.durable to Lsn(135168) and set silent_loss=true
        test wal::tests::review_b_failed_opening_before_step7_does_not_drop_durable_demand ... FAILED
        test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 51 filtered out; finished in 0.16s

  3. writer::tests::review_b_spare_batch_buffer_is_covered_by_memory_budget (crates/wal/src/writer.rs:2113)
      • Tries: Flushes one 48,000 B batch (populating buffer.spare), places a 48,000 B group, starts a 12,000 B group, and compares spare + buffer.bytes + group.bytes capacity against budget.used() - io_memory.
      • Fails on unchanged code (exit 101):
        live WAL record buffers (156000 B = spare 96000 + buffer 48000 + group 12000) exceed MemoryBudget reservation (104224 B)
        test writer::tests::review_b_spare_batch_buffer_is_covered_by_memory_budget ... FAILED
        test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 154 filtered out; finished in 0.01s
  4. open::tests::review_b_p1_a25_sparse_open_resident_memory (crates/wal/src/open.rs:1776)
      • Tries: On Linux (UringRuntime), opens + replays a 64 MiB segment holding one 64-byte group, asserting live VmRSS growth < 16 MiB while measuring VmRSS/VmHWM/RssAnon for 64 MiB and 1 MiB segments.
      • Unchanged code (Linux Docker, exit 0):
        P1-A25 64MiB: before=(VmRSS=5700 KiB, VmHWM=8608 KiB, RssAnon=432 KiB) after_open=(VmRSS=5700 KiB, VmHWM=8612 KiB, RssAnon=432 KiB) during_replay=(VmRSS=8844 KiB, VmHWM=8844 KiB) deltas=(VmRSS_replay=+3144 KiB, VmHWM=+236 KiB, RssAnon_open=+0 KiB)
        P1-A25 1MiB: before=(RssAnon=1452 KiB, VmHWM=9572 KiB) during_replay=(RssAnon=2488 KiB, VmHWM=9572 KiB)
        test open::tests::review_b_p1_a25_sparse_open_resident_memory ... ok
      • 1-line mutation (crates/wal/src/files.rs:183 read_sparse -> read_all, reverted; exit 101):
        64 MiB sparse opening faulted in untouched zero pages: live VmRSS grew by 66576 KiB (VmHWM=73228 KiB)
        test open::tests::review_b_p1_a25_sparse_open_resident_memory ... FAILED
  5. io::tests::review_b_read_sparse_clears_output_on_mid_read_truncation_and_matches_read_all (crates/sys/src/io.rs:446)
      • Tries: Runs read_sparse at offset = ALIGN with blocks whose only non-zero byte is at offset ALIGN - 1 or 511, scripted short reads, and mid-read truncation, checking equality with read_all and got_s.is_empty() on error.
      • Unchanged code (exit 0):
        test io::tests::review_b_read_sparse_clears_output_on_mid_read_truncation_and_matches_read_all ... ok
        test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 98 filtered out; finished in 0.01s
      • 1-line mutation (crates/sys/src/io.rs:151 block.iter().any(|&b| b != 0) -> block[0] != 0, reverted; exit 101):
        thread 'io::tests::review_b_read_sparse_clears_output_on_mid_read_truncation_and_matches_read_all' panicked at crates/sys/src/io.rs:488:13:
        assertion `left == right` failed
        test io::tests::review_b_read_sparse_clears_output_on_mid_read_truncation_and_matches_read_all ... FAILED
  6. wal::tests::review_b_hostile_segment_files_never_panic_or_loop (tools/columnitectl/src/wal.rs:245)
      • Tries: Feeds a 24-byte flags::TXN record with valid CRC (< RECORD_HEADER + TXN_FIELDS = 40), a 1 GiB k_max header over a 4,160-byte slice, and an EOF-cut MAX_RECORD claim into dump_wal and LogScanner.
      • Unchanged code (exit 0):
        test wal::tests::review_b_hostile_segment_files_never_panic_or_loop ... ok
        test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 36 filtered out; finished in 0.00s
      • 1-line mutation (crates/wal/src/record.rs:337 removing && self.bytes.len() >= RECORD_HEADER + TXN_FIELDS, reverted; exit 101):
        index out of bounds: the len is 24 but the index is 24
        test wal::tests::review_b_hostile_segment_files_never_panic_or_loop ... FAILED
  Full Test Diff (git diff)
    diff --git a/crates/sys/src/io.rs b/crates/sys/src/io.rs
    index a481d46..eed2d36 100644
    --- a/crates/sys/src/io.rs
    +++ b/crates/sys/src/io.rs
    @@ -437,4 +437,71 @@ mod tests {
             })
             .unwrap();
         }
    +
    +    /// Review Lens B adversarial test (Q9): `read_sparse` at a non-zero offset
    +    /// with blocks whose only non-zero byte is at the very end of the block or
    +    /// range, and mid-read truncation to both 0-progress EOF and sub-range tail,
    +    /// must match `read_all` and leave `into` empty on error rather than half-filled.
    +    #[test]
    +    fn review_b_read_sparse_clears_output_on_mid_read_truncation_and_matches_read_all() {
    +        let env = SimEnv::new(9303, SimConfig::default());
    +        let e = env.clone();
    +        env.block_on(async move {
    +            let base = e.disk();
    +            let f = base.create("review_b_sparse.bin").await.unwrap();
    +            let mut raw = vec![0u8; 7 * ALIGN];
    +            // Only the final byte of block 1, block 3, and the unaligned end in block 6 are non-zero.
    +            raw[2 * ALIGN - 1] = 0x11;
    +            raw[4 * ALIGN - 1] = 0x22;
    +            raw[6 * ALIGN + 511] = 0x33;
    +            let (w, _) = write_all(base, &|| Ok(f), &|e| e, 0, AlignedBuf::from_slice(&raw)).await;
    +            w.unwrap();
    +            let file_len = 6 * ALIGN + 512;
    +            base.set_len(f, file_len as u64).await.unwrap();
    +
    +            let off = ALIGN as u64;
    +            let want_len = 5 * ALIGN + 512;
    +            let script = vec![2 * ALIGN, ALIGN, 512, 3 * ALIGN];
    +            let d_s = ShrinkAndShortDisk {
    +                inner: base.clone(),
    +                reads: std::cell::Cell::new(0),
    +                shrink_after_first: None,
    +                scripted_max: script.clone(),
    +            };
    +            let d_a = ShrinkAndShortDisk {
    +                inner: base.clone(),
    +                reads: std::cell::Cell::new(0),
    +                shrink_after_first: None,
    +                scripted_max: script,
    +            };
    +            let (mut io_s, mut io_a) =
    +                (AlignedBuf::zeroed(2 * ALIGN), AlignedBuf::zeroed(2 * ALIGN));
    +            let (mut got_s, mut got_a) = (vec![0xCC; 12_288], vec![0xDD; 12_288]);
    +            assert_eq!(
    +                read_sparse(&d_s, f, off, want_len, &mut io_s, &mut got_s).await,
    +                Ok(())
    +            );
    +            assert_eq!(
    +                read_all(&d_a, f, off, want_len, &mut io_a, &mut got_a).await,
    +                Ok(())
    +            );
    +            assert_eq!(got_s, got_a);
    +
    +            // Truncate mid-read so the second read hits EOF after 2 * ALIGN already copied.
    +            let d_trunc = ShrinkAndShortDisk {
    +                inner: base.clone(),
    +                reads: std::cell::Cell::new(0),
    +                shrink_after_first: Some(off + (2 * ALIGN) as u64),
    +                scripted_max: vec![2 * ALIGN],
    +            };
    +            let err = read_sparse(&d_trunc, f, off, want_len, &mut io_s, &mut got_s).await;
    +            assert_eq!(err, Err(SysError::Io));
    +            assert!(
    +                got_s.is_empty(),
    +                "caller left with {} stale/partial bytes on error",
    +                got_s.len()
    +            );
    +        })
    +        .unwrap();
    +    }
     }
    diff --git a/crates/wal/src/buffer.rs b/crates/wal/src/buffer.rs
    index 96ff7b1..c6d629a 100644
    --- a/crates/wal/src/buffer.rs
    +++ b/crates/wal/src/buffer.rs
    @@ -441,6 +441,22 @@ mod tests {
         use crate::testlog::{LOG, SMALL, TestLog, scan};
         use proptest::prelude::*;

    +    impl Group {
    +        pub(crate) fn bytes_capacity_for_test(&self) -> usize {
    +            self.bytes.capacity()
    +        }
    +    }
    +
    +    impl LogBuffer {
    +        pub(crate) fn bytes_capacity_for_test(&self) -> usize {
    +            self.bytes.capacity()
    +        }
    +
    +        pub(crate) fn spare_capacity_for_test(&self) -> usize {
    +            self.spare.capacity()
    +        }
    +    }
    +
         const HEADER: RecordHeader = RecordHeader {
             rm: 9,
             kind: 1,
    diff --git a/crates/wal/src/open.rs b/crates/wal/src/open.rs
    index 1ff167a..2df537b 100644
    --- a/crates/wal/src/open.rs
    +++ b/crates/wal/src/open.rs
    @@ -1762,4 +1762,221 @@ mod tests {
             assert_eq!(completed_openings, 1);
             assert_eq!(unacked_promoted, 1);
         }
    +
    +    /// Review Lens B adversarial & measurement test (Q10, P1-A25):
    +    /// On Linux over `UringRuntime` (`O_DIRECT`), opens a 64 MiB segment holding
    +    /// only one 64-byte group and checks `/proc/self/status` (`VmRSS`, `VmHWM`,
    +    /// `RssAnon`) so that losing P1-A25's sparse-read saving (e.g. falling back
    +    /// to `read_all` or writing the untouched zero pages) fails the test; also
    +    /// measures 1 MiB segments after freeing a 4 MiB buffer (which raises glibc's
    +    /// dynamic `mmap` threshold past 1 MiB).
    +    #[test]
    +    #[allow(clippy::disallowed_methods)]
    +    fn review_b_p1_a25_sparse_open_resident_memory() {
    +        #[cfg(target_os = "linux")]
    +        {
    +            use columnite_sys::uring::UringRuntime;
    +            use std::path::PathBuf;
    +            use std::sync::atomic::{AtomicU32, Ordering};
    +
    +            fn proc_kib(field: &str) -> usize {
    +                let status = std::fs::read_to_string("/proc/self/status").unwrap();
    +                status
    +                    .lines()
    +                    .find_map(|line| line.strip_prefix(field))
    +                    .and_then(|rest| rest.split_whitespace().next())
    +                    .and_then(|n| n.parse::<usize>().ok())
    +                    .unwrap_or(0)
    +            }
    +
    +            static SEQ: AtomicU32 = AtomicU32::new(0);
    +            let base = std::env::var_os("COLUMNITE_TEST_DIR")
    +                .map_or_else(std::env::temp_dir, PathBuf::from);
    +            let dir_64 = base.join(format!(
    +                "columnite-p1a25-64m-{}-{}",
    +                std::process::id(),
    +                SEQ.fetch_add(1, Ordering::Relaxed)
    +            ));
    +            let dir_1 = base.join(format!(
    +                "columnite-p1a25-1m-{}-{}",
    +                std::process::id(),
    +                SEQ.fetch_add(1, Ordering::Relaxed)
    +            ));
    +            std::fs::create_dir_all(&dir_64).unwrap();
    +            std::fs::create_dir_all(&dir_1).unwrap();
    +
    +            // 1. 64 MiB segment (`Geometry::DEFAULT`) with one short 64-byte group.
    +            let log_64 = LogId {
    +                geometry: Geometry::DEFAULT,
    +                ..LOG
    +            };
    +            let start_64 = Geometry::DEFAULT.segment_start(1).unwrap();
    +            let anchor_64 = Anchor::new_log(start_64);
    +            let rt = UringRuntime::new(&dir_64).unwrap();
    +            let env = rt.env();
    +            rt.block_on({
    +                let env = env.clone();
    +                async move {
    +                    env.disk().create_dir(DIR).await.unwrap();
    +                    env.disk().sync_dir("").await.unwrap();
    +                    create(
    +                        &env,
    +                        &log_64,
    +                        &MemoryBudget::root("wal", Limit::Unlimited),
    +                    )
    +                    .await
    +                    .unwrap();
    +                    let cfg = Config {
    +                        log: log_64,
    +                        buffer_limit: 16 << 20,
    +                        budget: MemoryBudget::root("wal", Limit::Unlimited),
    +                    };
    +                    let mut opening =
    +                        Opening::start(env.clone(), cfg, anchor_64, start_64, &mut |_| {})
    +                            .await
    +                            .unwrap();
    +                    opening.buffer.place(group(&[vec![0x5A; 64]]));
    +                    let mut batch = opening.buffer.cut().unwrap();
    +                    let mut io = AlignedBuf::zeroed(PIECE);
    +                    let segs = &opening.segments;
    +                    write_batch(env.disk(), &mut batch, &|n| open_file(segs, n), &mut io)
    +                        .await
    +                        .unwrap();
    +                    opening.buffer.complete(batch);
    +                    opening.close().await;
    +                }
    +            })
    +            .unwrap();
    +
    +            let rss_before_64 = proc_kib("VmRSS:");
    +            let hwm_before_64 = proc_kib("VmHWM:");
    +            let anon_before_64 = proc_kib("RssAnon:");
    +
    +            let (rss_during_64, hwm_during_64, anon_during_64, rss_replay_64, hwm_replay_64) = rt
    +                .block_on(async move {
    +                    let budget = MemoryBudget::root("wal", Limit::Bytes(128 << 20));
    +                    let cfg = Config {
    +                        log: log_64,
    +                        buffer_limit: 16 << 20,
    +                        budget: budget.clone(),
    +                    };
    +                    let mut seen = Seen::default();
    +                    let opening =
    +                        Opening::start(env, cfg, anchor_64, start_64, &mut |r| seen.record(r))
    +                            .await
    +                            .unwrap();
    +                    assert_eq!(seen.0.len(), 1);
    +                    let rss_open = proc_kib("VmRSS:");
    +                    let hwm_open = proc_kib("VmHWM:");
    +                    let anon_open = proc_kib("RssAnon:");
    +
    +                    let mut replay = opening.replay().unwrap();
    +                    let mut replayed = Seen::default();
    +                    while let Some(groups) = replay.next().await.unwrap() {
    +                        groups.records().for_each(|r| replayed.record(&r));
    +                    }
    +                    assert_eq!(replayed, seen);
    +                    let rss_rep = proc_kib("VmRSS:");
    +                    let hwm_rep = proc_kib("VmHWM:");
    +                    drop(replay);
    +                    opening.close().await;
    +                    assert_eq!(budget.used(), 0);
    +                    (rss_open, hwm_open, anon_open, rss_rep, hwm_rep)
    +                })
    +                .unwrap();
    +            drop(rt);
    +            let _ = std::fs::remove_dir_all(&dir_64);
    +
    +            let rss_delta_64 = rss_replay_64.saturating_sub(rss_before_64);
    +            let hwm_delta_64 = hwm_replay_64.saturating_sub(hwm_before_64);
    +            let anon_delta_64 = anon_during_64.saturating_sub(anon_before_64);
    +            eprintln!(
    +                "P1-A25 64MiB: before=(VmRSS={rss_before_64} KiB, VmHWM={hwm_before_64} KiB, RssAnon={anon_before_64} KiB) \
    +                 after_open=(VmRSS={rss_during_64} KiB, VmHWM={hwm_during_64} KiB, RssAnon={anon_during_64} KiB) \
    +                 during_replay=(VmRSS={rss_replay_64} KiB, VmHWM={hwm_replay_64} KiB) \
    +                 deltas=(VmRSS_replay=+{rss_delta_64} KiB, VmHWM=+{hwm_delta_64} KiB, RssAnon_open=+{anon_delta_64} KiB)"
    +            );
    +
    +            // 2. 1 MiB segment after freeing a 4 MiB mmap chunk (raises glibc's
    +            // dynamic mmap threshold above 1 MiB so `vec![0; 1 << 20]` is served
    +            // from the heap and memset-zeroed).
    +            let warm = vec![0x11u8; 4 << 20];
    +            std::hint::black_box(&warm);
    +            drop(warm);
    +            // Drain the 4 MiB brk heap chunk with an untouched dummy or measure a fresh 1 MiB `vec![0; 1 << 20]`
    +            // inside `Opening::start` + `Replay` on a 1 MiB segment:
    +            let geom_1 = Geometry::new(1 << 20).unwrap();
    +            let log_1 = LogId {
    +                geometry: geom_1,
    +                ..LOG
    +            };
    +            let start_1 = geom_1.segment_start(1).unwrap();
    +            let anchor_1 = Anchor::new_log(start_1);
    +            let rt1 = UringRuntime::new(&dir_1).unwrap();
    +            let env1 = rt1.env();
    +            rt1.block_on({
    +                let env1 = env1.clone();
    +                async move {
    +                    env1.disk().create_dir(DIR).await.unwrap();
    +                    env1.disk().sync_dir("").await.unwrap();
    +                    create(&env1, &log_1, &MemoryBudget::root("wal", Limit::Unlimited))
    +                        .await
    +                        .unwrap();
    +                }
    +            })
    +            .unwrap();
    +            let anon_before_1 = proc_kib("RssAnon:");
    +            let hwm_before_1 = proc_kib("VmHWM:");
    +            let (anon_replay_1, hwm_replay_1) = rt1
    +                .block_on(async move {
    +                    let cfg = Config {
    +                        log: log_1,
    +                        buffer_limit: 64 << 10,
    +                        budget: MemoryBudget::root("wal", Limit::Unlimited),
    +                    };
    +                    let opening =
    +                        Opening::start(env1, cfg, anchor_1, start_1, &mut |_| {}).await.unwrap();
    +                    let mut replay = opening.replay().unwrap();
    +                    while replay.next().await.unwrap().is_some() {}
    +                    let a = proc_kib("RssAnon:");
    +                    let h = proc_kib("VmHWM:");
    +                    drop(replay);
    +                    opening.close().await;
    +                    (a, h)
    +                })
    +                .unwrap();
    +            drop(rt1);
    +            let _ = std::fs::remove_dir_all(&dir_1);
    +            eprintln!(
    +                "P1-A25 1MiB: before=(RssAnon={anon_before_1} KiB, VmHWM={hwm_before_1} KiB) \
    +                 during_replay=(RssAnon={anon_replay_1} KiB, VmHWM={hwm_replay_1} KiB)"
    +            );
    +
    +            // While `Replay` still holds the live 64 MiB `segment` Vec in memory,
    +            // losing P1-A25's sparse-read saving makes `VmRSS` jump by >= 64 MiB
    +            // (~66,576 KiB); with `read_sparse`, live `VmRSS` grows by ~3 MiB.
    +            assert!(
    +                rss_delta_64 < 16 * 1024,
    +                "64 MiB sparse opening faulted in untouched zero pages: live VmRSS grew by {rss_delta_64} KiB (VmHWM={hwm_replay_64} KiB)"
    +            );
    +        }
    +
    +        #[cfg(not(target_os = "linux"))]
    +        {
    +            let env = new_env(9304);
    +            run(&env, |e| async move {
    +                let budget = MemoryBudget::root("wal", Limit::Bytes(4 << 20));
    +                let cfg = Config {
    +                    log: LOG,
    +                    buffer_limit: 64 << 10,
    +                    budget: budget.clone(),
    +                };
    +                let opening =
    +                    Opening::start(e, cfg, new_log(), new_log().redo, &mut |_| {}).await.unwrap();
    +                assert_eq!(budget.used(), io_memory(SMALL));
    +                opening.close().await;
    +                assert_eq!(budget.used(), 0);
    +            });
    +        }
    +    }
     }
    diff --git a/crates/wal/src/writer.rs b/crates/wal/src/writer.rs
    index 531a897..43ff159 100644
    --- a/crates/wal/src/writer.rs
    +++ b/crates/wal/src/writer.rs
    @@ -1408,6 +1408,7 @@ mod tests {
             fail_next_close: Rc<std::cell::Cell<bool>>,
             fail_sync_if_empty: Rc<std::cell::Cell<bool>>,
             fail_sync: Rc<std::cell::Cell<bool>>,
    +        tmp_creates: Rc<std::cell::Cell<u32>>,
             stopped: Rc<RefCell<Option<Probe>>>,
             late: Rc<RefCell<Vec<&'static str>>>,
         }
    @@ -1432,6 +1433,7 @@ mod tests {
                         fail_next_close: Rc::default(),
                         fail_sync_if_empty: Rc::default(),
                         fail_sync: Rc::default(),
    +                    tmp_creates: Rc::default(),
                         stopped: Rc::default(),
                         late: Rc::default(),
                     },
    @@ -1475,6 +1477,9 @@ mod tests {
                 self.sim.disk().create_dir(path).await
             }
             async fn create(&self, path: &str) -> columnite_sys::Result<FileId> {
    +            if path.ends_with(".tmp") {
    +                self.tmp_creates.set(self.tmp_creates.get() + 1);
    +            }
                 self.sim.disk().create(path).await
             }
             async fn open(&self, path: &str) -> columnite_sys::Result<FileId> {
    @@ -2022,4 +2027,144 @@ mod tests {
             }
             assert!((20..150).contains(&unfinished), "{unfinished}");
         }
    +
    +    /// Review Lens B adversarial test (Q7, Blocking Finding 1):
    +    /// When only one segment exists on disk (`oldest == ready == 1`) and an
    +    /// opening's open record fills its last 4 KiB block (`cut_end == segment_start(2)`),
    +    /// no segment can ever be removed ("The last existing segment always stays",
    +    /// and P1-A17: "If the log has nothing to free, because something else filled
    +    /// the disk, no checkpoint is taken for space and the reserve is kept").
    +    /// `wal.is_space_short()` must therefore be `false`, and an idle checkpointer
    +    /// loop must not trigger endless `create_segment` attempts on the full disk.
    +    #[test]
    +    fn review_b_space_short_false_and_no_endless_attempts_with_one_segment() {
    +        let fenv = FaultEnv::new(9301);
    +        let sim = fenv.sim.clone();
    +        sim.block_on(async move {
    +            let wal = open_new(&fenv.sim).await;
    +            for id in 0..29u64 {
    +                let end = append(&wal, id, 4096 - 24).await.unwrap();
    +                wal.wait_durable(end).await.unwrap();
    +            }
    +            wal.close().await.unwrap();
    +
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
    +            fenv.disk.tmp_creates.set(0);
    +
    +            // Reopen: the open record fills the last 4 KiB block of segment 1,
    +            // leaving `durable() == cut_end == segment_start(2)` with only segment 1 on disk.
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
    +            // Let `manage_segments` finish its initial startup creation attempt.
    +            fenv.sleep(Duration::from_millis(20)).await;
    +            let after_startup = fenv.disk.tmp_creates.get();
    +            assert_eq!(after_startup, 1);
    +            assert_eq!(wal.with(|s| (s.oldest(), s.ready())), (1, 1));
    +
    +            // Simulate 4 cycles of an idle checkpointer driven by `is_space_short()`.
    +            for _ in 0..4 {
    +                if wal.is_space_short() {
    +                    if wal.checkpoint(Vec::new).await.is_ok() {
    +                        let _ = wal.remove_below(Lsn::MAX).await;
    +                    }
    +                    fenv.sleep(Duration::from_secs(1)).await;
    +                }
    +            }
    +            let total_attempts = fenv.disk.tmp_creates.get();
    +            let short = wal.is_space_short();
    +            wal.close().await.unwrap();
    +
    +            assert!(
    +                !short && total_attempts == after_startup,
    +                "single-segment full log falsely reported is_space_short()={short} and repeated create_segment {total_attempts} times (startup={after_startup})"
    +            );
    +        })
    +        .unwrap();
    +    }
    +
    +    /// Review Lens B adversarial test (Q10, Non-blocking Finding 3):
    +    /// After a batch completes, `LogBuffer::complete` retains `batch.bytes` in
    +    /// `LogBuffer::spare` while `undurable` drops to 0. `Credit::grant` only
    +    /// reserves `undurable + 2 * outstanding`, forgetting `spare`, so live
    +    /// record-buffer allocations (`spare` + `buffer.bytes` + `WalGroup`) exceed
    +    /// the bytes reserved in `MemoryBudget` beyond `io_memory`.
    +    #[test]
    +    fn review_b_spare_batch_buffer_is_covered_by_memory_budget() {
    +        let env = new_env(9302);
    +        run(&env, |e| async move {
    +            let cfg = config(1 << 30);
    +            let budget = cfg.budget.clone();
    +            let opening = Opening::start(e.clone(), cfg, new_log(), new_log().redo, &mut |_| {})
    +                .await
    +                .unwrap();
    +            let wal = opening.into_wal();
    +            e.sleep(Duration::from_millis(50)).await;
    +
    +            // Batch 1 (48,000 B across two 24,000 B records): flushes and moves its
    +            // ~53 KiB buffer into `buffer.spare`.
    +            let rec_body = 24_000 - 24;
    +            let grp_bytes = 2 * HEADER.record_len(rec_body).unwrap();
    +            let c1 = wal.credit(grp_bytes).await.unwrap();
    +            let mut g1 = wal.begin(c1).unwrap();
    +            g1.append(&HEADER, &vec![0x11; rec_body]).unwrap();
    +            g1.append(&HEADER, &vec![0x11; rec_body]).unwrap();
    +            let end1 = g1.finish().last();
    +            wal.wait_durable(end1).await.unwrap();
    +
    +            // Group 2A (48,000 B): obtain credit and place synchronously without yielding
    +            // to the flusher yet, so `buffer.bytes` holds 48,000 B alongside `buffer.spare`.
    +            let c2a = wal.credit(grp_bytes).await.unwrap();
    +            let mut g2a = wal.begin(c2a).unwrap();
    +            g2a.append(&HEADER, &vec![0xAA; rec_body]).unwrap();
    +            g2a.append(&HEADER, &vec![0xAA; rec_body]).unwrap();
    +            let _ = g2a.finish();
    +
    +            // Group 2B (12,000 B): fits under `LIMIT` (49,152 + 16,112 <= 65,536), so
    +            // `credit` resolves on first poll without yielding to `flusher`.
    +            let b2 = 12_000 - 24;
    +            let mut fut_2b = Box::pin(wal.credit(HEADER.record_len(b2).unwrap()));
    +            let Poll::Ready(Ok(c2b)) = poll_once(&mut fut_2b) else {
    +                panic!("expected immediate grant within buffer limit");
    +            };
    +            let mut g2b = wal.begin(c2b).unwrap();
    +            g2b.append(&HEADER, &vec![0xBB; b2]).unwrap();
    +
    +            let (spare_cap, buf_cap) =
    +                wal.with(|s| (s.buffer.spare_capacity_for_test(), s.buffer.bytes_capacity_for_test()));
    +            let group_cap = g2b.group.bytes_capacity_for_test();
    +            let live_record_bytes = spare_cap + buf_cap + group_cap;
    +            let reserved_record_bytes = budget.used().saturating_sub(io_memory(SMALL));
    +
    +            drop(g2b);
    +            wal.close().await.unwrap();
    +
    +            assert!(
    +                live_record_bytes <= reserved_record_bytes,
    +                "live WAL record buffers ({live_record_bytes} B = spare {spare_cap} + buffer {buf_cap} + group {group_cap}) exceed MemoryBudget reservation ({reserved_record_bytes} B)"
    +            );
    +        });
    +    }
     }
    diff --git a/testing/sim/src/wal.rs b/testing/sim/src/wal.rs
    index 20a3dfd..5a944eb 100644
    --- a/testing/sim/src/wal.rs
    +++ b/testing/sim/src/wal.rs
    @@ -1726,4 +1726,162 @@ mod tests {
                 "checker accepted an incomplete tail group (`!first.open.is_empty()`) in both reads"
             );
         }
    +
    +    /// Review Lens B adversarial test (Q12, Blocking Finding 2):
    +    /// When a durable, acknowledged group (`g2` at `e2`, sector 3) is temporarily
    +    /// hidden in the OS page cache (`SimDisk::current`) across `sim.kill()` by an
    +    /// unsynced misdirected write while `SimDisk::durable` still holds intact `g2`,
    +    /// and the next `World::open(true)` fails at Step 6's `write_at` (`crash_after_io`
    +    /// in `SimDisk::begin`, writing ZERO bytes to `SimDisk` and never reaching Step 7),
    +    /// a subsequent power failure (`sim.crash()`) restores intact `g2` on disk.
    +    /// Because the failed opening never overwrote `verdict.end` (in fact wrote 0 bytes
    +    /// to `SimDisk`), `World` must NOT drop its demand `model.durable >= e2` or set
    +    /// `model.silent_loss = true` (which disables false-corruption detection).
    +    #[test]
    +    fn review_b_failed_opening_before_step7_does_not_drop_durable_demand() {
    +        let mut reproduced = false;
    +        for seed in 0..300u64 {
    +            let sim = SimEnv::new(seed, SimConfig::default());
    +            let world = silent_world(&sim);
    +            let (env, log) = (world.env.clone(), world.log);
    +            let e2 = sim
    +                .block_on({
    +                    let world = Rc::clone(&world);
    +                    async move {
    +                        env.sim.disk().create_dir("wal").await.unwrap();
    +                        env.sim.disk().sync_dir("").await.unwrap();
    +                        create(&env, &log, &MemoryBudget::root("wal", Limit::Unlimited))
    +                            .await
    +                            .unwrap();
    +                        let Opened::Log(wal) = world.open(false).await.unwrap() else {
    +                            panic!("expected open log");
    +                        };
    +                        env.sleep(Duration::from_millis(50)).await;
    +                        let hdr = RecordHeader {
    +                            rm: 9,
    +                            kind: 1,
    +                            ..RecordHeader::OPEN
    +                        };
    +                        // g1 (sector 2, file offset 8192..12288) and g2 (sector 3, 12288..16384):
    +                        // both acknowledged and durable in `SimDisk::durable`.
    +                        let mut last_ack = Lsn::ZERO;
    +                        for tag in [1u8, 2u8] {
    +                            let c = wal.credit(hdr.record_len(100).unwrap()).await.unwrap();
    +                            let mut grp = wal.begin(c).unwrap();
    +                            grp.append(&hdr, &[tag; 100]).unwrap();
    +                            let end = grp.finish().last();
    +                            wal.wait_durable(end).await.unwrap();
    +                            world.model.borrow_mut().groups.push(Group {
    +                                end,
    +                                records: vec![(end, 9, padded(vec![tag; 100]))],
    +                            });
    +                            world.acknowledge(end);
    +                            last_ack = end;
    +                        }
    +                        // Unacknowledged g3: flusher's `write_at` is misdirected, and its `fsync`
    +                        // hits `crash_after_io` before completing.
    +                        let base_io = env.sim.sim_disk().io_count();
    +                        env.sim.sim_disk().set_faults(DiskFaults {
    +                            misdirected_write_ppm: 1_000_000,
    +                            crash_after_io: Some(base_io + 2),
    +                            ..DiskFaults::default()
    +                        });
    +                        let c3 = wal.credit(hdr.record_len(100).unwrap()).await.unwrap();
    +                        let mut grp3 = wal.begin(c3).unwrap();
    +                        grp3.append(&hdr, &[3u8; 100]).unwrap();
    +                        let _ = grp3.finish();
    +                        env.sleep(Duration::from_millis(10)).await;
    +                        last_ack
    +                    }
    +                })
    +                .unwrap();
    +
    +            // Pick a seed where g3's unsynced write landed on sector 3 (g2's sector).
    +            let hit_g2 = sim
    +                .sim_disk()
    +                .injected()
    +                .iter()
    +                .any(|f| f.kind == FaultKind::MisdirectedWrite && f.landed == Some(3));
    +            if !hit_g2 {
    +                continue;
    +            }
    +            sim.kill();
    +            sim.sim_disk().set_faults(DiskFaults::default());
    +
    +            let v_before = sim
    +                .block_on({
    +                    let w = Rc::clone(&world);
    +                    async move { w.judge().await }
    +                })
    +                .unwrap()
    +                .unwrap();
    +            assert!(v_before.first.is_some() && !v_before.header && !v_before.proof);
    +
    +            // Cut off `World::open(true)` at Step 6's `write_at` (`SimDisk::begin` fails
    +            // with `SysError::Crashed`, so 0 bytes are written to `SimDisk`!).
    +            let n_segs = sim
    +                .block_on({
    +                    let env = world.env.clone();
    +                    async move { env.sim.disk().list("wal").await.unwrap().len() as u64 }
    +                })
    +                .unwrap();
    +            // In `Opening::start`: 1 (`list`) + 1 (`sync_dir`) + `n_segs` (`read_at`) + 1 (`rewrite` `write_at`).
    +            let cut_at_step6_write = sim.sim_disk().io_count() + 2 + n_segs + 1;
    +            sim.sim_disk().set_faults(DiskFaults {
    +                crash_after_io: Some(cut_at_step6_write),
    +                torn_ppm: 0,
    +                ..DiskFaults::default()
    +            });
    +            let res = sim
    +                .block_on({
    +                    let w = Rc::clone(&world);
    +                    async move { w.open(true).await }
    +                })
    +                .unwrap()
    +                .unwrap();
    +            assert!(matches!(res, Opened::NotNow));
    +
    +            // Power failure (`torn_ppm = 0`): pick seed where `SimDisk::crash` restores
    +            // `SimDisk::durable[3]` (intact `g2`) rather than the unsynced pending sector.
    +            sim.crash();
    +            sim.sim_disk().set_faults(DiskFaults::default());
    +
    +            let found_on_disk = sim
    +                .block_on({
    +                    let env = world.env.clone();
    +                    let anchor = world.model.borrow().anchor;
    +                    async move {
    +                        let cfg = Config {
    +                            log,
    +                            buffer_limit: 64 << 10,
    +                            budget: MemoryBudget::root("wal", Limit::Unlimited),
    +                        };
    +                        let mut reader = Reader::default();
    +                        let opening = Opening::start(env, cfg, anchor, anchor.redo, &mut |r| {
    +                            reader.record(log.geometry, r);
    +                        })
    +                        .await
    +                        .unwrap();
    +                        opening.close().await;
    +                        reader.groups.len()
    +                    }
    +                })
    +                .unwrap();
    +            if found_on_disk < 2 {
    +                continue;
    +            }
    +
    +            // Both `g1` and `g2` survived intact on disk and the failed opening wrote 0 bytes!
    +            reproduced = true;
    +            let m = world.model.borrow();
    +            assert!(
    +                m.durable >= e2 && !m.silent_loss,
    +                "seed {seed}: failed opening wrote 0 bytes to SimDisk and g2 ({e2:?}) is intact on disk, yet checker dropped model.durable to {:?} and set silent_loss={}",
    +                m.durable,
    +                m.silent_loss
    +            );
    +            break;
    +        }
    +        assert!(reproduced, "no seed in 0..300 hit the misdirected-onto-sector-3 + durable-win path");
    +    }
     }
    diff --git a/tools/columnitectl/src/wal.rs b/tools/columnitectl/src/wal.rs
    index c5d0995..da61ef3 100644
    --- a/tools/columnitectl/src/wal.rs
    +++ b/tools/columnitectl/src/wal.rs
    @@ -234,4 +234,72 @@ mod tests {
             f[20] ^= 1;
             assert!(dump(&f).starts_with("status: header checksum mismatch"));
         }
    +
    +    /// Review Lens B adversarial test (Q11): hostile segment inputs — a 24-byte
    +    /// minimum-length record with `flags::TXN` set and a valid CRC (shorter than
    +    /// `RECORD_HEADER + TXN_FIELDS = 40`), a segment header claiming 1 GiB at
    +    /// `k_max` over a truncated 4,160-byte slice, and an oversized record length
    +    /// cut off by EOF — must never panic, overflow, or loop in `Record::decode`,
    +    /// `LogScanner`, or `dump_wal`.
    +    #[test]
    +    fn review_b_hostile_segment_files_never_panic_or_loop() {
    +        use columnite_wal::record::{MAX_RECORD, RECORD_HEADER, RuleError, flags};
    +        use columnite_wal::scan::{Anchor, LogError, LogScanner};
    +
    +        let gib = Geometry::new(1 << 30).unwrap();
    +        let data_len = (1u64 << 30) - SEGMENT_HEADER as u64;
    +        let k_max = (u64::MAX / data_len) - 1;
    +        let big_log = LogId {
    +            cluster_id: [0x42; 16],
    +            timeline: 1,
    +            geometry: gib,
    +        };
    +        let hdr = SegmentHeader::new(big_log, k_max).unwrap();
    +        let mut hostile = hdr.encode();
    +
    +        // At offset 4096: valid 24-byte record (no room for 16-byte TXN fields!)
    +        // with `flags::TXN | flags::GROUP_END` set and a valid CRC.
    +        let at0 = hdr.first_lsn;
    +        let mut short_txn = vec![0u8; RECORD_HEADER];
    +        short_txn[..4].copy_from_slice(&(RECORD_HEADER as u32).to_le_bytes());
    +        short_txn[16] = 7; // rm
    +        short_txn[17] = 3; // kind
    +        short_txn[18..20].copy_from_slice(&(flags::TXN | flags::GROUP_END).to_le_bytes());
    +        let crc0 = stamp(Seed::new(&big_log), &mut short_txn, at0, 0, at0);
    +        hostile.extend_from_slice(&short_txn);
    +
    +        // At offset 4120: claims `MAX_RECORD` (32,768) bytes, but file ends 40 bytes later.
    +        let mut truncated = vec![0xFFu8; 40];
    +        truncated[..4].copy_from_slice(&(MAX_RECORD as u32).to_le_bytes());
    +        hostile.extend_from_slice(&truncated);
    +        assert_eq!(hostile.len(), 4160);
    +
    +        let text = dump(&hostile);
    +        assert!(text.contains("note: the file has 4160 bytes\n"), "{text}");
    +        assert!(
    +            text.contains("[transaction fields, which this format reserves]\n"),
    +            "{text}"
    +        );
    +        assert!(text.ends_with("records: 1\n"), "{text}");
    +
    +        // Also feed a full-sized 128 KiB segment holding the 24-byte `flags::TXN`
    +        // record into `LogScanner`: must return `Err(LogError::Rule { rule: ReservedTxn })`.
    +        let small_hdr = SegmentHeader::new(LOG, 1).unwrap();
    +        let mut full_seg = small_hdr.encode();
    +        let s_at0 = small_hdr.first_lsn;
    +        let _ = crc0;
    +        stamp(Seed::new(&LOG), &mut short_txn, s_at0, 0, s_at0);
    +        full_seg.extend_from_slice(&short_txn);
    +        full_seg.resize(LOG.geometry.segment_size(), 0);
    +
    +        let mut scanner = LogScanner::new(LOG, Anchor::new_log(s_at0)).unwrap();
    +        let err = scanner.segment(1, &full_seg, &mut |_| {}).unwrap_err();
    +        assert_eq!(
    +            err,
    +            LogError::Rule {
    +                at: s_at0,
    +                rule: RuleError::ReservedTxn,
    +            }
    +        );
    +    }
     }
  ──────
  5. Limits

  • cargo-fuzz (wal_scan): Could not run cargo +nightly fuzz run --fuzz-dir . wal_scan because no nightly toolchain or cargo-fuzz binary is installed on the host or inside the docker/test.sh container; audited testing/fuzz/fuzz_targets/wal_scan.rs directly and
  exercised crafted hostile byte inputs via unit tests and existing proptest suites.
  • Alternative allocators (jemalloc/mimalloc) for P1-A25: Measured real Linux resident memory under glibc (docker/test.sh); behavior under non-glibc allocators or custom MALLOC_MMAP_THRESHOLD_ values was deduced analytically rather than benchmarked across
  allocators.
  • Rule 1 & Rule 4 confirmation: Confirmed. Before and while writing these findings, I did not read docs/review/reports/, docs/review/audits/, commit messages, or commit diffs (git log, git show), did not modify any non-test production code, and did not commit or
  push.
````

## Disposition

On `ec2623c`, the latest code, the reviewer's three tests that failed still failed. The fixes are
on `phase1-close`.

| Finding | Outcome | Commit |
| --- | --- | --- |
| F1 checkpoints for space with nothing to free | Fixed as suggested: short of space needs a segment that a removal may take (below the current one and the last that exists) and room for the checkpoint. Existing tests that called the old signature check the last segment too. | `5e369c1` |
| F2A a failed opening relaxes the model | Fixed, differently from the suggestion. A write at the crash point no longer counts. But the reviewer's test did not show a write of 0 bytes: the opening rewrote the block below the damage and the crash came at its fsync. Writing at or past the reader's end is not the condition either, because an fsync of the segment makes damage that only the page cache held durable. The model now gives up the batch only after an fsync of the damaged segment or a write over the damage. The test of that rule follows it, and still requires that the log then opens. | `d654479` |
| F2B faults in `.tmp` files | Fixed: a lost or dropped write of zeros into a new segment's `.tmp` file excuses nothing, unless it covers the header's sector. | `d654479` |
| F2C files left in `wal/` | Fixed: after every opening, no `.tmp` file and one run of segments from what the opening keeps. | `d654479` |
| F3 the spare buffer and growth | Fixed after an EGM review (P1-A17): both record buffers are allocated and reserved once at the most one batch can hold, a checkpoint may pass the limit only by itself, and groups are allocated at their size. The limit is checked in debug builds; 10,000 seeds of `wal`, `storage`, `table` and `tree` ran with it. | `5e369c1` |
| F4 the sparse read and the allocator | Documented in P1-A25 with the reviewer's measurements; its Linux test is kept. No change to the read: the default segment is above glibc's largest `mmap` threshold. | `5e369c1` |
| F5.1 a second watcher | Fixed: several tasks may watch at once. | `5e369c1` |
| F5.2 timeline 0 | Not changed: the manifest accepts only timeline 1 (`crates/storage/src/manifest.rs`), and every segment must match the manifest's log. | |
| F5.3 dump-wal's buffer | Fixed: the read is sized from the file and never passes the cap. | `a8e6ec9` |

The reviewer's tests are kept under plain names. Two needed changes: the memory test now holds by
construction, and the opening test expects the two record buffers in the budget.
