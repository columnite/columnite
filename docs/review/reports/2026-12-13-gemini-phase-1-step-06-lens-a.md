# Phase 1 review, step 6 (recovery and checkpoints), lens A, commit 192deb5

- **Reviewer:** Gemini 4 Carbon, high effort, run by the maintainer (`agy`)
- **Author model:** Claude Opus 5.5
- **Brief:** [step-06-recovery-and-checkpoints.md](../phase-1/step-06-recovery-and-checkpoints.md), lens A
- **Verdict:** reject. All findings were checked; what was done with each is under
  [Disposition](#disposition).

The report follows as pasted from the terminal, which wrapped its lines, with the `git diff` of the
reviewer's tests that it printed. Spaces at line ends were removed.

````text
  Phase 1 Step 6 Review — Lens A (Durability and Correctness)

  1. Verdict

  reject
  Finding 1 is a blocking defect under the brief's criteria ("a panic or a non-XX001 answer to corrupt input in 5"): Pool::redo does not validate common page headers on restored full-page images, sealing corrupt format >= 2 images from a format-1 WAL into
  pages/main.db and failing Store::open with SQLSTATE 0A000 (FEATURE_NOT_SUPPORTED) instead of XX001 (DATA_CORRUPTED)—or succeeding (Ok) when not evicted. In addition, three non-trivial defects in checkpointer.rs and Pool::redo (Findings 2–4) cause the checkpointer
  to sleep forever while triggers hold, skip clean-shutdown/idle checkpoints (exposing acknowledged writes to silent 1-bit WAL rot after clean Store::close) or fire spurious checkpoints on a still log, and accept imageless first records after the redo LSN.
  ──────
  2. Findings

  Finding 1 (Blocking — Q5): Pool::redo skips PageHeader::read_from on restored full-page images, poisoning main.db and returning 0A000 on corrupt WAL input

  • Location: crates/buffer/src/pool.rs:1048-1057, crates/buffer/src/access.rs:150-153, crates/buffer/src/page.rs:254-278.
  • Severity: Blocking (non-XX001 answer to corrupt input in Question 5; accepts and seals corrupt headers into pages/main.db).
  • Scenario: A format-1 WAL segment cannot legally carry a page image with format != 1 (docs/format/wal.md:90-94, crates/buffer/src/page.rs:48), format = 0, or owner = INDEX_BIT (0x8000_0000). On Base::Image(image), Pool::redo calls page.restore(image) and checks
  only found.page_id() != id, found.page_lsn() > record.start(), and apply(...) (Page has no .format() accessor, so apply cannot inspect format).
      1. If a corrupt format-1 WAL record has image[6..8] = 2 (format = 2) for PageId(1), followed by eviction of PageId(1) during redo and a later Base::Page record for PageId(1): Pool::write (crates/buffer/src/pool.rs:787) seals the format = 2 page with a valid
      CRC32C into pages/main.db, and permit.load (crates/buffer/src/pool.rs:914) verifies that CRC and fails Store::open with PageError::UnknownFormat { format: 2 } → SQLSTATE 0A000 instead of XX001.
      2. If PageId(1) is not evicted during redo, Store::open returns Ok(store) for format = 2, format = 0, or owner = 0x8000_0000, and the next checkpoint seals the corrupt header into pages/main.db.
  • Evidence: Test store::tests::redo_corrupt_page_image_header_must_be_xx001 fails on unchanged code (left: SqlState(0A000), right: SqlState(XX001)).
  • Suggested fix: After Base::Image(image) => page.restore(image) in crates/buffer/src/pool.rs:1048, validate the common header via PageHeader::read_from(buf) and map any Err(_) (including UnknownFormat) to Err(corrupt()) (PoolError::Redo(record.start(), Some(id)),
  SQLSTATE XX001).

  Finding 2 (Major — Q7): Checkpointer sleeps forever while wal_bytes, interval, and idle triggers hold after a full disk at position <= last_end clears

  • Location: crates/storage/src/store/checkpointer.rs:274-303, crates/wal/src/writer.rs:149-155.
  • Severity: Major (unbounded WAL growth; automatic checkpoints permanently stop).
  • Scenario: Whenever checkpointer::run evaluates wait while self.wal.is_full() and position <= t.last_end both hold (e.g., create_segment fails with NoSpace and then a checkpoint finishes while capacity still prevents a spare segment):
      • Shared::deadline (crates/storage/src/store/checkpointer.rs:277-282) checks position <= t.last_end first and returns None (no timer).
      • Shared::watch_at (crates/storage/src/store/checkpointer.rs:293-298) checks self.wal.is_full() first and returns Lsn::new(u64::MAX).
      • The task blocks in shared.wait(Some(Lsn::MAX), None). Once disk space is freed and writers append records, Credit::settle (crates/wal/src/credit.rs:220-222) clears self.full = false without space_short becoming true and without waking state.watch. Because
      watch.0 == u64::MAX and timer == None, the checkpointer never wakes again regardless of wal_bytes, interval, or idle.
  • Evidence: Test store::tests::checkpointer_wakes_once_full_disk_at_open_clears fails on unchanged code (automatic_checkpoints() == 0 after freeing space, writing 6 allocations past wal_bytes, and sleeping 30 s past idle and interval).
  • Suggested fix: Check if position <= t.last_end before if self.wal.is_full() in Shared::watch_at, and wake state.watch in crates/wal/src/writer.rs:149-155 whenever credit.is_full() transitions from true to false (which also eliminates the 1 s RETRY polling timer
  in Shared::deadline at crates/storage/src/store/checkpointer.rs:280-282).
  Finding 3 (Major — Q7): t.last_end = block_end(anchor.end) misdetects log growth in both directions—skipping idle and clean-shutdown checkpoints or checkpointing a still log
  • Location: crates/storage/src/store/checkpointer.rs:207, crates/storage/src/store/checkpointer.rs:225, crates/storage/src/store/checkpointer.rs:263, crates/wal/src/segment.rs:355-361, crates/wal/src/buffer.rs:321-329.
  • Severity: Major (cleanly closed database skips shutdown checkpoint, allowing silent loss of acknowledged writes on 1-bit WAL rot; still database takes spurious checkpoint).
  • Scenario:
      1. False negative (missed idle/interval/shutdown checkpoint): Wal::checkpoint (crates/wal/src/writer.rs:326-327) places its 24-byte record ending at anchor.end and yields on wait_durable. Any pool.with_write group G placed into the uncut buffer before the
      flusher cuts the batch—fitting with a 24-byte filler inside block_end(anchor.end) (up to 4,048 bytes)—is padded to block_end(anchor.end). Thus wal.insert_position() == block_end(anchor.end) == t.last_end even though G was acknowledged after anchor.end (M).
      Neither idle/interval nor Store::close (Shared::last) takes a checkpoint (grown == false), and Pool::close leaves dirty pages un-flushed. If 1 bit flips at rest in a trailing 512-byte sector of that WAL block (inside G, after M), the next Store::open sees
      intact records up to M, treats G as a torn tail, and silently loses acknowledged data on a cleanly closed database.
      2. False positive (checkpoint on a still log): In LogBuffer::padding (crates/wal/src/buffer.rs:321-329), when a batch containing the checkpoint record ends with 8 or 16 bytes left before a 4 KiB boundary (n < RECORD_HEADER, outside a segment's last block),
      cut() pads by n + 4096 (4,104 or 4,112 bytes) to block_end(anchor.end) + 4096. Because t.last_end is block_end(anchor.end), position > t.last_end holds immediately with zero subsequent writes, firing a spurious checkpoint after idle (or at Store::close).
  • Evidence: Both store::tests::clean_shutdown_and_idle_checkpoint_after_same_block_write (value after 1-bit WAL rot=Some(444) (expected Some(777))) and store::tests::no_checkpoint_while_log_stays_still_after_cross_block_padding (left: (1, Lsn(233472)), right: (0,
  Lsn(229376))) fail on unchanged code.
  • Suggested fix: Track last_group_end: Lsn in LogBuffer (updated only in LogBuffer::place, never on batch fillers), initialize Turn::last_end = wal.last_group_end(), set t.last_end = anchor.end in Shared::take, and define growth as wal.last_group_end() > t.
  last_end.
  Finding 4 (Medium — Q2, Q5): Pool::redo accepts imageless first records after R when main.db has R < page_lsn <= record.start(), and misses slot conflicts across eviction
  • Location: crates/buffer/src/pool.rs:1028-1057.
  • Severity: Medium (format-invariant violation of docs/format/wal.md:131-132 not refused).
  • Scenario: When Pool::redo encounters a Base::Page record for a page not in state.table, it calls permit.load(id, slot) and rejects stale only if found.page_lsn() <= state.image_from (page_lsn <= R). If an earlier crashed run already flushed that page to main.db
  with R < page_lsn <= record.start(), stale is false and Pool::redo accepts the record even though this redo never wrote the page. Likewise, frame.slot == slot (crates/buffer/src/pool.rs:1041) only checks frames currently in state.table, so a corrupt second
  Base::Image/Base::Empty record naming a different slot for an evicted PageId is accepted.
  • Evidence: Test store::tests::redo_refuses_imageless_first_record_when_disk_page_exceeds_redo_lsn fails on unchanged code (Store::open returns Ok).
  • Suggested fix: In Log::Recovering, track redone: FxHashMap<PageId, Slot> for this recovery pass; refuse Base::Page before permit.load if !redone.contains_key(&id), and refuse any record whose slot differs from redone[&id].
  Finding 5 (Minor — Q5, Q7, Q10): Error diagnostics and full-disk polling timer

  • Locations: crates/buffer/src/pool.rs:1025-1026, crates/buffer/src/pool/error.rs:139-143, crates/storage/src/store/checkpointer.rs:242, crates/storage/src/store/checkpointer.rs:280-282, crates/storage/src/store.rs:98.
  • Severity: Minor.
  • Details & fixes:
      1. PoolError::Redo(record.start(), None) omits PageId even when body.len() >= 8 fails change::decode (e.g., slot == 0, bad prefix flags, short image), and PoolError::Page during Pool::redo omits the record's LSN and uses PageError::hint() without warning to
      keep WAL/manifest files (against P1-A16). Parse PageId first when body.len() >= 8, and wrap/preserve the WAL/manifest hint on PoolError::Page.
      2. Shared::advance (crates/storage/src/store/checkpointer.rs:242) hardcodes wal.stop("update", "MANIFEST", SysError::Io) instead of forwarding ManifestError::Io's (operation, file, cause) (dropping SysError::Foreign's hint), and
      StoreError::Open(SysError::Foreign) (crates/storage/src/store.rs:98) likewise ignores SysError::Foreign.hint().
      3. Shared::deadline arms a recurring 1 s RETRY timer whenever wal.is_full() && position > t.last_end, polling an idle full database every second and turning simulator deadlocks into StepLimit failures (contrary to P1-A26 item 3); waking Wal::watch when full
      clears removes this timer.
  ──────
  3. Answers
  • Q1: yes — Manifests::open chooses a valid anchor (R, M, C) whose WAL segment exists and Opening::start verifies chained CRCs and durable claims, rewrites+fsyncs through the last complete group E >= M, and appends an fsynced open record, after which redo replays
  only complete groups in [R, E) via Pool::redo (creating frames from Empty/Image without reading disk and applying Base::Page in log order while WAL-before-data prevents post-E disk writes) (crates/storage/src/store.rs:148-181, crates/storage/src/store.rs:267-281,
  crates/wal/src/open.rs:339-388, crates/buffer/src/pool.rs:788-791, crates/buffer/src/pool.rs:1023-1070).
  • Q2: no — For any engine-written log, redo never reads a crash-torn page because Pool::start sets image_from = anchor.redo and begin_checkpoint monotonically advances it synchronously under single-threaded append order so every page's first record >= R has
  Base::Image or Base::Empty (yes) and takes permit.create without reading main.db; however, for a corrupt imageless record, Pool::redo loads main.db and fails to refuse it whenever R < page_lsn <= record.start() (no), because checking page_lsn > R cannot
  distinguish a prior run's flush from a page this redo wrote and evicted (no) (crates/storage/src/store.rs:172, crates/buffer/src/pool.rs:637, crates/buffer/src/pool.rs:688-692, crates/buffer/src/pool.rs:1028-1057).
  • Q3: yes — Shared::advance keeps P1-D6's exact order (synchronous begin_checkpoint -> flush_before writing dirty < R and fsyncing main.db -> durable wal.checkpoint -> manifests.update -> wal.remove_below(manifests.keep())), a kill at any step recovers cleanly
  from the newer durable or fallback manifest copy (make_good rewrites+fsyncs un-synced copies), and a failure at each step either returns retryable DiskFull/OutOfMemory without corrupting image_from/manifests or stops the engine and latches Turn::ended for all
  subsequent calls (crates/storage/src/store/checkpointer.rs:216-247, crates/storage/src/store/checkpointer.rs:429-450, crates/buffer/src/pool.rs:392-401, crates/storage/src/manifests.rs:378-412, crates/storage/src/manifests.rs:604-630).
  • Q4: no — A page untouched by redo had its last modification < R and was already made durable by the successful fsync(main.db) required before R could enter any manifest, while every page modified >= R has an image/init record in [R, E) that Pool::redo
  reconstructs via permit.create without reading or trusting volatile main.db cache contents and marks dirty (state.changed) so the next checkpoint rewrites it before fsyncing, and file growth resets growth.durable = 0 at Pool::start (crates/buffer/src/pool.rs:150-
  158, crates/buffer/src/pool.rs:854-872, crates/buffer/src/pool.rs:995, crates/buffer/src/pool.rs:1031-1067).
  • Q5: no — Redo refuses unknown RMs/kinds, undecodable prefixes, cached slot mismatches, mismatched image page_id or page_lsn > record.start(), and disk pages with page_lsn > opening.end(), and no input reaches a panic (Permit::occupy's "is in two slots" assert is
  unreachable because redo is sequential so cached frames are Ready and hit try_pin, while post-attach loads use fixed/immutable mapping slots), but Pool::redo fails to validate restored image headers via PageHeader::read_from (accepting corrupt images or failing
  with non-XX001 0A000 after eviction) and omits PageId on Redo(_, None) and LSN on PoolError::Page (crates/buffer/src/pool.rs:918-934, crates/buffer/src/pool.rs:1023-1070, crates/buffer/src/pool.rs:1186-1220, crates/buffer/src/change.rs:101-119).
  • Q6: yes — Every failure branch in Store::open and Database::open closes opened files, awaits pool/log tasks, and drops memory reservations so retrying after an I/O error succeeds; and yes, pages/main.db can be written before redo finishes when pool writers flush
  dirty unpinned frames for eviction in Log::Recovering mode, which is safe because Opening::start already fsynced the WAL through E and retry redo reconstructs >= R pages from images/init (crates/storage/src/store.rs:149-180, crates/storage/src/database.rs:67-79,
  crates/buffer/src/pool.rs:410-435, crates/buffer/src/pool.rs:984-1005, crates/wal/src/open.rs:239-242).
  • Q7: no — Space-short checkpoints work and free segments so writers resume once space is freed, the task never spins without waiting, and while open it avoids spending the reserve on non-space checkpoints (TOML config callers are explicitly deferred to the server
  in P1-A26 item 6), but t.last_end = block_end(anchor.end) both skips idle/interval/shutdown checkpoints after same-block post-checkpoint writes and fires spurious checkpoints on a still log after cross-block padding, and watch_at returning u64::MAX when is_full()
  && position <= last_end makes the checkpointer sleep forever after space is freed (crates/storage/src/store/checkpointer.rs:207-211, crates/storage/src/store/checkpointer.rs:225, crates/storage/src/store/checkpointer.rs:250-303,
  crates/storage/src/store/checkpointer.rs:405-428, crates/wal/src/credit.rs:214-236).
  • Q8: no — Two checkpoints cannot run at once and no checkpoint overlaps close because only the single checkpointer task runs Shared::take until Store::close(self) sets stopping, awaits self.task, and only then runs Shared::last; a dropped Store::checkpoint future
  leaves at most an incremented ticket (coalesced into one checkpoint) and one waker drained by wake_all, and every non-passing task error is latched in Turn::ended and returned to all waiting/later checkpoint requests and Store::close (crates/storage/src/store.
  rs:239-263, crates/storage/src/store/checkpointer.rs:152-212, crates/storage/src/store/checkpointer.rs:429-455).
  • Q9: yes — World::faults never enables lost_write_ppm, misdirected_write_ppm, or bit_rot_ppm and picks one random crash_after_io in 1..=400 rather than every I/O, World::compare never inspects SPACE (slot 1) or extra allocated pages past state.keys(), World::open
  excuses Trouble::Full during read-only comparison, and Coverage omits automatic_checkpoints despite P1-A26 item 7 (testing/sim/src/pages.rs:84-101, testing/sim/src/pages.rs:181-224, testing/sim/src/pages.rs:346-359).
  • Q10: no — Most StoreError paths report accurate SQLSTATEs, texts, and WAL/manifest-preserving corruption hints, but a corrupt format-1 WAL image with format >= 2 surfaces as 0A000 via PoolError::Page, PoolError::Page uses PageError::hint() which omits the "do
  not delete WAL or manifest files" warning, and StoreError::Open(SysError::Foreign) and checkpointer's hardcoded wal.stop drop SysError::Foreign's hint (crates/storage/src/store.rs:61-101, crates/storage/src/store/checkpointer.rs:242, crates/buffer/src/pool/error.
  rs:121-153, crates/buffer/src/page.rs:629-646).
  • Q11: yes — Recovery runs in O(log bytes from R) time and bounded MemoryBudget memory: redo holds one pin at a time (pool.permit(1)), Replay buffers one segment plus cross-segment group bytes, Opening::start enforces budget limits on Kept with 53200 OutOfMemory,
  and pool writers flush dirty unpinned frames in Log::Recovering mode so large logs/dirty sets do not exhaust the pool (crates/storage/src/store.rs:271-280, crates/wal/src/open.rs:272-282, crates/wal/src/open.rs:357-360, crates/buffer/src/pool.rs:309-332,
  crates/buffer/src/pool.rs:410-435).
  ──────
  4. Tests

  All tests were run both natively (cargo test -p columnite-storage store::, cargo test -p columnite-sim pages, plus cargo run -q -p columnite-sim --profile sim -- pages --from 0 --seeds 25000 → pages: 25000 seeds from 0, 0 failed, exit code 0) and on Linux via
  COLUMNITE_TARGET_VOLUME=columnite-target-review-06 sh docker/test.sh cargo nextest run --no-fail-fast -p columnite-storage -p columnite-sim -E 'test(store::tests::) | test(pages::tests::)' (13 tests run: 8 passed, 5 failed, exit code 100).
  1. store::tests::redo_corrupt_page_image_header_must_be_xx001
      • Tries: Appends a format-1 WAL record for PageId(1) whose full-page image has corrupt format = 2, evicts PageId(1) in a 1-frame pool during redo, and replays a Base::Page record forcing reload; asserts XX001.
      • Mutation: None — fails on unchanged code (Finding 1).
      • Unchanged run (exit code 101):
        assertion `left == right` failed: corrupt WAL image must report XX001, got 0A000: page 1 in slot 3 of pages/main.db: unknown hot-row page format 2
      left: SqlState(0A000)
     right: SqlState(XX001)
    test result: FAILED. 6 passed; 5 failed; 0 ignored; 0 measured; 63 filtered out; finished in 2.44s
  2. store::tests::checkpointer_wakes_once_full_disk_at_open_clears
      • Tries: Triggers segment-preallocation DiskFull so a checkpoint ends with is_full() && position <= last_end, then removes the disk capacity limit, allocates 6 pages past wal_bytes, sleeps 30 s past idle and interval, and asserts automatic_checkpoints() > 0.
      • Mutation: None — fails on unchanged code (Finding 2).
      • Unchanged run (exit code 101):
        thread 'store::tests::checkpointer_wakes_once_full_disk_at_open_clears' panicked at crates/storage/src/store/tests.rs:382:9:
        checkpointer waited forever while wal_bytes, interval and idle triggers all held
    test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 73 filtered out; finished in 0.03s
  3. store::tests::clean_shutdown_and_idle_checkpoint_after_same_block_write
      • Tries: Uses pool.with_write to place a 640-byte page update (777) right after the 24-byte checkpoint record in the same 4 KiB WAL batch, waits past idle, calls Store::close(), flips 1 bit in the trailing 512-byte sector of that WAL block, and reopens Store.
      • Mutation: None — fails on unchanged code (Finding 3, false negative + silent loss after clean shutdown).
      • Unchanged run (exit code 101):
        thread 'store::tests::clean_shutdown_and_idle_checkpoint_after_same_block_write' panicked at crates/storage/src/store/tests.rs:492:9:
        idle=0, M=221208 vs g2_end=221848, value after 1-bit WAL rot=Some(444) (expected Some(777))
        test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 73 filtered out; finished in 0.04s

  4. store::tests::no_checkpoint_while_log_stays_still_after_cross_block_padding
      • Tries: Uses pool.with_write to place a 4,056-byte group ahead of the 24-byte checkpoint record (4,080 bytes, padding 4,112 bytes across the next 4 KiB boundary), performs zero writes afterwards, sleeps 10 s, and asserts no automatic checkpoint ran on the
      still log.
      • Mutation: None — fails on unchanged code (Finding 3, false positive).
      • Unchanged run (exit code 101):
        assertion `left == right` failed: checkpointer took a spurious checkpoint while the log stayed completely still
          left: (1, Lsn(233472))
         right: (0, Lsn(229376))
    test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 73 filtered out; finished in 0.02s
  5. store::tests::redo_refuses_imageless_first_record_when_disk_page_exceeds_redo_lsn
      • Tries: Places an intact sealed page with page_lsn = R + 8 in Slot(3) and appends an imageless (Base::Page) first record after R via WalGroup::append; asserts Store::open refuses with XX001.
      • Mutation: None — fails on unchanged code (Finding 4).
      • Unchanged run (exit code 101):
        thread 'store::tests::redo_refuses_imageless_first_record_when_disk_page_exceeds_redo_lsn' panicked at crates/storage/src/store/tests.rs:668:14:
        first record after R without image or init must be refused (wal.md)
        test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 73 filtered out; finished in 0.02s
  6. store::tests::checkpoint_crash_and_kill_at_every_io_and_after_failed_fsync
      • Tries: Runs crash(), kill(), and kill() + crash() at every single I/O (1..=total_ios, torn_ppm = 1_000_000) of two checkpoints across a segment boundary, checks post-open image protection & 2-frame redo eviction, and tests failed fsync(main.db) → kill() →
      reopen → checkpoint → crash().
      • Unchanged run (exit code 0):
    test store::tests::checkpoint_crash_and_kill_at_every_io_and_after_failed_fsync ... ok
    test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 73 filtered out; finished in 1.05s
      • Mutation (reverted): crates/storage/src/store.rs:172 anchor.redo → opening.end() in Pool::start.
      • Mutated run (exit code 101):
        called `Result::unwrap()` on an `Err` value: Pages(Redo(Lsn(315392), Some(PageId(1))))
    test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 73 filtered out; finished in 0.74s
  7. store::tests::full_log_frees_segments_and_resumes_writes_without_manual_checkpoint
      • Tries: Writes 35 × 12 KiB groups (> 420 KiB) under a 4-segment capacity cap with wal_bytes = 0, interval = 0, idle = 0, enabled = true and no manual checkpoints, verifying automatic Cause::Space checkpoints reclaim segments and let all 35 writes complete.
      • Unchanged run (exit code 0):
        test store::tests::full_log_frees_segments_and_resumes_writes_without_manual_checkpoint ... ok
        test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 73 filtered out; finished in 0.01s
      • Mutation (reverted): crates/storage/src/store/checkpointer.rs:258 if self.wal.is_space_short() → if false.
      • Mutated run (exit code 101):
        write 32 did not recover after 40 tries: no space left on the device for another WAL segment
        test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 73 filtered out; finished in 0.05s
  8. pages::tests::bit_rot_and_misdirected_writes_on_page_file_recover_or_refuse_xx001
      • Tries: Injects bit_rot_ppm: 400_000 (bit_rot_in: "pages/main.db"), misdirected_write_ppm: 350_000 on main.db flushes, and targeted cell bit flips across 60 seeds, asserting every round either repairs to an acknowledged-preserving model prefix or fails
      cleanly with XX001.
      • Unchanged run (exit code 0):
        test pages::tests::bit_rot_and_misdirected_writes_on_page_file_recover_or_refuse_xx001 ... ok
        test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 41 filtered out; finished in 0.72s
      • Mutation (reverted): crates/buffer/src/page.rs:419 if stored != computed → if false in PageCodec::verify_checksum.
      • Mutated run (exit code 101):
        seed 8 round 2: silent corruption {1: [32, 11, 2, 7, 12, 10, 39, 33], ...}, first=11
        test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 41 filtered out; finished in 0.09s
  Test Source (git diff)
    diff --git a/crates/storage/src/store/tests.rs b/crates/storage/src/store/tests.rs
    index 89cf26d..5df1b46 100644
    --- a/crates/storage/src/store/tests.rs
    +++ b/crates/storage/src/store/tests.rs
    @@ -182,3 +182,752 @@ fn errors_speak_for_their_source() {
             assert_ne!(error.sqlstate(), SqlState::INTERNAL_ERROR);
         }
     }
    +
    +fn cell_apply(
    +    change: columnite_buffer::change::Change<'_>,
    +    page: &mut columnite_buffer::access::PageMut<'_>,
    +) -> bool {
    +    match (change.rm, change.kind) {
    +        (9, 1) => {
    +            page.set_kind(PageType::HotRow, Owner::SYSTEM);
    +            true
    +        }
    +        (9, 2) if page.as_page().page_type() == Some(PageType::HotRow) => {
    +            let Some(bytes) = change.body.get(..8) else {
    +                return false;
    +            };
    +            let v = u64::from_le_bytes(bytes.try_into().unwrap());
    +            page.put_u64(32, v);
    +            true
    +        }
    +        _ => false,
    +    }
    +}
    +
    +async fn write_cell(store: &Store<SimEnv>, id: u64, val: u64) -> Result<columnite_base::id::Lsn, StoreError> {
    +    let pool = store.pool();
    +    let permit = pool.permit(1).await?;
    +    let pin = permit.page(columnite_base::id::PageId::new(id)).await?;
    +    let credit = pool.credit(change_len(8).unwrap(), 1).await?;
    +    let body = val.to_le_bytes();
    +    let done = pool.with_write(&[&pin], credit, |w| {
    +        w.change(0, 9, 2, &body);
    +        Ok::<_, ()>(())
    +    })?;
    +    let ((), end) = done.unwrap();
    +    let end = end.unwrap();
    +    store.wal().wait_durable(end).await?;
    +    Ok(end)
    +}
    +
    +async fn read_cell(store: &Store<SimEnv>, id: u64) -> Result<Option<u64>, StoreError> {
    +    let permit = store.pool().permit(1).await?;
    +    match permit.page(columnite_base::id::PageId::new(id)).await {
    +        Ok(pin) => Ok(Some(pin.read(|p| p.u64_at(32))?)),
    +        Err(PoolError::Unmapped(_)) => Ok(None),
    +        Err(e) => Err(e.into()),
    +    }
    +}
    +
    +/// Finding 1 (Q5): a format-1 WAL record whose full-page image carries a
    +/// corrupt header (`format = 2`) must be refused in redo with `XX001`, not
    +/// sealed into `pages/main.db` and later reported as `0A000`.
    +#[test]
    +fn redo_corrupt_page_image_header_must_be_xx001() {
    +    use columnite_buffer::change::IMAGE;
    +    use columnite_wal::record::RecordHeader;
    +
    +    run(|e| async move {
    +        let c = Config {
    +            max_frames: 1,
    +            apply: cell_apply,
    +            checkpoints: Checkpoints::OFF,
    +            ..config()
    +        };
    +        create(e.clone(), c.geometry, &c.budget).await.unwrap();
    +        let manifests = Manifests::open(e.clone(), c.geometry).await.unwrap();
    +        let log_cfg = open::Config {
    +            log: manifests.log(),
    +            buffer_limit: c.log_buffer,
    +            budget: c.budget.clone(),
    +        };
    +        let opening = Opening::start(
    +            e.clone(),
    +            log_cfg,
    +            manifests.anchor(),
    +            manifests.keep(),
    +            &mut |_| {},
    +        )
    +        .await
    +        .unwrap();
    +        let wal = opening.into_wal();
    +
    +        let append_one = |header: RecordHeader, body: Vec<u8>| {
    +            let wal = wal.clone();
    +            async move {
    +                let len = header.record_len(body.len()).unwrap();
    +                let credit = wal.credit(len).await.unwrap();
    +                let mut g = wal.begin(credit).unwrap();
    +                g.append(&header, &body).unwrap();
    +                let end = g.finish().last();
    +                wal.wait_durable(end).await.unwrap();
    +            }
    +        };
    +
    +        // Record 1: Page 1 in Slot 3 with a full-page image whose page format is 2.
    +        let mut bad_body = Vec::with_capacity(16 + IMAGE + 8);
    +        bad_body.extend_from_slice(&1u64.to_le_bytes());
    +        bad_body.extend_from_slice(&3u32.to_le_bytes());
    +        bad_body.extend_from_slice(&0u32.to_le_bytes());
    +        let mut image = vec![0u8; IMAGE];
    +        image[4] = PageType::HotRow as u8;
    +        image[6..8].copy_from_slice(&2u16.to_le_bytes()); // corrupt format = 2
    +        image[16..24].copy_from_slice(&1u64.to_le_bytes());
    +        bad_body.extend_from_slice(&image);
    +        bad_body.extend_from_slice(&42u64.to_le_bytes());
    +        let with_image = RecordHeader {
    +            rm: 9,
    +            kind: 2,
    +            group_end: true,
    +            page_images: true,
    +            space: 0,
    +            txn: None,
    +        };
    +        append_one(with_image, bad_body).await;
    +
    +        // Record 2: Page 2 in Slot 4 (`init`), evicting Page 1 from the 1-frame pool.
    +        let mut init_p2 = Vec::with_capacity(16);
    +        init_p2.extend_from_slice(&2u64.to_le_bytes());
    +        init_p2.extend_from_slice(&4u32.to_le_bytes());
    +        init_p2.extend_from_slice(&1u32.to_le_bytes());
    +        let no_image = RecordHeader {
    +            page_images: false,
    +            kind: 1,
    +            ..with_image
    +        };
    +        append_one(no_image, init_p2).await;
    +
    +        // Record 3: Page 1 in Slot 3 without an image, forcing reload of Slot 3.
    +        let mut delta_p1 = Vec::with_capacity(24);
    +        delta_p1.extend_from_slice(&1u64.to_le_bytes());
    +        delta_p1.extend_from_slice(&3u32.to_le_bytes());
    +        delta_p1.extend_from_slice(&0u32.to_le_bytes());
    +        delta_p1.extend_from_slice(&99u64.to_le_bytes());
    +        append_one(
    +            RecordHeader {
    +                kind: 2,
    +                ..no_image
    +            },
    +            delta_p1,
    +        )
    +        .await;
    +        wal.close().await.unwrap();
    +
    +        let err = Store::open(e.clone(), c)
    +            .await
    +            .err()
    +            .expect("corrupt format-2 image in a format-1 WAL must be refused");
    +        assert_eq!(
    +            err.sqlstate(),
    +            SqlState::DATA_CORRUPTED,
    +            "corrupt WAL image must report XX001, got {}: {err}",
    +            err.sqlstate()
    +        );
    +    });
    +}
    +
    +/// Finding 2 (Q7): if the disk is full when the log has not grown (`position <= last_end`),
    +/// freeing disk space and writing past `wal_bytes`, `interval` and `idle` must still wake
    +/// the checkpointer.
    +#[test]
    +fn checkpointer_wakes_once_full_disk_at_open_clears() {
    +    use std::time::Duration;
    +
    +    run(|e| async move {
    +        let c = Config {
    +            max_frames: 20,
    +            apply: cell_apply,
    +            checkpoints: Checkpoints {
    +                wal_bytes: 16 << 10,
    +                interval: Duration::from_secs(2),
    +                idle: Duration::from_secs(1),
    +                enabled: true,
    +            },
    +            ..config()
    +        };
    +        create(e.clone(), c.geometry, &c.budget).await.unwrap();
    +        let used = e.sim_disk().used();
    +        e.sim_disk().set_faults(DiskFaults {
    +            capacity: Some(used + 4096),
    +            ..DiskFaults::default()
    +        });
    +
    +        let store = Store::open(e.clone(), c).await.unwrap();
    +        // Let segment preallocation fail (`is_full() == true`), then finish one checkpoint
    +        // so the checkpointer enters `wait` while `is_full() && position <= last_end`.
    +        e.sleep(Duration::from_millis(10)).await;
    +        assert!(store.wal().is_full());
    +        store.checkpoint().await.unwrap();
    +        assert!(store.wal().is_full());
    +
    +        // Free space on the device and write past `wal_bytes`, then wait past `idle` and `interval`.
    +        e.sim_disk().set_faults(DiskFaults::default());
    +        for _ in 0..6 {
    +            allocate(&store).await.unwrap();
    +        }
    +        assert!(!store.wal().is_full());
    +        e.sleep(Duration::from_secs(30)).await;
    +        let auto = store.automatic_checkpoints();
    +        store.close().await.unwrap();
    +        assert!(
    +            auto > 0,
    +            "checkpointer waited forever while wal_bytes, interval and idle triggers all held"
    +        );
    +    });
    +}
    +
    +/// Finding 3a (Q7): an acknowledged `pool.with_write` placed after the checkpoint record in the
    +/// same 4 KiB WAL batch must still trigger `idle` and clean-shutdown (`Store::close`) checkpoints.
    +#[test]
    +fn clean_shutdown_and_idle_checkpoint_after_same_block_write() {
    +    use std::time::Duration;
    +
    +    run(|e| async move {
    +        let c = Config {
    +            max_frames: 20,
    +            apply: cell_apply,
    +            checkpoints: Checkpoints {
    +                wal_bytes: 0,
    +                interval: Duration::ZERO,
    +                idle: Duration::from_secs(1),
    +                enabled: true,
    +            },
    +            ..config()
    +        };
    +        create(e.clone(), c.geometry, &c.budget).await.unwrap();
    +        let store = Rc::new(Store::open(e.clone(), c.clone()).await.unwrap());
    +        allocate(&store).await.unwrap();
    +        write_cell(&store, 1, 111).await.unwrap();
    +        store.checkpoint().await.unwrap();
    +
    +        // Dirty Page 1 before the checkpoint so `flush_before(redo)` has to write + fsync `main.db`.
    +        write_cell(&store, 1, 222).await.unwrap();
    +
    +        // Slow `main.db` I/O (~20 ms) while starting the checkpoint so `begin_checkpoint()` raises
    +        // `image_from`, then touch Page 1 once (`333`, with image) and start a slow WAL batch so
    +        // the flusher stays busy when `Wal::checkpoint` places its 24-byte checkpoint record.
    +        e.sim_disk().set_faults(DiskFaults {
    +            slow_io_ppm: 1_000_000,
    +            ..DiskFaults::default()
    +        });
    +        let cp_store = Rc::clone(&store);
    +        let cp = e.spawn(async move { cp_store.checkpoint().await });
    +        e.sleep(Duration::from_micros(5)).await;
    +        e.sim_disk().set_faults(DiskFaults::default());
    +
    +        // `begin_checkpoint` has run; this write logs Page 1's image so the next write needs none.
    +        write_cell(&store, 1, 333).await.unwrap();
    +
    +        // Put a slow WAL batch in flight right before `flush_before` finishes.
    +        let permit = store.pool().permit(1).await.unwrap();
    +        let pin = permit.page(columnite_base::id::PageId::new(1)).await.unwrap();
    +        let c1 = store.pool().credit(change_len(8).unwrap(), 1).await.unwrap();
    +        let c2 = store.pool().credit(change_len(600).unwrap(), 1).await.unwrap();
    +        e.sim_disk().set_faults(DiskFaults {
    +            slow_io_ppm: 1_000_000,
    +            ..DiskFaults::default()
    +        });
    +        let _ = store
    +            .pool()
    +            .with_write(&[&pin], c1, |w| {
    +                w.change(0, 9, 2, &444u64.to_le_bytes());
    +                Ok::<_, ()>(())
    +            })
    +            .unwrap()
    +            .unwrap();
    +        e.sleep(Duration::from_micros(5)).await;
    +        e.sim_disk().set_faults(DiskFaults::default());
    +
    +        // Wait until `flush_before` finishes and `Wal::checkpoint` places its 24-byte record.
    +        while store.wal().insert_position().get() % 4096 != 24 {
    +            e.sleep(Duration::from_micros(200)).await;
    +        }
    +        let cp_record_end = store.wal().insert_position();
    +
    +        // Real `pool.with_write` of 640 bytes right after the checkpoint record in the same 4 KiB block.
    +        let mut body = vec![0u8; 600];
    +        body[..8].copy_from_slice(&777u64.to_le_bytes());
    +        let ((), g2_end) = store
    +            .pool()
    +            .with_write(&[&pin], c2, |w| {
    +                w.change(0, 9, 2, &body);
    +                Ok::<_, ()>(())
    +            })
    +            .unwrap()
    +            .unwrap();
    +        let g2_end = g2_end.unwrap();
    +        drop((pin, permit));
    +
    +        cp.await.unwrap();
    +        store.wal().wait_durable(g2_end).await.unwrap();
    +        assert!(g2_end > cp_record_end);
    +
    +        // Wait well past `idle` (1 s), then perform a clean shutdown.
    +        e.sleep(Duration::from_secs(10)).await;
    +        let idle_taken = store.automatic_checkpoints();
    +        let store = Rc::try_unwrap(store).ok().unwrap();
    +        store.close().await.unwrap();
    +
    +        let manifests = Manifests::open(e.clone(), c.geometry).await.unwrap();
    +        let anchor = manifests.anchor();
    +        // Flip one bit in the second 512-byte sector of that last WAL block (inside `777`'s record,
    +        // after `anchor.end`): if `close` had checkpointed, `777` would be in `main.db` and covered by `M`.
    +        let (seg, off) = c.geometry.locate(cp_record_end);
    +        let wal_path = format!("wal/{}", columnite_wal::segment::file_name(seg));
    +        assert!(e.sim_disk().corrupt(&wal_path, (off + 520) as u64, 0));
    +        let reopened = Store::open(e.clone(), c).await.unwrap();
    +        let after_rot = read_cell(&reopened, 1).await.unwrap();
    +        reopened.close().await.unwrap();
    +
    +        assert!(
    +            idle_taken > 0 && anchor.end > g2_end && after_rot == Some(777),
    +            "idle={idle_taken}, M={} vs g2_end={g2_end}, value after 1-bit WAL rot={after_rot:?} (expected Some(777))",
    +            anchor.end
    +        );
    +    });
    +}
    +
    +/// Finding 3b (Q7): when a batch holding the checkpoint record ends < 24 bytes before a 4 KiB
    +/// boundary and pads across the next block, no checkpoint may run while the log stays still.
    +#[test]
    +fn no_checkpoint_while_log_stays_still_after_cross_block_padding() {
    +    use std::time::Duration;
    +
    +    run(|e| async move {
    +        let c = Config {
    +            max_frames: 20,
    +            apply: cell_apply,
    +            checkpoints: Checkpoints {
    +                wal_bytes: 0,
    +                interval: Duration::ZERO,
    +                idle: Duration::from_secs(1),
    +                enabled: true,
    +            },
    +            ..config()
    +        };
    +        create(e.clone(), c.geometry, &c.budget).await.unwrap();
    +        let store = Rc::new(Store::open(e.clone(), c.clone()).await.unwrap());
    +        allocate(&store).await.unwrap();
    +        write_cell(&store, 1, 10).await.unwrap();
    +        store.checkpoint().await.unwrap();
    +
    +        // Dirty Page 1 so `flush_before` has slow `main.db` I/O while we prepare a 4056-byte group.
    +        write_cell(&store, 1, 20).await.unwrap();
    +        e.sim_disk().set_faults(DiskFaults {
    +            slow_io_ppm: 1_000_000,
    +            ..DiskFaults::default()
    +        });
    +        let cp_store = Rc::clone(&store);
    +        let cp = e.spawn(async move { cp_store.checkpoint().await });
    +        e.sleep(Duration::from_micros(5)).await;
    +        e.sim_disk().set_faults(DiskFaults::default());
    +
    +        // Log Page 1's image after `begin_checkpoint` so the 4056-byte change below carries no image.
    +        write_cell(&store, 1, 30).await.unwrap();
    +
    +        let permit = store.pool().permit(1).await.unwrap();
    +        let pin = permit.page(columnite_base::id::PageId::new(1)).await.unwrap();
    +        let c1 = store.pool().credit(change_len(8).unwrap(), 1).await.unwrap();
    +        // 24 header + 16 prefix + 4016 body = 4056 bytes; + 24-byte checkpoint record = 4080 bytes
    +        // (16 < 24 bytes left in the block, so `cut` pads by 4112 bytes).
    +        assert_eq!(change_len(4016), Some(4056));
    +        let c2 = store.pool().credit(4056, 1).await.unwrap();
    +
    +        e.sim_disk().set_faults(DiskFaults {
    +            slow_io_ppm: 1_000_000,
    +            ..DiskFaults::default()
    +        });
    +        let _ = store
    +            .pool()
    +            .with_write(&[&pin], c1, |w| {
    +                w.change(0, 9, 2, &40u64.to_le_bytes());
    +                Ok::<_, ()>(())
    +            })
    +            .unwrap()
    +            .unwrap();
    +        e.sleep(Duration::from_micros(5)).await;
    +        e.sim_disk().set_faults(DiskFaults::default());
    +
    +        let mut body = vec![0u8; 4016];
    +        body[..8].copy_from_slice(&50u64.to_le_bytes());
    +        let _ = store
    +            .pool()
    +            .with_write(&[&pin], c2, |w| {
    +                w.change(0, 9, 2, &body);
    +                Ok::<_, ()>(())
    +            })
    +            .unwrap()
    +            .unwrap();
    +        drop((pin, permit));
    +        assert_eq!(store.wal().insert_position().get() % 4096, 4056);
    +
    +        cp.await.unwrap();
    +        let auto_after_cp = store.automatic_checkpoints();
    +        let pos_after_cp = store.wal().insert_position();
    +
    +        // Zero writes happen from here on: the log stays completely still.
    +        e.sleep(Duration::from_secs(10)).await;
    +        let auto_still = store.automatic_checkpoints();
    +        let pos_still = store.wal().insert_position();
    +        let store = Rc::try_unwrap(store).ok().unwrap();
    +        store.close().await.unwrap();
    +
    +        assert_eq!(
    +            (auto_still, pos_still),
    +            (auto_after_cp, pos_after_cp),
    +            "checkpointer took a spurious checkpoint while the log stayed completely still"
    +        );
    +    });
    +}
    +
    +/// Finding 4 (Q2): if the first record for a page at or after the redo LSN has neither an image
    +/// nor `init`, opening must refuse it as corruption (`wal.md`), even if `main.db` already holds
    +/// an intact page from a prior run with `page_lsn > R`.
    +#[test]
    +fn redo_refuses_imageless_first_record_when_disk_page_exceeds_redo_lsn() {
    +    use columnite_base::id::{Lsn, PageId, Slot};
    +    use columnite_buffer::page::PageHeader;
    +    use columnite_sys::buf::AlignedBuf;
    +    use columnite_sys::io::write_all;
    +    use columnite_wal::record::RecordHeader;
    +
    +    run(|e| async move {
    +        let c = Config {
    +            max_frames: 8,
    +            apply: cell_apply,
    +            checkpoints: Checkpoints::OFF,
    +            ..config()
    +        };
    +        create(e.clone(), c.geometry, &c.budget).await.unwrap();
    +        let manifests = Manifests::open(e.clone(), c.geometry).await.unwrap();
    +        let r = manifests.anchor().redo;
    +
    +        // Write an intact, sealed Page 1 in Slot 3 with `page_lsn = R + 8` (as left by a prior run).
    +        let slot3 = Slot::new(3).unwrap();
    +        let mut page = vec![0u8; PAGE_SIZE];
    +        let mut h = PageHeader::new(PageType::HotRow, PageId::new(1), Owner::SYSTEM);
    +        h.page_lsn = Lsn::new(r.get() + 8);
    +        h.write_to(&mut page);
    +        PageCodec::new(manifests.log().cluster_id).seal(slot3, &mut page);
    +        let file = e.disk().open(PAGE_FILE).await.unwrap();
    +        let (res, _) = write_all(
    +            e.disk(),
    +            &|| Ok(file),
    +            &|err| err,
    +            3 * PAGE_SIZE as u64,
    +            AlignedBuf::from_slice(&page),
    +        )
    +        .await;
    +        res.unwrap();
    +        e.disk().fsync(file).await.unwrap();
    +        e.disk().close(file).await.unwrap();
    +
    +        // Append an imageless (`Base::Page`) record for Page 1 after `R` directly with `WalGroup::append`.
    +        let log_cfg = open::Config {
    +            log: manifests.log(),
    +            buffer_limit: c.log_buffer,
    +            budget: c.budget.clone(),
    +        };
    +        let opening = Opening::start(e.clone(), log_cfg, manifests.anchor(), manifests.keep(), &mut |_| {})
    +            .await
    +            .unwrap();
    +        let wal = opening.into_wal();
    +        let header = RecordHeader {
    +            rm: 9,
    +            kind: 2,
    +            group_end: true,
    +            page_images: false,
    +            space: 0,
    +            txn: None,
    +        };
    +        let mut body = Vec::with_capacity(24);
    +        body.extend_from_slice(&1u64.to_le_bytes());
    +        body.extend_from_slice(&3u32.to_le_bytes());
    +        body.extend_from_slice(&0u32.to_le_bytes()); // Base::Page (no image, no init)
    +        body.extend_from_slice(&55u64.to_le_bytes());
    +        let credit = wal.credit(header.record_len(body.len()).unwrap()).await.unwrap();
    +        let mut group = wal.begin(credit).unwrap();
    +        group.append(&header, &body).unwrap();
    +        let end = group.finish().last();
    +        wal.wait_durable(end).await.unwrap();
    +        wal.close().await.unwrap();
    +
    +        let err = Store::open(e.clone(), c)
    +            .await
    +            .err()
    +            .expect("first record after R without image or init must be refused (wal.md)");
    +        assert_eq!(err.sqlstate(), SqlState::DATA_CORRUPTED);
    +    });
    +}
    +
    +/// Q1-Q4: deterministic crash and kill at every single I/O of a workload + two checkpoints,
    +/// plus failed `fsync` of `main.db` followed by `kill`, recovery, checkpoint and power-loss `crash`.
    +#[test]
    +fn checkpoint_crash_and_kill_at_every_io_and_after_failed_fsync() {
    +    let base_cfg = Config {
    +        max_frames: 20,
    +        apply: cell_apply,
    +        checkpoints: Checkpoints::OFF,
    +        ..config()
    +    };
    +
    +    // Measure total I/Os of the two-checkpoint sequence across a segment boundary.
    +    let setup = |e: SimEnv, c: Config| async move {
    +        create(e.clone(), c.geometry, &c.budget).await.unwrap();
    +        let s = Store::open(e.clone(), c).await.unwrap();
    +        // Push the log into segment 2 while both manifests still point at segment 1.
    +        for _ in 0..8 {
    +            allocate(&s).await.unwrap();
    +        }
    +        write_cell(&s, 1, 10).await.unwrap();
    +        write_cell(&s, 2, 20).await.unwrap();
    +        s
    +    };
    +
    +    let total_ios = {
    +        let env = SimEnv::new(7, SimConfig::default());
    +        let (e, c) = (env.clone(), base_cfg.clone());
    +        env.block_on(async move {
    +            let s = setup(e.clone(), c).await;
    +            let before = e.sim_disk().io_count();
    +            write_cell(&s, 1, 100).await.unwrap();
    +            s.checkpoint().await.unwrap();
    +            write_cell(&s, 2, 200).await.unwrap();
    +            s.checkpoint().await.unwrap();
    +            let used = e.sim_disk().io_count() - before;
    +            s.close().await.unwrap();
    +            used
    +        })
    +        .unwrap()
    +    };
    +    assert!(total_ios >= 10, "{total_ios}");
    +
    +    for step in 1..=total_ios {
    +        for mode in 0..3u64 {
    +            let env = SimEnv::new(100 + step * 3 + mode, SimConfig::default());
    +            let (e, c) = (env.clone(), base_cfg.clone());
    +            let (acked1, acked2) = env
    +                .block_on(async move {
    +                    let s = setup(e.clone(), c).await;
    +                    e.sim_disk().set_faults(DiskFaults {
    +                        crash_after_io: Some(e.sim_disk().io_count() + step),
    +                        torn_ppm: 1_000_000,
    +                        ..DiskFaults::default()
    +                    });
    +                    let a1 = write_cell(&s, 1, 100).await.is_ok();
    +                    let _ = s.checkpoint().await;
    +                    let a2 = a1 && write_cell(&s, 2, 200).await.is_ok();
    +                    let _ = s.checkpoint().await;
    +                    let _ = s.close().await;
    +                    (a1, a2)
    +                })
    +                .unwrap();
    +            match mode {
    +                0 => env.crash(),
    +                1 => env.kill(),
    +                _ => {
    +                    // Process death followed by power loss before the next opening runs.
    +                    env.kill();
    +                    env.crash();
    +                }
    +            }
    +            env.sim_disk().set_faults(DiskFaults::default());
    +            let (e, c) = (env.clone(), base_cfg.clone());
    +            env.block_on(async move {
    +                let s = Store::open(e.clone(), c).await.unwrap();
    +                let v1 = read_cell(&s, 1).await.unwrap();
    +                let v2 = read_cell(&s, 2).await.unwrap();
    +                let valid = match (v1, v2) {
    +                    (Some(10), Some(20)) => !acked1 && !acked2,
    +                    (Some(100), Some(20)) => !acked2,
    +                    (Some(100), Some(200)) => true,
    +                    _ => false,
    +                };
    +                assert!(
    +                    valid,
    +                    "step {step} mode={mode}: got ({v1:?}, {v2:?}) with acked=({acked1}, {acked2})"
    +                );
    +                s.checkpoint().await.unwrap();
    +                s.close().await.unwrap();
    +            })
    +            .unwrap();
    +        }
    +    }
    +
    +    // Post-open image rule & redo eviction: after reopening (before any new checkpoint),
    +    // the first write to a page must carry an image (surviving a torn `main.db` flush),
    +    // and redo in a small pool must be able to evict and reload pages it wrote.
    +    {
    +        let env = SimEnv::new(4242, SimConfig::default());
    +        let small_cfg = Config {
    +            max_frames: 2,
    +            ..base_cfg.clone()
    +        };
    +        let (e, c) = (env.clone(), base_cfg.clone());
    +        env.block_on(async move {
    +            let s = setup(e.clone(), c).await;
    +            s.checkpoint().await.unwrap();
    +            // Log multiple records for Page 1 separated by other pages (eviction during redo).
    +            write_cell(&s, 1, 301).await.unwrap();
    +            for id in 2..=5 {
    +                write_cell(&s, id, 400 + id).await.unwrap();
    +            }
    +            write_cell(&s, 1, 302).await.unwrap();
    +            s.close().await.unwrap();
    +        })
    +        .unwrap();
    +        let (e, c) = (env.clone(), small_cfg);
    +        env.block_on(async move {
    +            let s = Store::open(e.clone(), c).await.unwrap();
    +            assert_eq!(read_cell(&s, 1).await.unwrap(), Some(302));
    +            // Modify Page 6 (untouched since the checkpoint) BEFORE any checkpoint in this run,
    +            // then crash mid-flush so its slot in `main.db` is torn.
    +            write_cell(&s, 6, 999).await.unwrap();
    +            e.sim_disk().set_faults(DiskFaults {
    +                torn_ppm: 1_000_000,
    +                ..DiskFaults::default()
    +            });
    +            let pos = s.wal().insert_position();
    +            // Do not fsync `main.db`: let `flush_before` write `main.db` into `pending` while failing fsync.
    +            e.sim_disk().set_faults(DiskFaults {
    +                torn_ppm: 1_000_000,
    +                crash_after_io: Some(e.sim_disk().io_count() + 2),
    +                ..DiskFaults::default()
    +            });
    +            let _ = s.pool().flush_before(pos).await;
    +        })
    +        .unwrap();
    +        env.crash();
    +        env.sim_disk().set_faults(DiskFaults::default());
    +        let (e, c) = (env.clone(), base_cfg.clone());
    +        env.block_on(async move {
    +            let s = Store::open(e.clone(), c).await.unwrap();
    +            assert_eq!(read_cell(&s, 6).await.unwrap(), Some(999));
    +            s.close().await.unwrap();
    +        })
    +        .unwrap();
    +    }
    +
    +    // Q4: failed fsync of `main.db` -> kill (page cache still looks current!) -> reopen -> checkpoint -> crash.
    +    for seed in 0..25 {
    +        let env = SimEnv::new(5000 + seed, SimConfig::default());
    +        let (e, c) = (env.clone(), base_cfg.clone());
    +        env.block_on(async move {
    +            create(e.clone(), c.geometry, &c.budget).await.unwrap();
    +            let s = Store::open(e.clone(), c).await.unwrap();
    +            allocate(&s).await.unwrap();
    +            write_cell(&s, 1, 10).await.unwrap();
    +            s.checkpoint().await.unwrap();
    +
    +            write_cell(&s, 1, 20).await.unwrap();
    +            e.sim_disk().set_faults(DiskFaults {
    +                fsync_error_ppm: 1_000_000,
    +                ..DiskFaults::default()
    +            });
    +            assert!(s.checkpoint().await.is_err());
    +        })
    +        .unwrap();
    +        env.kill();
    +        env.sim_disk().set_faults(DiskFaults::default());
    +        let (e, c) = (env.clone(), base_cfg.clone());
    +        env.block_on(async move {
    +            let s = Store::open(e.clone(), c).await.unwrap();
    +            assert_eq!(read_cell(&s, 1).await.unwrap(), Some(20));
    +            s.checkpoint().await.unwrap();
    +            s.close().await.unwrap();
    +        })
    +        .unwrap();
    +        env.crash();
    +        let (e, c) = (env.clone(), base_cfg.clone());
    +        env.block_on(async move {
    +            let s = Store::open(e.clone(), c).await.unwrap();
    +            assert_eq!(
    +                read_cell(&s, 1).await.unwrap(),
    +                Some(20),
    +                "seed {seed}: stale page survived after failed fsync of main.db"
    +            );
    +            s.close().await.unwrap();
    +        })
    +        .unwrap();
    +    }
    +}
    +
    +/// Q7: filling a capacity-capped WAL without calling `Store::checkpoint` triggers automatic
    +/// space-freeing checkpoints (`Cause::Space`), removes old segments, and lets writes continue.
    +#[test]
    +fn full_log_frees_segments_and_resumes_writes_without_manual_checkpoint() {
    +    use std::time::Duration;
    +
    +    run(|e| async move {
    +        let c = Config {
    +            log_buffer: 64 << 10,
    +            max_frames: 20,
    +            apply: cell_apply,
    +            checkpoints: Checkpoints {
    +                wal_bytes: 0,
    +                interval: Duration::ZERO,
    +                idle: Duration::ZERO,
    +                enabled: true,
    +            },
    +            ..config()
    +        };
    +        create(e.clone(), c.geometry, &c.budget).await.unwrap();
    +        let store = Store::open(e.clone(), c).await.unwrap();
    +        allocate(&store).await.unwrap();
    +        store.checkpoint().await.unwrap();
    +
    +        let used = e.sim_disk().used();
    +        // Room for at most 4 segments total (each 128 KiB), while 35 writes of ~12 KiB
    +        // consume > 420 KiB of log and require old segments to be freed.
    +        e.sim_disk().set_faults(DiskFaults {
    +            capacity: Some(used + 2 * (128 << 10)),
    +            ..DiskFaults::default()
    +        });
    +
    +        let mut saw_full = 0u32;
    +        for i in 1..=35u64 {
    +            let mut tries = 0;
    +            loop {
    +                let step = async {
    +                    let pool = store.pool();
    +                    let permit = pool.permit(1).await?;
    +                    let pin = permit.page(columnite_base::id::PageId::new(1)).await?;
    +                    let mut body = vec![0u8; 12_000];
    +                    body[..8].copy_from_slice(&i.to_le_bytes());
    +                    let credit = pool.credit(change_len(body.len()).unwrap(), 1).await?;
    +                    let done = pool.with_write(&[&pin], credit, |w| {
    +                        w.change(0, 9, 2, &body);
    +                        Ok::<_, ()>(())
    +                    })?;
    +                    let ((), end) = done.unwrap();
    +                    store.wal().wait_durable(end.unwrap()).await?;
    +                    Ok::<_, StoreError>(())
    +                };
    +                match step.await {
    +                    Ok(()) => break,
    +                    Err(err) if err.sqlstate() == SqlState::DISK_FULL && tries < 40 => {
    +                        saw_full += 1;
    +                        tries += 1;
    +                        e.sleep(Duration::from_millis(5)).await;
    +                    }
    +                    Err(err) => panic!("write {i} did not recover after {tries} tries: {err}"),
    +                }
    +            }
    +        }
    +        assert!(saw_full > 0, "capacity limit was never hit");
    +        assert!(store.automatic_checkpoints() >= 2);
    +        assert_eq!(read_cell(&store, 1).await.unwrap(), Some(35));
    +        e.sim_disk().set_faults(DiskFaults::default());
    +        store.close().await.unwrap();
    +    });
    +}
    diff --git a/testing/sim/src/pages.rs b/testing/sim/src/pages.rs
    index c87f655..ba0563c 100644
    --- a/testing/sim/src/pages.rs
    +++ b/testing/sim/src/pages.rs
    @@ -545,4 +545,233 @@ mod tests {
             assert!(sum.checkpoints > 200 && sum.lost > 50, "{sum:?}");
             assert!(sum.allocated > 1000 && sum.full > 50, "{sum:?}");
         }
    +
    +    /// Brief idea #3 (Q1, Q2, Q5, Q9): bit rot and misdirected writes on `pages/main.db`
    +    /// must either be repaired by full-page-image redo to an exact prefix of the model
    +    /// or be refused with SQLSTATE `XX001`, never returning corrupted data.
    +    #[test]
    +    fn bit_rot_and_misdirected_writes_on_page_file_recover_or_refuse_xx001() {
    +        use columnite_sys::sim::FaultKind;
    +
    +        let mut clean_or_repaired = 0u32;
    +        let mut refused_xx001 = 0u32;
    +        let mut misdirected_hits = 0u32;
    +
    +        for seed in 0..60 {
    +            let env = SimEnv::new(9_000 + seed, SimConfig::default());
    +            let geometry = Geometry::new(SEGMENT).unwrap();
    +            let world = Rc::new(World {
    +                env: env.clone(),
    +                config: Config {
    +                    geometry,
    +                    log_buffer: 128 << 10,
    +                    budget: MemoryBudget::root("pages-faults", Limit::Unlimited),
    +                    max_frames: OPERATION_PINS + 8,
    +                    grow_by: 4 * PAGE_SIZE as u64,
    +                    apply,
    +                    checkpoints: columnite_storage::store::Checkpoints::OFF,
    +                },
    +                first: 1,
    +                now: RefCell::default(),
    +                base: RefCell::default(),
    +                since: RefCell::default(),
    +                acked: Cell::new(Lsn::ZERO),
    +                values: Cell::new(0),
    +                coverage: Cell::default(),
    +            });
    +            let (e, budget) = (env.clone(), world.config.budget.clone());
    +            env.block_on(async move { create(e, geometry, &budget).await })
    +                .unwrap()
    +                .unwrap();
    +
    +            let mut damaged = false;
    +            for r in 0..3 {
    +                let w = Rc::clone(&world);
    +                let ok = env
    +                    .block_on(async move {
    +                        let store = match Store::open(w.env.clone(), w.config.clone()).await {
    +                            Ok(s) => s,
    +                            Err(e) => {
    +                                assert_eq!(e.sqlstate(), SqlState::DATA_CORRUPTED, "seed {seed}: {e}");
    +                                return false;
    +                            }
    +                        };
    +
    +                        // Compare with model: every readable state must match an allowed prefix,
    +                        // and any page error must be `XX001`.
    +                        let mut state = w.base.borrow().clone();
    +                        let mut states = vec![state.clone()];
    +                        let mut first = 0;
    +                        for (n, op) in w.since.borrow().iter().enumerate() {
    +                            state.extend(op.pages.iter().copied());
    +                            states.push(state.clone());
    +                            if op.end <= w.acked.get() {
    +                                first = n + 1;
    +                            }
    +                        }
    +                        let mut found = BTreeMap::new();
    +                        for &id in state.keys() {
    +                            let permit = store.pool().permit(1).await.unwrap();
    +                            match permit.page(PageId::new(id)).await {
    +                                Ok(pin) => {
    +                                    let c = match pin.read(cells) {
    +                                        Ok(c) => c,
    +                                        Err(e) => {
    +                                            assert_eq!(e.sqlstate(), SqlState::DATA_CORRUPTED);
    +                                            let _ = store.close().await;
    +                                            return false;
    +                                        }
    +                                    };
    +                                    found.insert(id, c);
    +                                }
    +                                Err(PoolError::Unmapped(_)) => {}
    +                                Err(e) => {
    +                                    assert_eq!(
    +                                        e.sqlstate(),
    +                                        SqlState::DATA_CORRUPTED,
    +                                        "seed {seed} round {r}: {e}"
    +                                    );
    +                                    let _ = store.close().await;
    +                                    return false;
    +                                }
    +                            }
    +                        }
    +                        let matched = states.iter().rposition(|s| *s == found);
    +                        assert!(
    +                            matched.is_some_and(|n| n >= first),
    +                            "seed {seed} round {r}: silent corruption {found:?}, first={first}"
    +                        );
    +                        w.since.borrow_mut().clear();
    +                        w.base.borrow_mut().clone_from(&found);
    +                        *w.now.borrow_mut() = found;
    +                        w.acked.set(Lsn::ZERO);
    +
    +                        for _ in 0..8 {
    +                            if let Err(t) = w.operate(&store).await {
    +                                let Trouble::Wrong(msg) = t else {
    +                                    panic!("unexpected I/O trouble without I/O faults");
    +                                };
    +                                assert!(
    +                                    msg.starts_with("an operation failed:"),
    +                                    "seed {seed} round {r}: {msg}"
    +                                );
    +                                let _ = store.close().await;
    +                                return false;
    +                            }
    +                        }
    +                        if r < 2 {
    +                            store.checkpoint().await.unwrap();
    +                            for _ in 0..3 {
    +                                if let Err(t) = w.operate(&store).await {
    +                                    let Trouble::Wrong(msg) = t else {
    +                                        panic!("unexpected I/O trouble without I/O faults");
    +                                    };
    +                                    assert!(
    +                                        msg.starts_with("an operation failed:"),
    +                                        "seed {seed} round {r}: {msg}"
    +                                    );
    +                                    let _ = store.close().await;
    +                                    return false;
    +                                }
    +                            }
    +                        }
    +                        // Inject misdirected writes solely on `pages/main.db` flushes before crashing
    +                        // (without advancing the manifest, so redo repairs imaged slots and any
    +                        // overwritten pre-redo slot is detected as `XX001`).
    +                        w.env.sim_disk().set_faults(DiskFaults {
    +                            torn_ppm: 600_000,
    +                            misdirected_write_ppm: 350_000,
    +                            bit_rot_ppm: 400_000,
    +                            bit_rot_in: PAGE_FILE,
    +                            ..DiskFaults::default()
    +                        });
    +                        let pos = store.wal().insert_position();
    +                        let _ = store.pool().flush_before(pos).await;
    +                        true
    +                    })
    +                    .unwrap();
    +
    +                if !ok {
    +                    refused_xx001 += 1;
    +                    damaged = true;
    +                    break;
    +                }
    +                clean_or_repaired += 1;
    +                env.crash();
    +                if seed % 5 == 0 {
    +                    let _ = env
    +                        .sim_disk()
    +                        .corrupt(PAGE_FILE, (3 * PAGE_SIZE + 32) as u64, 0);
    +                }
    +                misdirected_hits += u32::try_from(
    +                    env.sim_disk()
    +                        .injected()
    +                        .iter()
    +                        .filter(|f| {
    +                            f.kind == FaultKind::MisdirectedWrite
    +                                && f.path.as_deref() == Some(PAGE_FILE)
    +                        })
    +                        .count(),
    +                )
    +                .unwrap();
    +                env.sim_disk().set_faults(DiskFaults::default());
    +            }
    +
    +            if !damaged {
    +                let w = Rc::clone(&world);
    +                let final_ok = env
    +                    .block_on(async move {
    +                        let store = match Store::open(w.env.clone(), w.config.clone()).await {
    +                            Ok(s) => s,
    +                            Err(e) => {
    +                                assert_eq!(e.sqlstate(), SqlState::DATA_CORRUPTED, "seed {seed}: {e}");
    +                                return false;
    +                            }
    +                        };
    +                        let mut state = w.base.borrow().clone();
    +                        let mut states = vec![state.clone()];
    +                        let mut first = 0;
    +                        for (n, op) in w.since.borrow().iter().enumerate() {
    +                            state.extend(op.pages.iter().copied());
    +                            states.push(state.clone());
    +                            if op.end <= w.acked.get() {
    +                                first = n + 1;
    +                            }
    +                        }
    +                        let mut found = BTreeMap::new();
    +                        for &id in state.keys() {
    +                            let permit = store.pool().permit(1).await.unwrap();
    +                            match permit.page(PageId::new(id)).await {
    +                                Ok(pin) => {
    +                                    found.insert(id, pin.read(cells).unwrap());
    +                                }
    +                                Err(PoolError::Unmapped(_)) => {}
    +                                Err(e) => {
    +                                    assert_eq!(e.sqlstate(), SqlState::DATA_CORRUPTED, "seed {seed}: {e}");
    +                                    let _ = store.close().await;
    +                                    return false;
    +                                }
    +                            }
    +                        }
    +                        let matched = states.iter().rposition(|s| *s == found);
    +                        assert!(
    +                            matched.is_some_and(|n| n >= first),
    +                            "seed {seed} final: silent corruption {found:?}"
    +                        );
    +                        store.close().await.unwrap();
    +                        true
    +                    })
    +                    .unwrap();
    +                if final_ok {
    +                    clean_or_repaired += 1;
    +                } else {
    +                    refused_xx001 += 1;
    +                }
    +            }
    +        }
    +        assert!(
    +            clean_or_repaired > 20 && refused_xx001 > 10 && misdirected_hits > 10,
    +            "clean_or_repaired={clean_or_repaired} refused_xx001={refused_xx001} misdirected_hits={misdirected_hits}"
    +        );
    +    }
     }
  ──────
  5. Limits

  • Real kernel fallocate + fsync errseq recovery: All recovery and failed-fsync tests ran on SimDisk (both macOS and Linux Docker), not against real io_uring over a fault-injecting block device (dm-flakey/dm-delay). I could not verify empirically whether Linux
  ext4/XFS/Btrfs guarantees that repeating fallocate(0, to) + fsync after a prior failed fsync clears kernel error state and makes pre-existing extent length metadata durable (explicitly noted as an unverified assumption in P1-A20,
  docs/design/05-phase-1-decisions.md:1334-1335), nor whether Btrfs NoSpace during an in-place manifest overwrite occurs in practice.
  • Out-of-scope resource managers: I did not audit node::apply (step 8) or hot::apply (step 10) for panics or malformed-record refusals during Database::open redo (only mapping::apply, system::apply, and pages::apply were inspected).
  • Rule 1 confirmation: I strictly followed Rule 1. Only the brief (docs/review/phase-1/step-06-recovery-and-checkpoints.md), the documents named by the brief (docs/design/05-phase-1-decisions.md, docs/format/wal.md, docs/format/manifest.md), and the codebase were
  read; I did not read docs/review/reports/, docs/review/audits/, commit messages, or git history (git log, git show), and all non-test files remain completely unmodified.
