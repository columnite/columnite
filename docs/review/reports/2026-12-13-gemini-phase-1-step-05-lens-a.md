# Phase 1 review, step 5 (buffer manager), lens A, commit 192deb5

- **Reviewer:** Gemini 4 Carbon, high effort, run by the maintainer (`agy`)
- **Author model:** Claude Opus 5.5
- **Brief:** [step-05-buffer-manager.md](../phase-1/step-05-buffer-manager.md), lens A
- **Verdict:** reject. All findings were checked; what was done with each is under
  [Disposition](#disposition).

The report follows as pasted from the terminal, which wrapped its lines, with the `git diff` of the
reviewer's tests that it printed. Spaces at line ends were removed.

````text
  1. Verdict
  reject — Blocking defects were found and reproduced with failing tests on the unchanged code in Question 4 (failed page-file and WAL writes/fsyncs fail to stop both sides or suppress durability reporting), Question 8 (Pool::close can return while writer I/O is
  still in flight), and Question 6 (a dropped Pool::close future can steal the closer waker and permanently deadlock an awaiting Pool::close), plus two non-blocking findings (Question 5 / WAL normal positions in Pool::redo, and Question 12 foreign-pool Pin misuse).
  ──────
  2. Findings
  Finding 1 — Recovery page-file write failure before Pool::attach leaves the WAL unstopped and writable (Severity: Blocking, Q4)
  • Location: crates/buffer/src/pool.rs:481-493, crates/buffer/src/pool.rs:1010-1012
  • Scenario: Pool::start (crates/buffer/src/pool.rs:1004) spawns 8 background run_writer tasks while state.log is Log::Recovering(_). When Pool::redo evicts dirty pages in a small pool, multiple writers issue write_all concurrently. As soon as one writer finishes,
  the final Pool::redo call claims that frame and returns Ok(()) while a second writer's write_all is still in flight (e.g., between short-write chunks or during Opening::replay::next().await). If that second writer's write_at fails, Pool::stop sets state.error =
  Some(PoolError::Io { operation: "write", cause }), sees Log::Recovering(_), and cannot stop any WAL yet. When recovery then calls pool.attach(wal), attach blindly sets state.log = Log::Open(wal) without checking state.error or calling wal.stop(...). The WAL stays
  open (wal.check() == Ok(())) and continues writing records/checkpoints and reporting them durable (Store::open in crates/storage/src/store.rs:180-202 also returns Ok).
  • Evidence: Test a_failed_write_before_attach_stops_the_log fails on unchanged code (WAL was not stopped after recovery write error: Ok(())).
  • Suggested fix: In Pool::attach, inspect state.error inside self.with(...); if it holds Some(PoolError::Io { operation, cause }), call wal.stop(operation, "pages/main.db", cause) immediately after storing Log::Open(wal).
  Finding 2 — WAL fsync/write failure during Pool::flush_before keeps writing/fsyncing main.db and reports flush_before as Ok(()) (Severity: Blocking, Q4)
  • Location: crates/buffer/src/pool.rs:720-734, crates/buffer/src/pool.rs:767-772, crates/buffer/src/pool.rs:824, crates/buffer/src/pool.rs:923
  • Scenario: Page 1 is dirty with page_lsn <= wal.durable(). redo = pool.begin_checkpoint() and pool.flush_before(redo) start. While a pool writer is writing Page 1 to pages/main.db, a concurrent operation appends at >= redo and the WAL flusher fails fsync on the
  WAL segment (wal stops with WalError::Stopped). Because run_writer (crates/buffer/src/pool.rs:824), Pool::file (crates/buffer/src/pool.rs:768), Pool::fsync (crates/buffer/src/pool.rs:806), and Pool::read (crates/buffer/src/pool.rs:923) only check state.error
  rather than state.check() (which checks wal.check()), the pool continues writing Page 1 and calls disk.fsync on pages/main.db, setting flush.done = true. In flush_before's poll_fn, if done (crates/buffer/src/pool.rs:727) is evaluated before else if let Err(e) =
  state.check(), so flush_before returns Ok(()) after the WAL fsync failure.
  • Evidence: Test a_failed_wal_fsync_during_flush_before_is_not_reported_done fails on unchanged code (flush_before reported Ok after WAL fsync failed: Ok(())).
  • Suggested fix: Check state.check()? before if done in Pool::flush_before; check state.check() (or wal.check()) in Pool::file, Pool::fsync, Pool::run_writer, and Pool::read.
  Finding 3 — Pool::close returns before in-flight writer tasks finish and can deadlock after a dropped close future (Severity: Blocking, Q8 & Q6)
  • Location: crates/buffer/src/pool.rs:217, crates/buffer/src/pool.rs:744-764, crates/buffer/src/pool.rs:953
  • Scenario:
      1. Premature return with writes in flight (Q8): Pool::close(&self) drains self.0.writers (Vec<JoinHandle<()>>) via std::mem::take on its first poll (crates/buffer/src/pool.rs:749); dropping a JoinHandle detaches the task without cancelling it
      (crates/sys/src/task.rs:28-30). If a pool.close() future is dropped at Pending (Q6) and pool.close().await is later called — or if two tasks call pool.close().await concurrently on cloned Pool handles (unlike Wal::close in crates/wal/src/writer.rs:437-449) —
      the second close sees writers empty and state.reads == 0, returning Ok(()) immediately while writers are still executing write_at, fsync, or allocate on pages/main.db.
      2. Deadlock (Q6): state.closer is a single Option<Waker> (crates/buffer/src/pool.rs:217). When Task A awaits pool.close() while state.reads > 0, a second pool.close() future polled past entry (e.g., in a select!) and dropped overwrites state.closer
      (crates/buffer/src/pool.rs:758) without waking Task A; when Pool::read finishes, it wakes only the dead waker and Task A hangs forever.
  • Evidence: Tests close_waits_for_writers_after_a_dropped_close (6 more disk I/Os occur after close returns) and close_does_not_hang_when_a_second_close_is_dropped_during_read (SimError::Deadlock) both fail on unchanged code.
  • Suggested fix: Track active_writers: usize in State (initialized to WRITERS, decremented on run_writer exit) and replace closer: Option<Waker> with closers: Vec<Waker>. Have Pool::close wait in poll_fn until state.active_writers == 0 && state.reads == 0.

  Finding 4 — Pool::redo stores non-normal page_lsn near segment ends, diverging from GroupEnds and with_write (Severity: Non-blocking / Major, Q5)
  • Location: crates/buffer/src/pool.rs:1066, crates/buffer/src/pool.rs:668, crates/wal/src/record.rs:280-283
  • Scenario: When a WAL record ends 8, 16, or 24 bytes before a segment boundary, LogBuffer::place (crates/wal/src/buffer.rs:257-258, crates/wal/src/buffer.rs:339-341) normalizes self.at via Geometry::normalize to the start of the next segment, so Pool::write_group
  stamps page_lsn = seg_next. In recovery, Pool::redo calls page.set_lsn(record.end()), where Record::end() is explicitly unnormalized (seg_next - 8..24). Recovery therefore writes a non-normal LSN into the page header (violating docs/format/wal.md:29-32 and
  crates/wal/src/segment.rs:115), producing different on-disk page_lsn, page checksums, and later WAL page images than live execution.
  • Evidence: Test redo_normalizes_page_lsn_at_segment_end fails on unchanged code (left: Lsn(253952), right: Lsn(253944)).
  • Suggested fix: Pass Geometry in pool::Config (or normalize in Replay / Pool::redo) and call page.set_lsn(geometry.normalize(record.end())) (also rejecting record.end() > log_end).

  Finding 5 — Pool::with_write does not verify that Pin (or Allocation / WalCredit) belongs to self (Severity: Non-blocking / Minor, Q12)
  • Location: crates/buffer/src/pool.rs:626-640, crates/buffer/src/pool.rs:1028-1041
  • Scenario: Passing a Pin from pool_a into pool_b.with_write indexes pool_b's state.frames[pin.frame] without checking Rc::ptr_eq(&pin.share.0.pool.0, &self.0), silently reading/mutating/logging whatever frame happens to sit at that index in pool_b rather than
  panicking per rule C4.
  • Evidence: Test foreign_pin_in_with_write_panics (#[should_panic]) fails on unchanged code because no panic occurs.
  • Suggested fix: Assert Rc::ptr_eq(&pin.share.0.pool.0, &self.0) for every pin in write_group (and Rc::ptr_eq(&permit.0.pool.0, &self.0) in Pool::redo, plus matching Wal identity in Wal::begin).
  ──────
  3. Answers
  • Q1: yes — Pool::write copies frame.buf under self.with, reads page_lsn from that exact copy, seals it, and in Log::Open awaits wal.wait_durable(lsn) before write_all (while Log::Recovering relies on Opening::start having made the log through log_end durable
  beforehand) (crates/buffer/src/pool.rs:774-799, crates/wal/src/open.rs:372-388).
  • Q2: yes — write_group sets image = !fresh && lsn <= state.image_from, Writer::record logs &page.buf[..IMAGE] before mutating and clears page.image so a second change in the closure logs no image, fresh pages log Base::Empty, evicted pages persist page_lsn on
  disk, and image_from stays at Pool::start's redo until begin_checkpoint (crates/buffer/src/pool.rs:629-640, 688-692, 985, 1010-1012, 1362-1425).
  • Q3: yes — State::changed keeps the earliest unwritten start in Frame::dirty and records post-copy changes in Frame::later, run_writer promotes dirty = later after write_all, and State::work starts Work::Fsync(id) only when !self.syncing (waiting out any growth
  fsync) and all dirty starts are >= below (crates/buffer/src/pool.rs:353-360, 390-409, 702-737, 805-817, 837-865).
  • Q4: yes — fsync is never retried and no concurrent/later fsync is taken as proof (crates/buffer/src/pool.rs:396, 805-817, 859-864), but (1) after a recovery page-file write fails before attach, Pool::attach does not stop wal so wal still writes and reports
  durability (crates/buffer/src/pool.rs:481-493, 1010-1012), and (2) after a WAL fsync fails, pool writers keep writing/fsyncing main.db and flush_before checks done before state.check(), returning Ok(()) (crates/buffer/src/pool.rs:727-730, 767-772, 824).
  • Q5: yes — with_write builds WalGroup off-log, panics on Err after a change, leaves pages/WAL untouched on Err before a change, sets dirty start from insert_position() before finish() (at or below the first record even across segment-end fillers), and sets live
  page_lsn from GroupEnds::of, though Pool::redo uses unnormalized Record::end() near segment ends (crates/buffer/src/pool.rs:624-677, 1066, crates/wal/src/buffer.rs:244-260, 338-345).
  • Q6: yes — under P1-A19's order, permitted <= frames.len() guarantees at least one unpinned frame when pinners wait and State::work finds unpinned dirty frames without counting pinned/writing skips toward LOOK_AHEAD (crates/buffer/src/pool.rs:410-436, 508-521,
  1107-1158, 1275-1299), and dropped permit/load/flush_before futures clean up, but a dropped close future detaches self.0.writers and can overwrite state.closer to deadlock another awaiting close (crates/buffer/src/pool.rs:749-762).
  • Q7: yes — Pool::read always puts buf back into frame.buf (using temporary buffers for short-read retries), removes failed-verify and AheadOfLog IDs from state.table, sets Contents::Failed(e) and wakes all frame.waiting tasks so every waiter gets the error and
  later loads retry (crates/buffer/src/pool.rs:890-955, 1275-1299).
  • Q8: no — nothing is spawned once state.closing is set (crates/buffer/src/pool.rs:227-229, 1221, 1278-1283), and a single awaited close waits for writers and reads, but Pool::close drains self.0.writers via std::mem::take on first poll so a second close (after a
  dropped close or concurrent close(&self)) returns Ok(()) while writer write/fsync/allocate I/O is still in flight (crates/buffer/src/pool.rs:744-764).
  • Q9: yes — PageMut::body restricts mutations to BODY (32..16320) besides typed header setters, copy_within checks both source and destination ranges, clear/restore/seal guarantee zeroed reserved bytes 16320..16384, and change::decode rejects every body encode
  cannot produce (crates/buffer/src/access.rs:143-225, crates/buffer/src/change.rs:81-119, crates/buffer/src/page.rs:387-398).
  • Q10: yes — PoolError SQLSTATEs (including 53200, XX000, 57P01, XX001, 0A000), messages (naming pages/main.db, slot, and page ID), and hints match P1-A14 and never advise deleting WAL or manifest files (crates/buffer/src/pool/error.rs:68-153,
  crates/buffer/src/page.rs:618-646).
  • Q11: yes — State::work can scan arbitrarily many pinned/writing frames without incrementing looked, unpin and Waiter::poll wake all 8 writers even on clean unpins or permit/turn waits, and Queue scans linearly; frame memory is bounded by max_frames and budget
  plus 8 fixed 16 KiB writer buffers and per-op scratch (crates/buffer/src/pool.rs:117-131, 278, 284-306, 418-432, 820, 1128).
  • Q12: yes — duplicate pins, re-entrant pool calls from closures, insufficient credit, with_write before attach, and redo after attach all panic, but passing a Pin from one Pool to another Pool::with_write does not panic and silently accesses the second pool's
  frame (crates/buffer/src/pool.rs:363-367, 550-554, 624-640, 1035-1038, 1317, crates/wal/src/buffer.rs:115-120).
  ──────
  4. Tests
  All tests live in crates/buffer/src/pool/tests.rs and were run with cargo test -p columnite-buffer pool:: on macOS and COLUMNITE_TARGET_VOLUME=columnite-target-review-05 sh docker/test.sh cargo nextest run --no-fail-fast -p columnite-buffer on Linux.

  1. a_failed_write_before_attach_stops_the_log — Fails a background recovery writer's short-write continuation before Pool::attach, then checks whether wal is stopped.
      • Mutation: None (fails on unchanged code; exit code 101, Linux nextest 100).
      • Output:
        thread 'pool::tests::a_failed_write_before_attach_stops_the_log' panicked at crates/buffer/src/pool/tests.rs:840:17:
        WAL was not stopped after recovery write error: Ok(())
        test result: FAILED. 0 passed; 1 failed

  2. a_failed_wal_fsync_during_flush_before_is_not_reported_done — Triggers a real SimDisk WAL fsync error while Pool::flush_before is writing a dirty page and checks that flush_before fails.
      • Mutation: None (fails on unchanged code; exit code 101, Linux nextest 100).
      • Output:
        thread 'pool::tests::a_failed_wal_fsync_during_flush_before_is_not_reported_done' panicked at crates/buffer/src/pool/tests.rs:890:9:
        flush_before reported Ok after WAL fsync failed: Ok(())
        test result: FAILED. 0 passed; 1 failed

  3. close_waits_for_writers_after_a_dropped_close — Drops a pool.close() future at Pending while a writer is mid-write, awaits a second pool.close(), and checks that no further writer disk I/O occurs afterwards.
      • Mutation: None (fails on unchanged code; exit code 101, Linux nextest 100).
      • Output:
        assertion `left == right` failed: writer I/O continued after Pool::close returned
          left: 51
     right: 45
    test result: FAILED. 0 passed; 1 failed
  4. close_does_not_hang_when_a_second_close_is_dropped_during_read — Awaits pool.close() during a slow Pool::read while a second close() polls past entry and drops.
      • Mutation: None (fails on unchanged code; exit code 101, Linux nextest 100).
      • Output:
        awaiting close deadlocked after a dropped second close: Deadlock
        test result: FAILED. 0 passed; 1 failed
  5. redo_normalizes_page_lsn_at_segment_end — Places a 40-byte init record 48 bytes before segment 2 (GroupEnds = Lsn(253952)), replays it via Pool::redo, and checks that page_lsn is normalized.
      • Mutation: None (fails on unchanged code; exit code 101, Linux nextest 100).
      • Output:
        assertion `left == right` failed: non-normal page_lsn Lsn(253944)
          left: Lsn(253952)
         right: Lsn(253944)
      test result: FAILED. 0 passed; 1 failed
  6. foreign_pin_in_with_write_panics — Passes a Pin of pool_a to pool_b.with_write, expecting a C4 panic.
      • Mutation: None (fails on unchanged code; exit code 101, Linux nextest 100).
      • Output:
        note: test did not panic as expected at crates/buffer/src/pool/tests.rs:1078:4
        test result: FAILED. 0 passed; 1 failed
  7. change_during_write_and_image_boundary_survive_crash — Mutates a page between a writer's copy and write completion, crashes right after flush_before, and tests two changes in one closure at page_lsn == image_from.
      • Unchanged code: test pool::tests::change_during_write_and_image_boundary_survive_crash ... ok (exit code 0).
      • Mutation A (crates/buffer/src/pool.rs:845 frame.dirty = later; → frame.dirty = None;, reverted): exit code 101:
        assertion `left == right` failed
          left: 1
         right: 22
        test result: FAILED. 0 passed; 1 failed
      • Mutation B (crates/buffer/src/pool.rs:637 lsn <= state.image_from → lsn < state.image_from, reverted): exit code 101:
        missing image at lsn == image_from
        test result: FAILED. 0 passed; 1 failed
  8. page_is_never_written_ahead_of_durable_wal — Crashes concurrent page creations/evictions across I/O steps and verifies every valid slot in main.db has page_lsn <= wal_end.
      • Unchanged code: test pool::tests::page_is_never_written_ahead_of_durable_wal ... ok (exit code 0).
      • Mutation (crates/buffer/src/pool.rs:788 if let Some(wal) = wal → if let Some(wal) = wal.filter(|_| false), reverted): exit code 101:
        page 12 on disk at Lsn(135344) ahead of durable WAL Lsn(135168)
        test result: FAILED. 0 passed; 1 failed
  9. tight_pool_dropped_futures_and_uncached_ahead_of_log_reads — Exercises max_frames == permit contention, drops permit/load/flush_before at first Pending, and verifies multi-waiter AheadOfLog reads under short I/O are uncached and retryable.
      • Unchanged code: test pool::tests::tight_pool_dropped_futures_and_uncached_ahead_of_log_reads ... ok (exit code 0).
      • Mutation (crates/buffer/src/pool.rs:945 delete state.table.remove(&id);, reverted): exit code 101:
    assertion `left == right` failed
      left: Ok(0)
     right: Ok(2020)
    test result: FAILED. 0 passed; 1 failed
  10. failed_fsync_during_concurrent_growth_and_flush — Fails fsync while both file growth and flush_before wait, checking neither succeeds and wal stops.
      • Unchanged code: test pool::tests::failed_fsync_during_concurrent_growth_and_flush ... ok (exit code 0).
      • Mutation (crates/buffer/src/pool.rs:807 if let Err(cause) = synced → if let Err(cause) = synced.or(Ok(())), reverted): exit code 101:
        assertion `left == right` failed
      left: Ok(())
     right: Err(Io { operation: "fsync", cause: Io })
        test result: FAILED. 0 passed; 1 failed
    diff --git a/crates/buffer/src/pool/tests.rs b/crates/buffer/src/pool/tests.rs
    index 4cdfa16..07931ac 100644
    --- a/crates/buffer/src/pool/tests.rs
    +++ b/crates/buffer/src/pool/tests.rs
    @@ -755,3 +755,766 @@ fn redo_refuses_a_page_without_an_image() {
             }
         });
     }
    +
    +/// Q4: A background page-file write failure during recovery before `attach`
    +/// must stop the attached WAL as well.
    +#[test]
    +fn a_failed_write_before_attach_stops_the_log() {
    +    use columnite_wal::record::{Record, Seed, stamp};
    +    let mut hit = false;
    +    for seed_num in 1..=30 {
    +        let env = SimEnv::new(seed_num, SimConfig::default());
    +        let e = env.clone();
    +        let triggered = env
    +            .block_on(async move {
    +                let geometry = Geometry::new(128 << 10).unwrap();
    +                let log = LogId {
    +                    cluster_id: [3; 16],
    +                    timeline: 1,
    +                    geometry,
    +                };
    +                let root = MemoryBudget::root("log", Limit::Unlimited);
    +                e.disk().create_dir("wal").await.unwrap();
    +                open::create(&e, &log, &root).await.unwrap();
    +                let anchor = Anchor::new_log(geometry.segment_start(1).unwrap());
    +                let wal_cfg = open::Config {
    +                    log,
    +                    buffer_limit: 256 << 10,
    +                    budget: root,
    +                };
    +                let opening = Opening::start(e.clone(), wal_cfg, anchor, anchor.redo, &mut |_| {})
    +                    .await
    +                    .unwrap();
    +                let file = e.disk().create(FILE).await.unwrap();
    +                let config = Config {
    +                    file,
    +                    codec: PageCodec::new([3; 16]),
    +                    budget: unlimited(),
    +                    max_frames: 2,
    +                    grow_by: 4 * PAGE_SIZE as u64,
    +                    apply,
    +                };
    +                let end = Lsn::new(anchor.redo.get() + 4096);
    +                let pool = Pool::start(&e, config, anchor.redo, end);
    +                e.sim_disk().set_faults(DiskFaults {
    +                    short_io_ppm: 1_000_000,
    +                    ..DiskFaults::default()
    +                });
    +                let permit = pool.permit(1).await.unwrap();
    +                let seed = Seed::new(&log);
    +                let mut at = anchor.redo;
    +                for n in 1..=3 {
    +                    let (id, slot) = page(n);
    +                    let body = encode(id, slot, Base::Empty, &[]);
    +                    let mut bytes = Vec::new();
    +                    header(9, 1, false).append_to(&body, &mut bytes).unwrap();
    +                    stamp(seed, &mut bytes, at, 0, at);
    +                    let rec = Record::decode(seed, &bytes, at).unwrap();
    +                    pool.redo(&permit, &rec).await.unwrap();
    +                    at = rec.end();
    +                }
    +                drop(permit);
    +                let writing = pool.with(|s| s.frames.iter().any(|f| f.writing));
    +                if !writing {
    +                    let _ = pool.close().await;
    +                    opening.close().await;
    +                    let _ = e.disk().close(file).await;
    +                    return false;
    +                }
    +                e.sim_disk().set_faults(DiskFaults {
    +                    short_io_ppm: 1_000_000,
    +                    io_error_ppm: 1_000_000,
    +                    ..DiskFaults::default()
    +                });
    +                e.sleep(Duration::from_millis(5)).await;
    +                e.sim_disk().set_faults(DiskFaults::default());
    +
    +                let wal = opening.into_wal();
    +                pool.attach(wal.clone());
    +
    +                let expected = PoolError::Io {
    +                    operation: "write",
    +                    cause: SysError::Io,
    +                };
    +                assert_eq!(pool.permit(1).await.err(), Some(expected));
    +                assert!(
    +                    matches!(wal.check(), Err(WalError::Stopped { .. })),
    +                    "WAL was not stopped after recovery write error: {:?}",
    +                    wal.check()
    +                );
    +                assert!(wal.checkpoint(Vec::new).await.is_err());
    +                let _ = pool.close().await;
    +                let _ = wal.close().await;
    +                let _ = e.disk().close(file).await;
    +                true
    +            })
    +            .unwrap();
    +        if triggered {
    +            hit = true;
    +            break;
    +        }
    +    }
    +    assert!(hit, "no seed caught an in-flight second writer");
    +}
    +
    +/// Q4: If a WAL fsync fails while `flush_before` is in progress, the pool must
    +/// not complete `flush_before` with `Ok(())`.
    +#[test]
    +fn a_failed_wal_fsync_during_flush_before_is_not_reported_done() {
    +    run(1, |e| async move {
    +        let (pool, wal) = start(&e, 4, unlimited()).await;
    +        make(&pool, 1).await;
    +        wal.wait_durable(wal.insert_position()).await.unwrap();
    +
    +        let redo = pool.begin_checkpoint();
    +        // Multi-sector page writes split under `short_io_ppm`, whereas a 1-block
    +        // WAL write reaches `fsync` after a single `write_at` and fails first.
    +        e.sim_disk().set_faults(DiskFaults {
    +            short_io_ppm: 1_000_000,
    +            fsync_error_ppm: 1_000_000,
    +            ..DiskFaults::default()
    +        });
    +        let mut flush = Box::pin(pool.flush_before(redo));
    +        assert!(poll_fn(|cx| Poll::Ready(flush.as_mut().poll(cx).is_pending())).await);
    +
    +        make(&pool, 2).await;
    +        while wal.check().is_ok() {
    +            e.sleep(Duration::from_micros(10)).await;
    +        }
    +        assert!(matches!(wal.check(), Err(WalError::Stopped { .. })));
    +        e.sim_disk().set_faults(DiskFaults::default());
    +        // Let the pool writer finish its post-failure page write and fsync.
    +        e.sleep(Duration::from_millis(5)).await;
    +
    +        let outcome = flush.await;
    +        assert!(
    +            matches!(outcome, Err(PoolError::Log(WalError::Stopped { .. }))),
    +            "flush_before reported Ok after WAL fsync failed: {outcome:?}"
    +        );
    +        let _ = pool.close().await;
    +        let _ = wal.close().await;
    +    });
    +}
    +
    +/// Q8 & Q6: `Pool::close` must wait for in-flight writer I/O even if an earlier
    +/// `close` future was dropped at `Pending` (or called concurrently).
    +#[test]
    +fn close_waits_for_writers_after_a_dropped_close() {
    +    run(1, |e| async move {
    +        let (pool, wal) = start(&e, 4, unlimited()).await;
    +        make(&pool, 1).await;
    +        wal.wait_durable(wal.insert_position()).await.unwrap();
    +
    +        e.sim_disk().set_faults(DiskFaults {
    +            short_io_ppm: 1_000_000,
    +            slow_io_ppm: 1_000_000,
    +            ..DiskFaults::default()
    +        });
    +        {
    +            let mut flush = Box::pin(pool.flush_before(pool.begin_checkpoint()));
    +            assert!(poll_fn(|cx| Poll::Ready(flush.as_mut().poll(cx).is_pending())).await);
    +            while !pool.with(|s| s.frames.iter().any(|f| f.writing)) {
    +                e.sleep(Duration::from_micros(5)).await;
    +            }
    +        }
    +        {
    +            let mut dropped_close = Box::pin(pool.close());
    +            assert!(poll_fn(|cx| Poll::Ready(dropped_close.as_mut().poll(cx).is_pending())).await);
    +        }
    +        pool.close().await.unwrap();
    +        let io_at_close = e.sim_disk().io_count();
    +        e.sleep(Duration::from_millis(50)).await;
    +        assert_eq!(
    +            e.sim_disk().io_count(),
    +            io_at_close,
    +            "writer I/O continued after Pool::close returned"
    +        );
    +        wal.close().await.unwrap();
    +    });
    +}
    +
    +/// Q6 & Q8: A dropped second `close` future while a `read` task is running
    +/// must not steal the waker and deadlock the awaiting `close`.
    +#[test]
    +fn close_does_not_hang_when_a_second_close_is_dropped_during_read() {
    +    let env = SimEnv::new(1, SimConfig::default());
    +    let e = env.clone();
    +    env.block_on(async move {
    +        let (pool, wal) = start(&e, 1, unlimited()).await;
    +        make(&pool, 1).await;
    +        make(&pool, 2).await;
    +        pool.flush_before(pool.begin_checkpoint()).await.unwrap();
    +
    +        e.sim_disk().set_faults(DiskFaults {
    +            slow_io_ppm: 1_000_000,
    +            ..DiskFaults::default()
    +        });
    +        {
    +            let permit = pool.permit(1).await.unwrap();
    +            let mut load = Box::pin(permit.load(page(1).0, page(1).1));
    +            assert!(poll_fn(|cx| Poll::Ready(load.as_mut().poll(cx).is_pending())).await);
    +        }
    +        assert_eq!(pool.with(|s| s.reads), 1);
    +
    +        let p = pool.clone();
    +        let closer = e.spawn(async move { p.close().await });
    +        while pool.with(|s| s.closer.is_none()) {
    +            e.sleep(Duration::from_micros(10)).await;
    +        }
    +        let (p2, e2) = (pool.clone(), e.clone());
    +        e.spawn(async move {
    +            let mut second = Box::pin(p2.close());
    +            assert!(poll_fn(|cx| Poll::Ready(second.as_mut().poll(cx).is_pending())).await);
    +            // Let `closer` process the `wake_all` from `second`'s entry, then
    +            // poll `second` once more (as in a `select!`) before dropping it.
    +            e2.sleep(Duration::from_micros(20)).await;
    +            assert!(poll_fn(|cx| Poll::Ready(second.as_mut().poll(cx).is_pending())).await);
    +        })
    +        .await;
    +        closer.await.unwrap();
    +        wal.close().await.unwrap();
    +    })
    +    .expect("awaiting close deadlocked after a dropped second close");
    +}
    +
    +/// Q5: `Pool::redo` must normalize `page_lsn` near the end of a segment so it
    +/// agrees with `GroupEnds` and `Pool::with_write`.
    +#[test]
    +fn redo_normalizes_page_lsn_at_segment_end() {
    +    use columnite_wal::record::RM_LOG;
    +    run(1, |e| async move {
    +        let geometry = Geometry::new(128 << 10).unwrap();
    +        let seg2 = geometry.segment_start(2).unwrap();
    +        let (pool, wal) = start(&e, 4, unlimited()).await;
    +
    +        // Advance the log to 48 bytes before `seg2`, so a 40-byte `init` record
    +        // leaves 8 unused bytes in segment 1 and normalizes to `seg2`.
    +        let target = seg2.get() - 48;
    +        let pad_hdr = header(9, 3, false);
    +        while wal.insert_position().get() < target {
    +            let rem = usize::try_from(target - wal.insert_position().get()).unwrap();
    +            let rec_len = if rem > 8192 {
    +                4096
    +            } else if rem > 48 && rem - 24 < 24 {
    +                24
    +            } else {
    +                rem
    +            };
    +            let credit = wal.credit(rec_len).await.unwrap();
    +            let mut group = wal.begin(credit).unwrap();
    +            group.append(&pad_hdr, &vec![0; rec_len - 24]).unwrap();
    +            let _ = group.finish();
    +        }
    +        assert_eq!(wal.insert_position().get(), target);
    +
    +        let permit = pool.permit(1).await.unwrap();
    +        let (id, slot) = page(50);
    +        let pin = permit.create(id, slot).await.unwrap();
    +        let credit = pool.credit(change_len(0).unwrap(), 0).await.unwrap();
    +        let (_, end) = pool
    +            .with_write(&[&pin], credit, |w| {
    +                w.init(0, 9, 1, &[]);
    +                Ok::<_, ()>(())
    +            })
    +            .unwrap()
    +            .unwrap();
    +        assert_eq!(end, Some(seg2));
    +        assert_eq!(pin.read(|p| p.page_lsn()).unwrap(), seg2);
    +        drop((pin, permit));
    +        pool.flush_before(pool.begin_checkpoint()).await.unwrap();
    +        close(pool, wal).await;
    +
    +        let log = LogId {
    +            cluster_id: [3; 16],
    +            timeline: 1,
    +            geometry,
    +        };
    +        let anchor = Anchor::new_log(geometry.segment_start(1).unwrap());
    +        let wal_cfg = open::Config {
    +            log,
    +            buffer_limit: 256 << 10,
    +            budget: MemoryBudget::root("log2", Limit::Unlimited),
    +        };
    +        let opening = Opening::start(e.clone(), wal_cfg, anchor, anchor.redo, &mut |_| {})
    +            .await
    +            .unwrap();
    +        let file = e.disk().open(FILE).await.unwrap();
    +        let config = Config {
    +            file,
    +            codec: PageCodec::new([3; 16]),
    +            budget: unlimited(),
    +            max_frames: 4,
    +            grow_by: 4 * PAGE_SIZE as u64,
    +            apply,
    +        };
    +        let recovered = Pool::start(&e, config, anchor.redo, opening.end());
    +        let permit = recovered.permit(1).await.unwrap();
    +        let mut replay = opening.replay().unwrap();
    +        while let Some(groups) = replay.next().await.unwrap() {
    +            for rec in groups.records() {
    +                if rec.header().rm != RM_LOG && rec.header().kind != 3 {
    +                    recovered.redo(&permit, &rec).await.unwrap();
    +                }
    +            }
    +        }
    +        drop(replay);
    +        let pin = permit.try_pin(id).unwrap();
    +        let lsn = pin.read(|p| p.page_lsn()).unwrap();
    +        drop((pin, permit));
    +        let _ = recovered.close().await;
    +        opening.close().await;
    +        e.disk().close(file).await.unwrap();
    +
    +        assert_eq!(geometry.normalize(lsn), lsn, "non-normal page_lsn {lsn:?}");
    +        assert_eq!(lsn, seg2);
    +    });
    +}
    +
    +/// Q12: Passing a `Pin` from one `Pool` to another `Pool::with_write` must
    +/// panic (rule C4) rather than corrupting the second pool's frame at the same
    +/// index.
    +#[test]
    +#[should_panic]
    +fn foreign_pin_in_with_write_panics() {
    +    run(1, |e| async move {
    +        let (pool_a, wal_a) = start(&e, 4, unlimited()).await;
    +        make(&pool_a, 1).await;
    +        let permit_a = pool_a.permit(1).await.unwrap();
    +        let pin_a = permit_a.try_pin(page(1).0).unwrap();
    +
    +        let file_b = e.disk().create("other.db").await.unwrap();
    +        let config_b = Config {
    +            file: file_b,
    +            codec: PageCodec::new([3; 16]),
    +            budget: unlimited(),
    +            max_frames: 4,
    +            grow_by: 4 * PAGE_SIZE as u64,
    +            apply,
    +        };
    +        let pool_b = Pool::start(&e, config_b, Lsn::new(1), wal_a.insert_position());
    +        pool_b.attach(wal_a.clone());
    +        make(&pool_b, 2).await;
    +
    +        let credit = pool_b.credit(1000, 1).await.unwrap();
    +        std::mem::forget((pin_a.share.0.clone(), permit_a, pool_a, wal_a));
    +        let pin_a = std::mem::ManuallyDrop::new(pin_a);
    +        let _ = pool_b.with_write(&[&pin_a], credit, |w| {
    +            w.change(0, 9, 2, &99_u64.to_le_bytes());
    +            Ok::<_, ()>(())
    +        });
    +    });
    +}
    +
    +/// Q2 & Q3: A change between a writer's copy and the end of its write survives
    +/// a crash right after `flush_before` returns, and a change at the exact
    +/// `page_lsn == image_from` boundary logs one full pre-image.
    +#[test]
    +fn change_during_write_and_image_boundary_survive_crash() {
    +    use columnite_wal::scan::LogScanner;
    +    let env = SimEnv::new(7, SimConfig::default());
    +    let e = env.clone();
    +    let r_boundary = env
    +        .block_on(async move {
    +            let (pool, wal) = start(&e, 4, unlimited()).await;
    +            make(&pool, 1).await;
    +            wal.wait_durable(wal.insert_position()).await.unwrap();
    +
    +            e.sim_disk().set_faults(DiskFaults {
    +                short_io_ppm: 1_000_000,
    +                slow_io_ppm: 1_000_000,
    +                ..DiskFaults::default()
    +            });
    +            // Start writing version 1 (value = 1), and mutate to version 2
    +            // (value = 22) while `frame.writing` is true.
    +            let r1 = pool.begin_checkpoint();
    +            let mut first_flush = Box::pin(pool.flush_before(r1));
    +            assert!(poll_fn(|cx| Poll::Ready(first_flush.as_mut().poll(cx).is_pending())).await);
    +            while !pool.with(|s| s.frames.iter().any(|f| f.writing)) {
    +                e.sleep(Duration::from_micros(5)).await;
    +            }
    +            let permit = pool.permit(1).await.unwrap();
    +            let pin = permit.try_pin(page(1).0).unwrap();
    +            let credit = pool.credit(change_len(8).unwrap(), 1).await.unwrap();
    +            pool.with_write(&[&pin], credit, |w| {
    +                w.change(0, 9, 2, &22_u64.to_le_bytes());
    +                Ok::<_, ()>(())
    +            })
    +            .unwrap()
    +            .unwrap();
    +            assert!(pool.with(|s| s.frames[pin.frame].later.is_some()));
    +            first_flush.await.unwrap();
    +
    +            // Flush version 2 of page 1 (`dirty == later < r_v2`); page 1 is
    +            // never touched again before the crash, so losing `later` leaves
    +            // version 1 on disk after `env.crash()`.
    +            let r_v2 = pool.begin_checkpoint();
    +            e.sim_disk().set_faults(DiskFaults::default());
    +            pool.flush_before(r_v2).await.unwrap();
    +            drop((pin, permit));
    +
    +            // On page 2, take `begin_checkpoint` synchronously after a change
    +            // so `r_boundary == v3_end` (`page_lsn == image_from`), then apply
    +            // two changes in one closure.
    +            make(&pool, 2).await;
    +            let permit2 = pool.permit(1).await.unwrap();
    +            let pin2 = permit2.try_pin(page(2).0).unwrap();
    +            let credit = pool.credit(change_len(8).unwrap(), 1).await.unwrap();
    +            let (_, v3_end) = pool
    +                .with_write(&[&pin2], credit, |w| {
    +                    w.change(0, 9, 2, &25_u64.to_le_bytes());
    +                    Ok::<_, ()>(())
    +                })
    +                .unwrap()
    +                .unwrap();
    +            let r_boundary = pool.begin_checkpoint();
    +            assert_eq!(Some(r_boundary), v3_end);
    +            pool.flush_before(r_boundary).await.unwrap();
    +
    +            let credit = pool.credit(2 * change_len(8).unwrap(), 1).await.unwrap();
    +            let (_, v4_end) = pool
    +                .with_write(&[&pin2], credit, |w| {
    +                    w.change(0, 9, 2, &33_u64.to_le_bytes());
    +                    w.change(0, 9, 2, &44_u64.to_le_bytes());
    +                    Ok::<_, ()>(())
    +                })
    +                .unwrap()
    +                .unwrap();
    +            wal.wait_durable(v4_end.unwrap()).await.unwrap();
    +            drop((pin2, permit2));
    +            (r_v2, r_boundary)
    +        })
    +        .unwrap();
    +
    +    // Crash immediately after `flush_before` returns.
    +    env.crash();
    +
    +    let (_r_v2, r_boundary) = r_boundary;
    +    let e = env.clone();
    +    env.block_on(async move {
    +        let codec = PageCodec::new([3; 16]);
    +        let f = e.disk().open(FILE).await.unwrap();
    +        let (res, buf1) = e
    +            .disk()
    +            .read_at(f, PAGE_SIZE as u64, AlignedBuf::zeroed(PAGE_SIZE))
    +            .await;
    +        assert_eq!(res.unwrap(), PAGE_SIZE);
    +        codec
    +            .verify(Slot::new(1).unwrap(), &buf1, PageId::new(1))
    +            .unwrap();
    +        assert_eq!(Page::new(&buf1).u64_at(32), 22);
    +        e.disk().close(f).await.unwrap();
    +
    +        // Check the WAL records at `r_boundary`: first has image of 25, second has none.
    +        let geometry = Geometry::new(128 << 10).unwrap();
    +        let log = LogId {
    +            cluster_id: [3; 16],
    +            timeline: 1,
    +            geometry,
    +        };
    +        let seg = e.disk().open("wal/0000000000000001.wal").await.unwrap();
    +        let mut io = AlignedBuf::zeroed(16 << 10);
    +        let mut raw = Vec::new();
    +        read_all(e.disk(), seg, 0, 128 << 10, &mut io, &mut raw)
    +            .await
    +            .unwrap();
    +        e.disk().close(seg).await.unwrap();
    +        // Read records from `r_boundary`, skipping any batch-padding filler.
    +        let seed = columnite_wal::record::Seed::new(&log);
    +        let (_, mut off) = geometry.locate(r_boundary);
    +        let mut at = r_boundary;
    +        let first = loop {
    +            let rec = Record::decode(seed, &raw[off..], at).unwrap();
    +            if !rec.is_filler() {
    +                break rec;
    +            }
    +            off += rec.bytes().len();
    +            at = rec.end();
    +        };
    +        assert!(first.header().page_images, "missing image at lsn == image_from");
    +        let (_, _, base1, _) = decode(true, first.body()).unwrap();
    +        let Base::Image(img) = base1 else {
    +            panic!("expected Base::Image");
    +        };
    +        assert_eq!(u64::from_le_bytes(img[32..40].try_into().unwrap()), 25);
    +        let second_off = off + first.bytes().len();
    +        let second = Record::decode(seed, &raw[second_off..], first.end()).unwrap();
    +        assert!(!second.header().page_images, "second change in closure had image");
    +        let _ = LogScanner::new(log, Anchor::new_log(geometry.segment_start(1).unwrap())).unwrap();
    +    })
    +    .unwrap();
    +}
    +
    +/// Q1: Across crashes during concurrent writes and evictions, no page slot in
    +/// `main.db` ever has a `page_lsn` above the durable end of the WAL.
    +#[test]
    +fn page_is_never_written_ahead_of_durable_wal() {
    +    use columnite_wal::scan::LogScanner;
    +    let mut checked_pages = 0usize;
    +    for crash_io in (18..=58).step_by(2) {
    +        let env = SimEnv::new(crash_io, SimConfig::default());
    +        let e = env.clone();
    +        let _ = env.block_on(async move {
    +            let (pool, _wal) = start(&e, 2, unlimited()).await;
    +            e.sim_disk().set_faults(DiskFaults {
    +                crash_after_io: Some(e.sim_disk().io_count() + crash_io),
    +                slow_io_ppm: 400_000,
    +                ..DiskFaults::default()
    +            });
    +            let mut tasks = Vec::new();
    +            for t in 1..=4_u64 {
    +                let p = pool.clone();
    +                tasks.push(e.spawn(async move {
    +                    let Ok(permit) = p.permit(1).await else { return };
    +                    let (id, slot) = page(10 + t);
    +                    let Ok(pin) = permit.create(id, slot).await else { return };
    +                    let Ok(credit) = p.credit(2 * change_len(8).unwrap(), 0).await else {
    +                        return;
    +                    };
    +                    let _ = p.with_write(&[&pin], credit, |w| {
    +                        w.init(0, 9, 1, &[]);
    +                        w.change(0, 9, 2, &(t * 100).to_le_bytes());
    +                        Ok::<_, ()>(())
    +                    });
    +                }));
    +            }
    +            for task in tasks {
    +                task.await;
    +            }
    +            let _ = pool.flush_before(pool.begin_checkpoint()).await;
    +        });
    +        env.crash();
    +        env.sim_disk().set_faults(DiskFaults::default());
    +
    +        let e = env.clone();
    +        checked_pages += env
    +            .block_on(async move {
    +                let geometry = Geometry::new(128 << 10).unwrap();
    +                let log = LogId {
    +                    cluster_id: [3; 16],
    +                    timeline: 1,
    +                    geometry,
    +                };
    +                let mut scanner =
    +                    LogScanner::new(log, Anchor::new_log(geometry.segment_start(1).unwrap()))
    +                        .unwrap();
    +                let mut io = AlignedBuf::zeroed(16 << 10);
    +                let mut seg_bytes = Vec::new();
    +                for name in e.disk().list("wal").await.unwrap() {
    +                    if let Some(num) = columnite_wal::segment::parse_file_name(&name) {
    +                        let f = e.disk().open(&format!("wal/{name}")).await.unwrap();
    +                        read_all(e.disk(), f, 0, 128 << 10, &mut io, &mut seg_bytes)
    +                            .await
    +                            .unwrap();
    +                        e.disk().close(f).await.unwrap();
    +                        scanner.segment(num, &seg_bytes, &mut |_| {}).unwrap();
    +                    }
    +                }
    +                let wal_end = scanner.finish().unwrap().end;
    +
    +                let codec = PageCodec::new([3; 16]);
    +                let f = e.disk().open(FILE).await.unwrap();
    +                let len = e.disk().len(f).await.unwrap();
    +                let mut seen = 0usize;
    +                for n in 11..=14_u64 {
    +                    let off = n * PAGE_SIZE as u64;
    +                    if off + PAGE_SIZE as u64 > len {
    +                        continue;
    +                    }
    +                    let (r, buf) = e.disk().read_at(f, off, AlignedBuf::zeroed(PAGE_SIZE)).await;
    +                    assert_eq!(r.unwrap(), PAGE_SIZE);
    +                    if let Ok(hdr) = codec.verify(Slot::new(n).unwrap(), &buf, PageId::new(n)) {
    +                        assert!(
    +                            hdr.page_lsn <= wal_end,
    +                            "page {n} on disk at {:?} ahead of durable WAL {:?}",
    +                            hdr.page_lsn,
    +                            wal_end
    +                        );
    +                        seen += 1;
    +                    }
    +                }
    +                e.disk().close(f).await.unwrap();
    +                seen
    +            })
    +            .unwrap();
    +    }
    +    assert!(checked_pages > 0, "no flushed pages were checked across crashes");
    +}
    +
    +/// Q6, Q7 & Q4: Contention when `max_frames` equals one permit, dropped async
    +/// futures at first `Pending`, failed fsync with concurrent growth + flush, and
    +/// uncached multi-waiter `AheadOfLog` reads under short I/O.
    +#[test]
    +fn tight_pool_dropped_futures_and_uncached_ahead_of_log_reads() {
    +    run(3, |e| async move {
    +        // 1. Pool with `max_frames == 3` == one full permit, 5 tasks pinning and
    +        // dirtying every frame in turn.
    +        let (pool, wal) = start(&e, 3, unlimited()).await;
    +        for n in 10..=15 {
    +            make(&pool, n).await;
    +        }
    +        pool.flush_before(pool.begin_checkpoint()).await.unwrap();
    +
    +        let mut tasks = Vec::new();
    +        for t in 0..5_u64 {
    +            let p = pool.clone();
    +            tasks.push(e.spawn(async move {
    +                let permit = p.permit(3).await.unwrap();
    +                let mut pins = Vec::new();
    +                for k in 0..3 {
    +                    let (id, slot) = page(10 + ((t + k) % 6));
    +                    let pin = match permit.try_pin(id) {
    +                        Some(pin) => pin,
    +                        None => permit.load(id, slot).await.unwrap(),
    +                    };
    +                    pins.push(pin);
    +                }
    +                let credit = p.credit(3 * change_len(8).unwrap(), 3).await.unwrap();
    +                let refs: Vec<&Pin<SimEnv>> = pins.iter().collect();
    +                p.with_write(&refs, credit, |w| {
    +                    for i in 0..3 {
    +                        w.change(i, 9, 2, &(100 + t).to_le_bytes());
    +                    }
    +                    Ok::<_, ()>(())
    +                })
    +                .unwrap()
    +                .unwrap();
    +            }));
    +        }
    +        for task in tasks {
    +            task.await;
    +        }
    +
    +        // 2. Drop `permit`, `load` (waiting for frame AND waiting for disk read),
    +        // and `flush_before` at their first `Pending`.
    +        let held = pool.permit(3).await.unwrap();
    +        let p0 = held.load(page(10).0, page(10).1).await.unwrap();
    +        let p1 = held.load(page(11).0, page(11).1).await.unwrap();
    +        let p2 = held.load(page(12).0, page(12).1).await.unwrap();
    +        let credit = pool.credit(3 * change_len(8).unwrap(), 3).await.unwrap();
    +        pool.with_write(&[&p0, &p1, &p2], credit, |w| {
    +            for i in 0..3 {
    +                w.change(i, 9, 2, &7_u64.to_le_bytes());
    +            }
    +            Ok::<_, ()>(())
    +        })
    +        .unwrap()
    +        .unwrap();
    +        {
    +            let mut drop_permit = Box::pin(pool.permit(1));
    +            assert!(poll_fn(|cx| Poll::Ready(drop_permit.as_mut().poll(cx).is_pending())).await);
    +        }
    +        drop((p0, p1, p2));
    +        {
    +            // All 3 frames are dirty, so `load` of evicted page 15 hits `frames_wanted`.
    +            let mut drop_frame_wait = Box::pin(held.load(page(15).0, page(15).1));
    +            assert!(
    +                poll_fn(|cx| Poll::Ready(drop_frame_wait.as_mut().poll(cx).is_pending())).await
    +            );
    +        }
    +        pool.flush_before(pool.begin_checkpoint()).await.unwrap();
    +        {
    +            // Clean frames exist, so `load` of evicted page 15 reaches `Contents::Loading`.
    +            let mut drop_read_wait = Box::pin(held.load(page(15).0, page(15).1));
    +            assert!(poll_fn(|cx| Poll::Ready(drop_read_wait.as_mut().poll(cx).is_pending())).await);
    +        }
    +        drop(held);
    +        make(&pool, 16).await;
    +        {
    +            let mut drop_flush = Box::pin(pool.flush_before(pool.begin_checkpoint()));
    +            assert!(poll_fn(|cx| Poll::Ready(drop_flush.as_mut().poll(cx).is_pending())).await);
    +        }
    +        e.sleep(Duration::from_millis(5)).await;
    +        pool.with(|s| {
    +            assert_eq!(s.permitted, 0);
    +            assert!(s.permits.waiting.is_empty());
    +            assert!(s.frames_wanted.waiting.is_empty());
    +            assert_eq!(s.reads, 0);
    +            assert!(s.flush.is_none());
    +            assert!(s.frames.iter().all(|f| f.buf.is_some()));
    +        });
    +
    +        // 3. Multi-waiter `AheadOfLog` under short reads is never cached and can retry.
    +        let ahead_lsn = Lsn::new(wal.insert_position().get() + 64);
    +        let (bad_id, bad_slot) = page(20);
    +        let mut raw_page = AlignedBuf::zeroed(PAGE_SIZE);
    +        let mut hdr = crate::page::PageHeader::new(PageType::HotRow, bad_id, Owner::SYSTEM);
    +        hdr.page_lsn = ahead_lsn;
    +        hdr.write_to(&mut raw_page);
    +        PageCodec::new([3; 16]).seal(bad_slot, &mut raw_page);
    +        let f = pool.0.config.file;
    +        write_all(e.disk(), &|| Ok(f), &|e| e, slot_offset(bad_slot), raw_page)
    +            .await
    +            .0
    +            .unwrap();
    +
    +        e.sim_disk().set_faults(DiskFaults {
    +            short_io_ppm: 1_000_000,
    +            ..DiskFaults::default()
    +        });
    +        let waiters: Vec<_> = (0..3)
    +            .map(|_| {
    +                let p = pool.clone();
    +                e.spawn(async move { value(&p, 20).await })
    +            })
    +            .collect();
    +        for w in waiters {
    +            assert_eq!(
    +                w.await,
    +                Err(PoolError::AheadOfLog {
    +                    id: bad_id,
    +                    slot: bad_slot,
    +                    lsn: ahead_lsn,
    +                })
    +            );
    +        }
    +        e.sim_disk().set_faults(DiskFaults::default());
    +        let check_permit = pool.permit(1).await.unwrap();
    +        assert!(check_permit.try_pin(bad_id).is_none());
    +        drop(check_permit);
    +        assert!(pool.with(|s| s.frames.iter().all(|fr| fr.buf.is_some())));
    +
    +        // Fix the page on disk; a later `load` must try again and succeed.
    +        let mut good_page = AlignedBuf::zeroed(PAGE_SIZE);
    +        hdr.page_lsn = wal.insert_position();
    +        hdr.write_to(&mut good_page);
    +        good_page[32..40].copy_from_slice(&2020_u64.to_le_bytes());
    +        PageCodec::new([3; 16]).seal(bad_slot, &mut good_page);
    +        write_all(e.disk(), &|| Ok(f), &|e| e, slot_offset(bad_slot), good_page)
    +            .await
    +            .0
    +            .unwrap();
    +        assert_eq!(value(&pool, 20).await, Ok(2020));
    +        close(pool, wal).await;
    +    });
    +}
    +
    +/// Q3 & Q4: When `fsync` fails while both a file growth (`allocate`) and
    +/// `flush_before` wait for their fsyncs, neither returns success and the log
    +/// stops.
    +#[test]
    +fn failed_fsync_during_concurrent_growth_and_flush() {
    +    run(4, |e| async move {
    +        let (pool, wal) = start(&e, 20, unlimited()).await;
    +        // Let the log finish creating its initial spare segments first.
    +        e.sleep(Duration::from_millis(100)).await;
    +        make(&pool, 50).await;
    +        wal.wait_durable(wal.insert_position()).await.unwrap();
    +        e.sim_disk().set_faults(DiskFaults {
    +            fsync_error_ppm: 1_000_000,
    +            ..DiskFaults::default()
    +        });
    +        let p1 = pool.clone();
    +        let growing = e.spawn(async move { grow(&p1, 9).await });
    +        let flushing = pool.flush_before(pool.begin_checkpoint()).await;
    +        let grown = growing.await;
    +        let expected = PoolError::Io {
    +            operation: "fsync",
    +            cause: SysError::Io,
    +        };
    +        assert_eq!(flushing, Err(expected.clone()));
    +        assert_eq!(grown, Err(expected));
    +        assert!(matches!(wal.check(), Err(WalError::Stopped { .. })));
    +        let _ = pool.close().await;
    +        let _ = wal.close().await;
    +    });
    +}
  ──────
  5. Limits

  • Real kernel io_uring fault injection for Pool: All Pool tests run against SimEnv/SimDisk (both natively on macOS and inside the Linux Docker container via cargo nextest), rather than injecting block-layer errors into UringRuntime directly, because Pool tests use
  SimDisk's deterministic fault and crash model.
  • Out-of-scope steps: I did not audit step 7's radix-tree mapping invariants (crates/buffer/src/mapping.rs), step 8's B+tree, or the pages simulator scenario (docs/review/phase-1/step-05-buffer-manager.md:28-32), and multi-thread/shuttle/loom/Miri checks remain
  deferred to Phase 3 per P1-A19.
  • Rule 1 confirmation: I strictly followed Rule 1. Before and while writing these findings, I read only the codebase, the brief (docs/review/phase-1/step-05-buffer-manager.md), and the documents named by the brief (docs/review/s4-review-prompt.md,
  docs/review/wal-buffer-s4.md, docs/design/05-phase-1-decisions.md, docs/format/wal.md, docs/format/page.md). I did not read docs/review/reports/, docs/review/audits/, commit messages, or historical diffs (git log, git show). All mutations to
  crates/buffer/src/pool.rs were reverted, and nothing was committed.
````

## Disposition

On `1641e35`, the latest code, the reviewer's six tests that failed still failed. The fixes are on
`phase1-close`; P1-A19 states the rules.

| Finding | Outcome | Commit |
| --- | --- | --- |
| F1 a failed write before `attach` | Fixed as suggested: `attach` stops the log if a write of the file failed during recovery. | `e5a5bef` |
| F2 the log stops during `flush_before` | Fixed. The pool takes the log's failure as its own the first time it looks (`State::failed`), so writers start no I/O and every waiter is woken; `flush_before` looks at failures before completion. | `e5a5bef` |
| F3 `close` after a dropped `close`, two closers | Fixed as suggested: the state counts the writer tasks, `close` waits until none is left and no read runs, and all tasks waiting in `close` are woken. | `e5a5bef` |
| F4 redo leaves `page_lsn` not normal | Fixed: redo normalizes the record's end. `Pool::start` takes the log's geometry for that. | `e5a5bef` |
| F5 a pin of another pool | Fixed: `with_write` and `redo` panic on a pin or permit of another pool. | `e5a5bef` |

The reviewer's ten tests are kept (`3d55670`); one needed the panic message it expects, and the long
ones are marked as such for clippy.
