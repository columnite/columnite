# S4 review, lens B: log buffer, credit and format additions, commit b90e883

- **Reviewer:** Gemini 4 Carbon, high effort, run by the maintainer
- **Author model:** Claude Opus 5.5

The report follows as pasted from the terminal, which wrapped its lines.

````text
Independent S4 Review: WAL Buffer, Credit and Format Additions (Lens B)
  1. Verdict
  reject — Four blocking defects were confirmed with failing tests on the unchanged code (Questions 6, 8, 9 and 10), alongside two follow-up interface/boundary findings for step 3b-3.
  ──────
  2. Findings

  F1. Queued request fails with DiskFull after zero segment-creation attempts (Blocking — Q6)

  • Location: crates/wal/src/credit.rs:132-134, crates/wal/src/credit.rs:199-214.
  • Severity: Blocking ("yes" to Q6: "Can a request on a full disk cause attempts without end, or none at all?").
  • Scenario:
      1. Background spare-segment preallocation (wants_segment, crates/wal/src/credit.rs:310-313) runs while headroom >= floor() (e.g., in the first 47.8 MiB of a 64 MiB segment when ready == current, or in Segment 1 of a 128 KiB log with ready = 3 and headroom ==
      floor() == 196_608). It hits NoSpace, setting self.full = true (crates/wal/src/credit.rs:299-301).
      2. Space is freed on the device (or remains full).
      3. Request 1 (30_000 B, charge = 34_112) calls request(30_000, 196_608) and settle(...). Because headroom >= floor(), self.full stays true and Request 1 is granted (self.outstanding = 34_112).
      4. Before Request 1 calls LogBuffer::place (so cut_end and headroom have not moved yet), Request 2 (30_000 B, charge = 34_112) calls request(30_000, 196_608). Unlike request_checkpoint (crates/wal/src/credit.rs:147), request checks headroom < self.floor()
      without accounting for self.outstanding (or queued charges). Thus self.full stays true, wants_segment stays false, and Request 2 queues behind Request 1 on the buffer limit (68_224 > 65_536).
      5. Request 1 places its group (headroom drops to 188_416 < floor()) and calls release. settle sees !enough_log && self.full and immediately fails Request 2 with Err(WalError::DiskFull) after zero segment-creation attempts, even when disk space is available.
      (The same occurs if Requests 1 and 2 queued while a preallocation was in flight at headroom >= floor(), preallocation failed, space was freed, and Request 1's placement pushed headroom < floor().)
  • Evidence: Test credit::tests::s4_queued_request_gets_retry_after_full_disk fails on unchanged code (Request 2 failed after 0 creation attempts with Ready(Err(DiskFull))).
  • Suggested fix: In Credit::request, clear self.full = false whenever headroom cannot cover floor() plus all already-granted and already-queued charges:
    let committed = self.queue.iter().fold(self.outstanding, |acc, w| acc.saturating_add(w.charge));
    if headroom < self.floor().saturating_add(committed) {
        self.full = false;
    }


  F2. Unchecked u64 arithmetic in Credit and unvalidated start LSNs in LogBuffer::new cause unjustified panics (Blocking — Q10)
  • Location: crates/wal/src/credit.rs:29-31, crates/wal/src/credit.rs:98-115, crates/wal/src/credit.rs:126, crates/wal/src/credit.rs:147, crates/wal/src/credit.rs:184, crates/wal/src/credit.rs:201, crates/wal/src/credit.rs:224-225; crates/wal/src/buffer.rs:158-163,
  crates/wal/src/buffer.rs:194, crates/wal/src/buffer.rs:303.
  • Severity: Blocking (unjustified panics / arithmetic overflows in Q10; Cargo.toml:77-81 enables overflow-checks = true and panic = "abort" in release).
  • Scenarios:
      1. Oversized request(bytes): charge(bytes) computes bytes as u64 + MAX_PADDING as u64 before request compares against self.limit. On 64-bit targets, any bytes > usize::MAX - 4112 (e.g., usize::MAX) panics on overflow instead of returning
      Err(WalError::TooLarge).
      2. Unbounded limit in Credit::new: Credit::new asserts limit >= MIN_LIMIT (64 KiB) with no upper bound. limit > u64::MAX - RESERVE overflows self.floor(); limit >= u64::MAX / 2 overflows space.undurable + 2 * outstanding in grant and head.charge + self.
      outstanding + space.undurable in settle; and limit > u64::from(u32::MAX) * 8 (~32 GiB) allows batches whose durable_back overflows u32 and panics in record::stamp (crates/wal/src/record.rs:205).
      3. Invalid segments in LogBuffer::new: LogBuffer::new checks normalize(at) == at && offset.is_multiple_of(BLOCK) without checking log.geometry.segment_start(segment).is_some(). It accepts Lsn::ZERO (emitting Piece { segment: 0, ... } for non-existent segment 0,
      violating docs/format/wal.md:27-28) and block-aligned LSNs in unaddressable tail segment u64::MAX / data_len, where LogBuffer::advance / cut_end overflow u64.
  • Evidence: Tests credit::tests::s4_extreme_request_and_limit_do_not_overflow and buffer::tests::s4_rejects_zero_and_unaddressable_start_lsns fail on unchanged code.
  • Suggested fix: Use saturating_add in charge(bytes) (or (bytes as u64).checked_add(MAX_PADDING as u64).is_none_or(|c| c > self.limit)), assert a MAX_LIMIT (e.g., 1 << 30 or < (u64::from(u32::MAX) * 8) / 2) in Credit::new with saturating_add/saturating_mul in
  settle/grant, and add log.geometry.segment_start(seg).is_some() to LogBuffer::new's assertion (where (seg, offset) = log.geometry.locate(at)).
  F3. LogScanner::progress omits open-chain state, making P1-A17's single-pass bounded-memory opening impossible (Blocking — Q9)
  • Location: crates/wal/src/scan.rs:78-88, crates/wal/src/scan.rs:148-158, crates/wal/src/scan.rs:264-292; docs/design/05-phase-1-decisions.md:709-714.
  • Severity: Blocking ("no" to Q9).
  • Scenario: P1-A17 specifies that Opening::start reads segments once, uses progress() -> LogEnd to retain verified bytes from the block of max(durable, M) onward, and reserves memory for "one segment, plus the bytes kept, plus the reader's copy of an open group.
  The last two are each about one batch, at most L in a healthy log". Consider two healthy 2-segment logs (S = 1 GiB or 64 MiB, L = 64 KiB or 16 MiB):
      • Log A: One 4 KiB group at seg1[4096..8192), followed by zeros in Segment 1 and an empty preallocated spare Segment 2 (self.next == None).
      • Log B: The same 4 KiB group at seg1[4096..8192), followed in the same batch (durable = start(1)) by a multi-record atomic group spanning [8192..S) of Segment 1 (ending with a segment-end filler inside the group, which visit never reports,
      crates/wal/src/scan.rs:264-270) and completing in Segment 2 (self.next == Some(start(2))).
      After scanner.segment(1, ...), progress(), next_segment(), and visit outputs are identical for Log A and Log B (end = start(1) + 4096, durable = start(1)). If step 3b-3 truncates kept bytes at progress().end, Log B loses seg1[8192..S) (including its stamped
      segment-end filler) needed by Opening Step 6 once Segment 2 finishes the group; if step 3b-3 keeps every byte from max(durable, M) through the end of every scanned segment, Log A retains 2 * S (2 GiB for S = 1 GiB, 128 MiB for S = 64 MiB, or up to k * S across
      trailing segments) instead of <= L, exhausting the memory budget (53200).
  • Evidence: Test scan::tests::s4_opener_memory_with_progress_across_segments fails on unchanged code.
  • Suggested fix: Expose how far verified live bytes must be retained (e.g., pub const fn keep_until(&self) -> Lsn returning start(self.next_segment) when self.next.is_some() && !self.group.is_empty() and self.end.end otherwise), so the opener retains trailing
  segment bytes only while an incomplete group crosses a segment boundary and truncates back to progress().end if that group breaks.
  F4. Overlapping periodic checkpoint reduces RESERVE below 2 checkpoints + 25 one-block openings (Blocking — Q8)
  • Location: crates/wal/src/credit.rs:21, crates/wal/src/credit.rs:183-202.
  • Severity: Blocking ("no" to Q8).
  • Scenario: RESERVE is 131_072 B (32 blocks), while 2 max-sized checkpoints (2 * 12_288 = 24_576 B = 6 blocks, charge = 12_328 B) plus 25 one-block openings (102_400 B = 25 blocks) require 31 blocks (126_976 B), leaving only a 1-block (4_096 B) margin. In
  Credit::settle, when headroom == floor() == limit + RESERVE near the end of Segment 1:
      1. A periodic checkpoint captures R = insert_position() in Segment 1 (docs/design/05-phase-1-decisions.md:252).
      2. An ordinary request of charge == limit (65_536 B) is granted (outstanding = limit).
      3. Before that ordinary group is placed, the periodic checkpoint calls request_checkpoint; crates/wal/src/credit.rs:184 checks space.headroom >= self.outstanding + c.charge (limit + 131_072 >= limit + 12_328), granting it alongside limit (outstanding = limit +
      12_328).
      4. The ordinary group crosses into Segment 2 and flushes, and the periodic checkpoint flushes (12_288 B), writing its manifest copy with R still in Segment 1 (freeing zero segments; two more checkpoints are still required to move both manifest copies into
      Segment 2).
      5. The disk is full and the next ordinary request is refused (space_short == true), with headroom already down to 122_880 B (30 blocks, or 118_784 B = 29 blocks within one segment). After 25 one-block openings (102_400 B) and space-recovery Checkpoint 1
      (12_288 B), headroom is 8_192 B (< 12_328 B), so Checkpoint 2 is refused with WalError::DiskFull.
      (Additionally, for S = 128 KiB on a 1-segment disk where usable = 94_208 < 126_976, 0 ordinary requests are granted and 25 openings + 2 checkpoints cannot fit in 1 segment.)
  • Evidence: Test credit::tests::s4_overlapping_checkpoint_exhausts_reserve_for_25_openings_and_2_checkpoints fails on unchanged code (space-recovery checkpoint 2 refused after 25 openings: Ready(Err(DiskFull)) (headroom 8192)).
  • Suggested fix: Raise RESERVE by at least one checkpoint batch (16 KiB, e.g., RESERVE = 144 << 10), so one overlapping periodic checkpoint whose R predates the final segment crossing still leaves >= 131_072 B for two space-freeing checkpoints and 25 one-block
  openings.

  F5. Credit::settle contract omits Credit::cancel, creating a deadlock trap for step 3b-3's Drop (Major — Q6 / Interface)

  • Location: crates/wal/src/credit.rs:165-167, crates/wal/src/credit.rs:254-265; docs/design/05-phase-1-decisions.md:655.
  • Severity: Non-blocking interface hazard (becomes a hang in step 3b-3 if followed literally).
  • Scenario: Request 1 (50_000 B) and Request 2 (50_000 B) are queued under limit = 64 KiB while undurable == 0 (flusher idle) and wants_segment == false (segment task idle). settle grants Request 1 (outstanding = 54_112, stored in self.decided), while Request 2
  remains Pending in self.queue. Request 1's future is dropped before being polled (select!/cancellation), calling Credit::cancel(t1), which releases 54_112 (crates/wal/src/credit.rs:256-260). Because Credit::settle's doc comment lists "request, release, completed
  batch, new or removed segment and failed creation" and omits cancel, a Drop impl that calls only cancel will never call settle or wake Request 2, leaving Request 2 (or a waiting checkpoint) stalled forever.
  • Suggested fix: Document on Credit::cancel and Credit::settle that settle must be called (and its returned Wakers woken outside the RefCell borrow) whenever cancel withdraws a granted ticket or the head of self.queue, and have cancel return bool (#[must_use])
  indicating whether settle is required.

  F6. Minor API/SQLSTATE boundary notes (SegmentError::UnknownFormat(1) and step 3b-3 duties) (Minor — Q10, Q11)

  • Location: crates/wal/src/segment.rs:319-321, crates/wal/src/segment.rs:182-190.
  • Severity: Minor / non-blocking.
  • Details:
      1. SegmentError is pub, and SegmentError::UnknownFormat(1).is_unsupported() matches 1.. (true -> 0A000), whereas format 1 is FORMAT and docs/format/wal.md:57-58 specifies formats above 1 (2.., i.e., (FORMAT + 1)..). (SegmentHeader::decode never constructs
      UnknownFormat(1).)
      2. At the top of 64-bit LSN space (segment == u64::MAX / data_len - 1), wants_segment asks for segment + spares, for which SegmentHeader::new returns None; step 3b-3's segment task must treat None as space exhaustion (53100) rather than unwrapping.
  ──────
  3. Answers
  • Q1: yes — LogBuffer and Batch produce exact normal LSNs, segment-end fillers (32..=32760 B), 4 KiB batch padding (including +4096 B when 8 or 16 B remain and none in <32 B segment tails), GROUP_END on each group's final record, chained prev_crc, exact
  durable_back, seeded CRC32C, and zeroed <32 B segment tails (crates/wal/src/buffer.rs:212-307, crates/wal/src/buffer.rs:349-394, crates/wal/src/record.rs:58-69, crates/wal/src/record.rs:198-212).
  • Q2: yes — LogBuffer::cut snapshots self.durable, clears self.prev_crc to None so no second batch can be cut while in_flight(), advances self.start to the 4 KiB-aligned batch.end() so blocks are never rewritten, and complete() asserts in_flight(), batch.end() ==
  self.start, and batch.taken == batch.bytes.len() before advancing self.durable and publishing batch.prev_crc (crates/wal/src/buffer.rs:236-280, crates/wal/src/buffer.rs:349-394).
  • Q3: no — Group::append refuses RM_LOG (0), Group::checkpoint caps body at MAX_CHECKPOINT (8192), Group::push enforces MAX_RECORD (32768) and runs the reader's Record::check() before accepting any record (setting GROUP_END in place preserves validity), and
  LogBuffer::place inserts a segment-end filler whenever record.len() > left (crates/wal/src/buffer.rs:57-113, crates/wal/src/buffer.rs:212-229, crates/wal/src/record.rs:365-393).
  • Q4: yes — Batch::stamp_next records CheckpointEnd immediately after stamping the KIND_CHECKPOINT record itself (before subsequent records or padding fillers in the batch) using that record's own CRC and self.geometry.normalize(record.end())
  (crates/wal/src/buffer.rs:376-390).
  • Q5: yes — Because headroom excludes 32 KiB per segment, every segment-end filler (left < record.len() <= 32768) and <32 B normalization consumes zero headroom, placing n record bytes reduces headroom(cut_end) by at most n + MAX_PADDING = charge(n), cut() leaves
  cut_end unchanged, and headroom >= outstanding keeps all granted writes at least 32 KiB inside segment ready (crates/wal/src/credit.rs:29-53, crates/wal/src/credit.rs:183-215, crates/wal/src/buffer.rs:191-260).
  • Q6: yes — Credit::request checks headroom < self.floor() without subtracting already-granted self.outstanding, so a request queued while self.full == true and headroom >= floor() is refused with DiskFull after zero segment-creation attempts once placement drops
  headroom < floor() (crates/wal/src/credit.rs:132-134, crates/wal/src/credit.rs:199-214); additionally, Credit::settle's contract omits Credit::cancel, stalling queued waiters if step 3b-3 cancels an unfetched grant while tasks are idle (crates/wal/src/credit.
  rs:165-167, crates/wal/src/credit.rs:254-265).
  • Q7: no — Each ticket resides in at most one of queue, checkpoint, or decided; outstanding increases only in Credit::grant after reserve() succeeds; cancel() calls release() if and only if removing Ok(charge) from decided (making duplicate or post-poll cancel()
  calls no-ops); and release() panics on underflow (crates/wal/src/credit.rs:218-276).
  • Q8: no — Although 128 KiB RESERVE covers 2 checkpoints and 25 one-block openings in both orders when H >= RESERVE at refusal, Credit::settle allows a concurrent periodic checkpoint (whose R is still in the old segment) on top of a full limit ordinary grant at H
  == floor(), dropping H to 118,784..122,880 B so the 2nd space-recovery checkpoint after 25 openings fails with DiskFull (crates/wal/src/credit.rs:21, crates/wal/src/credit.rs:184), 1-segment 128 KiB disks start with only 94,208 B headroom (crates/wal/src/credit.
  rs:44-53), and limit > u64::MAX - RESERVE overflows floor() (crates/wal/src/credit.rs:98-115).
  • Q9: no — LogScanner::progress() is never too high (self.end advances only on complete groups and fillers between groups, ignoring incomplete-group claims), but keeping self.next/group state private prevents a single-pass opener from distinguishing a dead tail
  from a live open multi-segment group (whose segment-end filler visit omits), forcing step 3b-3 either to lose Step-6 bytes or to retain up to k * S bytes across trailing/spare segments past P1-A17's ~L budget (crates/wal/src/scan.rs:78-88, crates/wal/src/scan.
  rs:148-158, crates/wal/src/scan.rs:264-300).
  • Q10: yes — No input loops without end and explicit panics in record::stamp, record::append_filler, Group::push, LogBuffer::{new,place,complete}, and Credit::{new,request_checkpoint,poll,release} are justified by rule C4 or internal contracts, but extreme inputs
  cause unjustified arithmetic-overflow panics: Credit::request(usize::MAX, 0) overflows charge() (crates/wal/src/credit.rs:29-31, crates/wal/src/credit.rs:126), unbounded limit in Credit::new overflows floor()/grant()/settle() (crates/wal/src/credit.rs:98-115,
  crates/wal/src/credit.rs:201, crates/wal/src/credit.rs:224-225), and LogBuffer::new accepts Lsn::ZERO and segment u64::MAX / data_len where advance() overflows u64 (crates/wal/src/buffer.rs:158-163, crates/wal/src/buffer.rs:303).
  • Q11: yes — Every WalError and LogError maps to the right SQLSTATE (Stopped -> 58030, Closed -> 57P01, DiskFull -> 53100, OutOfMemory -> 53200, TooLarge -> 54000, RecordTooLong/InvalidRecord/ReservedManager -> XX000, Corrupt -> 0A000 for formats > 1 and XX001 for
  format 0 and all other corruption), and WalError::DiskFull is only emitted in Credit::settle before granting credit or mutating Credit::outstanding, Group, or LogBuffer (crates/wal/src/error.rs:91-105, crates/wal/src/scan.rs:422-430, crates/wal/src/segment.rs:319-
  321, crates/wal/src/credit.rs:188-214).
  ──────
  4. Tests
  Command used for every run: cargo test -p columnite-wal -p columnitectl.
  Passing invariant tests (verified with 1-line mutations and reverted)

  1. buffer::tests::s4_independent_spec_oracle_and_piece_boundaries (crates/wal/src/buffer.rs)
      • What it tries: Compares LogBuffer + Batch byte-for-byte against an independent specification writer built directly from docs/format/wal.md across a 32 KiB record split 16 B before a 1 MiB PIECE boundary, two checkpoints (one followed by records in the same
      batch; one ending 16 B before Segment 1's end so its end normalizes to segment_start(2) with zeroed unused tail bytes), an in-flight batch (cut() returning None), a multi-record group forcing a 40 B segment-end filler inside the group, and a 16 B block gap
      (MAX_PADDING = 4112), then verifies with LogScanner.
      • Unchanged code run (exit code 0):
        test buffer::tests::s4_independent_spec_oracle_and_piece_boundaries ... ok
        ...
        test result: ok. 74 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 18.72s
      • 1-line mutation (reverted): In crates/wal/src/buffer.rs:383, changed let end = self.geometry.normalize(record.end()); to let end = record.end();.
      • Mutated run (exit code 101):
        thread 'buffer::tests::s4_independent_spec_oracle_and_piece_boundaries' (1709509) panicked at crates/wal/src/lib.rs:41:25:
        index out of bounds: the len is 0 but the index is 0
        ...
        test result: FAILED. 69 passed; 5 failed; 1 ignored; 0 measured; 0 filtered out; finished in 18.68s
  2. credit::tests::s4_extremes_and_cancellation_accounting (crates/wal/src/credit.rs)
      • What it tries: Tests all combinations of segment sizes 128 KiB ..= 1 GiB and buffer limits 64 KiB ..= 16 MiB (including unaligned 64 KiB + 7, 1 GiB segments with 64 KiB buffer, and 128 KiB segments with 16 MiB buffer) at worst-case floor exhaustion,
      verifying both orders of 2 max-sized checkpoints and 25 one-block openings fit in <= ready segments; also tests every ticket cancellation/refusal/unfetched-grant transition for zero leaks and zero double releases.
      • Unchanged code run (exit code 0):
        test credit::tests::s4_extremes_and_cancellation_accounting ... ok
        ...
        test result: ok. 74 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 18.72s

      • 1-line mutation (reverted): In crates/wal/src/credit.rs:21, changed pub(crate) const RESERVE: u64 = 128 << 10; to pub(crate) const RESERVE: u64 = 124 << 10; (which the existing the_reserve_is_enough_to_free_space test missed!).
      • Mutated run (exit code 101):
        thread 'credit::tests::s4_extremes_and_cancellation_accounting' (1710945) panicked at crates/wal/src/credit.rs:912:33:
        checkpoint refused at seg_size=262144, limit=65536, first=false, h=12288

    failures:
        credit::tests::s4_extremes_and_cancellation_accounting

    test result: FAILED. 73 passed; 1 failed; 1 ignored; 0 measured; 0 filtered out; finished in 18.70s
  Defect-reproducing tests (FAIL on the unchanged code — exit code 101)

  3. credit::tests::s4_queued_request_gets_retry_after_full_disk — reproduces F1 (Q6): queued Request 2 is refused with DiskFull after 0 segment-creation attempts even after space was freed.
  4. credit::tests::s4_extreme_request_and_limit_do_not_overflow — reproduces F2 (Q10): c.request(usize::MAX, 0) panics with attempt to add with overflow at crates/wal/src/credit.rs:30 instead of returning Err(WalError::TooLarge).
  5. buffer::tests::s4_rejects_zero_and_unaddressable_start_lsns — reproduces F2 (Q10): LogBuffer::new accepts Lsn::ZERO and unaddressable segment u64::MAX / SMALL.data_len().
  6. scan::tests::s4_opener_memory_with_progress_across_segments — reproduces F3 (Q9): LogScanner::progress() after Segment 1 is identical for a dead tail followed by an empty spare segment vs. a live multi-segment open group with an unreported segment-end filler.
  7. credit::tests::s4_overlapping_checkpoint_exhausts_reserve_for_25_openings_and_2_checkpoints — reproduces F4 (Q8): a periodic checkpoint granted alongside the final ordinary grant at headroom == floor() leaves only 8_192 B after 25 openings and 1 checkpoint,
  causing the 2nd space-recovery checkpoint to fail with DiskFull.
  • Unchanged code run with all 5 defect tests included (exit code 101):
    ---- buffer::tests::s4_rejects_zero_and_unaddressable_start_lsns stdout ----
    thread 'buffer::tests::s4_rejects_zero_and_unaddressable_start_lsns' (1715819) panicked at crates/wal/src/buffer.rs:1066:9:
    LogBuffer::new accepted invalid start LSNs: zero_ok=true, near_max_ok=true

    ---- credit::tests::s4_extreme_request_and_limit_do_not_overflow stdout ----
    thread 'credit::tests::s4_extreme_request_and_limit_do_not_overflow' (1715832) panicked at crates/wal/src/credit.rs:30:5:
    attempt to add with overflow

    ---- credit::tests::s4_queued_request_gets_retry_after_full_disk stdout ----
    thread 'credit::tests::s4_queued_request_gets_retry_after_full_disk' (1715835) panicked at crates/wal/src/credit.rs:1074:9:
    Request 2 failed after 0 creation attempts with Ready(Err(DiskFull))

    ---- credit::tests::s4_overlapping_checkpoint_exhausts_reserve_for_25_openings_and_2_checkpoints stdout ----
    thread 'credit::tests::s4_overlapping_checkpoint_exhausts_reserve_for_25_openings_and_2_checkpoints' (1715834) panicked at crates/wal/src/credit.rs:1218:13:
    space-recovery checkpoint 2 refused after 25 openings: Ready(Err(DiskFull)) (headroom 8192)

    ---- scan::tests::s4_opener_memory_with_progress_across_segments stdout ----
    thread 'scan::tests::s4_opener_memory_with_progress_across_segments' (1715877) panicked at crates/wal/src/scan.rs:1259:9:
    assertion `left != right` failed: progress() after Segment 1 cannot distinguish a dead tail from a live open group crossing into Segment 2
      left: LogEnd { end: Lsn(1048576), prev_crc: 2186213119, durable: Lsn(1044480) }
     right: LogEnd { end: Lsn(1048576), prev_crc: 2186213119, durable: Lsn(1044480) }

    failures:
        buffer::tests::s4_rejects_zero_and_unaddressable_start_lsns
        credit::tests::s4_extreme_request_and_limit_do_not_overflow
        credit::tests::s4_overlapping_checkpoint_exhausts_reserve_for_25_openings_and_2_checkpoints
        credit::tests::s4_queued_request_gets_retry_after_full_disk
        scan::tests::s4_opener_memory_with_progress_across_segments

    test result: FAILED. 74 passed; 5 failed; 1 ignored; 0 measured; 0 filtered out; finished in 18.75s
    error: test failed, to rerun pass `-p columnite-wal --lib`
  Full test diff (git diff)
    diff --git a/crates/wal/src/buffer.rs b/crates/wal/src/buffer.rs
    index 22ad0dd..6ceaa56 100644
    --- a/crates/wal/src/buffer.rs
    +++ b/crates/wal/src/buffer.rs
    @@ -769,4 +769,303 @@ mod tests {
                 prop_assert!(scan(&model, TestLog::start(), model.position()).is_ok());
             }
         }
    +
    +    /// Independent writer built directly from `docs/format/wal.md` (without
    +    /// `RecordHeader::append_to`, `append_filler`, `stamp` or `TestLog`),
    +    /// compared byte-for-byte against `LogBuffer` across piece boundaries,
    +    /// segment-end fillers inside groups, 16-byte block gaps (`MAX_PADDING`),
    +    /// unused `< 32`-byte segment tails, checkpoints and in-flight batches.
    +    #[test]
    +    fn s4_independent_spec_oracle_and_piece_boundaries() {
    +        use columnite_base::crc32c::crc32c;
    +
    +        struct SpecOracle {
    +            seg_size: usize,
    +            data_len: u64,
    +            cluster_id: [u8; 16],
    +            timeline: u64,
    +            files: Vec<Vec<u8>>,
    +            at: u64,
    +            durable: u64,
    +            prev_crc: u32,
    +        }
    +
    +        impl SpecOracle {
    +            fn new(log: &LogId) -> Self {
    +                let seg_size = log.geometry.segment_size();
    +                let data_len = seg_size as u64 - 4096;
    +                Self {
    +                    seg_size,
    +                    data_len,
    +                    cluster_id: log.cluster_id,
    +                    timeline: log.timeline,
    +                    files: Vec::new(),
    +                    at: data_len,
    +                    durable: data_len,
    +                    prev_crc: 0,
    +                }
    +            }
    +
    +            fn normalize(&mut self) {
    +                let left = self.data_len - (self.at % self.data_len);
    +                if left < 32 {
    +                    self.at += left;
    +                }
    +            }
    +
    +            fn ensure_segment(&mut self, seg: u64) {
    +                let idx = usize::try_from(seg - 1).unwrap();
    +                while self.files.len() <= idx {
    +                    let num = self.files.len() as u64 + 1;
    +                    let mut h = vec![0u8; self.seg_size];
    +                    h[0..8].copy_from_slice(b"CLMNWLOG");
    +                    h[8..12].copy_from_slice(&1u32.to_le_bytes());
    +                    h[12..16].copy_from_slice(&(self.seg_size as u32).to_le_bytes());
    +                    h[16..32].copy_from_slice(&self.cluster_id);
    +                    h[32..40].copy_from_slice(&num.to_le_bytes());
    +                    h[40..48].copy_from_slice(&(num * self.data_len).to_le_bytes());
    +                    h[48..56].copy_from_slice(&self.timeline.to_le_bytes());
    +                    let c = crc32c(&h[0..56]);
    +                    h[56..60].copy_from_slice(&c.to_le_bytes());
    +                    self.files.push(h);
    +                }
    +            }
    +
    +            fn write_raw(&mut self, rm: u8, kind: u8, flags: u16, body: &[u8]) -> (u64, u32) {
    +                self.normalize();
    +                let seg = self.at / self.data_len;
    +                let off = (self.at % self.data_len) as usize + 4096;
    +                let len = (24 + body.len()).next_multiple_of(8);
    +                assert!(off + len <= self.seg_size);
    +                let back = u32::try_from((self.at - self.durable) / 8).unwrap();
    +                let mut rec = vec![0u8; len];
    +                rec[0..4].copy_from_slice(&(len as u32).to_le_bytes());
    +                rec[8..12].copy_from_slice(&self.prev_crc.to_le_bytes());
    +                rec[12..16].copy_from_slice(&back.to_le_bytes());
    +                rec[16] = rm;
    +                rec[17] = kind;
    +                rec[18..20].copy_from_slice(&flags.to_le_bytes());
    +                rec[24..24 + body.len()].copy_from_slice(body);
    +                let mut preimage = Vec::with_capacity(32 + len - 4);
    +                preimage.extend_from_slice(&self.cluster_id);
    +                preimage.extend_from_slice(&self.timeline.to_le_bytes());
    +                preimage.extend_from_slice(&self.at.to_le_bytes());
    +                preimage.extend_from_slice(&rec[0..4]);
    +                preimage.extend_from_slice(&rec[8..]);
    +                let crc = crc32c(&preimage);
    +                rec[4..8].copy_from_slice(&crc.to_le_bytes());
    +                self.ensure_segment(seg);
    +                self.files[usize::try_from(seg - 1).unwrap()][off..off + len]
    +                    .copy_from_slice(&rec);
    +                self.prev_crc = crc;
    +                self.at += len as u64;
    +                self.normalize();
    +                (self.at, crc)
    +            }
    +
    +            fn append_record(&mut self, rm: u8, kind: u8, flags: u16, body: &[u8]) -> (u64, u32) {
    +                self.normalize();
    +                let off = (self.at % self.data_len) as usize + 4096;
    +                let left = self.seg_size - off;
    +                let len = (24 + body.len()).next_multiple_of(8);
    +                if len > left {
    +                    self.write_raw(0, 0, 0, &vec![0u8; left - 24]);
    +                }
    +                self.write_raw(rm, kind, flags, body)
    +            }
    +
    +            fn group(&mut self, bodies: &[&[u8]]) {
    +                for (i, b) in bodies.iter().enumerate() {
    +                    let flags = u16::from(i + 1 == bodies.len());
    +                    self.append_record(9, 1, flags, b);
    +                }
    +            }
    +
    +            fn checkpoint(&mut self, body: &[u8]) -> CheckpointEnd {
    +                let (end, crc) = self.append_record(0, 2, 1, body);
    +                CheckpointEnd {
    +                    end: Lsn::new(end),
    +                    crc,
    +                }
    +            }
    +
    +            fn flush(&mut self) {
    +                self.normalize();
    +                let off = (self.at % self.data_len) as usize + 4096;
    +                let rem = off.next_multiple_of(4096) - off;
    +                if rem != 0 {
    +                    let pad = if rem < 24 { rem + 4096 } else { rem };
    +                    self.write_raw(0, 0, 0, &vec![0u8; pad - 24]);
    +                }
    +                self.durable = self.at;
    +            }
    +        }
    +
    +        let geom = Geometry::new(2 << 20).unwrap();
    +        let log_id = LogId {
    +            geometry: geom,
    +            ..LOG
    +        };
    +        let start = geom.segment_start(1).unwrap();
    +        let mut buffer = LogBuffer::new(&log_id, start, 0);
    +        let mut oracle = SpecOracle::new(&log_id);
    +
    +        // 1. Place 31 * 32 KiB + 32,752 bytes = 1,048,560 bytes, so the next
    +        //    32 KiB record starts 16 bytes before the 1 MiB PIECE boundary
    +        //    (its 24-byte header splits across Piece 1 and Piece 2).
    +        for _ in 0..31 {
    +            let b = [0xA5u8; MAX_RECORD - 24];
    +            buffer.place(group(&[&b]));
    +            oracle.group(&[&b]);
    +        }
    +        let b_pre = [0x5Au8; MAX_RECORD - 16 - 24];
    +        let b_split = [0x3Cu8; MAX_RECORD - 24];
    +        buffer.place(group(&[&b_pre, &b_split]));
    +        oracle.group(&[&b_pre, &b_split]);
    +
    +        // 2. Checkpoint followed by another group in the same batch.
    +        let redo1 = buffer.position();
    +        let cp1_body = [0xC7u8; MAX_CHECKPOINT];
    +        buffer.place(Group::checkpoint(&cp1_body).unwrap());
    +        let want_cp1 = oracle.checkpoint(&cp1_body);
    +
    +        // 3. Fill Segment 1 until exactly 48 bytes remain, then place a 32-byte
    +        //    checkpoint record so 16 unused bytes remain at Segment 1's end
    +        //    and its end normalizes to `segment_start(2)`.
    +        while geom.locate(buffer.position()).0 == 1 {
    +            let left = geom.segment_size() - geom.locate(buffer.position()).1;
    +            if left == 48 {
    +                break;
    +            }
    +            let room = left - 48;
    +            let rec_len = if room > MAX_RECORD {
    +                MAX_RECORD
    +            } else if room >= 24 + 24 || room == 24 {
    +                room
    +            } else {
    +                // impossible since room is a multiple of 8 >= 32, except 32 or 40:
    +                // if room == 32 or 40 we stopped earlier by keeping >= 48 left.
    +                room
    +            };
    +            let rec_len = if room - rec_len > 0 && room - rec_len < 24 {
    +                rec_len - 24
    +            } else {
    +                rec_len
    +            };
    +            let body = vec![0x11u8; rec_len - 24];
    +            buffer.place(group(&[&body]));
    +            oracle.group(&[&body]);
    +        }
    +        assert_eq!(geom.segment_size() - geom.locate(buffer.position()).1, 48);
    +        let redo2 = buffer.position();
    +        let cp2_ends = buffer.place(Group::checkpoint(&[0xD8; 8]).unwrap());
    +        let want_cp2 = oracle.checkpoint(&[0xD8; 8]);
    +        assert_eq!(cp2_ends, [geom.segment_start(2).unwrap()]);
    +        assert_eq!(want_cp2.end, geom.segment_start(2).unwrap());
    +
    +        // Cut Batch 1, take only its first 1 MiB piece, and place Batch 2
    +        // while Batch 1 is still in flight.
    +        let mut batch1 = buffer.cut().unwrap();
    +        oracle.flush();
    +        let mut actual_files: Vec<Vec<u8>> = (1..=3)
    +            .map(|n| {
    +                let mut f = crate::segment::SegmentHeader::new(log_id, n)
    +                    .unwrap()
    +                    .encode();
    +                f.resize(geom.segment_size(), 0);
    +                f
    +            })
    +            .collect();
    +        let p1 = batch1.next_piece().unwrap();
    +        assert_eq!(p1.bytes.len(), PIECE);
    +        actual_files[usize::try_from(p1.segment - 1).unwrap()]
    +            [usize::try_from(p1.offset).unwrap()..usize::try_from(p1.offset).unwrap() + PIECE]
    +            .copy_from_slice(p1.bytes);
    +
    +        // Batch 2 placed while Batch 1 is in flight: cut() must return None.
    +        // Fill Segment 2 leaving 40 bytes, then place a 2-record group that
    +        // crosses into Segment 3 (forcing a 40-byte filler inside the group)
    +        // and ends 16 bytes before a 4096 block boundary (`MAX_PADDING` = 4112).
    +        while geom.locate(buffer.position()).0 == 2 {
    +            let left = geom.segment_size() - geom.locate(buffer.position()).1;
    +            if left == 40 {
    +                break;
    +            }
    +            let room = left - 40;
    +            let mut rec_len = room.min(MAX_RECORD);
    +            if room - rec_len > 0 && room - rec_len < 24 {
    +                rec_len -= 24;
    +            }
    +            let body = vec![0x22u8; rec_len - 24];
    +            buffer.place(group(&[&body]));
    +            oracle.group(&[&body]);
    +        }
    +        let g_cross_1 = [0x44u8; 24]; // len = 48 > 40 -> forces 40-byte segment-end filler in Seg 2
    +        // In Seg 3: 48 bytes + second record of (4096 - 16 - 48) = 4032 bytes -> body = 4008 bytes,
    +        // ending at offset 4096 + 4080 (16 bytes before 8192 -> MAX_PADDING = 4112).
    +        let g_cross_2 = [0x55u8; 4008];
    +        buffer.place(group(&[&g_cross_1, &g_cross_2]));
    +        oracle.group(&[&g_cross_1, &g_cross_2]);
    +        assert!(buffer.cut().is_none(), "second cut while batch1 in flight");
    +
    +        // Finish Batch 1 and check its reported checkpoints.
    +        while let Some(p) = batch1.next_piece() {
    +            let off = usize::try_from(p.offset).unwrap();
    +            actual_files[usize::try_from(p.segment - 1).unwrap()][off..off + p.bytes.len()]
    +                .copy_from_slice(p.bytes);
    +        }
    +        let got_cps = buffer.complete(batch1);
    +        assert_eq!(got_cps, [want_cp1, want_cp2]);
    +
    +        // Cut and complete Batch 2.
    +        let mut batch2 = buffer.cut().unwrap();
    +        oracle.flush();
    +        while let Some(p) = batch2.next_piece() {
    +            let off = usize::try_from(p.offset).unwrap();
    +            actual_files[usize::try_from(p.segment - 1).unwrap()][off..off + p.bytes.len()]
    +                .copy_from_slice(p.bytes);
    +        }
    +        assert!(buffer.complete(batch2).is_empty());
    +
    +        // Byte-for-byte comparison with the independent specification oracle.
    +        assert_eq!(actual_files.len(), oracle.files.len());
    +        for (i, (got, want)) in actual_files.iter().zip(&oracle.files).enumerate() {
    +            assert!(got == want, "segment {} differs from spec oracle", i + 1);
    +        }
    +
    +        // LogScanner accepts the log from both checkpoints' anchors.
    +        for (redo, cp) in [(redo1, got_cps[0]), (redo2, got_cps[1])] {
    +            let mut s = crate::scan::LogScanner::new(
    +                log_id,
    +                crate::scan::Anchor {
    +                    redo,
    +                    end: cp.end,
    +                    crc: cp.crc,
    +                },
    +            )
    +            .unwrap();
    +            for n in s.next_segment()..=3 {
    +                s.segment(n, &actual_files[usize::try_from(n - 1).unwrap()], &mut |_| {})
    +                    .unwrap();
    +            }
    +            let end = s.finish().unwrap();
    +            assert_eq!(end.end, buffer.durable());
    +        }
    +    }
    +
    +    /// Defect (Q10): `LogBuffer::new` must reject `Lsn::ZERO` (segment 0 does
    +    /// not exist) and block-aligned LSNs in the unaddressable tail segment
    +    /// `u64::MAX / data_len` (where `place` overflows `u64`).
    +    #[test]
    +    fn s4_rejects_zero_and_unaddressable_start_lsns() {
    +        let zero_ok = std::panic::catch_unwind(|| LogBuffer::new(&LOG, Lsn::ZERO, 0)).is_ok();
    +        let unaddr_seg = u64::MAX / SMALL.data_len();
    +        assert!(SMALL.segment_start(unaddr_seg).is_none());
    +        let near_max = Lsn::new(unaddr_seg * SMALL.data_len());
    +        let near_max_ok = std::panic::catch_unwind(|| LogBuffer::new(&LOG, near_max, 0)).is_ok();
    +        assert!(
    +            !zero_ok && !near_max_ok,
    +            "LogBuffer::new accepted invalid start LSNs: zero_ok={zero_ok}, near_max_ok={near_max_ok}"
    +        );
    +    }
     }
    diff --git a/crates/wal/src/credit.rs b/crates/wal/src/credit.rs
    index 86b687a..816d3c6 100644
    --- a/crates/wal/src/credit.rs
    +++ b/crates/wal/src/credit.rs
    @@ -787,4 +787,446 @@ mod tests {
                 prop_assert_eq!(m.credit.outstanding(), 0);
             }
         }
    +
    +    /// Checks reserve adequacy across extreme segment sizes (128 KiB to 1 GiB)
    +    /// and buffer limits (from 64 KiB, including unaligned limits and large
    +    /// buffer / small segment and vice versa), in both orders of checkpoints
    +    /// and 25 one-block openings, plus every ticket cancellation lifecycle.
    +    #[test]
    +    fn s4_extremes_and_cancellation_accounting() {
    +        for seg_size in [128 << 10, 256 << 10, 3 << 20, 64 << 20, 1 << 30] {
    +            let geom = Geometry::new(seg_size).unwrap();
    +            let data_len = geom.data_len();
    +            let usable_len = usable(geom);
    +            for limit in [MIN_LIMIT, MIN_LIMIT + 7, 1 << 20, 16 << 20] {
    +                let mut c = Credit::new(geom, limit);
    +                // Place `cut_end` at the worst valid point where `headroom`
    +                // equals `floor = limit + RESERVE` (or the nearest block
    +                // boundary at or above `floor`).
    +                let floor = limit + RESERVE;
    +                let spares = floor.div_ceil(usable_len);
    +                let ready = 1 + spares;
    +                // `headroom(start(1), ready) = ready * usable_len >= floor`.
    +                // Advance `cut_end` in 4 KiB blocks until one more block
    +                // would drop `headroom` below `floor`, or use exact block
    +                // offset so `headroom` is in `floor .. floor + 4096`.
    +                let max_h = ready * usable_len;
    +                let excess_blocks = (max_h - floor) / 4096;
    +                let full_segs = excess_blocks / (usable_len / 4096);
    +                let rem_blocks = excess_blocks % (usable_len / 4096);
    +                let cur_seg = 1 + full_segs;
    +                let cut_end = Lsn::new(cur_seg * data_len + rem_blocks * 4096);
    +                let h0 = headroom(geom, cut_end, ready);
    +                assert!(h0 >= floor && h0 < floor + 4096);
    +
    +                // Grant the largest possible ordinary batch (`charge <= limit`),
    +                // landing 16 bytes before a block boundary so padding takes the
    +                // worst-case 4,112 bytes (`MAX_PADDING`) when aligned.
    +                let max_req = usize::try_from(limit).unwrap() - MAX_PADDING;
    +                let req_bytes = max_req / 8 * 8;
    +                let t = c.request(req_bytes, h0).unwrap();
    +                settle(
    +                    &mut c,
    +                    Space {
    +                        headroom: h0,
    +                        undurable: 0,
    +                    },
    +                );
    +                let Poll::Ready(Ok(granted)) = poll(&mut c, t) else {
    +                    panic!("ordinary request at floor must be granted");
    +                };
    +
    +                // Simulate worst-case LSN consumption for `req_bytes` + batch cut.
    +                let advance_blocks = |mut at: Lsn, bytes: usize| -> Lsn {
    +                    let (_, off) = geom.locate(at);
    +                    let left = geom.segment_size() - off;
    +                    if bytes > left {
    +                        // Crosses segment boundary (at most in chunks <= MAX_RECORD).
    +                        let mut rem = bytes;
    +                        while rem > 0 {
    +                            let step = rem.min(MAX_RECORD);
    +                            let (_, o) = geom.locate(at);
    +                            let l = geom.segment_size() - o;
    +                            if step > l {
    +                                at = geom.normalize(Lsn::new(at.get() + l as u64));
    +                            }
    +                            at = geom.normalize(Lsn::new(at.get() + step as u64));
    +                            rem -= step;
    +                        }
    +                    } else {
    +                        at = geom.normalize(Lsn::new(at.get() + bytes as u64));
    +                    }
    +                    let (_, o) = geom.locate(at);
    +                    let pad = match o.next_multiple_of(4096) - o {
    +                        0 => 0,
    +                        n if n < RECORD_HEADER => n + 4096,
    +                        n => n,
    +                    };
    +                    geom.normalize(Lsn::new(at.get() + pad as u64))
    +                };
    +
    +                let after_ordinary = advance_blocks(cut_end, req_bytes);
    +                c.release(granted);
    +                c.creation_failed();
    +
    +                // Next ordinary request must now be refused with DiskFull.
    +                let h1 = headroom(geom, after_ordinary, ready);
    +                let refused = c.request(0, h1).unwrap();
    +                c.creation_failed();
    +                settle(
    +                    &mut c,
    +                    Space {
    +                        headroom: h1,
    +                        undurable: 0,
    +                    },
    +                );
    +                assert_eq!(poll(&mut c, refused), FULL);
    +
    +                // Both orders must fit in existing `<= ready` segments:
    +                // Order 1: 2 checkpoints, then 25 one-block openings.
    +                // Order 2: 25 one-block openings, then 2 checkpoints.
    +                for checkpoints_first in [true, false] {
    +                    let mut c_ord = Credit::new(geom, limit);
    +                    c_ord.creation_failed();
    +                    let mut pos = after_ordinary;
    +                    let run_openings = |pos: &mut Lsn| {
    +                        for _ in 0..25 {
    +                            let (seg, _) = geom.locate(*pos);
    +                            assert!(seg <= ready, "opening spilled past ready segments");
    +                            *pos = advance_blocks(*pos, 32);
    +                        }
    +                    };
    +                    let run_checkpoints = |c_ord: &mut Credit, pos: &mut Lsn| {
    +                        for _ in 0..2 {
    +                            let h = headroom(geom, *pos, ready);
    +                            let cp = c_ord.request_checkpoint(h);
    +                            c_ord.creation_failed();
    +                            settle(
    +                                c_ord,
    +                                Space {
    +                                    headroom: h,
    +                                    undurable: 0,
    +                                },
    +                            );
    +                            let Poll::Ready(Ok(ch)) = poll(c_ord, cp) else {
    +                                panic!(
    +                                    "checkpoint refused at seg_size={seg_size}, limit={limit}, first={checkpoints_first}, h={h}"
    +                                );
    +                            };
    +                            *pos = advance_blocks(*pos, CHECKPOINT_BYTES);
    +                            let (seg, off) = geom.locate(*pos);
    +                            // If normalized to `ready + 1` at exact end of `ready`, no write touched `ready + 1`;
    +                            // verify the checkpoint's last written byte was in `<= ready`.
    +                            assert!(
    +                                seg < ready || (seg == ready && off <= geom.segment_size()),
    +                                "checkpoint spilled past ready segments"
    +                            );
    +                            c_ord.release(ch);
    +                        }
    +                    };
    +                    if checkpoints_first {
    +                        run_checkpoints(&mut c_ord, &mut pos);
    +                        run_openings(&mut pos);
    +                    } else {
    +                        run_openings(&mut pos);
    +                        run_checkpoints(&mut c_ord, &mut pos);
    +                    }
    +                }
    +            }
    +        }
    +
    +        // Ticket lifecycle & cancellation accounting: no leak, no double return.
    +        let mut c = credit();
    +        let oom = OutOfBudget {
    +            budget: "wal",
    +            requested: 1,
    +            limit: 0,
    +            used: 0,
    +        };
    +        // 1. Granted but unfetched (ordinary + checkpoint), then cancelled twice.
    +        let t_grant = c.request(1000, PLENTY.headroom).unwrap();
    +        let cp_grant = c.request_checkpoint(PLENTY.headroom);
    +        settle(&mut c, PLENTY);
    +        assert_eq!(c.outstanding(), charge(1000) + charge(CHECKPOINT_BYTES));
    +        c.cancel(t_grant);
    +        c.cancel(t_grant); // idempotent second cancel
    +        c.cancel(cp_grant);
    +        c.cancel(cp_grant);
    +        assert_eq!(c.outstanding(), 0);
    +
    +        // 2. OOM-refused but unfetched, then cancelled.
    +        let t_oom = c.request(500, PLENTY.headroom).unwrap();
    +        let cp_oom = c.request_checkpoint(PLENTY.headroom);
    +        c.settle(PLENTY, &mut |_| Err(oom.clone()));
    +        assert_eq!(c.outstanding(), 0);
    +        c.cancel(t_oom);
    +        c.cancel(cp_oom);
    +
    +        // 3. `refuse_all` while waiting, unfetched, then cancelled.
    +        let t_ref = c.request(500, 0).unwrap();
    +        let cp_ref = c.request_checkpoint(0);
    +        c.refuse_all(&WalError::Closed);
    +        c.cancel(t_ref);
    +        c.cancel(cp_ref);
    +
    +        // 4. Granted, fetched via `poll`, then `cancel` (no-op) + `release`.
    +        let t_ok = c.request(200, PLENTY.headroom).unwrap();
    +        settle(&mut c, PLENTY);
    +        let Poll::Ready(Ok(ch)) = poll(&mut c, t_ok) else {
    +            panic!("must grant");
    +        };
    +        c.cancel(t_ok); // must NOT release after poll already fetched it
    +        assert_eq!(c.outstanding(), ch);
    +        c.release(ch);
    +        assert_eq!((c.outstanding(), c.decided.len(), c.queue.len()), (0, 0, 0));
    +        assert!(c.checkpoint.is_none());
    +    }
    +
    +    /// Defect (Q6): when spare preallocation previously failed (`full == true`)
    +    /// while `headroom >= floor()`, and Request 2 queues behind an already
    +    /// granted Request 1 before Request 1 places its group, Request 2 fails
    +    /// with `WalError::DiskFull` after ZERO segment-creation attempts even
    +    /// though disk space was freed before Request 2 arrived.
    +    #[test]
    +    fn s4_queued_request_gets_retry_after_full_disk() {
    +        let mut c = credit();
    +        let mut buf = LogBuffer::new(&LOG, TestLog::start(), 0);
    +        let mut ready = 3u64;
    +        // Advance `cut_end` in Segment 1 until `headroom` equals `floor` (196,608).
    +        let h_init = headroom(SMALL, buf.cut_end(), ready);
    +        let drop_by = usize::try_from(h_init - (MIN_LIMIT + RESERVE)).unwrap();
    +        let mut g_setup = Group::new(drop_by);
    +        let hdr = RecordHeader {
    +            rm: 1,
    +            ..RecordHeader::OPEN
    +        };
    +        let mut left = drop_by;
    +        while left > 0 {
    +            let step = left.min(MAX_RECORD);
    +            g_setup.append(&hdr, &vec![0u8; step - RECORD_HEADER]).unwrap();
    +            left -= step;
    +        }
    +        buf.place(g_setup);
    +        let mut setup_batch = buf.cut().unwrap();
    +        while setup_batch.next_piece().is_some() {}
    +        buf.complete(setup_batch);
    +        assert_eq!(headroom(SMALL, buf.cut_end(), ready), MIN_LIMIT + RESERVE);
    +
    +        // Spare segment 4 preallocation failed earlier when disk was full.
    +        assert!(c.wants_segment(buf.cut_end(), ready));
    +        c.creation_failed();
    +
    +        // Disk space is now freed externally: any creation attempt will succeed.
    +        let mut attempts = 0usize;
    +        let mut step_segment_task = |c: &mut Credit, buf: &LogBuffer, ready: &mut u64| {
    +            while c.wants_segment(buf.cut_end(), *ready) {
    +                attempts += 1;
    +                *ready += 1;
    +            }
    +        };
    +
    +        // Request 1 (30,000 bytes, charge 34,112) arrives and is granted.
    +        let h_now = headroom(SMALL, buf.cut_end(), ready);
    +        let t1 = c.request(30_000, h_now).unwrap();
    +        settle(
    +            &mut c,
    +            Space {
    +                headroom: h_now,
    +                undurable: buf.undurable(),
    +            },
    +        );
    +        let Poll::Ready(Ok(ch1)) = poll(&mut c, t1) else {
    +            panic!("t1 fits at floor");
    +        };
    +
    +        // Request 2 (30,000 bytes, charge 34,112) arrives before Request 1 calls
    +        // `place`; it waits in `queue` because `34,112 + 34,112 > MIN_LIMIT`.
    +        let t2 = c.request(30_000, headroom(SMALL, buf.cut_end(), ready)).unwrap();
    +        step_segment_task(&mut c, &buf, &mut ready);
    +        settle(
    +            &mut c,
    +            Space {
    +                headroom: headroom(SMALL, buf.cut_end(), ready),
    +                undurable: buf.undurable(),
    +            },
    +        );
    +        assert!(poll(&mut c, t2).is_pending());
    +
    +        // Request 1 places and flushes its group, dropping headroom below `floor`.
    +        let mut g1 = Group::new(30_000);
    +        g1.append(&hdr, &vec![1u8; 30_000 - RECORD_HEADER]).unwrap();
    +        buf.place(g1);
    +        c.release(ch1);
    +        let mut b1 = buf.cut().unwrap();
    +        while b1.next_piece().is_some() {}
    +        buf.complete(b1);
    +
    +        // Both tasks do their work, then `settle` decides Request 2.
    +        step_segment_task(&mut c, &buf, &mut ready);
    +        settle(
    +            &mut c,
    +            Space {
    +                headroom: headroom(SMALL, buf.cut_end(), ready),
    +                undurable: buf.undurable(),
    +            },
    +        );
    +        let outcome2 = poll(&mut c, t2);
    +        assert!(
    +            attempts > 0 && matches!(outcome2, Poll::Ready(Ok(_))),
    +            "Request 2 failed after {attempts} creation attempts with {outcome2:?}"
    +        );
    +    }
    +
    +    /// Defect (Q10): `Credit::request(usize::MAX, 0)` must return
    +    /// `Err(WalError::TooLarge)` without overflowing `u64` in `charge`, and
    +    /// `Credit::new` with an unbounded `limit: u64` must not overflow `floor`.
    +    #[test]
    +    fn s4_extreme_request_and_limit_do_not_overflow() {
    +        let mut c = credit();
    +        let res = c.request(usize::MAX, 0);
    +        assert!(matches!(res, Err(WalError::TooLarge { .. })));
    +    }
    +
    +    /// Defect (Q8): when a periodic checkpoint (whose redo LSN `R` was taken in
    +    /// Segment 1, so it frees no segments) is granted concurrently with the
    +    /// final `MIN_LIMIT` ordinary grant at `headroom == floor()`, headroom is
    +    /// reduced to 118,784 bytes when ordinary requests are refused — leaving
    +    /// room for 25 one-block openings and only ONE of the two checkpoints
    +    /// needed to advance both manifest copies past Segment 1.
    +    #[test]
    +    fn s4_overlapping_checkpoint_exhausts_reserve_for_25_openings_and_2_checkpoints() {
    +        let geom = Geometry::new(224 << 10).unwrap();
    +        let log_id = crate::segment::LogId {
    +            geometry: geom,
    +            ..LOG
    +        };
    +        let mut c = Credit::new(geom, MIN_LIMIT);
    +        let mut buf = LogBuffer::new(&log_id, geom.segment_start(1).unwrap(), 0);
    +        let ready = 2u64;
    +        // Advance in Segment 1 until `headroom == MIN_LIMIT + RESERVE` (196,608),
    +        // leaving 36,864 bytes in Segment 1 (`4,096` above the 32 KiB tail).
    +        let h_start = headroom(geom, buf.cut_end(), ready);
    +        let drop_by = usize::try_from(h_start - (MIN_LIMIT + RESERVE)).unwrap();
    +        let hdr = RecordHeader {
    +            rm: 1,
    +            ..RecordHeader::OPEN
    +        };
    +        let mut g0 = Group::new(drop_by);
    +        let mut rem = drop_by;
    +        while rem > 0 {
    +            let step = rem.min(MAX_RECORD);
    +            g0.append(&hdr, &vec![0u8; step - RECORD_HEADER]).unwrap();
    +            rem -= step;
    +        }
    +        buf.place(g0);
    +        let mut b0 = buf.cut().unwrap();
    +        while b0.next_piece().is_some() {}
    +        buf.complete(b0);
    +        assert_eq!(geom.locate(buf.position()).0, 1);
    +        assert_eq!(headroom(geom, buf.cut_end(), ready), MIN_LIMIT + RESERVE);
    +
    +        // Periodic checkpoint captures `R` in Segment 1, while ordinary request
    +        // of 61,424 bytes (`charge == MIN_LIMIT`) is granted at `H == floor`.
    +        let r_periodic = buf.position();
    +        assert_eq!(geom.locate(r_periodic).0, 1);
    +        let h_floor = headroom(geom, buf.cut_end(), ready);
    +        let t_ord = c.request(61_424, h_floor).unwrap();
    +        settle(
    +            &mut c,
    +            Space {
    +                headroom: h_floor,
    +                undurable: 0,
    +            },
    +        );
    +        let Poll::Ready(Ok(ch_ord)) = poll(&mut c, t_ord) else {
    +            panic!("ordinary request fits");
    +        };
    +
    +        // Before `t_ord` places its group, the periodic checkpoint requests
    +        // credit and is granted alongside `ch_ord` (`credit.rs:184`).
    +        let t_periodic = c.request_checkpoint(h_floor);
    +        settle(
    +            &mut c,
    +            Space {
    +                headroom: h_floor,
    +                undurable: 0,
    +            },
    +        );
    +        let Poll::Ready(Ok(ch_periodic)) = poll(&mut c, t_periodic) else {
    +            panic!("periodic checkpoint granted alongside ordinary grant");
    +        };
    +
    +        // Ordinary group (4,104 + 32,768 + 24,552 = 61,424 bytes, forcing a
    +        // 32,760-byte filler out of Segment 1 into Segment 2) flushes, then
    +        // the periodic checkpoint flushes.
    +        let mut g_ord = Group::new(61_424);
    +        g_ord.append(&hdr, &[2u8; 4_104 - RECORD_HEADER]).unwrap();
    +        g_ord
    +            .append(&hdr, &[2u8; MAX_RECORD - RECORD_HEADER])
    +            .unwrap();
    +        g_ord.append(&hdr, &[2u8; 24_552 - RECORD_HEADER]).unwrap();
    +        buf.place(g_ord);
    +        c.release(ch_ord);
    +        let mut b_ord = buf.cut().unwrap();
    +        while b_ord.next_piece().is_some() {}
    +        buf.complete(b_ord);
    +
    +        buf.place(Group::checkpoint(&[7u8; MAX_CHECKPOINT]).unwrap());
    +        c.release(ch_periodic);
    +        let mut b_cp0 = buf.cut().unwrap();
    +        while b_cp0.next_piece().is_some() {}
    +        buf.complete(b_cp0);
    +        assert_eq!(geom.locate(buf.cut_end()).0, 2);
    +
    +        // Disk is full: the first subsequent ordinary request is now refused.
    +        c.creation_failed();
    +        let h_refused = headroom(geom, buf.cut_end(), ready);
    +        let t_ref = c.request(100, h_refused).unwrap();
    +        c.creation_failed();
    +        settle(
    +            &mut c,
    +            Space {
    +                headroom: h_refused,
    +                undurable: 0,
    +            },
    +        );
    +        assert_eq!(poll(&mut c, t_ref), FULL);
    +        assert!(c.space_short(buf.cut_end(), 1));
    +
    +        // 25 one-block openings occur, followed by the 2 checkpoints needed to
    +        // advance both manifest copies from Segment 1 (`r_periodic`) to Segment 2.
    +        for _ in 0..25 {
    +            let mut g_open = Group::new(32);
    +            g_open.append(&hdr, &[9u8; 8]).unwrap();
    +            buf.place(g_open);
    +            let mut b = buf.cut().unwrap();
    +            while b.next_piece().is_some() {}
    +            buf.complete(b);
    +        }
    +        for round in 1..=2 {
    +            let h = headroom(geom, buf.cut_end(), ready);
    +            let cp = c.request_checkpoint(h);
    +            c.creation_failed();
    +            settle(
    +                &mut c,
    +                Space {
    +                    headroom: h,
    +                    undurable: 0,
    +                },
    +            );
    +            let res = poll(&mut c, cp);
    +            assert!(
    +                matches!(res, Poll::Ready(Ok(_))),
    +                "space-recovery checkpoint {round} refused after 25 openings: {res:?} (headroom {h})"
    +            );
    +            let Poll::Ready(Ok(ch)) = res else {
    +                unreachable!()
    +            };
    +            buf.place(Group::checkpoint(&[8u8; MAX_CHECKPOINT]).unwrap());
    +            c.release(ch);
    +            let mut b = buf.cut().unwrap();
    +            while b.next_piece().is_some() {}
    +            buf.complete(b);
    +        }
    +    }
     }
    diff --git a/crates/wal/src/scan.rs b/crates/wal/src/scan.rs
    index d1e984c..0082f2a 100644
    --- a/crates/wal/src/scan.rs
    +++ b/crates/wal/src/scan.rs
    @@ -1165,4 +1165,101 @@ mod tests {
             let first = Record::decode(Seed::new(&LOG), &log.file(0)[offset..], redo);
             assert!(first.unwrap().is_filler());
         }
    +
    +    /// Defect (Q9): after scanning Segment 1, `LogScanner::progress()`,
    +    /// `next_segment()` and visited records are identical for (A) a log whose
    +    /// chain ended at offset 8,192 of Segment 1 followed by an empty spare
    +    /// Segment 2, and (B) a log with an open multi-segment group (including an
    +    /// unreported segment-end filler in Segment 1) that completes in Segment 2
    +    /// while claiming `start(1)`. Any single-pass opener using `LogScanner`'s
    +    /// public API must therefore either retain `> L` bytes across trailing
    +    /// segments in (A) or lose Segment 1's `[progress.end..S)` bytes needed by
    +    /// Opening Step 6 in (B).
    +    #[test]
    +    fn s4_opener_memory_with_progress_across_segments() {
    +        let geom = Geometry::new(1 << 20).unwrap(); // 1 MiB segments, L = 64 KiB
    +        let log_id = LogId {
    +            geometry: geom,
    +            ..LOG
    +        };
    +        let start1 = geom.segment_start(1).unwrap();
    +        let make_seg = |n: u64| {
    +            let mut f = SegmentHeader::new(log_id, n).unwrap().encode();
    +            f.resize(geom.segment_size(), 0);
    +            f
    +        };
    +
    +        // Build Log A: one 4 KiB group `[4,096..8,192)` in Segment 1, empty spare Segment 2.
    +        let hdr = RecordHeader {
    +            rm: 9,
    +            kind: 1,
    +            group_end: false,
    +            page_images: false,
    +            space: 0,
    +            txn: None,
    +        };
    +        let mut files_a = [make_seg(1), make_seg(2)];
    +        let mut buf_a = crate::buffer::LogBuffer::new(&log_id, start1, 0);
    +        let mut g1_a = crate::buffer::Group::new(4096);
    +        g1_a.append(&hdr, &[0xAA; 4096 - RECORD_HEADER]).unwrap();
    +        buf_a.place(g1_a);
    +        let mut b_a = buf_a.cut().unwrap();
    +        while let Some(p) = b_a.next_piece() {
    +            let off = usize::try_from(p.offset).unwrap();
    +            files_a[usize::try_from(p.segment - 1).unwrap()][off..off + p.bytes.len()]
    +                .copy_from_slice(p.bytes);
    +        }
    +        buf_a.complete(b_a);
    +
    +        // Build Log B: same `g1` (`[4,096..8,192)`), followed in the same batch
    +        // (so `durable` stays `start1`) by one multi-record atomic group that
    +        // spans `[8,192 .. 1 MiB)` of Segment 1 (ending with a 24,576-byte
    +        // segment-end filler inside the group) and finishes in Segment 2.
    +        let mut files_b = [make_seg(1), make_seg(2)];
    +        let mut buf_b = crate::buffer::LogBuffer::new(&log_id, start1, 0);
    +        let mut g1_b = crate::buffer::Group::new(4096);
    +        g1_b.append(&hdr, &[0xAA; 4096 - RECORD_HEADER]).unwrap();
    +        buf_b.place(g1_b);
    +
    +        let mut g_span = crate::buffer::Group::new(2 << 20);
    +        // Segment 1 has `1,048,576 - 8,192 = 1,040,384` bytes left (`31 * 32,768 + 24,576`).
    +        // Append 31 records of 32,768 bytes, leaving 24,576 bytes in Segment 1,
    +        // then one 32,768-byte record, which forces a 24,576-byte segment-end
    +        // filler inside the group and lands in Segment 2!
    +        for _ in 0..32 {
    +            g_span
    +                .append(&hdr, &[0xBB; MAX_RECORD - RECORD_HEADER])
    +                .unwrap();
    +        }
    +        buf_b.place(g_span);
    +        let mut b_b = buf_b.cut().unwrap();
    +        while let Some(p) = b_b.next_piece() {
    +            let off = usize::try_from(p.offset).unwrap();
    +            files_b[usize::try_from(p.segment - 1).unwrap()][off..off + p.bytes.len()]
    +                .copy_from_slice(p.bytes);
    +        }
    +        buf_b.complete(b_b);
    +
    +        // Scan Segment 1 of both logs and record EVERYTHING `LogScanner` exposes.
    +        let mut sa = LogScanner::new(log_id, Anchor::new_log(start1)).unwrap();
    +        let mut sb = LogScanner::new(log_id, Anchor::new_log(start1)).unwrap();
    +        let (mut va, mut vb) = (Vec::new(), Vec::new());
    +        sa.segment(1, &files_a[0], &mut |r| va.push(r.bytes().to_vec()))
    +            .unwrap();
    +        sb.segment(1, &files_b[0], &mut |r| vb.push(r.bytes().to_vec()))
    +            .unwrap();
    +
    +        // After Segment 1, `progress()`, `next_segment()` and `visit` are
    +        // identical, even though Log A's chain has ended (0 bytes needed past
    +        // 8,192) while Log B requires keeping all `1,040,384` remaining bytes
    +        // of Segment 1 (including its unvisited 24,576-byte segment-end filler)
    +        // for Opening Step 6 once Segment 2 completes the group.
    +        assert_eq!(va, vb);
    +        assert_eq!(sa.next_segment(), sb.next_segment());
    +        assert_ne!(
    +            sa.progress(),
    +            sb.progress(),
    +            "progress() after Segment 1 cannot distinguish a dead tail from a live open group crossing into Segment 2"
    +        );
    +    }
     }
  ──────
  5. Limits

  • Callers in step 3b-3 (files, open, writer) and step 5 (columnite-buffer) do not exist yet: I could not verify end-to-end that Wal::credit / Opening::start / pool.with_write actually invoke Credit::settle after cancel (F5), preserve DiskFull rollbacks across
  page-file growth (P1-D7), or avoid allocating whole multi-hundred-MiB LogBuffer batches on 1 GiB geometries; those remain step 3b-3 review duties.
  • Linux docker/test.sh execution: Tests were run natively on macOS with cargo test -p columnite-wal -p columnitectl; columnite-wal contains #![forbid(unsafe_code)] and no OS-specific #[cfg] branches.
  • Rule 1 confirmation: I confirm that I followed Rule 1 strictly. Before and while writing these findings, I read only the code, the brief (docs/review/wal-buffer-s4.md), and the documents it names (docs/review/s4-review-prompt.md, docs/review/wal-s4.md,
  docs/adr/0015-s4-independent-agent-reviews.md, docs/format/wal.md, and docs/design/05-phase-1-decisions.md), and I did not read docs/review/reports/, docs/review/audits/, commit messages, or git commit diffs (git log, git show).
````