````

## Disposition

On `30c3aee`, the latest code, four of the reviewer's five failing tests still failed. The one about
padding on a still log passed already; why was not traced (the batches after review 3B may differ).
The cause it targets is real and is fixed with F3. The
fixes are on `phase1-close`.

| Finding | Outcome | Commit |
| --- | --- | --- |
| F1 a redo image with a bad header | Fixed as suggested: redo refuses an image that `PageHeader::read_from` refuses, as corruption (XX001). | `17e7b5a` |
| F2 the checkpointer sleeps after a full disk | Fixed: until the log grows the task waits for the next group, also on a full disk; once it has grown on a full disk it looks again every second. The suggested wake-up when the disk is no longer full was not needed for that. | `3483f98` |
| F3 growth measured against the block's end | Fixed as suggested: `Wal::last_group_end`, which padding does not move, against the checkpoint record's end. | `3483f98` |
| F4 redo misses a broken log over a later page | Not fixed; documented in P1-A19 after an EGM review. The suggested set of redone pages is memory outside the budget (M6) or a new 53200 failure. Two reviewers proposed a field in records without an image (the `page_lsn` they apply to), which closes it exactly but changes the log format; the maintainer left the choice to the author, who kept the format (P1-A19). Debug builds now check the rule exactly, so the tests and the simulator with debug assertions catch a writer that breaks it. The test pins both outcomes. | `17e7b5a`, see below |
| F5.1 diagnostics of redo errors | Not changed: the record's position is in `Redo`, and the page's own error names page, slot and file. | |
| F5.2 hints of foreign files | Fixed: a failed manifest update stops the log with its own operation, file and cause; an opening error keeps the device's hint. | `3483f98`, `17e7b5a` |
| F5.3 the retry timer on a full disk | Kept, now only once the log has grown on a full disk (P1-A26). | `3483f98` |

The reviewer's tests are kept (`7ffac7b`); the long ones are marked as such for clippy.
