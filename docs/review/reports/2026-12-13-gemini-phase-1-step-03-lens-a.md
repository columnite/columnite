# Phase 1 review, step 3 (write-ahead log), lens A, commit 192deb5

- **Reviewer:** Gemini 4 Carbon, high effort, run by the maintainer (`agy`)
- **Author model:** Claude Opus 5.5
- **Brief:** [step-03-wal.md](../phase-1/step-03-wal.md), lens A
- **Verdict:** reject. All findings were checked; what was done with each is under
  [Disposition](#disposition).

The report follows as pasted from the terminal, which wrapped its lines. The `git diff` of the
reviewer's tests, which the report printed, is reproduced from the checkout the review ran in. The
first version of the test `review_lens_a_independent_codec_and_sector_tear_subsets` did not end:
its loop could not reach 0 to 24 bytes before a segment's end, which the format skips. After an
hour the maintainer told the reviewer, who bounded the loop; the diff has that version.

````text
  S4 Code Review — Phase 1 Step 3: Write-Ahead Log (Lens A) 

  1. Verdict
  reject — three blocking defects found under docs/review/phase-1/step-03-wal.md:89-95 (in Q4, Q6, and Q12), each demonstrated by an adversarial test that fails on the unchanged code, plus three non-blocking findings (Q10, Q9, Q11).
  ──────
  2. Findings

  Finding 1 (Blocking — Q6 third question, Q4): Opening::replay rejects a healthy opened log with WalError::Corrupt(LogError::BadAnchor) (XX001) in the last block of segment k_max

  • Location: crates/wal/src/open.rs:267-276, crates/wal/src/scan.rs:67-80 (also crates/wal/src/writer.rs:326-332).
  • Severity: Blocking (Q6 third question = no, Q4 = no; "calling a healthy log corrupt, because then the database does not open", docs/review/phase-1/step-03-wal.md:7-8).
  • Scenario: Let k_max = (u64::MAX / data_len) - 1 be the highest addressable segment (crates/wal/src/segment.rs:124-131). A healthy log ending in [(k_max + 1) * data_len - 4096 ..= (k_max + 1) * data_len - 32] satisfies anchor.is_possible(geometry). Opening::start
  scans k_max, writes the 32-byte open record into k_max, pads the batch to opening.durable() == (k_max + 1) * data_len (crates/wal/src/open.rs:439-446), and returns Ok(opening). Calling opening.replay() builds Anchor { redo: self.redo, end: self.durable(), crc }
  (crates/wal/src/open.rs:267-271). Although Replay::read explicitly handles segment_start(k_max + 1) == None (crates/wal/src/open.rs:517-521), Anchor::is_possible requires geometry.segment_start(geometry.locate(self.end).0).is_some() (crates/wal/src/scan.rs:71),
  which is false for (k_max + 1) * data_len, so LogScanner::new returns Err(LogError::BadAnchor) (XX001). Likewise, Wal::checkpoint ending 0, 8, 16, or 24 bytes before k_max's end normalizes CheckpointEnd::end to (k_max + 1) * data_len (crates/wal/src/writer.rs:326),
  producing a checkpoint anchor that cannot be reopened.
  • Evidence: Test open::tests::review_lens_a_replay_after_opening_in_last_block_of_last_possible_segment fails on unchanged code (exit 101).
  • Suggested fix: In Anchor::is_possible (crates/wal/src/scan.rs:68-80), keep valid(self.redo) requiring an existing segment, and permit self.end at the exact post-k_max boundary (geometry.locate(at).1 == SEGMENT_HEADER && geometry.segment_start(geometry.
  locate(at).0 - 1).is_some()). A later Opening::start at end == (k_max + 1) * data_len then hits create_segment(k_max + 1) (crates/wal/src/open.rs:384) and cleanly returns WalError::DiskFull (53100) instead of XX001.
  Finding 2 (Blocking — Q4): segment::block_end disagrees with wal.md and LogBuffer::padding by 4 KiB at 8 and 16 bytes before an interior block boundary (and panics near Lsn::MAX)
  • Location: crates/wal/src/segment.rs:355-361 vs. crates/wal/src/buffer.rs:224-227, crates/wal/src/buffer.rs:321-329; caller at crates/storage/src/store/checkpointer.rs:225.
  • Severity: Blocking (Q4 = no).
  • Scenario: segment::block_end(lsn) claims "The cut that makes a record durable fills the rest of its block, so a log that ended at lsn and has not grown since has its insert position here", returning lsn.get().next_multiple_of(4096). Per
  docs/format/wal.md:166-167 and LogBuffer::padding (crates/wal/src/buffer.rs:325-327), when 8 or 16 bytes (< RECORD_HEADER = 24) remain before an interior 4 KiB boundary, no filler fits, so cut() pads with 4104 or 4112 bytes to the next 4 KiB boundary
  (next_multiple_of(4096) + 4096). When a checkpoint record ends 8 or 16 bytes before a block boundary, checkpointer.rs:225 sets t.last_end = block_end(anchor.end) — 4 KiB below wal.insert_position(). The checkpointer immediately treats an idle database as dirty
  (position > t.last_end at checkpointer.rs:207, 263, 276, 296), arming background timers while idle (violating P1-A26) and writing a redundant checkpoint and manifest on timer expiry or Store::close(). In addition, next_multiple_of(4096) panics on u64 overflow for
  lsn > u64::MAX - 4095.
  • Evidence: Test segment::tests::review_lens_a_block_end_matches_cut_at_every_block_offset fails on unchanged code at left = 8 (Lsn(131072) != Lsn(135168), exit 101).
  • Suggested fix: Match LogBuffer::padding with saturating arithmetic (normal LSNs are never < 32 bytes before a segment end):
    let block = crate::buffer::BLOCK as u64;
    let rem = (block - lsn.get() % block) % block;
    let add = if rem > 0 && rem < crate::record::RECORD_HEADER as u64 { rem + block } else { rem };
    Lsn::new(lsn.get().saturating_add(add))
  Finding 3 (Blocking — Q12): Scenario wal accepts (a) leaked incomplete atomic groups at the log tail and (b) writes or segment removals before Opening::start rejects a corrupt log
  • Location: testing/sim/src/wal.rs:272-298, testing/sim/src/wal.rs:579-612, testing/sim/src/wal.rs:624, testing/sim/src/wal.rs:671.
  • Severity: Blocking (Q12 first question = yes; "for 12, a violation the scenario is meant to find and accepts", docs/review/phase-1/step-03-wal.md:94).
  • Scenario:
      1. Atomicity (Q2/Q6): Reader::record (testing/sim/src/wal.rs:282-298) buffers records with group_end == false in Reader::open. World::open checks only &first.groups in self.check(...) (testing/sim/src/wal.rs:612) without asserting first.open.is_empty(), and
      compares second == first (testing/sim/src/wal.rs:624). If both LogScanner and Replay leak an incomplete tail group, second.open == first.open holds and the scenario passes.
      2. No mutation before corruption is ruled out (Q6 second question): World::open snapshots before = writes() (testing/sim/src/wal.rs:580), yet when Opening::start returns Err(WalError::Corrupt(_)) (testing/sim/src/wal.rs:598-603) — or Err(WalError::Stopped |
      DiskFull) while verdict.header || verdict.proof is true (testing/sim/src/wal.rs:584-596) — it never checks writes() == before or that .wal segment files were not removed, and run_counted immediately breaks (testing/sim/src/wal.rs:1138). Also, when self.silent
      is true, World::check checks only opening.end() >= end (testing/sim/src/wal.rs:671) rather than opening.end() == verdict.end.
  • Evidence: Test wal::tests::review_lens_a_checker_rejects_incomplete_tail_groups fails on unchanged code (exit 101); code trace at testing/sim/src/wal.rs:580-604.
  • Suggested fix: Assert first.open.is_empty() before self.check; snapshot existing .wal segment numbers before Opening::start and verify writes() == before and unchanged .wal files whenever verdict.header || verdict.proof holds; assert opening.end() == verdict.end
  when self.silent is true.
  Finding 4 (Non-blocking — Q10): Kept::narrow retains unreserved heap capacity when from == self.from
  • Location: crates/wal/src/open.rs:158-169, crates/wal/src/open.rs:350-359.
  • Severity: Non-blocking (Q10 budget accounting; rule M6).
  • Scenario: If an incomplete multi-record group spans most of Segment 1 (e.g., ~64 MiB) and ends as a torn tail at the start of Segment 2 while spare Segment 3+ exist, Kept::narrow on Segment 2 sees from == self.from, truncates kept.bytes to 4096 without calling
  shrink_to_fit() (crates/wal/src/open.rs:161-167), and memory.try_resize(needed) shrinks the budget reservation to fixed + kept.bytes.len() (4096), holding ~64 MiB of dirty unreserved heap memory across remaining segment scans and rewrites.
  • Evidence: Test open::tests::review_lens_a_kept_narrow_releases_capacity_when_shrinking_reservation fails on unchanged code (1044480 unreserved bytes retained, exit 101).
  • Suggested fix: Move self.bytes.shrink_to_fit(); outside if from > self.from whenever self.bytes.capacity() > self.bytes.len().
  Finding 5 (Non-blocking — Q9 interface hardening): pub async fn read_sparse leaves into.len() == len on Err or cancellation

  • Location: crates/sys/src/io.rs:120-122, crates/sys/src/io.rs:134-158.
  • Severity: Non-blocking (no WAL caller ignores Err: crates/wal/src/files.rs:183, crates/wal/src/open.rs:346, open.rs:489-494, 527).
  • Scenario: read_sparse sets *into = vec![0; len] upfront (crates/sys/src/io.rs:135). Unlike read_all (where into.len() == done < len on error), into already has the full requested length len ([partial_prefix, 0..0]) after an Err or dropped future, so a future
  caller inspecting into after an error could mistake a half-filled buffer for a whole zero-tailed file.
  • Suggested fix: Set *into = Vec::new();, populate a local let mut out = vec![0; len];, and assign *into = out; only before Ok(()).
  Finding 6 (Non-blocking — Q11): Direct Record::decode near Lsn::MAX overflows u64 in Record::end()

  • Location: crates/wal/src/record.rs:281-284.
  • Severity: Non-blocking (unreachable through LogScanner or dump-wal because SegmentHeader::decode enforces first_lsn.checked_add(data_len).is_some() at crates/wal/src/segment.rs:237-241).
  • Scenario: Record::decode and Record::end are pub; decoding a valid 24-byte record at start = Lsn::MAX and calling record.end() evaluates self.start.get() + self.bytes.len() as u64, overflowing u64.
  • Suggested fix: Reject start.get().checked_add(len as u64).is_none() in Record::decode_Prefix/Record::decode or use saturating_add.
  ──────
  3. Answers

  • Q1: yes — SegmentHeader (crates/wal/src/segment.rs:198-279, crates/wal/src/files.rs:178-195), Record (record.rs:58-69, 134-212, 237-407), and LogBuffer (crates/wal/src/buffer.rs:244-345) match every offset, size, little-endian field, filler/padding rule, < 32-
  byte segment-end zero tail, and test vector of docs/format/wal.md:36-171, verified byte-for-byte against a clean-room writer/CRC32C (scan::tests::review_lens_a_independent_codec_and_sector_tear_subsets).
  • Q2: yes — LogBuffer pads cuts to 4 KiB blocks (crates/wal/src/buffer.rs:321-329), LogScanner withholds records until group_end and stops cleanly on torn tail batches (crates/wal/src/scan.rs:309-458), and Opening::start rewrites/fsyncs unverified blocks before
  writing a random-nonce open record in a separate batch (crates/wal/src/open.rs:371-448, crates/wal/src/crashsim.rs:174-456).
  • Q3: yes (first), no (second) — read_chain, 8-byte-stepped look_ahead, and Anchor checks (scan.rs:329-351, 419-430, 450-455) report LogError::Lost or BadAnchor whenever any byte at >= R of an earlier batch is damaged, lost, or misdirected and any single record of
  a later batch survives; only 32-bit CRC32C collisions, bytes < R, and unused < 32-byte segment tails are outside detection, all named in docs/format/wal.md:231-245.
  • Q4: no — Blocking: segment::block_end (crates/wal/src/segment.rs:359-361) disagrees by 4 KiB with LogBuffer::padding (crates/wal/src/buffer.rs:321-329) at 8 and 16 bytes before a block's end, and positions 0, 8, 16, and 24 bytes before segment k_max's end
  normalize to (k_max + 1) * data_len in Opening::start and Wal::checkpoint (crates/wal/src/open.rs:439-446, crates/wal/src/writer.rs:326) but are rejected as BadAnchor by Anchor::is_possible (crates/wal/src/scan.rs:68-80).
  • Q5: yes (first), no (second) — durable advances only after write_all and fsync succeed on segments whose creation sync_dired "wal" (files.rs:61-65, 121-127, crates/wal/src/writer.rs:499-515); any write, fsync, or sync_dir failure latches state.error, skips
  complete(batch), refuses waiters, and halts flusher I/O before the next transfer via Wal::file (writer.rs:138-140, 466-476, 504-511, crates/sys/src/io.rs:46-49).
  • Q6: no (yes to first, no to second, no to third) — Blocking on third: Opening::start syncs "wal", scans all segments before rewrite+fsync, removes only < keep.min(first) afterwards, and writes/fsyncs the open record before returning (open.rs:325-389, 393-448),
  leaving corrupt logs untouched and page-cache data durable; however, Opening::replay (crates/wal/src/open.rs:267-276) fails with WalError::Corrupt(LogError::BadAnchor) after a valid opening in the last 4 KiB block of k_max (Finding 1).
  • Q7: yes — Credit (credit.rs:43-67, 190-249, 277-297, 323-349) preserves ΔH ≤ charge across segment-end fillers, holds RESERVE = 144 KiB covering an overlapping checkpoint + 25 one-block openings + 2 checkpoints (except a < 168 KiB single-segment test log with
  nothing to free), gates creation retries via full/failed_at, and resumes on space_freed() (crates/wal/src/writer.rs:584-620).
  • Q8: no (first), yes (second and third), no (fourth) — .tmp segment creation (crates/wal/src/files.rs:48-127) and lowest-first removal (crates/wal/src/files.rs:199-209, crates/wal/src/open.rs:376-379, writer.rs:346-348, 626-637) leave no gap, unopenable state, or
  permanent .tmp; Request, DurableWaiter, and Checkpointing clean up on drop while all I/O runs in owned tasks (writer.rs:496-562, 669-713); State::update wakes all waiters (crates/wal/src/writer.rs:110-156); and Wal::close joins tasks and closes every handle
  (crates/wal/src/writer.rs:434-463).
  • Q9: yes (first), no (second, for WAL callers) — read_sparse (crates/sys/src/io.rs:126-159) produces identical bytes and SysError::Io results to read_all (crates/sys/src/io.rs:74-101) across short reads, intra-block ends, mid-read truncation, and non-zero offset;
  WAL callers always abort on Err (crates/wal/src/files.rs:183, open.rs:346, 492-494, 527), though pub async fn read_sparse leaves into.len() == len on error (Finding 5).
  • Q10: no (look-ahead), yes (glibc threshold), no (budget & test coverage) — On Linux (UringRuntime), look_ahead (crates/wal/src/scan.rs:423-429) only reads untouched mmap pages (64 MiB sparse open: RssAnon 396 -> 420 kB, VmHWM 5972 -> 8504 kB), whereas a 1 MiB
  segment after a 4 MiB heap warm-up falls below glibc's <= 32 MiB M_MMAP_THRESHOLD and memsets brk memory (RssAnon 1420 -> 2468 kB, +1048 kB); Kept::narrow leaks unreserved capacity when from == self.from (crates/wal/src/open.rs:158-169, Finding 4); and no existing
  test checks RSS/HWM.
  • Q11: no (for SegmentHeader, LogScanner, dump-wal; minor direct Record::end overflow at Lsn::MAX) — SegmentHeader::decode (crates/wal/src/segment.rs:217-254), LogScanner (crates/wal/src/scan.rs:266-458), and dump_wal/read_file (tools/columnitectl/src/wal.rs:31-76,
  tools/columnitectl/src/lib.rs:41, 540-550, capped at 1 GiB + 1) do not panic, loop, or allocate unboundedly (only direct Record::decode(..., Lsn::MAX) + Record::end() overflows at crates/wal/src/record.rs:283, Finding 6); remaining writer panics
  (record.rs:171, 205, buffer.rs:115, 178, 245, 302, credit.rs:35, 157, 269, 294, writer.rs:265, 312, 331, 474, 659, 785) guard internal invariants/caller contracts per rule C4.
  • Q12: yes (first — Blocking), yes (second and third) — Blocking on first: testing/sim/src/wal.rs misses leaked incomplete tail groups (testing/sim/src/wal.rs:612, 624) and writes/removals before Opening::start rejects a corrupt log (testing/sim/src/wal.rs:580-604,
  Finding 3); SQLSTATE mappings (crates/wal/src/error.rs:92-105, crates/wal/src/scan.rs:538-545) are accurate, and WalError::DiskFull leaves logical log state unchanged (crates/wal/src/files.rs:70-75, crates/wal/src/open.rs:384, writer.rs:219-230, 306-325).
  ──────
  4. Tests

  Suite & Fuzz Runs
  • cargo run -q -p columnite-sim --profile sim -- wal --from 0 --seeds 100000: wal: 100000 seeds from 0, 0 failed (exit 0).
  • COLUMNITE_TARGET_VOLUME=columnite-target-review-03 sh docker/test.sh cargo nextest run --no-fail-fast -p columnite-wal -p columnite-sys -p columnite-sim: Summary [ 61.699s] 347 tests run: 343 passed (1 slow), 4 failed, 6 skipped (exit 100; only the 4 defect-
  exposing tests below failed).
  • cd testing/fuzz && cargo +nightly fuzz run --fuzz-dir . wal_scan -- -max_total_time=15: Done 23120 runs in 16 second(s) (exit 0).
  Deliberate Bugs Named in docs/review/phase-1/step-03-wal.md:117-119

  1. read_sparse copies only if block[0] != 0 (crates/sys/src/io.rs:151): Caught by io::tests::a_sparse_read_gives_the_same_bytes and io::tests::review_lens_a_read_sparse_mid_read_shrink_and_short_unaligned_reads (test result: FAILED. 2 passed; 2 failed, exit 101;
  reverted).
  2. read_sparse computes let at = i * ALIGN; without done (crates/sys/src/io.rs:152): Caught by io::tests::a_sparse_read_gives_the_same_bytes and io::tests::review_lens_a_read_sparse_mid_read_shrink_and_short_unaligned_reads (test result: FAILED. 2 passed; 2 failed,
  exit 101; reverted).
  3. Credit::cancel calls self.release(charge) twice (crates/wal/src/credit.rs:280): Caught by credit::tests::cancelled_requests_return_everything and credit::tests::s4_extremes_and_cancellation_accounting (panicked at crates/wal/src/credit.rs:294:13: WAL credit
  returned twice, test result: FAILED. 23 passed; 2 failed, exit 101; reverted).
  Adversarial Tests Added

  1. open::tests::review_lens_a_replay_after_opening_in_last_block_of_last_possible_segment (crates/wal/src/open.rs)
      • Tries: Opens a valid log ending in the last 4 KiB block of segment k_max via Opening::start, then calls opening.replay().
      • Unchanged code (FAILS, exit 101):
        Opening::replay falsely called a healthy opened log corrupt: Corrupt(BadAnchor(Anchor { redo: Lsn(18446744073709535168), end: Lsn(18446744073709535232), crc: 48654095 }))
        test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 150 filtered out; finished in 0.00s
      • Temporary fix in crates/wal/src/scan.rs:79 (reverted): test open::tests::review_lens_a_replay_after_opening_in_last_block_of_last_possible_segment ... ok (exit 0).
  2. segment::tests::review_lens_a_block_end_matches_cut_at_every_block_offset (crates/wal/src/segment.rs)
      • Tries: Compares segment::block_end(rec_end) against LogBuffer::position() after cutting batches ending 0, 8, 16, 24, 32, 40 bytes before a 4 KiB block boundary.
      • Unchanged code (FAILS, exit 101):
        assertion `left == right` failed: left=8 bytes before block end: segment::block_end(Lsn(131064)) != post-cut insert position Lsn(135168)
          left: Lsn(131072)
         right: Lsn(135168)
        test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 150 filtered out; finished in 0.00s

      • Temporary fix in crates/wal/src/segment.rs:359-361 (reverted): test segment::tests::review_lens_a_block_end_matches_cut_at_every_block_offset ... ok (exit 0).
  3. wal::tests::review_lens_a_checker_rejects_incomplete_tail_groups (testing/sim/src/wal.rs)
      • Tries: Feeds an unclosed tail record (group_end == false) into both first and second Reader instances and verifies that world.check(&first.groups, ...) + second == first rejects it.
      • Unchanged code (FAILS, exit 101):
        checker accepted an incomplete tail group (`!first.open.is_empty()`) in both reads
        test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 41 filtered out; finished in 0.01s
  4. open::tests::review_lens_a_kept_narrow_releases_capacity_when_shrinking_reservation (crates/wal/src/open.rs)
      • Tries: Populates Kept across a 1 MiB segment, then narrows until to start1 + 4096 with from == self.from and checks kept.bytes.capacity().
      • Unchanged code (FAILS, exit 101):
        Kept::narrow left 1044480 bytes of unreserved heap capacity after shrinking to 4096 bytes
        test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 150 filtered out; finished in 0.01s

      • Temporary fix in crates/wal/src/open.rs:165 (reverted): test open::tests::review_lens_a_kept_narrow_releases_capacity_when_shrinking_reservation ... ok (exit 0).
  5. io::tests::review_lens_a_read_sparse_mid_read_shrink_and_short_unaligned_reads (crates/sys/src/io.rs)
      • Tries: Compares read_sparse vs read_all across non-zero offset, intra-block end, last-byte-only non-zero blocks, scripted short reads/sub-block stalls, and mid-read file truncation.
      • Unchanged code (PASSES, exit 0): test io::tests::review_lens_a_read_sparse_mid_read_shrink_and_short_unaligned_reads ... ok.
      • Mutation (crates/sys/src/io.rs:151: if block[0] != 0, reverted) (FAILS, exit 101):
        thread 'io::tests::review_lens_a_read_sparse_mid_read_shrink_and_short_unaligned_reads' panicked at crates/sys/src/io.rs:404:13:
        assertion `left == right` failed
        test result: FAILED. 2 passed; 2 failed; 0 ignored; 0 measured; 84 filtered out; finished in 0.09s
  6. scan::tests::review_lens_a_independent_codec_and_sector_tear_subsets (crates/wal/src/scan.rs)
      • Tries: Compares a clean-room writer/CRC32C from wal.md byte-for-byte with LogBuffer across 0..=40 bytes before block/segment ends; tests all 256 lost 512-byte sector subsets of a 4 KiB batch + torn open record; verifies LogError::Lost when only one +8-
      aligned later-batch record survives.
      • Unchanged code (PASSES, exit 0): test scan::tests::review_lens_a_independent_codec_and_sector_tear_subsets ... ok (0.30s).
      • Mutation (crates/wal/src/scan.rs:423: .step_by(16) instead of .step_by(RECORD_ALIGN), reverted) (FAILS, exit 101):
        sector 0: expected LogError::Lost from odd-8-byte look-ahead record, got Ok((LogEnd { end: Lsn(131072), prev_crc: 2638314471, durable: Lsn(131072) }, [[1, 0, 0, 0, 0, 0, 0, 0]]))
        test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 150 filtered out; finished in 0.19s
  7. open::tests::review_lens_a_kill_and_crash_at_every_io_with_unsynced_page_cache (crates/wal/src/open.rs)
      • Tries: Kills a writer leaving an unsynced multi-segment batch in OS page cache, cuts Opening::start after every single I/O (1..=N) with 50% torn writes, immediately triggers power loss (env.crash()), and verifies every group reported by a completed opening
      survives.
      • Unchanged code (PASSES, exit 0): test open::tests::review_lens_a_kill_and_crash_at_every_io_with_unsynced_page_cache ... ok (0.04s).
      • Mutation (crates/wal/src/open.rs:372: if false { rewrite(...).await?; }, reverted) (FAILS, exit 101):
        thread 'open::tests::review_lens_a_kill_and_crash_at_every_io_with_unsynced_page_cache' panicked at crates/wal/src/open.rs:639:17:
        called `Result::unwrap()` on an `Err` value: Corrupt(Lost { end: Lsn(180224), proof: Lsn(311296) })
        test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 150 filtered out; finished in 0.02s
  Full Source of Added Tests (git diff)
    diff --git a/crates/sys/src/io.rs b/crates/sys/src/io.rs
    index acd2df3..4ede3e4 100644
    --- a/crates/sys/src/io.rs
    +++ b/crates/sys/src/io.rs
    @@ -268,4 +268,174 @@ mod tests {
                 .unwrap();
             }
         }
    +
    +    /// Wraps a [`Disk`] to script short reads, single sub-block stalls, and
    +    /// mid-read file truncation after the first `read_at` completes.
    +    struct ShrinkAndShortDisk<D> {
    +        inner: D,
    +        reads: std::cell::Cell<u32>,
    +        shrink_after_first: Option<u64>,
    +        scripted_max: Vec<usize>,
    +    }
    +
    +    impl<D: Disk> Disk for ShrinkAndShortDisk<D> {
    +        async fn create_dir(&self, path: &str) -> crate::Result<()> {
    +            self.inner.create_dir(path).await
    +        }
    +        async fn create(&self, path: &str) -> crate::Result<FileId> {
    +            self.inner.create(path).await
    +        }
    +        async fn open(&self, path: &str) -> crate::Result<FileId> {
    +            self.inner.open(path).await
    +        }
    +        async fn close(&self, file: FileId) -> crate::Result<()> {
    +            self.inner.close(file).await
    +        }
    +        async fn read_at(
    +            &self,
    +            file: FileId,
    +            offset: u64,
    +            buf: AlignedBuf,
    +        ) -> (crate::Result<usize>, AlignedBuf) {
    +            let idx = self.reads.get() as usize;
    +            self.reads.set(self.reads.get() + 1);
    +            let (res, back) = self.inner.read_at(file, offset, buf).await;
    +            let res = res.map(|n| {
    +                self.scripted_max
    +                    .get(idx)
    +                    .copied()
    +                    .map_or(n, |cap| n.min(cap))
    +            });
    +            if idx == 0
    +                && let Some(new_len) = self.shrink_after_first
    +            {
    +                self.inner.set_len(file, new_len).await.unwrap();
    +            }
    +            (res, back)
    +        }
    +        async fn write_at(
    +            &self,
    +            file: FileId,
    +            offset: u64,
    +            buf: AlignedBuf,
    +        ) -> (crate::Result<usize>, AlignedBuf) {
    +            self.inner.write_at(file, offset, buf).await
    +        }
    +        async fn fsync(&self, file: FileId) -> crate::Result<()> {
    +            self.inner.fsync(file).await
    +        }
    +        async fn set_len(&self, file: FileId, len: u64) -> crate::Result<()> {
    +            self.inner.set_len(file, len).await
    +        }
    +        async fn allocate(&self, file: FileId, offset: u64, len: u64) -> crate::Result<()> {
    +            self.inner.allocate(file, offset, len).await
    +        }
    +        async fn len(&self, file: FileId) -> crate::Result<u64> {
    +            self.inner.len(file).await
    +        }
    +        async fn remove(&self, path: &str) -> crate::Result<()> {
    +            self.inner.remove(path).await
    +        }
    +        async fn rename(&self, from: &str, to: &str) -> crate::Result<()> {
    +            self.inner.rename(from, to).await
    +        }
    +        async fn list(&self, dir: &str) -> crate::Result<Vec<String>> {
    +            self.inner.list(dir).await
    +        }
    +        async fn sync_dir(&self, dir: &str) -> crate::Result<()> {
    +            self.inner.sync_dir(dir).await
    +        }
    +    }
    +
    +    /// Adversarial test (Q9): compares `read_sparse` and `read_all` across
    +    /// non-zero `offset`, unaligned range end inside a block, blocks whose only
    +    /// non-zero byte is the last byte, scripted short reads + sub-block stalls,
    +    /// and a file truncated mid-read (both to a block boundary and intra-block).
    +    #[test]
    +    fn review_lens_a_read_sparse_mid_read_shrink_and_short_unaligned_reads() {
    +        let env = SimEnv::new(4242, SimConfig::default());
    +        let e = env.clone();
    +        env.block_on(async move {
    +            let base = e.disk();
    +            let f = base.create("sparse.bin").await.unwrap();
    +            let total = 8 * ALIGN;
    +            let mut raw = vec![0u8; total];
    +            // Block 2 (at offset 2 * ALIGN): only its very last byte is non-zero.
    +            raw[3 * ALIGN - 1] = 0xE1;
    +            // Block 4: all zero.
    +            // Block 5: first and middle bytes non-zero.
    +            raw[5 * ALIGN] = 0xA5;
    +            raw[5 * ALIGN + 2048] = 0x5A;
    +            // Block 7: only the final byte of the unaligned read range is non-zero.
    +            let offset = 2 * ALIGN as u64;
    +            let req_len = 5 * ALIGN + 313; // ends inside block 7 at 7 * ALIGN + 313
    +            raw[7 * ALIGN + 312] = 0x7F;
    +            let (w, _) = write_all(base, &|| Ok(f), &|e| e, 0, AlignedBuf::from_slice(&raw)).await;
    +            w.unwrap();
    +            base.set_len(f, (7 * ALIGN + 313) as u64).await.unwrap();
    +
    +            // 1. Non-zero offset, unaligned end, short reads + one sub-block stall (512 B).
    +            let script = vec![ALIGN, 512, 2 * ALIGN + 777, ALIGN, 512, 4 * ALIGN];
    +            let d_all = ShrinkAndShortDisk {
    +                inner: base.clone(),
    +                reads: std::cell::Cell::new(0),
    +                shrink_after_first: None,
    +                scripted_max: script.clone(),
    +            };
    +            let d_sparse = ShrinkAndShortDisk {
    +                inner: base.clone(),
    +                reads: std::cell::Cell::new(0),
    +                shrink_after_first: None,
    +                scripted_max: script,
    +            };
    +            let (mut io_a, mut io_s) = (
    +                AlignedBuf::zeroed(3 * ALIGN),
    +                AlignedBuf::zeroed(3 * ALIGN),
    +            );
    +            let (mut got_all, mut got_sparse) = (vec![0xFF; 19], vec![0xEE; 23]);
    +            assert_eq!(
    +                read_all(&d_all, f, offset, req_len, &mut io_a, &mut got_all).await,
    +                Ok(())
    +            );
    +            assert_eq!(
    +                read_sparse(&d_sparse, f, offset, req_len, &mut io_s, &mut got_sparse).await,
    +                Ok(())
    +            );
    +            assert_eq!(got_sparse, got_all);
    +            assert_eq!(got_sparse, &raw[2 * ALIGN..7 * ALIGN + 313]);
    +
    +            // 2. File shrinks mid-read (between `len` check / first `read_at` and second `read_at`),
    +            // both to a block boundary (`3 * ALIGN`) and inside a block (`3 * ALIGN + 137`).
    +            for shrunk_to in [3 * ALIGN as u64, (3 * ALIGN + 137) as u64] {
    +                let (w, _) =
    +                    write_all(base, &|| Ok(f), &|e| e, 0, AlignedBuf::from_slice(&raw)).await;
    +                w.unwrap();
    +                base.set_len(f, (7 * ALIGN + 313) as u64).await.unwrap();
    +                assert_eq!(base.len(f).await.unwrap(), (7 * ALIGN + 313) as u64);
    +                let d_s = ShrinkAndShortDisk {
    +                    inner: base.clone(),
    +                    reads: std::cell::Cell::new(0),
    +                    shrink_after_first: Some(shrunk_to),
    +                    scripted_max: vec![2 * ALIGN],
    +                };
    +                let r_sparse =
    +                    read_sparse(&d_s, f, 0, 6 * ALIGN, &mut io_s, &mut got_sparse).await;
    +
    +                let (w, _) =
    +                    write_all(base, &|| Ok(f), &|e| e, 0, AlignedBuf::from_slice(&raw)).await;
    +                w.unwrap();
    +                base.set_len(f, (7 * ALIGN + 313) as u64).await.unwrap();
    +                let d_a = ShrinkAndShortDisk {
    +                    inner: base.clone(),
    +                    reads: std::cell::Cell::new(0),
    +                    shrink_after_first: Some(shrunk_to),
    +                    scripted_max: vec![2 * ALIGN],
    +                };
    +                let r_all = read_all(&d_a, f, 0, 6 * ALIGN, &mut io_a, &mut got_all).await;
    +                assert_eq!(r_sparse, Err(SysError::Io), "shrunk_to={shrunk_to}");
    +                assert_eq!(r_sparse, r_all, "shrunk_to={shrunk_to}");
    +            }
    +        })
    +        .unwrap();
    +    }
     }
    diff --git a/crates/wal/src/open.rs b/crates/wal/src/open.rs
    index c06d568..a639465 100644
    --- a/crates/wal/src/open.rs
    +++ b/crates/wal/src/open.rs
    @@ -1542,4 +1542,225 @@ mod tests {
             }
             assert!(errors >= 36 && dropped == 3, "{errors} {dropped}");
         }
    +
    +    /// Adversarial test (Q4, Q6): a healthy log ending in the last 4 KiB block
    +    /// of the last addressable segment `k_max` opens cleanly via `Opening::start`,
    +    /// which writes the open record and pads the batch to `(k_max + 1) * data_len`.
    +    /// `Opening::replay()` must then return the first read's groups rather than
    +    /// falsely rejecting its own open-record anchor with `WalError::Corrupt`.
    +    #[test]
    +    fn review_lens_a_replay_after_opening_in_last_block_of_last_possible_segment() {
    +        let env = SimEnv::new(8080, SimConfig::default());
    +        run(&env, |e| async move {
    +            e.disk().create_dir(DIR).await.unwrap();
    +            e.disk().sync_dir("").await.unwrap();
    +
    +            let d = SMALL.data_len();
    +            let k_max = (u64::MAX / d) - 1;
    +            let last_normal = (k_max + 1) * d - 32;
    +            let ckpt_at = last_normal - 32; // 64 bytes before segment `k_max` ends
    +
    +            let mut seg_bytes = crate::segment::SegmentHeader::new(LOG, k_max)
    +                .unwrap()
    +                .encode();
    +            seg_bytes.resize(SMALL.segment_size(), 0);
    +            let mut ckpt_rec = Vec::new();
    +            RecordHeader::CHECKPOINT
    +                .append_to(&[0xCC; 8], &mut ckpt_rec)
    +                .unwrap();
    +            let ckpt_crc = crate::record::stamp(
    +                crate::record::Seed::new(&LOG),
    +                &mut ckpt_rec,
    +                Lsn::new(ckpt_at),
    +                0,
    +                Lsn::new(ckpt_at),
    +            );
    +            let off = SMALL.locate(Lsn::new(ckpt_at)).1;
    +            seg_bytes[off..off + 32].copy_from_slice(&ckpt_rec);
    +
    +            let seg_path = path(k_max);
    +            let file = e.disk().create(&seg_path).await.unwrap();
    +            let (w, _) = write_all(
    +                e.disk(),
    +                &|| Ok(file),
    +                &failed("write", &seg_path),
    +                0,
    +                AlignedBuf::from_slice(&seg_bytes),
    +            )
    +            .await;
    +            w.unwrap();
    +            e.disk().fsync(file).await.unwrap();
    +            e.disk().close(file).await.unwrap();
    +            e.disk().sync_dir(DIR).await.unwrap();
    +
    +            let anchor = Anchor {
    +                redo: Lsn::new(ckpt_at),
    +                end: Lsn::new(last_normal),
    +                crc: ckpt_crc,
    +            };
    +            assert!(anchor.is_possible(SMALL));
    +
    +            let mut first_records = Vec::new();
    +            let opening = Opening::start(
    +                e.clone(),
    +                config(1 << 30),
    +                anchor,
    +                anchor.redo,
    +                &mut |r| first_records.push((r.start(), r.header().kind, r.body().to_vec())),
    +            )
    +            .await
    +            .expect("Opening::start must accept a valid log in segment k_max");
    +            assert_eq!(opening.end(), Lsn::new(last_normal));
    +            assert_eq!(opening.durable(), Lsn::new((k_max + 1) * d));
    +
    +            let mut replay = opening
    +                .replay()
    +                .expect("Opening::replay falsely called a healthy opened log corrupt");
    +            let mut second_records = Vec::new();
    +            while let Some(groups) = replay.next().await.unwrap() {
    +                for r in groups.records() {
    +                    second_records.push((r.start(), r.header().kind, r.body().to_vec()));
    +                }
    +            }
    +            drop(replay);
    +            opening.close().await;
    +            assert_eq!(second_records, first_records);
    +        });
    +    }
    +
    +    /// Adversarial test (Q6, Q10): when an incomplete group fills almost all of
    +    /// segment 1 (`~1 MiB`) and turns out to be a torn tail in segment 2 while
    +    /// spare segment 3 follows, `open` shrinks its `MemoryReservation` for `kept`
    +    /// back down to `kept.bytes.len()` (`4 KiB`). `Kept::narrow` must release the
    +    /// ~1 MiB excess heap capacity even when `from == self.from`.
    +    #[test]
    +    fn review_lens_a_kept_narrow_releases_capacity_when_shrinking_reservation() {
    +        let geom = Geometry::new(1 << 20).unwrap();
    +        let start1 = geom.segment_start(1).unwrap();
    +        let start2 = geom.segment_start(2).unwrap();
    +        let mut kept = Kept {
    +            geometry: geom,
    +            from: Lsn::ZERO,
    +            bytes: Vec::new(),
    +        };
    +        // Segment 1: chain continues to `start2`, so `kept` reserves & stores ~1 MiB.
    +        let r1 = kept.narrow(start1, start2);
    +        let more1 = span(r1.start, r1.end);
    +        kept.bytes.reserve_exact(more1);
    +        kept.bytes.resize(more1, 0xAB);
    +        assert_eq!(kept.bytes.len(), geom.data_len() as usize);
    +
    +        // Segment 2: incomplete group ended, so `keep_until()` drops to `start1 + 4096`
    +        // while `from` stays `start1`. `open.rs:358` now reserves only `kept.bytes.len()` (4096).
    +        let _ = kept.narrow(start1, Lsn::new(start1.get() + 4096));
    +        assert_eq!(kept.bytes.len(), 4096);
    +        assert!(
    +            kept.bytes.capacity() <= 64 << 10,
    +            "Kept::narrow left {} bytes of unreserved heap capacity after shrinking to 4096 bytes",
    +            kept.bytes.capacity()
    +        );
    +    }
    +
    +    /// Adversarial test (Q2, Q5, Q6): deterministic kill of a writer leaving an
    +    /// unsynced multi-segment batch only in the OS page cache, followed by
    +    /// `Opening::start` cut off at every single I/O (`1..=max_io`) and an
    +    /// immediate power loss (`env.crash()`). Every group reported by any
    +    /// completed opening must survive the immediate power loss, and `replay`
    +    /// must match `analysis`.
    +    #[test]
    +    fn review_lens_a_kill_and_crash_at_every_io_with_unsynced_page_cache() {
    +        let mut completed_openings = 0usize;
    +        let mut unacked_promoted = 0usize;
    +        for cut in 1u64.. {
    +            let env = new_env(909);
    +            // Write 2 durable groups, then place a 2-segment batch into the OS page cache
    +            // WITHOUT fsyncing it, and kill the process (`env.kill()`).
    +            let acked = run(&env, |e| async move {
    +                let (mut opening, _) = start(&e, new_log(), new_log().redo).await;
    +                write(&e, &mut opening, &[vec![vec![0x11; 20_000]]])
    +                    .await
    +                    .unwrap();
    +                write(&e, &mut opening, &[vec![vec![0x22; 25_000]]])
    +                    .await
    +                    .unwrap();
    +                // Unsynced batch across segment boundary in page cache only:
    +                for g in [vec![vec![0x33; 30_000]; 2], vec![vec![0x44; 28_000]; 2]] {
    +                    opening.buffer.place(group(&g));
    +                }
    +                let last_seg = SMALL.locate(opening.buffer.cut_end()).0;
    +                for number in opening.segments.keys().max().copied().unwrap() + 1..=last_seg {
    +                    let file = create_segment(e.disk(), &LOG, number).await.unwrap();
    +                    opening.segments.insert(number, Some(file));
    +                }
    +                let mut batch = opening.buffer.cut().unwrap();
    +                while let Some(piece) = batch.next_piece() {
    +                    let f = open_file(&opening.segments, piece.segment).unwrap();
    +                    let (w, _) = write_all(
    +                        e.disk(),
    +                        &|| Ok(f),
    +                        &failed("write", "seg"),
    +                        piece.offset,
    +                        AlignedBuf::from_slice(piece.bytes),
    +                    )
    +                    .await;
    +                    w.unwrap();
    +                }
    +                // Deliberately no `fsync` before process death!
    +                2usize
    +            });
    +            env.kill();
    +
    +            env.sim_disk().set_faults(DiskFaults {
    +                crash_after_io: Some(env.sim_disk().io_count() + cut),
    +                torn_ppm: 500_000,
    +                ..DiskFaults::default()
    +            });
    +            let (finished, must_survive) = run(&env, move |e| async move {
    +                let mut seen = Seen::default();
    +                let mut visit = |r: &Record<'_>| seen.record(r);
    +                match Opening::start(
    +                    e,
    +                    config(1 << 30),
    +                    new_log(),
    +                    new_log().redo,
    +                    &mut visit,
    +                )
    +                .await
    +                {
    +                    Ok(o) => {
    +                        assert!(seen.0.len() >= acked);
    +                        let n = seen.0.len();
    +                        o.close().await;
    +                        (true, n)
    +                    }
    +                    Err(WalError::Stopped { .. }) => (false, acked),
    +                    Err(other) => panic!("cut {cut}: unexpected error {other}"),
    +                }
    +            });
    +
    +            // Immediate power failure right after `Opening::start` returned (or was cut off):
    +            // anything still only in the OS page cache is wiped now.
    +            env.sim_disk().set_faults(DiskFaults::default());
    +            env.crash();
    +
    +            run(&env, move |e| async move {
    +                let (o, after_power_loss) = start(&e, new_log(), new_log().redo).await;
    +                assert!(
    +                    after_power_loss.0.len() >= must_survive,
    +                    "cut {cut}: opening reported {must_survive} groups, but only {} survived power loss",
    +                    after_power_loss.0.len()
    +                );
    +                assert_eq!(second_read(&o).await, after_power_loss, "cut {cut}");
    +                o.close().await;
    +            });
    +
    +            if finished {
    +                completed_openings += 1;
    +                unacked_promoted += usize::from(must_survive > acked);
    +                break;
    +            }
    +        }
    +        assert_eq!(completed_openings, 1);
    +        assert_eq!(unacked_promoted, 1);
    +    }
     }
    diff --git a/crates/wal/src/scan.rs b/crates/wal/src/scan.rs
    index ee3815e..89abdc3 100644
    --- a/crates/wal/src/scan.rs
    +++ b/crates/wal/src/scan.rs
    @@ -1843,4 +1843,250 @@ mod tests {
                 prop_assert_eq!(s.finish().unwrap().end, log.position());
             }
         }
    +
    +    /// Independent bit-by-bit polynomial CRC32C (Castagnoli, reflected), sharing
    +    /// no implementation with `columnite_base::crc32c`.
    +    fn spec_crc32c(chunks: &[&[u8]]) -> u32 {
    +        let mut crc = 0xFFFF_FFFFu32;
    +        for chunk in chunks {
    +            for &b in *chunk {
    +                crc ^= u32::from(b);
    +                for _ in 0..8 {
    +                    let mask = u32::wrapping_neg(crc & 1);
    +                    crc = (crc >> 1) ^ (0x82F6_3B78 & mask);
    +                }
    +            }
    +        }
    +        !crc
    +    }
    +
    +    /// Adversarial test (Q1, Q2, Q3, Q4):
    +    /// 1. Builds a multi-segment log with a clean-room writer written solely from
    +    ///    the tables in `docs/format/wal.md` and `spec_crc32c`, and compares every
    +    ///    byte of every segment file with `LogBuffer` + `Batch` across batches
    +    ///    ending 0, 8, 16, 24, 32 and 40 bytes before block and segment ends.
    +    /// 2. Tests all 2^8 = 256 subsets of zeroed 512-byte sectors of a 4 KiB
    +    ///    multi-group last batch (followed by an interrupted open record torn across
    +    ///    512-byte sectors), and verifies every 512-byte damage in an earlier batch
    +    ///    is reported as `LogError::Lost` when any later-batch record is intact.
    +    #[test]
    +    fn review_lens_a_independent_codec_and_sector_tear_subsets() {
    +        let seg_size = SMALL.segment_size();
    +        let data_len = seg_size as u64 - 4096;
    +        let norm = |pos: u64| {
    +            let left = data_len - (pos % data_len);
    +            if left < 32 { pos + left } else { pos }
    +        };
    +        let make_hdr = |num: u64| {
    +            let mut h = vec![0u8; seg_size];
    +            h[0..8].copy_from_slice(b"CLMNWLOG");
    +            h[8..12].copy_from_slice(&1u32.to_le_bytes());
    +            h[12..16].copy_from_slice(&(seg_size as u32).to_le_bytes());
    +            h[16..32].copy_from_slice(&LOG.cluster_id);
    +            h[32..40].copy_from_slice(&num.to_le_bytes());
    +            h[40..48].copy_from_slice(&(num * data_len).to_le_bytes());
    +            h[48..56].copy_from_slice(&LOG.timeline.to_le_bytes());
    +            let crc = spec_crc32c(&[&h[0..56]]);
    +            h[56..60].copy_from_slice(&crc.to_le_bytes());
    +            h
    +        };
    +
    +        // Part 1: clean-room spec writer vs `LogBuffer` + `Batch` byte-for-byte.
    +        for target_left in [0usize, 8, 16, 24, 32, 40] {
    +            let mut spec_files = vec![make_hdr(1), make_hdr(2)];
    +            let mut spec_at = data_len;
    +            let mut spec_durable = data_len;
    +            let mut spec_prev = 0u32;
    +
    +            let put_rec =
    +                |files: &mut Vec<Vec<u8>>, at: &mut u64, prev: &mut u32, dur: u64, rm: u8, kind: u8, fl: u16, body: &[u8]| {
    +                    *at = norm(*at);
    +                    let len = (24 + body.len()).next_multiple_of(8);
    +                    let mut seg = (*at / data_len) as usize;
    +                    let mut off = (*at % data_len) as usize + 4096;
    +                    if off + len > seg_size {
    +                        let flen = seg_size - off;
    +                        let mut filler = vec![0u8; flen];
    +                        filler[0..4].copy_from_slice(&(flen as u32).to_le_bytes());
    +                        filler[8..12].copy_from_slice(&prev.to_le_bytes());
    +                        let back = ((*at - dur) / 8) as u32;
    +                        filler[12..16].copy_from_slice(&back.to_le_bytes());
    +                        let fcrc = spec_crc32c(&[
    +                            &LOG.cluster_id,
    +                            &LOG.timeline.to_le_bytes(),
    +                            &at.to_le_bytes(),
    +                            &filler[0..4],
    +                            &filler[8..],
    +                        ]);
    +                        filler[4..8].copy_from_slice(&fcrc.to_le_bytes());
    +                        files[seg - 1][off..off + flen].copy_from_slice(&filler);
    +                        *prev = fcrc;
    +                        *at = norm(*at + flen as u64);
    +                        seg = (*at / data_len) as usize;
    +                        off = (*at % data_len) as usize + 4096;
    +                    }
    +                    while files.len() < seg {
    +                        files.push(make_hdr(files.len() as u64 + 1));
    +                    }
    +                    let mut rec = vec![0u8; len];
    +                    rec[0..4].copy_from_slice(&(len as u32).to_le_bytes());
    +                    rec[8..12].copy_from_slice(&prev.to_le_bytes());
    +                    let back = ((*at - dur) / 8) as u32;
    +                    rec[12..16].copy_from_slice(&back.to_le_bytes());
    +                    rec[16] = rm;
    +                    rec[17] = kind;
    +                    rec[18..20].copy_from_slice(&fl.to_le_bytes());
    +                    rec[24..24 + body.len()].copy_from_slice(body);
    +                    let rcrc = spec_crc32c(&[
    +                        &LOG.cluster_id,
    +                        &LOG.timeline.to_le_bytes(),
    +                        &at.to_le_bytes(),
    +                        &rec[0..4],
    +                        &rec[8..],
    +                    ]);
    +                    rec[4..8].copy_from_slice(&rcrc.to_le_bytes());
    +                    files[seg - 1][off..off + len].copy_from_slice(&rec);
    +                    *prev = rcrc;
    +                    *at = norm(*at + len as u64);
    +                };
    +
    +            let flush_spec = |files: &mut Vec<Vec<u8>>, at: &mut u64, prev: &mut u32, dur: &mut u64| {
    +                *at = norm(*at);
    +                let off = (*at % data_len) as usize + 4096;
    +                let rem = (4096 - off % 4096) % 4096;
    +                if rem > 0 {
    +                    let pad = if rem < 24 { rem + 4096 } else { rem };
    +                    let seg = (*at / data_len) as usize;
    +                    let mut filler = vec![0u8; pad];
    +                    filler[0..4].copy_from_slice(&(pad as u32).to_le_bytes());
    +                    filler[8..12].copy_from_slice(&prev.to_le_bytes());
    +                    let back = ((*at - *dur) / 8) as u32;
    +                    filler[12..16].copy_from_slice(&back.to_le_bytes());
    +                    let fcrc = spec_crc32c(&[
    +                        &LOG.cluster_id,
    +                        &LOG.timeline.to_le_bytes(),
    +                        &at.to_le_bytes(),
    +                        &filler[0..4],
    +                        &filler[8..],
    +                    ]);
    +                    filler[4..8].copy_from_slice(&fcrc.to_le_bytes());
    +                    files[seg - 1][off..off + pad].copy_from_slice(&filler);
    +                    *prev = fcrc;
    +                    *at = norm(*at + pad as u64);
    +                }
    +                *dur = *at;
    +            };
    +
    +            let mut buf = crate::buffer::LogBuffer::new(&LOG, Lsn::new(data_len), 0, &[]);
    +            let mut real_files = vec![make_hdr(1), make_hdr(2)];
    +            let hdr = RecordHeader {
    +                rm: 9,
    +                kind: 3,
    +                group_end: false,
    +                page_images: false,
    +                space: 0,
    +                txn: None,
    +            };
    +
    +            // Batch 1 ends `target_left` bytes before the first 4 KiB block boundary.
    +            let b1_body = vec![0x3C; 4096 - 24 - target_left];
    +            put_rec(&mut spec_files, &mut spec_at, &mut spec_prev, spec_durable, 9, 3, 1, &b1_body);
    +            flush_spec(&mut spec_files, &mut spec_at, &mut spec_prev, &mut spec_durable);
    +
    +            let mut g1 = crate::buffer::Group::new(8192);
    +            g1.append(&hdr, &b1_body).unwrap();
    +            buf.place(g1);
    +            let mut batch1 = buf.cut().unwrap();
    +            s4_write(&mut real_files, LOG, &mut batch1);
    +            buf.complete(batch1);
    +
    +            // Batch 2 fills up to `target_left` bytes before segment 1's end, then Batch 3 enters segment 2.
    +            let seg1_target = 2 * data_len - target_left as u64;
    +            let mut steps = 0usize;
    +            while spec_at < seg1_target {
    +                steps += 1;
    +                assert!(steps <= 16, "unexpected loop in test setup");
    +                let room = (seg1_target - spec_at) as usize;
    +                let mut rlen = room.min(MAX_RECORD);
    +                if room - rlen > 0 && room - rlen < 24 {
    +                    rlen -= 24;
    +                }
    +                let body = vec![0x71; rlen - 24];
    +                put_rec(&mut spec_files, &mut spec_at, &mut spec_prev, spec_durable, 9, 3, 1, &body);
    +                let mut g = crate::buffer::Group::new(MAX_RECORD);
    +                g.append(&hdr, &body).unwrap();
    +                buf.place(g);
    +            }
    +            flush_spec(&mut spec_files, &mut spec_at, &mut spec_prev, &mut spec_durable);
    +            let mut batch2 = buf.cut().unwrap();
    +            s4_write(&mut real_files, LOG, &mut batch2);
    +            buf.complete(batch2);
    +
    +            put_rec(&mut spec_files, &mut spec_at, &mut spec_prev, spec_durable, 9, 3, 0, b"part1");
    +            put_rec(&mut spec_files, &mut spec_at, &mut spec_prev, spec_durable, 9, 3, 1, b"part2..");
    +            flush_spec(&mut spec_files, &mut spec_at, &mut spec_prev, &mut spec_durable);
    +            let mut g3 = crate::buffer::Group::new(1024);
    +            g3.append(&hdr, b"part1").unwrap();
    +            g3.append(&hdr, b"part2..").unwrap();
    +            buf.place(g3);
    +            let mut batch3 = buf.cut().unwrap();
    +            s4_write(&mut real_files, LOG, &mut batch3);
    +            buf.complete(batch3);
    +
    +            assert_eq!(real_files, spec_files, "mismatch for target_left={target_left}");
    +        }
    +
    +        // Part 2: all 256 subsets of lost 512-byte sectors of a 4 KiB batch + look-ahead alignment.
    +        let mut base = TestLog::new();
    +        base.open(1);
    +        let ack_lsn = base.flush();
    +        // Three groups inside one 4 KiB batch: 1-record, 2-record (crossing 512 B boundaries), 1-record.
    +        base.group(&[&[0x11; 480]]);
    +        base.group(&[&[0x22; 600], &[0x33; 700]]);
    +        base.group(&[&[0x44; 500]]);
    +        let tail_end = base.flush();
    +        assert_eq!(tail_end.get() - ack_lsn.get(), 4096);
    +
    +        for mask in 1u16..256 {
    +            let mut torn = base.clone();
    +            for sec in 0..8u64 {
    +                if mask & (1 << sec) != 0 {
    +                    torn.zero(ack_lsn.get() + sec * 512, 512);
    +                }
    +            }
    +            let (end, bodies) = scan(&torn, TestLog::start(), ack_lsn).unwrap();
    +            assert!(end.end >= ack_lsn, "mask={mask:#010b}: lost acknowledged data");
    +            // Never half of the 2-record group `[0x22; 600], [0x33; 700]`.
    +            let has_22 = bodies.iter().any(|b| b.first() == Some(&0x22));
    +            let has_33 = bodies.iter().any(|b| b.first() == Some(&0x33));
    +            assert_eq!(has_22, has_33, "mask={mask:#010b}: partial atomic group reported");
    +
    +            // Resume with an open record at `end`, then tear any subset of the open record's sectors.
    +            torn.resume(&end);
    +            torn.open(99);
    +            let after_open = torn.flush();
    +            let mut open_torn = torn.clone();
    +            open_torn.zero(end.end.get(), 512);
    +            let (end2, _) = scan(&open_torn, TestLog::start(), ack_lsn).unwrap();
    +            assert_eq!(end2.end, end.end, "mask={mask:#010b}, after_open={after_open:?}");
    +        }
    +
    +        // Part 3: damage in `base`'s batch followed by ONLY one intact record at odd 8-byte alignment (`+8`).
    +        let mut followed = base;
    +        followed.group(&[b""]); // 24 bytes at `tail_end`, so next record starts at `tail_end + 24` (not 16-aligned!)
    +        followed.group(&[b"proves_earlier_batch_was_durable"]); // 56 bytes at `[tail_end + 24 .. tail_end + 80)`
    +        let later_end = followed.flush();
    +        // Leave only the single odd-8-byte record `[tail_end + 24 .. tail_end + 80)` intact in the later batch.
    +        for sec in 0..8u64 {
    +            let mut damaged = followed.clone();
    +            damaged.zero(tail_end.get(), 24);
    +            damaged.zero(tail_end.get() + 80, (later_end.get() - (tail_end.get() + 80)) as usize);
    +            damaged.flip(ack_lsn.get() + sec * 512 + 4, 1);
    +            let res = scan(&damaged, TestLog::start(), ack_lsn);
    +            assert!(
    +                matches!(res, Err(LogError::Lost { .. })),
    +                "sector {sec}: expected LogError::Lost from odd-8-byte look-ahead record, got {res:?}"
    +            );
    +        }
    +    }
     }
    diff --git a/crates/wal/src/segment.rs b/crates/wal/src/segment.rs
    index c484868..1197c45 100644
    --- a/crates/wal/src/segment.rs
    +++ b/crates/wal/src/segment.rs
    @@ -528,4 +528,37 @@ mod tests {
                 assert!(!e.to_string().is_empty());
             }
         }
    +
    +    /// Adversarial test (Q4): `segment::block_end(lsn)` claims that the cut
    +    /// making a record at `lsn` durable leaves the log's insert position at
    +    /// `block_end(lsn)` when nothing was appended afterwards. Check positions
    +    /// 0, 8, 16, 24, 32 and 40 bytes before an interior 4 KiB block boundary.
    +    #[test]
    +    fn review_lens_a_block_end_matches_cut_at_every_block_offset() {
    +        let start = SMALL.segment_start(1).unwrap();
    +        let hdr = crate::record::RecordHeader {
    +            rm: 9,
    +            kind: 1,
    +            group_end: false,
    +            page_images: false,
    +            space: 0,
    +            txn: None,
    +        };
    +        for left in [0usize, 8, 16, 24, 32, 40] {
    +            let mut buf = crate::buffer::LogBuffer::new(&LOG, start, 0, &[]);
    +            let mut g = crate::buffer::Group::new(8192);
    +            let body_len = 4096 - RECORD_HEADER - left;
    +            g.append(&hdr, &vec![0xAA; body_len]).unwrap();
    +            let rec_end = *buf.place(g).last().unwrap();
    +            let mut batch = buf.cut().unwrap();
    +            while batch.next_piece().is_some() {}
    +            buf.complete(batch);
    +            assert_eq!(
    +                block_end(rec_end),
    +                buf.position(),
    +                "left={left} bytes before block end: segment::block_end({rec_end:?}) != post-cut insert position {:?}",
    +                buf.position()
    +            );
    +        }
    +    }
     }
    diff --git a/testing/sim/src/wal.rs b/testing/sim/src/wal.rs
    index ade9b45..61cf8fc 100644
    --- a/testing/sim/src/wal.rs
    +++ b/testing/sim/src/wal.rs
    @@ -1592,4 +1592,99 @@ mod tests {
             }
             assert!(kinds.iter().all(|&n| n > 10), "{kinds:?}");
         }
    +
    +    /// Adversarial test (Q12): verifies that the scenario checker does not
    +    /// silently accept an incomplete atomic group (`group_end == false`)
    +    /// emitted at the tail of both `Opening::start` (`first`) and
    +    /// `Opening::replay` (`second`).
    +    #[test]
    +    fn review_lens_a_checker_rejects_incomplete_tail_groups() {
    +        let sim = SimEnv::new(777, SimConfig::default());
    +        let world = silent_world(&sim);
    +        let (env, log) = (world.env.clone(), world.log);
    +        let geometry = log.geometry;
    +
    +        let leaked_incomplete_accepted = sim
    +            .block_on({
    +                let world = Rc::clone(&world);
    +                async move {
    +                    env.sim.disk().create_dir("wal").await.unwrap();
    +                    env.sim.disk().sync_dir("").await.unwrap();
    +                    create(&env, &log, &MemoryBudget::root("wal", Limit::Unlimited))
    +                        .await
    +                        .unwrap();
    +                    let Opened::Log(wal) = world.open(false).await.unwrap() else {
    +                        panic!("expected open log");
    +                    };
    +                    let header = RecordHeader {
    +                        rm: 9,
    +                        kind: 1,
    +                        ..RecordHeader::OPEN
    +                    };
    +                    let c1 = wal.credit(header.record_len(64).unwrap()).await.unwrap();
    +                    let mut grp1 = wal.begin(c1).unwrap();
    +                    grp1.append(&header, &[0xAB; 64]).unwrap();
    +                    let e1 = grp1.finish().last();
    +                    wal.wait_durable(e1).await.unwrap();
    +                    world.model.borrow_mut().groups.push(Group {
    +                        end: e1,
    +                        records: vec![(e1, 9, padded(vec![0xAB; 64]))],
    +                    });
    +                    world.acknowledge(e1);
    +                    wal.close().await.unwrap();
    +
    +                    let anchor = world.model.borrow().anchor;
    +                    let cfg = Config {
    +                        log,
    +                        buffer_limit: 64 << 10,
    +                        budget: MemoryBudget::root("wal", Limit::Unlimited),
    +                    };
    +                    let mut first = Reader::default();
    +                    let opening = Opening::start(env, cfg, anchor, anchor.redo, &mut |r| {
    +                        first.record(geometry, r);
    +                    })
    +                    .await
    +                    .unwrap();
    +                    let mut second = Reader::default();
    +                    let mut replay = opening.replay().unwrap();
    +                    while let Some(groups) = replay.next().await.unwrap() {
    +                        for r in groups.records() {
    +                            second.record(geometry, &r);
    +                        }
    +                    }
    +                    drop(replay);
    +
    +                    // Simulate a buggy scanner + replayer that both leaked a half-group record (`group_end = false`).
    +                    let mut raw_half = Vec::new();
    +                    RecordHeader {
    +                        rm: 9,
    +                        kind: 1,
    +                        group_end: false,
    +                        page_images: false,
    +                        space: 0,
    +                        txn: None,
    +                    }
    +                    .append_to(b"half_grp", &mut raw_half)
    +                    .unwrap();
    +                    let at = opening.end();
    +                    columnite_wal::record::stamp(Seed::new(&log), &mut raw_half, at, 0, at);
    +                    let half_rec = Record::decode(Seed::new(&log), &raw_half, at).unwrap();
    +                    first.record(geometry, &half_rec);
    +                    second.record(geometry, &half_rec);
    +
    +                    let check_ok = world
    +                        .check(&first.groups, &opening, Verdict::default())
    +                        .is_ok();
    +                    let eq_ok = second == first;
    +                    opening.close().await;
    +                    check_ok && eq_ok
    +                }
    +            })
    +            .unwrap();
    +
    +        assert!(
    +            !leaked_incomplete_accepted,
    +            "checker accepted an incomplete tail group (`!first.open.is_empty()`) in both reads"
    +        );
    +    }
     }
  ──────
  5. Limits

  • Physical power-loss / hardware controller faults: Durability guarantees were verified against SimDisk (including lost, torn, and misdirected sector writes plus process kills vs. power crashes) and Linux io_uring + O_DIRECT in Docker, not physical power-cut
  hardware.
  • Fuzz horizon: wal_scan was run for 15 seconds (23,120 executions, default 4096-byte input cap), not multi-hour corpus saturation across multi-megabyte inputs.
  • Out-of-scope caller duties (docs/review/phase-1/step-03-wal.md:36-38): Step 4's directory lock (fencing a killed process's in-flight io_uring writes before the next opening) and manifest persistence of Anchor and keep were treated as caller obligations; only the
  block_end consumer in crates/storage/src/store/checkpointer.rs:225 was traced to confirm Finding 2's impact.
  • Rule 1 confirmation: Confirmed. Before and while writing this report, I read only the codebase, docs/review/phase-1/step-03-wal.md, and the documents named in the brief (docs/review/{wal-s4,wal-buffer-s4,wal-writer-s4,s4-review-prompt}.md, docs/format/{wal,
  README}.md, docs/design/05-phase-1-decisions.md). I did not read docs/review/reports/, docs/review/audits/, commit messages, git log, or git show. No production code remains modified and nothing was committed.
