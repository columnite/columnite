# Phase 1 review, step 6 (recovery and checkpoints), lens B, commit 192deb5

- **Reviewer:** Gemini 4 Carbon, high effort, run by the maintainer (`agy`)
- **Author model:** Claude Opus 5.5
- **Brief:** [step-06-recovery-and-checkpoints.md](../phase-1/step-06-recovery-and-checkpoints.md), lens B
- **Verdict:** reject. All findings were checked; what was done with each is under
  [Disposition](#disposition).

The report follows as pasted from the terminal, which wrapped its lines, with the `git diff` of the
reviewer's tests that it printed. Spaces at line ends were removed.

````text
  Phase 1 Step 6 Code Review — Lens B (Checker, Errors, Interface and Performance)

    1. Verdict
    reject — Two blocking defects under the brief's rules (non-XX001 answers to corrupt WAL input in Question 5, and a DATA_CORRUPTED violation accepted by the pages checker in Question 9), plus six non-blocking defects across Pool::redo, checkpointer, StoreError, and
    Store's interface.
    ──────
    2. Findings

    F1. Pool::redo skips PageHeader validation on Base::Image, accepting corrupt images or returning 0A000 instead of XX001 (Blocking — Q5)

    • Location: crates/buffer/src/pool.rs:1048-1057, crates/buffer/src/page.rs:254-267, crates/buffer/src/page.rs:387-398.
    • Scenario: A corrupt format-1 WAL record (page_images = true) carries a 16,320-byte image whose 32-byte header has format = 2 (impossible in a format-1 WAL per docs/format/wal.md:90-95), format = 0, or owner = 0x8000_0000 (INDEX_BIT). Pool::redo calls page.
    restore(image) and checks only page_id == id and page_lsn <= record.start(), never calling PageHeader::read_from.
        1. Without eviction, Store::open returns Ok(store) instead of XX001, serves the corrupt page from memory, and on write-back PageCodec::seal seals the invalid header with a valid CRC32C into pages/main.db before a checkpoint deletes the WAL.
        2. With eviction during redo and a later Base::Page record for the same page, Pool::read verifies the newly sealed format = 2 page and fails Store::open with SqlState::FEATURE_NOT_SUPPORTED (0A000) instead of SqlState::DATA_CORRUPTED (XX001).
    • Evidence: store::tests::corrupt_image_header_in_redo_returns_xx001 fails on unchanged code (left: SqlState(0A000), right: SqlState(XX001)).
    • Suggested fix: For Base::Image(_), require PageHeader::read_from(buf).is_ok() inside Pool::redo before apply, returning Err(PoolError::Redo(record.start(), Some(id))) (XX001) on any header failure.
    F2. Pool::redo accepts an un-imaged first record when main.db holds page_lsn > R, and loses slot-consistency across eviction (Blocking — Q2, Q5)
    • Location: crates/buffer/src/pool.rs:1028-1057, docs/format/wal.md:131-132.
    • Scenario: wal.md specifies that the first record of a page at or after any redo LSN R has an image or starts from an empty page, and "Anything else there is corruption." Pool::redo does not track which pages this redo has touched; on a cache miss for Base::Page,
    it loads the slot from main.db and rejects only found.page_lsn() <= state.image_from (page_lsn <= R). If an earlier run after checkpoint R flushed the page at L1 > R (e.g., before a lost last WAL batch, a manifest fallback, or a killed failed-fsync run) and a
    corrupt WAL has its first record for that page at L2 >= L1 without an image, stale is false and Store::open succeeds (Ok) instead of returning XX001. Likewise, if (id, slot_a) is evicted during redo, a later (id, slot_b) record with Base::Image or Base::Empty
    misses try_pin and bypasses frame.slot == slot (crates/buffer/src/pool.rs:1041).
    • Evidence: store::tests::unimaged_first_record_in_redo_when_disk_page_lsn_exceeds_r_is_refused fails on unchanged code.
    • Suggested fix: Keep a HashMap<PageId, Slot> inside Log::Recovering recording every page touched by this redo (dropped in Pool::attach). In Pool::redo, reject Base::Page if id is absent from that map, and reject any record whose slot differs from the recorded
    Slot.

    F3. pages checker swallows non-WalError::Corrupt XX001 / XX000 errors on Store::close and has major fault/model blind spots (Blocking — Q9)

    • Location: testing/sim/src/pages.rs:453-457, testing/sim/src/pages.rs:172-187, testing/sim/src/pages.rs:204-214, testing/sim/src/pages.rs:346-359.
    • Scenario:
        1. In fault rounds (0..p.rounds), round matches store.close().await against Err(StoreError::Log(WalError::Corrupt(e))) and maps every other error (_ => Ok(())) to success—silently accepting XX001 (DATA_CORRUPTED) and XX000 (INTERNAL_ERROR) from
        StoreError::Manifest (during the shutdown checkpoint Shared::last) and StoreError::Pages.
        2. If Store::open succeeds in round n (making previously unacknowledged groups recovered and visible) and World::compare then hits Trouble::Io (testing/sim/src/pages.rs:181-184), self.base and self.acked are not updated; a subsequent crash losing those
        already-recovered groups is accepted in round n + 1 (violating P1-A17's rule that groups found by a successful opening count as acknowledged).
        3. World::compare never inspects the SPACE counter page or probes PageIds past state.keys(), is_fault excuses 58030/53100 even in rounds where zero I/O or capacity faults were injected, crash_after_io (1..=400) misses short rounds (which cleanly checkpoint in
        close() before crash()/kill()) and single-task in-flight I/Os, and World::faults leaves lost_write_ppm, dropped_write_ppm, misdirected_write_ppm, bit_rot_ppm, and strict_dir_sync disabled.
    • Evidence: pages::tests::round_rejects_data_corrupted_on_close_in_fault_round fails on unchanged code.
    • Suggested fix: In round, replace line 456 with Err(e) if is_fault(&e) => Ok(()), Err(e) => Err(format!("close: {e}")); record opening.end() into self.acked immediately after Store::open succeeds; verify 58030/53100 against injected faults/crashes; check SPACE
    counters and one unmapped ID past found; enable strict_dir_sync and bit_rot_in: PAGE_FILE.
    F4. segment::block_end ignores < 24-byte filler overflow, causing spurious checkpoints while the log stays still (Medium — Q7)
    • Location: crates/storage/src/store/checkpointer.rs:225, crates/storage/src/store/checkpointer.rs:207, crates/wal/src/segment.rs:355-361, crates/wal/src/buffer.rs:321-329.
    • Scenario: When a checkpoint record ends 8 or 16 bytes before a 4 KiB block boundary (outside a segment's final block, e.g. anchor.end % 4096 == 4080), LogBuffer::padding() pads by n + 4096 (4112 bytes, because a filler header needs 24 bytes), moving wal.
    insert_position() to B + 4096. Shared::take sets t.last_end = block_end(anchor.end) = B. With zero writes afterward, insert_position() > t.last_end is true: deadline() arms a timer on an idle database and fires a spurious automatic checkpoint (and Store::close
    takes a redundant second checkpoint).
    • Evidence: store::tests::still_log_after_sub_header_block_padding_takes_no_extra_checkpoint fails on unchanged code (left: 1, right: 0; insert_position advances from 143360 to 147456 with zero writes).
    • Suggested fix: Compute cut_end(geometry, anchor.end) using the exact rule of LogBuffer::padding (n < RECORD_HEADER => n + BLOCK, normalized by geometry.normalize) and store that in t.last_end.
    F5. Checkpointer polls on a 1-second timer forever on an idle database when wal.is_full() && !is_space_short() (Medium — Q7)
    • Location: crates/storage/src/store/checkpointer.rs:275-286, crates/wal/src/credit.rs:103.
    • Scenario: After one write (position > t.last_end), if background spare-segment preallocation hits NoSpace while cut_end is still in the oldest segment (is_full() == true, is_space_short() == false) and the database then goes idle, cause() returns None while
    deadline() schedules now + RETRY (1s) unconditionally. Because Credit::full never clears without a new credit request or segment removal, the task wakes every second forever—violating P1-A26 item 3 ("No polling... an idle database has no timer and the simulator
    still reports a deadlock instead of running into its step limit") and never taking the idle checkpoint even after disk space is freed.
    • Evidence: store::tests::idle_after_disk_full_stops_polling_and_reports_deadlock fails on unchanged code (left: Err(StepLimit(2000)), right: Err(Deadlock)).
    • Suggested fix: Do not arm a periodic RETRY timer in deadline() merely because wal.is_full(); wake the checkpointer from Wal::State::update when full transitions to false, or return None from deadline() while wal.is_full().
    F6. StoreError text, Foreign hints, corruption hints, and redo error fields disagree with design rules (Medium — Q5, Q10)
    • Location: crates/buffer/src/page.rs:639-646, crates/wal/src/scan.rs:547-553, crates/storage/src/store.rs:67, crates/storage/src/store.rs:93-100, crates/storage/src/store.rs:258-263, crates/buffer/src/pool/error.rs:138-153, crates/buffer/src/pool.rs:1026-1033.
    • Scenario & trace:
        1. Corrupt page hint (StoreError::Pages(PoolError::Page { .. })) says "restore from a backup; \columnitectl check` lists every damaged page"—mentioning **neither** WAL nor manifest files; corrupt log hint (LogError::hint) says "do not delete WAL
        files"—omitting manifest files (unlike PoolError::Redo` at crates/buffer/src/pool/error.rs:142).
        2. Store::close maps disk.close(self.file) failure to StoreError::Open, formatting "open of pages/main.db: ..." on a close error.
        3. StoreError::Open(SysError::Foreign) and PoolError::Io { cause: SysError::Foreign, .. } discard SysError::Foreign.hint(), violating P1-A24 (docs/design/05-phase-1-decisions.md:1557).
        4. In Pool::redo, prefix-decode failures on records of >= 16 bytes (e.g., slot == 0, unknown prefix flag, truncated image) return PoolError::Redo(record.start(), None) without the PageId present in bytes 0..8, while permit.load failures return PoolError::Page
        without the WAL record's LSN (against P1-A16, docs/design/05-phase-1-decisions.md:536).
    • Suggested fix: Add "do not delete WAL or manifest files" to PageError::hint and LogError::hint; replace StoreError::Open(SysError) with PageFile { operation: &'static str, cause: SysError } forwarding SysError::Foreign.hint() (and likewise in PoolError::Io);
    extract PageId from record.body()[..8] when len >= 8 and wrap redo load failures with the record LSN.
    F7. Public &Wal / &Pool accessors on Store permit silent invariant corruption or checkpointer deadlock (Low — Q8)

    • Location: crates/storage/src/store.rs:206-224, crates/wal/src/writer.rs:365-385, crates/buffer/src/pool.rs:688-706.
    • Scenario: Callers holding &Store (or &Database via Database::store()) can call store.wal().watch(...), overwriting the single State::watch waker slot and permanently wedging the checkpointer; call store.pool().begin_checkpoint(), advancing image_from without
    flushing or updating the manifest (silently breaking torn-page full-page images); or call flush_before / wal.checkpoint, panicking with "two checkpoints at a time".
    • Suggested fix: Restrict checkpoint/watch/close methods or expose narrow handle wrappers from Store rather than raw &Pool and &Wal, and align Store::checkpoint's doc comment (crates/storage/src/store.rs:237-238) with checkpointer::passing (which also
    retries/continues after OutOfMemory).

    F8. Opening::start holds all WAL segment FileIds open simultaneously and Pool::read misses AheadOfLog in (E, E_padded] (Low — Q5, Q11)

    • Location: crates/wal/src/open.rs:339-388, crates/buffer/src/pool.rs:918-931.
    • Scenario: Opening::start opens every segment from anchor.redo to the highest segment on disk and keeps all handles open in Segments until a post-recovery checkpoint runs remove_below, risking EMFILE (58030) if hundreds of segments accumulated while checkpoints
    were off or blocked. Separately, once Pool::attach switches state.log from Log::Recovering(E) to Log::Open(wal), Pool::read checks header.page_lsn > wal.insert_position(), where insert_position() is already padded past the open record (E + up to 4096), failing to
    flag a corrupt page untouched by redo whose page_lsn lies in (E, open_batch_end].
    • Suggested fix: Close read-only historical segment handles once rewrite and replay pass them (keeping only the active tail open for Wal), and reject page_lsn values falling inside the open-record padding window (E, first_post_open_lsn].
    ──────
    3. Answers
    • Q1: yes — On intact writer-produced logs (excluding the out-of-scope lost last WAL batch of P1-D4), Manifests::open (crates/storage/src/manifests.rs:324-344) selects the newest durable anchor R, Opening::start (crates/wal/src/open.rs:320-389) verifies the chain
    past M up to the last complete group E (covering every acknowledged wait_durable batch) and rewrites/fsyncs through the open record, and store::redo (crates/storage/src/store.rs:267-281) + Pool::redo (crates/buffer/src/pool.rs:1023-1070) reconstruct Base::Image
    via create+restore, Base::Empty via create+clear, and subsequent Base::Page records on the cached or recovery-evicted page.
    • Q2: no — On intact logs redo never reads a crash-torn page because Pool::start sets image_from = anchor.redo (crates/storage/src/store.rs:172, crates/buffer/src/pool.rs:985) and begin_checkpoint only raises image_from (crates/buffer/src/pool.rs:688-692), so
    every page's first record >= R (even after cut-off later checkpoints) has Base::Image or Base::Empty (crates/buffer/src/pool.rs:637) and skips disk reads (crates/buffer/src/pool.rs:1031); however, an un-imaged Base::Page record for a page this redo never wrote is
    not always refused (found.page_lsn() <= state.image_from at crates/buffer/src/pool.rs:1054 cannot distinguish an earlier run's page_lsn > R write from a page written and evicted by this redo; F2).
    • Q3: yes — Shared::advance (crates/storage/src/store/checkpointer.rs:231-247) strictly orders begin_checkpoint (crates/buffer/src/pool.rs:688), flush_before(redo) writing all dirty < redo frames and fsyncing main.db (crates/buffer/src/pool.rs:396-401,
    crates/buffer/src/pool.rs:854-865), durable wal.checkpoint (crates/wal/src/writer.rs:306-333), fsynced manifests.update advancing keep to the older copy's redo (crates/storage/src/manifests.rs:378-412), and wal.remove_below(manifests.keep())
    (crates/wal/src/writer.rs:341-353); kills between any pair recover from the older or newer manifest copy with full WAL intact, transient DiskFull/OutOfMemory at step 3 retries cleanly (crates/storage/src/store/checkpointer.rs:365-371,
    crates/storage/src/store/checkpointer.rs:440), and any I/O or manifest failure stops pool/WAL and persists in t.ended for all later calls (crates/storage/src/store/checkpointer.rs:240-244, crates/storage/src/store/checkpointer.rs:442-445).
    • Q4: no — On intact logs a page untouched by redo cannot be stale after a failed main.db fsync: Pool::fsync stops pool and WAL on failure (crates/buffer/src/pool.rs:481-493, crates/buffer/src/pool.rs:805-811) so the manifest's R never advances past un-synced
    writes, Pool::start resets growth.durable = 0 (crates/buffer/src/pool.rs:995), and Pool::redo honours "redo must not trust a page that only looks current" by creating Base::Image/Base::Empty pages without reading main.db and marking them dirty (state.changed at
    crates/buffer/src/pool.rs:1031, crates/buffer/src/pool.rs:1067) so they are rewritten before the next fsync (whereas on a corrupt un-imaged WAL record, crates/buffer/src/pool.rs:1054 would trust an un-fsynced page_lsn > R page; F2).
    • Q5: no — Unknown RMs/kinds (crates/buffer/src/pool.rs:1063), undecodable prefixes (crates/buffer/src/change.rs:101-119), cached-frame slot mismatches (crates/buffer/src/pool.rs:1041), wrong page_id or page_lsn > record.start() (crates/buffer/src/pool.rs:1055),
    and loaded page_lsn > opening.end() (crates/buffer/src/pool.rs:926) are refused without reaching Permit::occupy's "is in two slots" panic in sequential single-permit redo (crates/storage/src/store.rs:271, crates/buffer/src/pool.rs:1186-1219); however, corrupt
    PageHeader fields in Base::Image (format != 1, owner == INDEX_BIT) are accepted or yield 0A000 instead of XX001 (F1), evicted slot mismatches and un-imaged page_lsn > R records are accepted (F2), prefix failures omit PageId (crates/buffer/src/pool.rs:1026), and
    PoolError::Page omits the record LSN (crates/buffer/src/pool.rs:1032; F6).
    • Q6: yes — Every failure path in Store::open (crates/storage/src/store.rs:149-179) and Database::open / prepare (crates/storage/src/database.rs:67-79) awaits writer/reader/checkpointer tasks, closes all manifest/WAL/main.db handles, drops all MemoryReservations,
    and allows the next opening to succeed after an I/O error; to the second sub-question, yes, pages/main.db is written before redo finishes whenever dirty redone pages exceed pool frames/budget (Pool::start spawns 8 run_writer tasks at crates/buffer/src/pool.rs:1004
    and State::work flushes unpinned dirty pages at crates/buffer/src/pool.rs:410-436).
    • Q7: no — The checkpointer checkpoints at clean shutdown (Shared::last at crates/storage/src/store/checkpointer.rs:199-212), idle, wal_bytes, interval, and is_space_short (crates/storage/src/store/checkpointer.rs:250-272), maintains watch_at > position so it
    cannot zero-time spin (crates/storage/src/store/checkpointer.rs:292-303), gates non-space triggers on !wal.is_full() to preserve the 144 KiB reserve (crates/storage/src/store/checkpointer.rs:263), and unblocks writers once old segments are removed; however, it
    violates "none while the log stays still" after sub-24-byte block padding (F4) and polls every 1s forever while idle if wal.is_full() && !is_space_short() (F5).
    • Q8: no — Through Store's API two checkpoints cannot run concurrently and cannot overlap close, because only checkpointer::run calls Shared::take until Store::close(self) sets stopping = true and awaits self.task.await before calling Shared::last
    (crates/storage/src/store.rs:251-255, crates/storage/src/store/checkpointer.rs:216-229); a polled-then-dropped Store::checkpoint leaves t.requested incremented (triggering one completed checkpoint) and one waker in t.waiters drained by wake_all
    (crates/storage/src/store/checkpointer.rs:160-183, crates/storage/src/store/checkpointer.rs:434); fatal task errors are saved in t.ended and returned by every later request and close (crates/storage/src/store/checkpointer.rs:155-157,
    crates/storage/src/store/checkpointer.rs:204-206, crates/storage/src/store/checkpointer.rs:443), though direct misuse of store.pool()/store.wal() can panic or wedge watch (F7).
    • Q9: yes — The pages checker misses non-WalError::Corrupt XX001/XX000 errors on Store::close in fault rounds (testing/sim/src/pages.rs:453-457), regression of recovered unacknowledged groups if compare hits Trouble::Io (testing/sim/src/pages.rs:179-185), corrupt
    SPACE counters or leaked mappings above state.keys() (testing/sim/src/pages.rs:204-214), uninjected 58030/53100 errors (testing/sim/src/pages.rs:362-364), in-flight single-task kills and crashes beyond 1..=400 I/Os (testing/sim/src/pages.rs:349), and never enables
    lost_write_ppm, misdirected_write_ppm, bit_rot_ppm, or strict_dir_sync (testing/sim/src/pages.rs:350-358; F3).
    • Q10: no — SQLSTATE delegation on StoreError (crates/storage/src/store.rs:83-101) is otherwise sound, except corrupt WAL images in redo can yield 0A000 (F1), PageError::hint (crates/buffer/src/page.rs:644) mentions neither WAL nor manifest files, LogError::hint
    (crates/wal/src/scan.rs:551) omits manifest files, Store::close formats close(main.db) errors as "open of pages/main.db: ..." (crates/storage/src/store.rs:67, crates/storage/src/store.rs:262), and StoreError::Open / PoolError::Io drop SysError::Foreign.hint() (F6).
    • Q11: yes — For valid bounded-group logs, redo holds one pin at a time (pool.permit(1) at crates/storage/src/store.rs:271, Permit::share at crates/buffer/src/pool.rs:1175), recovery writers flush and evict dirty pages so pool memory stays bounded by
    min(max_frames, budget) (crates/buffer/src/pool.rs:309-333, crates/buffer/src/pool.rs:410-436), and Kept::narrow + Replay bound WAL memory to O(segment_size + buffer_limit) and time to O(log bytes) (crates/wal/src/open.rs:158-169,
    crates/wal/src/open.rs:272-282)—with the caveats that Opening::start holds O(segments) open FileIds simultaneously (crates/wal/src/open.rs:344-345; F8), buffers an unended multi-segment group until MemoryBudget refuses with 53200 (crates/wal/src/open.rs:358-359),
    and spends O(segment_size * MAX_RECORD) time on adversarial post-tail bytes (crates/wal/src/scan.rs:246-250).
    ──────
    4. Tests
    All tests were executed both natively and on Linux via COLUMNITE_TARGET_VOLUME=columnite-target-review-06 sh docker/test.sh ..., plus cargo run -q -p columnite-sim --profile sim -- pages --from 0 --seeds 100000 (pages: 100000 seeds from 0, 0 failed, exit code 0).
    All production-code mutations below were reverted after recording their failure output.

    1. store::tests::corrupt_image_header_in_redo_returns_xx001 (crates/storage/src/store/tests.rs)
        • Tries: Appends a format-1 WAL record with page_images = true whose image header has format = 2, evicts it in a 1-frame pool during redo, reloads it via a subsequent Base::Page record, and asserts Store::open fails with XX001.
        • Mutation: None — fails on unchanged code (F1).
        • Output (exit code 101):
          thread 'store::tests::corrupt_image_header_in_redo_returns_xx001' panicked at crates/storage/src/store/tests.rs:275:9:
      assertion `left == right` failed: expected XX001 on corrupt WAL image, got 0A000: page 1 in slot 3 of pages/main.db: unknown hot-row page format 2
        left: SqlState(0A000)
       right: SqlState(XX001)
      test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 72 filtered out; finished in 0.03s

    2. store::tests::unimaged_first_record_in_redo_when_disk_page_lsn_exceeds_r_is_refused (crates/storage/src/store/tests.rs)
        • Tries: Leaves PageId(1) in Slot(3) of main.db with page_lsn > R after a lost last WAL batch, appends a first post-R record for PageId(1) without an image or init via WalGroup::append, and asserts Store::open refuses with XX001.
        • Mutation: None — fails on unchanged code (F2).
        • Output (exit code 101):
          thread 'store::tests::unimaged_first_record_in_redo_when_disk_page_lsn_exceeds_r_is_refused' panicked at crates/storage/src/store/tests.rs:342:14:
      redo accepted an unimaged first record for a page it never wrote
      test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 72 filtered out; finished in 0.01s
    3. store::tests::still_log_after_sub_header_block_padding_takes_no_extra_checkpoint (crates/storage/src/store/tests.rs)
        • Tries: Places a checkpoint record at offset 4056..4080 within a 4 KiB block (16 < 24 bytes remaining), performs zero writes afterward, sleeps 10s (2 * idle), and asserts automatic_checkpoints() == 0.
        • Mutation: None — fails on unchanged code (F4).
        • Output (exit code 101):
          thread 'store::tests::still_log_after_sub_header_block_padding_takes_no_extra_checkpoint' panicked at crates/storage/src/store/tests.rs:409:9:
          assertion `left == right` failed: checkpointer took an automatic checkpoint while the log stayed still (insert_position moved from Lsn(143360) to Lsn(147456))
        left: 1
         right: 0
      test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 72 filtered out; finished in 0.01s
    4. store::tests::idle_after_disk_full_stops_polling_and_reports_deadlock (crates/storage/src/store/tests.rs)
        • Tries: Triggers NoSpace on spare-segment preallocation after one small write (is_full() && !is_space_short()), removes disk capacity limits, and awaits pending::<()>() under max_steps: 2_000 expecting SimError::Deadlock.
        • Mutation: None — fails on unchanged code (F5).
        • Output (exit code 101):
          thread 'store::tests::idle_after_disk_full_stops_polling_and_reports_deadlock' panicked at crates/storage/src/store/tests.rs:479:5:
          assertion `left == right` failed: idle database polled into StepLimit instead of Deadlock
            left: Err(StepLimit(2000))
       right: Err(Deadlock)
      test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 72 filtered out; finished in 0.01s
    5. pages::tests::round_rejects_data_corrupted_on_close_in_fault_round (testing/sim/src/pages.rs)
        • Tries: Sets manifest sequence = u64::MAX so Store::close's shutdown checkpoint fails with ManifestError::Exhausted (XX001), runs round with Some(DiskFaults::default()), and asserts round returns Err.
        • Mutation: None — fails on unchanged code (F3).
        • Output (exit code 101):
          thread 'pages::tests::round_rejects_data_corrupted_on_close_in_fault_round' panicked at testing/sim/src/pages.rs:762:9:
          checker accepted a round whose Store::close failed with XX001 (ManifestError::Exhausted)
          test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 42 filtered out; finished in 0.00s
    6. store::tests::full_disk_frees_old_segments_automatically_and_writes_continue (crates/storage/src/store/tests.rs)
        • Tries: Caps disk at 950 KiB with periodic/idle triggers disabled and executes 220 durable writes across > 12 segments without manual checkpoints.
        • Unchanged code (exit code 0): test store::tests::full_disk_frees_old_segments_automatically_and_writes_continue ... ok
        • Mutation (reverted): crates/storage/src/store/checkpointer.rs:258 if self.wal.is_space_short() → if false && self.wal.is_space_short().
        • Mutated output (exit code 101):
          thread 'store::tests::full_disk_frees_old_segments_automatically_and_writes_continue' panicked at crates/storage/src/store/tests.rs:528:25:
          writes stayed blocked on full disk at 102
          test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 72 filtered out; finished in 0.48s

    7. store::tests::checkpoint_survives_crash_and_kill_at_every_single_io (crates/storage/src/store/tests.rs)
        • Tries: Interrupts a segment-removing checkpoint with both a torn crash() and a kill() at every single I/O 1..=probe_ios + 1, verifying all 5 pages against the model and verifying post-recovery torn-flush protection.
        • Unchanged code (exit code 0): test store::tests::checkpoint_survives_crash_and_kill_at_every_single_io ... ok
        • Mutation (reverted): Insert self.wal.remove_below(anchor.redo).await?; before manifests.update(anchor) at crates/storage/src/store/checkpointer.rs:240 (also verified crates/storage/src/store.rs:172 anchor.redo → opening.end() fails
        pages::tests::pages_survive_and_every_case_is_reached on seed 18 with exit code 101).
        • Mutated output (exit code 101):
          thread 'store::tests::checkpoint_survives_crash_and_kill_at_every_single_io' panicked at crates/storage/src/store/tests.rs:695:61:
          called `Result::unwrap()` on an `Err` value: Manifest(SegmentMissing { file: "MANIFEST.b", sequence: 2, segment: 1, other: Some(LogGone(1)) })
          test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 72 filtered out; finished in 0.09s

    8. pages::tests::bit_rot_on_page_file_either_matches_model_or_refuses_xx001 (testing/sim/src/pages.rs)
        • Tries: Runs 80 multi-round seeds with bit_rot_ppm: 350_000 on pages/main.db and torn_ppm: 600_000, checking that every recovery opening and page read either matches a valid model prefix or fails with XX001.
        • Unchanged code (exit code 0): test pages::tests::bit_rot_on_page_file_either_matches_model_or_refuses_xx001 ... ok
        • Mutation (reverted): crates/buffer/src/page.rs:419 if stored != computed → if false && stored != computed.
        • Mutated output (exit code 101):
          thread 'pages::tests::bit_rot_on_page_file_either_matches_model_or_refuses_xx001' panicked at testing/sim/src/pages.rs:651:42:
          seed 32: silent corruption after bit rot (matched=None, first=16)
          test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 42 filtered out; finished in 0.69s
    Full Test Diff (git diff)
      diff --git a/crates/storage/src/store/tests.rs b/crates/storage/src/store/tests.rs
      index 89cf26d..95bf289 100644
      --- a/crates/storage/src/store/tests.rs
      +++ b/crates/storage/src/store/tests.rs
      @@ -182,3 +182,568 @@ fn errors_speak_for_their_source() {
               assert_ne!(error.sqlstate(), SqlState::INTERNAL_ERROR);
           }
       }
      +
      +fn test_apply(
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
      +            let v = u64::from_le_bytes([
      +                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
      +            ]);
      +            page.put_u64(32, v);
      +            true
      +        }
      +        _ => false,
      +    }
      +}
      +
      +fn raw_page_body(id: u64, slot: u32, flags: u32, image: Option<&[u8]>, change: &[u8]) -> Vec<u8> {
      +    let mut out = Vec::new();
      +    out.extend_from_slice(&id.to_le_bytes());
      +    out.extend_from_slice(&slot.to_le_bytes());
      +    out.extend_from_slice(&flags.to_le_bytes());
      +    if let Some(img) = image {
      +        out.extend_from_slice(img);
      +    }
      +    out.extend_from_slice(change);
      +    out
      +}
      +
      +/// Question 5: A corrupt page image header (unknown page format 2 inside a
      +/// format-1 WAL, or impossible format 0) must be refused by redo with `XX001`.
      +#[test]
      +fn corrupt_image_header_in_redo_returns_xx001() {
      +    run(|e| async move {
      +        let c = Config {
      +            max_frames: 1,
      +            apply: test_apply,
      +            checkpoints: Checkpoints::OFF,
      +            ..config()
      +        };
      +        create(e.clone(), c.geometry, &c.budget).await.unwrap();
      +        let store = Store::open(e.clone(), c.clone()).await.unwrap();
      +
      +        let mut bad_image = vec![0u8; columnite_buffer::change::IMAGE];
      +        bad_image[4] = PageType::HotRow as u8;
      +        bad_image[6..8].copy_from_slice(&2u16.to_le_bytes()); // format 2 in format-1 WAL
      +        bad_image[16..24].copy_from_slice(&1u64.to_le_bytes()); // page_id = 1
      +
      +        let b1 = raw_page_body(1, 3, 0, Some(&bad_image), &77u64.to_le_bytes());
      +        let b2 = raw_page_body(2, 4, 1, None, &[]);
      +        let b3 = raw_page_body(1, 3, 0, None, &88u64.to_le_bytes());
      +
      +        let h_img = columnite_wal::record::RecordHeader {
      +            rm: 9,
      +            kind: 2,
      +            group_end: false,
      +            page_images: true,
      +            space: 0,
      +            txn: None,
      +        };
      +        let h_init = columnite_wal::record::RecordHeader {
      +            kind: 1,
      +            page_images: false,
      +            ..h_img
      +        };
      +        let h_chg = columnite_wal::record::RecordHeader {
      +            kind: 2,
      +            page_images: false,
      +            ..h_img
      +        };
      +        let max_bytes = h_img.record_len(b1.len()).unwrap()
      +            + h_init.record_len(b2.len()).unwrap()
      +            + h_chg.record_len(b3.len()).unwrap();
      +        let credit = store.wal().credit(max_bytes).await.unwrap();
      +        let mut group = store.wal().begin(credit).unwrap();
      +        group.append(&h_img, &b1).unwrap();
      +        group.append(&h_init, &b2).unwrap();
      +        group.append(&h_chg, &b3).unwrap();
      +        let end = group.finish().last();
      +        store.wal().wait_durable(end).await.unwrap();
      +        store.close().await.unwrap();
      +
      +        let err = Store::open(e, c).await.err().expect("corrupt image accepted");
      +        assert_eq!(
      +            err.sqlstate(),
      +            SqlState::DATA_CORRUPTED,
      +            "expected XX001 on corrupt WAL image, got {}: {err}",
      +            err.sqlstate()
      +        );
      +    });
      +}
      +
      +/// Question 2 & 5 (`wal.md`, Page records): The first record of a page at or
      +/// after the manifest's redo LSN must carry an image or `init`. If it carries
      +/// neither, opening must refuse it as corruption (`XX001`), even when `main.db`
      +/// already holds a page with `page_lsn > R`.
      +#[test]
      +fn unimaged_first_record_in_redo_when_disk_page_lsn_exceeds_r_is_refused() {
      +    let env = SimEnv::new(7, SimConfig::default());
      +    let c = Config {
      +        max_frames: 20,
      +        apply: test_apply,
      +        checkpoints: Checkpoints::OFF,
      +        ..config()
      +    };
      +    let (e, cfg) = (env.clone(), c.clone());
      +    env.block_on(async move {
      +        create(e.clone(), cfg.geometry, &cfg.budget).await.unwrap();
      +        let store = Store::open(e.clone(), cfg).await.unwrap();
      +        // Let background spare-segment preallocation finish before injecting a
      +        // lost write on the last WAL batch (`wal.md`, What is detected).
      +        e.sleep(std::time::Duration::from_millis(50)).await;
      +        e.sim_disk().set_faults(DiskFaults {
      +            lost_write_ppm: 1_000_000,
      +            ..DiskFaults::default()
      +        });
      +        allocate(&store).await.unwrap();
      +        e.sim_disk().set_faults(DiskFaults::default());
      +        let upto = store.wal().insert_position();
      +        store.pool().flush_before(upto).await.unwrap();
      +    })
      +    .unwrap();
      +    env.crash();
      +
      +    // Reopen: the WAL from `R` now has only open records (no record for page 1),
      +    // while `pages/main.db` slot 3 holds page 1 with `R < page_lsn < insert_position`.
      +    // Append a record for page 1 without an image or `init`.
      +    let (e, cfg) = (env.clone(), c.clone());
      +    env.block_on(async move {
      +        let store = Store::open(e.clone(), cfg.clone()).await.unwrap();
      +        let body = raw_page_body(1, 3, 0, None, &99u64.to_le_bytes());
      +        let header = columnite_wal::record::RecordHeader {
      +            rm: 9,
      +            kind: 2,
      +            group_end: false,
      +            page_images: false,
      +            space: 0,
      +            txn: None,
      +        };
      +        let max_bytes = header.record_len(body.len()).unwrap();
      +        let credit = store.wal().credit(max_bytes).await.unwrap();
      +        let mut group = store.wal().begin(credit).unwrap();
      +        group.append(&header, &body).unwrap();
      +        let end = group.finish().last();
      +        store.wal().wait_durable(end).await.unwrap();
      +        store.close().await.unwrap();
      +
      +        let reopened = Store::open(e, cfg).await;
      +        let err = reopened
      +            .err()
      +            .expect("redo accepted an unimaged first record for a page it never wrote");
      +        assert_eq!(err.sqlstate(), SqlState::DATA_CORRUPTED, "{err}");
      +    })
      +    .unwrap();
      +}
      +
      +/// Question 7 (`P1-A26`): While the log stays completely still after an
      +/// explicit checkpoint, no automatic checkpoint may run, even when the
      +/// checkpoint record ended fewer than 24 bytes before a 4 KiB block boundary.
      +#[test]
      +fn still_log_after_sub_header_block_padding_takes_no_extra_checkpoint() {
      +    use std::time::Duration;
      +    run(|e| async move {
      +        let c = Config {
      +            apply: test_apply,
      +            checkpoints: Checkpoints {
      +                wal_bytes: 0,
      +                interval: Duration::ZERO,
      +                idle: Duration::from_secs(5),
      +                enabled: true,
      +            },
      +            ..config()
      +        };
      +        create(e.clone(), c.geometry, &c.budget).await.unwrap();
      +        let store = Store::open(e.clone(), c.clone()).await.unwrap();
      +        // Let background spare-segment preallocation finish first.
      +        e.sleep(Duration::from_millis(50)).await;
      +        let header = columnite_wal::record::RecordHeader {
      +            rm: 9,
      +            kind: 1,
      +            group_end: false,
      +            page_images: false,
      +            space: 0,
      +            txn: None,
      +        };
      +
      +        // Make batch 1's WAL write slow (100x latency = >= 2 ms) so it stays
      +        // in flight while `flush_before` completes at normal latency (<= 200 us),
      +        // ensuring the 4056B group and the 24B checkpoint record share batch 2.
      +        e.sim_disk().set_faults(DiskFaults {
      +            slow_io_ppm: 1_000_000,
      +            ..DiskFaults::default()
      +        });
      +        let first_body = raw_page_body(1, 3, 1, None, &[]);
      +        let first_len = header.record_len(first_body.len()).unwrap();
      +        let c1 = store.wal().credit(first_len).await.unwrap();
      +        let mut g1 = store.wal().begin(c1).unwrap();
      +        g1.append(&header, &first_body).unwrap();
      +        let _ = g1.finish();
      +        e.sleep(Duration::from_micros(50)).await;
      +        e.sim_disk().set_faults(DiskFaults::default());
      +        assert_eq!(store.wal().insert_position().get() % 4096, 0);
      +
      +        let need = 4056usize;
      +        let pad_body = raw_page_body(2, 4, 1, None, &vec![0u8; need - 24 - 16]);
      +        let c2 = store.wal().credit(need).await.unwrap();
      +        let mut g2 = store.wal().begin(c2).unwrap();
      +        g2.append(&header, &pad_body).unwrap();
      +        let _ = g2.finish();
      +        assert_eq!(store.wal().insert_position().get() % 4096, 4056);
      +
      +        store.checkpoint().await.unwrap();
      +        assert_eq!(store.automatic_checkpoints(), 0);
      +        let pos_after_checkpoint = store.wal().insert_position();
      +
      +        // Zero writes happen from here on: the log stays completely still.
      +        e.sleep(Duration::from_secs(10)).await;
      +        assert_eq!(
      +            store.automatic_checkpoints(),
      +            0,
      +            "checkpointer took an automatic checkpoint while the log stayed still \
      +             (insert_position moved from {pos_after_checkpoint:?} to {:?})",
      +            store.wal().insert_position()
      +        );
      +        store.close().await.unwrap();
      +    });
      +}
      +
      +/// Question 7 (`P1-A26` item 3): An idle database has no timer, so the
      +/// simulator still reports `SimError::Deadlock` instead of hitting its step
      +/// limit, even if an earlier spare-segment preallocation saw a full disk.
      +#[test]
      +fn idle_after_disk_full_stops_polling_and_reports_deadlock() {
      +    use columnite_sys::sim::SimError;
      +    let env = SimEnv::new(
      +        11,
      +        SimConfig {
      +            max_steps: 2_000,
      +            ..SimConfig::default()
      +        },
      +    );
      +    let c = Config {
      +        geometry: Geometry::new(512 << 10).unwrap(),
      +        log_buffer: 64 << 10,
      +        apply: test_apply,
      +        checkpoints: Checkpoints::DEFAULT,
      +        ..config()
      +    };
      +    let (e, cfg) = (env.clone(), c.clone());
      +    let store = env
      +        .block_on(async move {
      +            create(e.clone(), cfg.geometry, &cfg.budget).await.unwrap();
      +            // Cap disk right after segment 1 exists so spare segment 2 fails
      +            // with `NoSpace` (`wal.is_full() == true`), while segment 1 itself
      +            // still has > 208 KiB of headroom (`is_space_short() == false`).
      +            let cap = e.sim_disk().used() + (64 << 10);
      +            e.sim_disk().set_faults(DiskFaults {
      +                capacity: Some(cap),
      +                ..DiskFaults::default()
      +            });
      +            let store = Store::open(e.clone(), cfg).await.unwrap();
      +            let header = columnite_wal::record::RecordHeader {
      +                rm: 9,
      +                kind: 1,
      +                group_end: false,
      +                page_images: false,
      +                space: 0,
      +                txn: None,
      +            };
      +            let body = raw_page_body(1, 3, 1, None, &[]);
      +            let len = header.record_len(body.len()).unwrap();
      +            let credit = store.wal().credit(len).await.unwrap();
      +            let mut group = store.wal().begin(credit).unwrap();
      +            group.append(&header, &body).unwrap();
      +            let end = group.finish().last();
      +            store.wal().wait_durable(end).await.unwrap();
      +            e.sleep(std::time::Duration::from_millis(50)).await;
      +            assert!(store.wal().is_full());
      +            assert!(!store.wal().is_space_short());
      +            // Operator frees disk space; database then sits idle and a task deadlocks.
      +            e.sim_disk().set_faults(DiskFaults::default());
      +            store
      +        })
      +        .unwrap();
      +
      +    let outcome = env.block_on(std::future::pending::<()>());
      +    drop(store);
      +    assert_eq!(
      +        outcome,
      +        Err(SimError::Deadlock),
      +        "idle database polled into StepLimit instead of Deadlock"
      +    );
      +}
      +
      +/// Question 7 & brief idea 5: Fill the log under a tight disk capacity without
      +/// taking any checkpoint by hand; automatic space-short checkpoints must free
      +/// old segments so writes continue succeeding.
      +#[test]
      +fn full_disk_frees_old_segments_automatically_and_writes_continue() {
      +    run(|e| async move {
      +        let c = Config {
      +            log_buffer: 64 << 10,
      +            apply: test_apply,
      +            checkpoints: Checkpoints {
      +                // Turn off periodic/idle triggers so ONLY `is_space_short` can
      +                // free space automatically.
      +                wal_bytes: 0,
      +                interval: std::time::Duration::ZERO,
      +                idle: std::time::Duration::ZERO,
      +                enabled: true,
      +            },
      +            ..config()
      +        };
      +        create(e.clone(), c.geometry, &c.budget).await.unwrap();
      +        // Allow ~6 segments of 128 KiB plus main.db and manifests, then write
      +        // > 1.5 MiB of WAL (> 12 segments) with zero manual checkpoints.
      +        e.sim_disk().set_faults(DiskFaults {
      +            capacity: Some(950 << 10),
      +            ..DiskFaults::default()
      +        });
      +        let store = Store::open(e.clone(), c).await.unwrap();
      +        allocate(&store).await.unwrap();
      +
      +        let permit = store.pool().permit(1).await.unwrap();
      +        let pin = permit
      +            .page(columnite_base::id::PageId::new(1))
      +            .await
      +            .unwrap();
      +        for i in 1u64..=220 {
      +            let bytes = change_len(8).unwrap();
      +            let mut attempts = 0;
      +            let credit = loop {
      +                match store.pool().credit(bytes, 1).await {
      +                    Ok(credit) => break credit,
      +                    Err(PoolError::Log(WalError::DiskFull)) => {
      +                        attempts += 1;
      +                        assert!(attempts < 60, "writes stayed blocked on full disk at {i}");
      +                        e.sleep(std::time::Duration::from_millis(50)).await;
      +                    }
      +                    Err(other) => panic!("unexpected credit error: {other}"),
      +                }
      +            };
      +            let done = store
      +                .pool()
      +                .with_write(&[&pin], credit, |w| {
      +                    w.change(0, 9, 2, &i.to_le_bytes());
      +                    Ok::<_, ()>(())
      +                })
      +                .unwrap()
      +                .unwrap();
      +            store.wal().wait_durable(done.1.unwrap()).await.unwrap();
      +        }
      +        assert!(
      +            store.automatic_checkpoints() >= 2,
      +            "expected automatic space-short checkpoints, got {}",
      +            store.automatic_checkpoints()
      +        );
      +        let val = pin.read(|p| p.u64_at(32)).unwrap();
      +        assert_eq!(val, 220);
      +        drop((pin, permit));
      +        store.close().await.unwrap();
      +    });
      +}
      +
      +/// Question 1, 2, 3 & brief ideas 1-2: A fixed multi-page workload interrupted
      +/// by a crash (with torn writes) and by a kill after EVERY single I/O of a
      +/// segment-removing checkpoint, comparing every page against the model.
      +#[test]
      +fn checkpoint_survives_crash_and_kill_at_every_single_io() {
      +    let base_cfg = Config {
      +        log_buffer: 128 << 10,
      +        max_frames: 16,
      +        apply: test_apply,
      +        checkpoints: Checkpoints::OFF,
      +        ..config()
      +    };
      +
      +    // Measure exact I/O count of the second checkpoint (which flushes dirty
      +    // pages, appends checkpoint record, updates manifest, and removes old WAL
      +    // segments).
      +    let probe_ios = {
      +        let env = SimEnv::new(42, SimConfig::default());
      +        let (e, c) = (env.clone(), base_cfg.clone());
      +        env.block_on(async move {
      +            create(e.clone(), c.geometry, &c.budget).await.unwrap();
      +            let store = Store::open(e.clone(), c).await.unwrap();
      +            for _ in 0..5 {
      +                allocate(&store).await.unwrap();
      +            }
      +            // Push the log into segment 2 and checkpoint once so `keep` advances
      +            // on the next checkpoint. Page 5 is touched only before checkpoint 1.
      +            let permit = store.pool().permit(5).await.unwrap();
      +            let mut pins = Vec::new();
      +            for id in 1..=5 {
      +                pins.push(permit.page(columnite_base::id::PageId::new(id)).await.unwrap());
      +            }
      +            for step in 1u64..=12 {
      +                let refs: Vec<_> = pins.iter().collect();
      +                let credit = store.pool().credit(5 * change_len(8).unwrap(), 5).await.unwrap();
      +                let (_, end) = store
      +                    .pool()
      +                    .with_write(&refs, credit, |w| {
      +                        for idx in 0..5 {
      +                            w.change(idx, 9, 2, &(step * 100 + idx as u64).to_le_bytes());
      +                        }
      +                        Ok::<_, ()>(())
      +                    })
      +                    .unwrap()
      +                    .unwrap();
      +                store.wal().wait_durable(end.unwrap()).await.unwrap();
      +            }
      +            store.checkpoint().await.unwrap();
      +            for step in 13u64..=20 {
      +                let refs: Vec<_> = pins[..4].iter().collect();
      +                let credit = store.pool().credit(4 * change_len(8).unwrap(), 4).await.unwrap();
      +                let (_, end) = store
      +                    .pool()
      +                    .with_write(&refs, credit, |w| {
      +                        for idx in 0..4 {
      +                            w.change(idx, 9, 2, &(step * 100 + idx as u64).to_le_bytes());
      +                        }
      +                        Ok::<_, ()>(())
      +                    })
      +                    .unwrap()
      +                    .unwrap();
      +                store.wal().wait_durable(end.unwrap()).await.unwrap();
      +            }
      +            drop((pins, permit));
      +            let before = e.sim_disk().io_count();
      +            store.checkpoint().await.unwrap();
      +            let after = e.sim_disk().io_count();
      +            store.close().await.unwrap();
      +            after - before
      +        })
      +        .unwrap()
      +    };
      +    assert!(probe_ios >= 5, "expected multi-I/O checkpoint, got {probe_ios}");
      +
      +    for kill_mode in [false, true] {
      +        for cut in 1..=probe_ios + 1 {
      +            let env = SimEnv::new(1000 + cut, SimConfig::default());
      +            let (e, c) = (env.clone(), base_cfg.clone());
      +            env.block_on(async move {
      +                create(e.clone(), c.geometry, &c.budget).await.unwrap();
      +                let store = Store::open(e.clone(), c).await.unwrap();
      +                for _ in 0..5 {
      +                    allocate(&store).await.unwrap();
      +                }
      +                let permit = store.pool().permit(5).await.unwrap();
      +                let mut pins = Vec::new();
      +                for id in 1..=5 {
      +                    pins.push(permit.page(columnite_base::id::PageId::new(id)).await.unwrap());
      +                }
      +                for step in 1u64..=12 {
      +                    let refs: Vec<_> = pins.iter().collect();
      +                    let credit = store.pool().credit(5 * change_len(8).unwrap(), 5).await.unwrap();
      +                    let (_, end) = store
      +                        .pool()
      +                        .with_write(&refs, credit, |w| {
      +                            for idx in 0..5 {
      +                                w.change(idx, 9, 2, &(step * 100 + idx as u64).to_le_bytes());
      +                            }
      +                            Ok::<_, ()>(())
      +                        })
      +                        .unwrap()
      +                        .unwrap();
      +                    store.wal().wait_durable(end.unwrap()).await.unwrap();
      +                }
      +                store.checkpoint().await.unwrap();
      +                for step in 13u64..=20 {
      +                    let refs: Vec<_> = pins[..4].iter().collect();
      +                    let credit = store.pool().credit(4 * change_len(8).unwrap(), 4).await.unwrap();
      +                    let (_, end) = store
      +                        .pool()
      +                        .with_write(&refs, credit, |w| {
      +                            for idx in 0..4 {
      +                                w.change(idx, 9, 2, &(step * 100 + idx as u64).to_le_bytes());
      +                            }
      +                            Ok::<_, ()>(())
      +                        })
      +                        .unwrap()
      +                        .unwrap();
      +                    store.wal().wait_durable(end.unwrap()).await.unwrap();
      +                }
      +                drop((pins, permit));
      +                e.sim_disk().set_faults(DiskFaults {
      +                    crash_after_io: Some(e.sim_disk().io_count() + cut),
      +                    torn_ppm: 1_000_000,
      +                    ..DiskFaults::default()
      +                });
      +                let _ = store.checkpoint().await;
      +            })
      +            .unwrap();
      +
      +            if kill_mode {
      +                env.kill();
      +            } else {
      +                env.crash();
      +            }
      +            env.sim_disk().set_faults(DiskFaults::default());
      +
      +            let (e, c) = (env.clone(), base_cfg.clone());
      +            env.block_on(async move {
      +                let store = Store::open(e.clone(), c).await.unwrap();
      +                let permit = store.pool().permit(1).await.unwrap();
      +                for idx in 0u64..5 {
      +                    let pin = permit
      +                        .page(columnite_base::id::PageId::new(idx + 1))
      +                        .await
      +                        .unwrap();
      +                    let got = pin.read(|p| p.u64_at(32)).unwrap();
      +                    let expected = if idx < 4 { 20 * 100 + idx } else { 12 * 100 + 4 };
      +                    assert_eq!(
      +                        got,
      +                        expected,
      +                        "mismatch after kill={kill_mode} at checkpoint I/O {cut}"
      +                    );
      +                }
      +                // Page 5 was untouched since checkpoint 1 (`page_lsn <= anchor.redo < opening.end()`).
      +                // Modify page 5 and tear its write to ensure `Store::open` set
      +                // `image_from` to `anchor.redo` rather than `opening.end()`.
      +                let pin = permit.page(columnite_base::id::PageId::new(5)).await.unwrap();
      +                let credit = store.pool().credit(change_len(8).unwrap(), 1).await.unwrap();
      +                let (_, end) = store
      +                    .pool()
      +                    .with_write(&[&pin], credit, |w| {
      +                        w.change(0, 9, 2, &9999u64.to_le_bytes());
      +                        Ok::<_, ()>(())
      +                    })
      +                    .unwrap()
      +                    .unwrap();
      +                store.wal().wait_durable(end.unwrap()).await.unwrap();
      +                drop((pin, permit));
      +                e.sim_disk().set_faults(DiskFaults {
      +                    crash_after_io: Some(e.sim_disk().io_count() + 2),
      +                    torn_ppm: 1_000_000,
      +                    ..DiskFaults::default()
      +                });
      +                let _ = store.pool().flush_before(store.wal().insert_position()).await;
      +            })
      +            .unwrap();
      +            env.crash();
      +            env.sim_disk().set_faults(DiskFaults::default());
      +
      +            let (e, c) = (env.clone(), base_cfg.clone());
      +            env.block_on(async move {
      +                let store = Store::open(e, c).await.unwrap();
      +                let permit = store.pool().permit(1).await.unwrap();
      +                let pin = permit.page(columnite_base::id::PageId::new(5)).await.unwrap();
      +                assert_eq!(pin.read(|p| p.u64_at(32)).unwrap(), 9999);
      +                drop((pin, permit));
      +                store.close().await.unwrap();
      +            })
      +            .unwrap();
      +        }
      +    }
      +}
      +
      diff --git a/testing/sim/src/pages.rs b/testing/sim/src/pages.rs
      index c87f655..d11e057 100644
      --- a/testing/sim/src/pages.rs
      +++ b/testing/sim/src/pages.rs
      @@ -545,4 +545,223 @@ mod tests {
               assert!(sum.checkpoints > 200 && sum.lost > 50, "{sum:?}");
               assert!(sum.allocated > 1000 && sum.full > 50, "{sum:?}");
           }
      +
      +    /// Brief idea 3 & Question 9 (`P1-D12`, `P1-A23`): With bit rot on
      +    /// `pages/main.db` across crashes and checkpoints, every recovery opening
      +    /// and page comparison must either match the model or refuse with `XX001`.
      +    #[test]
      +    fn bit_rot_on_page_file_either_matches_model_or_refuses_xx001() {
      +        let mut matched = 0u32;
      +        let mut refused_xx001 = 0u32;
      +        for seed in 0..80 {
      +            let env = SimEnv::new(seed, SimConfig::default());
      +            let geometry = Geometry::new(SEGMENT).unwrap();
      +            let world = Rc::new(World {
      +                env: env.clone(),
      +                config: Config {
      +                    geometry,
      +                    log_buffer: 128 << 10,
      +                    budget: MemoryBudget::root("pages-rot", Limit::Unlimited),
      +                    max_frames: OPERATION_PINS + 4,
      +                    grow_by: 4 * PAGE_SIZE as u64,
      +                    apply,
      +                    checkpoints: crate::checkpoints(&env),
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
      +            for _ in 0..3 {
      +                let faults = DiskFaults {
      +                    crash_after_io: Some(env.sim_disk().io_count() + 1 + env.below(250)),
      +                    torn_ppm: 600_000,
      +                    bit_rot_ppm: 350_000,
      +                    bit_rot_in: PAGE_FILE,
      +                    ..DiskFaults::default()
      +                };
      +                let _ = env.block_on(round(Rc::clone(&world), Params::new(seed), Some(faults)));
      +                env.crash();
      +                env.sim_disk().set_faults(DiskFaults::default());
      +
      +                let checked: Result<(), SqlState> = env
      +                    .block_on({
      +                        let w = Rc::clone(&world);
      +                        async move {
      +                            let store = Store::open(w.env.clone(), w.config.clone())
      +                                .await
      +                                .map_err(|e| e.sqlstate())?;
      +                            // Check every candidate page directly so `PoolError`
      +                            // preserves its `SqlState` (`XX001` on bit rot) while
      +                            // silent data mismatches panic immediately.
      +                            let mut state = w.base.borrow().clone();
      +                            let mut states = vec![state.clone()];
      +                            let mut first = 0;
      +                            for (n, op) in w.since.borrow().iter().enumerate() {
      +                                state.extend(op.pages.iter().copied());
      +                                states.push(state.clone());
      +                                if op.end <= w.acked.get() {
      +                                    first = n + 1;
      +                                }
      +                            }
      +                            let mut found = BTreeMap::new();
      +                            let mut read_err = None;
      +                            for &id in state.keys() {
      +                                let permit = store
      +                                    .pool()
      +                                    .permit(1)
      +                                    .await
      +                                    .map_err(|e| e.sqlstate())?;
      +                                match permit.page(PageId::new(id)).await {
      +                                    Ok(pin) => {
      +                                        found.insert(
      +                                            id,
      +                                            pin.read(cells).map_err(|e| e.sqlstate())?,
      +                                        );
      +                                    }
      +                                    Err(PoolError::Unmapped(_)) => {}
      +                                    Err(e) => {
      +                                        read_err = Some(e.sqlstate());
      +                                        break;
      +                                    }
      +                                }
      +                            }
      +                            let closed = store.close().await;
      +                            if let Some(code) = read_err {
      +                                return Err(code);
      +                            }
      +                            closed.map_err(|e| e.sqlstate())?;
      +                            let matching = states.iter().rposition(|s| *s == found);
      +                            match matching {
      +                                Some(n) if n >= first => {
      +                                    w.since.borrow_mut().clear();
      +                                    w.base.borrow_mut().clone_from(&found);
      +                                    *w.now.borrow_mut() = found;
      +                                    w.acked.set(Lsn::ZERO);
      +                                    Ok(())
      +                                }
      +                                other => panic!(
      +                                    "seed {seed}: silent corruption after bit rot \
      +                                     (matched={other:?}, first={first})"
      +                                ),
      +                            }
      +                        }
      +                    })
      +                    .unwrap();
      +
      +                match checked {
      +                    Ok(()) => matched += 1,
      +                    Err(code) => {
      +                        assert_eq!(
      +                            code,
      +                            SqlState::DATA_CORRUPTED,
      +                            "seed {seed}: expected XX001 after bit rot in main.db, got {code}"
      +                        );
      +                        refused_xx001 += 1;
      +                        break;
      +                    }
      +                }
      +            }
      +        }
      +        assert!(matched > 20, "matched={matched}");
      +        assert!(refused_xx001 > 10, "refused_xx001={refused_xx001}");
      +    }
      +
      +    /// Question 9: In a fault round (`faults.is_some()`), `round` must NOT
      +    /// accept a `DATA_CORRUPTED` (`XX001`) error returned by `Store::close`,
      +    /// yet lines 453-457 swallow every close error except `WalError::Corrupt`.
      +    #[test]
      +    fn round_rejects_data_corrupted_on_close_in_fault_round() {
      +        use columnite_storage::manifest::Manifest;
      +        use columnite_storage::manifests::FILES;
      +
      +        // Pick a seed where `round`'s explicit checkpoint loop draws 0
      +        // iterations (`env.below(4) == 0`), so `ManifestError::Exhausted`
      +        // (`XX001`) reaches `store.close().await` at lines 453-457.
      +        let seed = (0..50u64)
      +            .find(|&s| {
      +                let probe = SimEnv::new(s, SimConfig::default());
      +                // `create` draws 2 u64s (cluster ID) and `Store::open` draws 1
      +                // u64 (open-record nonce) before `round` draws `ops` and the
      +                // explicit checkpoint count.
      +                for _ in 0..3 {
      +                    let _ = probe.next_u64();
      +                }
      +                probe.below(5) > 0 && probe.below(4) == 0
      +            })
      +            .unwrap();
      +        let env = SimEnv::new(seed, SimConfig::default());
      +        let geometry = Geometry::new(SEGMENT).unwrap();
      +        let world = Rc::new(World {
      +            env: env.clone(),
      +            config: Config {
      +                geometry,
      +                log_buffer: 128 << 10,
      +                budget: MemoryBudget::root("pages-close", Limit::Unlimited),
      +                max_frames: OPERATION_PINS + 8,
      +                grow_by: 4 * PAGE_SIZE as u64,
      +                apply,
      +                // Enabled so `Store::close` runs its final checkpoint (`Shared::last`).
      +                checkpoints: columnite_storage::store::Checkpoints::DEFAULT,
      +            },
      +            first: 1,
      +            now: RefCell::default(),
      +            base: RefCell::default(),
      +            since: RefCell::default(),
      +            acked: Cell::new(Lsn::ZERO),
      +            values: Cell::new(0),
      +            coverage: Cell::default(),
      +        });
      +        let (e, budget) = (env.clone(), world.config.budget.clone());
      +        env.block_on(async move { create(e, geometry, &budget).await })
      +            .unwrap()
      +            .unwrap();
      +
      +        // Rewrite both manifests with `sequence = u64::MAX` so `Store::open`
      +        // succeeds, an operation modifies pages, and `Store::close`'s final
      +        // checkpoint fails with `ManifestError::Exhausted` (`XX001`).
      +        let e = env.clone();
      +        env.block_on(async move {
      +            let disk = e.disk();
      +            let f = disk.open(FILES[0]).await.unwrap();
      +            let (r, buf) = disk.read_at(f, 0, AlignedBuf::zeroed(4096)).await;
      +            r.unwrap();
      +            disk.close(f).await.unwrap();
      +            let mut m = Manifest::decode(&buf).unwrap();
      +            m.sequence = u64::MAX;
      +            let bytes = m.encode();
      +            for name in FILES {
      +                let f = disk.open(name).await.unwrap();
      +                let (w, _) = disk.write_at(f, 0, AlignedBuf::from_slice(&bytes)).await;
      +                w.unwrap();
      +                disk.fsync(f).await.unwrap();
      +                disk.close(f).await.unwrap();
      +            }
      +        })
      +        .unwrap();
      +
      +        let params = Params {
      +            seed,
      +            rounds: 1,
      +            tasks: 1,
      +            ops: 4,
      +        };
      +        // Pass `Some(DiskFaults::default())`: `may_fail` is true (as in rounds
      +        // `0..p.rounds`), with ZERO injected I/O or disk-full faults.
      +        let res = env
      +            .block_on(round(Rc::clone(&world), params, Some(DiskFaults::default())))
      +            .unwrap();
      +        assert!(
      +            res.is_err(),
      +            "checker accepted a round whose Store::close failed with XX001 (ManifestError::Exhausted)"
      +        );
      +    }
       }
    ──────
    5. Limits

    • Real kernel / block-device power-loss and failed-fsync behavior: All tests ran against SimDisk (including inside the Linux container via docker/test.sh); I could not verify io_uring O_DIRECT + fallocate + fsync error recovery across real kernel page-cache resets
    or dm-flakey / kill -9 block delays because Store tests run on SimEnv.
    • Out-of-scope resource managers and multi-file misdirection on main.db: I traced node::apply, hot::apply, and system::apply only enough to check for panics reachable through Database::open, without auditing B+tree or PAX format invariants (steps 8 and 10, out of
    scope). For misdirected_write_ppm on pages/main.db, a misdirected write that lands in unused grow_by tail slots leaves the intended slot stale—a page-file lost write explicitly deferred by P1-A7 / P1-A23—so
    bit_rot_on_page_file_either_matches_model_or_refuses_xx001 isolates bit_rot_in: "pages/main.db".
    • Rule 1 confirmation: Confirmed. Before and while writing this report, I read only the code, the review brief, and the design/format documents named in the brief (05-phase-1-decisions.md, docs/format/wal.md, docs/format/manifest.md), and did not read
    docs/review/reports/, docs/review/audits/, commit messages, or historical git diffs (git log, git show).
````

## Disposition

The review read `192deb5`; review 6A had already changed several of the places it names on `phase1-close`. Each finding was
checked against the current code with the reviewer's tests. The checkpointer change went through an EGM review (`egm-design`,
`egm-inventive-catalyst`, `egm-zoom-out`), which found the draft's premise wrong (a request that goes through does not clear
the full-disk mark) and chose a wake when the mark clears over waiting for the next group; P1-A26 records it.

| Finding | Outcome | Commit |
| --- | --- | --- |
| F1 an image with a bad header is accepted, or gives 0A000 | Already fixed by review 6A: redo refuses an image whose header the format does not allow, with XX001. The reviewer's test passes. | `17e7b5a` (6A) |
| F2 a first record without an image is accepted when the file holds a later page; slots across eviction | Decided in review 6A after an EGM review (P1-A19): debug builds keep the pages redo wrote and refuse both cases exactly, so every test and the simulator with debug assertions check the logs the writer makes; release builds do not, since that set would be unbudgeted memory or new 53200 failures, and the chained checksums already catch lost and reordered records. The reviewer's test passes in the debug build it runs in. | `d2da7f6` (6A) |
| F3 the pages checker accepts damage from `close`; recovered groups after a failed comparison; blind spots | Fixed: in a round with faults, `close` may fail only with an I/O error or a full disk. Not done: counting what a successful opening found as acknowledged when the comparison then fails. Tried with the recovered end of the log, it failed 22 of 3,000 seeds: the model cannot tell which of its unacknowledged operations a later log overwrote without the comparison. The space page and IDs beyond the model are checked by `storage::verify`, which the scenarios `table` and `storage` end with; those also flip bits in the page file. | `489776f` |
| F4 a still log after padding takes an extra checkpoint | Already fixed by review 6A: the checkpointer measures growth by the end of the last group, not the insert position. The reviewer's test passes. | `3483f98` (6A) |
| F5 a timer every second on an idle database with a full disk | Fixed: `Wal::watch` also returns when the disk was full at its start and no longer is, and the checkpointer sets no timer while the disk is full. An idle database on a full disk sleeps; when the mark clears, the task takes what came due. | `489776f` |
| F6 hints, `close` named `open`, the hint of a link, redo error fields | The page hint already named WAL and manifest files (6A). Fixed: the hint of a damaged log names the manifest too; `StoreError::PageFile` names the operation (open or close); `PoolError::Io` passes on the hint of a link or mount, as `StoreError` already did. Not done: the page ID in a record whose prefix does not decode (the bytes are not trusted then) and the record's LSN on a failed read during redo (the read names page, slot and file; recovery stops at the first such error). | `489776f` |
| F7 `Store::pool` and `Store::wal` allow misuse | Kept for Phase 1: the database, the tables, the tools and the tests use them, and a narrower handle belongs to the API of Phase 2. `Store::checkpoint`'s doc now says that a lack of memory can be tried again too. | `489776f` |
| F8 every segment open during opening; a page LSN in the open record's padding | Deferred: the number of segments is bounded by the checkpoint triggers (`wal_bytes`, space), and the padding window was decided in review 11A (a refusal in the pool is a Phase 3 item, with the expected `page_lsn` of P1-D14). | |

The reviewer's eight tests are kept (`f677470`), unchanged but for clippy (names, unit patterns, `too_many_lines`). On
`6ed918d`, before this round's fixes, six passed and two failed as in the report: the idle full disk (F5) and the damage at
`close` (F3). On `f677470` all pass. `489776f` adds a test of the log waking a watcher when the full-disk mark clears;
removing that wake makes it fail.