````

## Disposition

On `46bfdb7`, the latest code, four of the reviewer's tests failed: the three it named, plus the
memory test (F4). The fixes are on `phase1-close`.

| Finding | Outcome | Commit |
| --- | --- | --- |
| F1 a log that filled the last segment | Fixed as suggested: an anchor's end may be the end of the last segment that can exist. The format says so; such a log reads, and its next opening fails as a full disk, which the reviewer's test now also checks. Two older tests said the opposite and were changed. | `62406bf` |
| F2 `block_end` and padding | Fixed as suggested, with the reviewer's arithmetic: where fewer than 24 bytes are left in a block, the next block too; saturating. | `62406bf` |
| F3.1 groups that are not whole | Fixed: the checker refuses a read that leaves a group open. | `d5310c3` |
| F3.2 changes to a damaged log | Fixed: when an opening refuses a log the checker knows to be damaged, no segment may have been created, written, removed or renamed. Removing a leftover `.tmp` file does not count: it is not part of the log, and the opening does that first (seed 168 showed it). | `d5310c3` |
| F3.3 the end with silent faults | Fixed: the log must end where the checker's reader stops. | `d5310c3` |
| F4 memory kept after narrowing | Fixed as suggested: the spare capacity goes whenever there is any. | `62406bf` |
| F5 `read_sparse` after an error | Fixed as suggested: the buffer is assigned only when the read succeeds; the reviewer's test checks that it is empty after an error. | `6a6d3e6` |
| F6 a record at the last LSN | Fixed: `Record::decode` refuses a record that would end past `Lsn::MAX`; new test. | `6a6d3e6` |

The reviewer's tests are kept under plain names. Its own writer, built from the format, keeps its
casts and length, with lint exceptions. Checked: the `wal`, `manifest`, `pages`, `tree`, `table`
and `storage` scenarios, 30,000 seeds each, none failed.
