# Phase 1 review, step 5 (buffer manager), lens B, commit 192deb5

- **Reviewer:** Gemini 4 Carbon, high effort, run by the maintainer (`agy`)
- **Author model:** Claude Opus 5.5
- **Brief:** [step-05-buffer-manager.md](../phase-1/step-05-buffer-manager.md), lens B
- **Verdict:** reject. All findings were checked; what was done with each is under
  [Disposition](#disposition).

The report follows as pasted from the terminal, which wrapped its lines, with the `git diff` of the
reviewer's tests that it printed. Spaces at line ends were removed.

````text
  1. Verdict

    reject — Two defects fall in the brief's blocking class: Pool::close violates Question 8 and deadlocks in Question 6 when called concurrently or retried on cloned Pool handles, and Pool::redo violates Question 7 by accepting and caching corrupt page-image headers
    (and leaving half-mutated Ready frames cached after a failed redo). In addition, there are non-blocking defects in interface misuse checks (Question 12), an error SQLSTATE mismatch against the specification (Question 10), test-coverage gaps in
    crates/buffer/src/pool/tests.rs for Questions 1–5, and writer-wakeup / dirty-scan performance traps (Question 11).
    ──────
    2. Findings
    F1. Pool::close returns while writer I/O is still in flight and deadlocks concurrent closers waiting on reads

    • Location: crates/buffer/src/pool.rs:217, crates/buffer/src/pool.rs:744-764, crates/buffer/src/pool.rs:952-953
    • Severity: Blocking (Questions 6 and 8)
    • Scenario: Pool<E> is a cloneable Rc handle ("Clones are handles of the same one", crates/buffer/src/pool.rs:455-464) and Pool::close(&self) takes &self:
        1. Premature return during writer I/O (Q8 / dropped close in Q6): Line 749 executes let writers = std::mem::take(&mut *self.0.writers.borrow_mut());. While Caller 1 is suspended at writer.await (or if Caller 1's close() future was dropped at its first Pending),
        Caller 2 calls pool.close().await, takes an empty Vec, sees state.reads == 0, and returns Ok(()) immediately while writer tasks are still executing write_at, fsync, or allocate on pages/main.db. Closing the file or reopening the database then races with in-
        flight writes.
        2. Deadlock of an awaited close() during an in-flight read (Q6): state.closer is a single Option<Waker> (crates/buffer/src/pool.rs:217). When state.reads > 0 and two tasks both call pool.close().await (neither dropped), the second overwrites state.closer =
        Some(cx.waker().clone()) (crates/buffer/src/pool.rs:758). When Pool::read finishes (crates/buffer/src/pool.rs:953), it wakes only state.closer.take(); the first closer is never woken and deadlocks forever. (Compare Wal::close in
        crates/wal/src/writer.rs:434-463, which handles this via Phase::Closed and closers: Vec<Waker>.)
    • Evidence: Both adversarial tests second_close_does_not_return_while_writes_are_in_flight and concurrent_close_during_read_wakes_every_closer in crates/buffer/src/pool/tests.rs fail on the unchanged code (the latter with Err(SysError::Deadlock)).
    • Suggested fix: Track closed: bool (set only after all writer JoinHandles have resolved and state.reads == 0) and replace closer: Option<Waker> with closers: Vec<Waker>. If writers was already taken (or if a spawned close-driver task owns the JoinHandles once
    closing becomes true, so even a dropped close() future cannot orphan the JoinHandles), make every close().await wait on closers until state.closed && state.reads == 0.

    F2. Pool::redo caches damaged page images without verifying PageHeader and leaves mutated Ready frames cached on redo failure

    • Location: crates/buffer/src/pool.rs:1040-1068
    • Severity: Blocking (Question 7: cached damaged page)
    • Scenario:
        1. Unverified Base::Image / Base::Empty headers: When Pool::redo restores Base::Image(image) via page.restore(image) (crates/buffer/src/pool.rs:1048), it checks only found.page_id() != id || found.page_lsn() > record.start() || stale
        (crates/buffer/src/pool.rs:1055). It never calls PageHeader::read_from(buf) (nor checks page_type().is_some() after Base::Empty + apply, unlike Writer::init at crates/buffer/src/pool.rs:1366-1367). A corrupt WAL image with format == 0, format > 1, owner ==
        0x8000_0000 (BadOwner), or an invalid page_type (when apply does not check page_type) is accepted with Ok(()), cached in state.table as Contents::Ready, and marked dirty; PageCodec::seal (crates/buffer/src/page.rs:387-398) only checks check_reserved, so
        writers then seal the damaged page with a valid CRC32C and write it to pages/main.db.
        2. In-place mutation on failed redo: If permit.try_pin(id) hits an already-cached Contents::Ready (and dirty) frame from an earlier redo record, page.clear(id), page.restore(image), or a partial apply (such as crates/buffer/src/mapping.rs:171-173 or
        crates/buffer/src/mapping.rs:186-192) mutates frame.buf in place before returning Err(PoolError::Redo(...)), leaving the corrupted buffer cached in state.table as Contents::Ready and still queued in state.dirty for write-back.
    • Evidence: Adversarial test redo_rejects_corrupt_image_header_and_uncaches_failed_page in crates/buffer/src/pool/tests.rs fails on the unchanged code (Pool::redo returns Ok(()) and caches the invalid-owner/format-0 page).
    • Suggested fix: In Pool::redo, verify PageHeader::read_from before and after apply (rejecting any non-PAGE_FORMAT or invalid type/owner as PoolError::Redo), apply redo changes on a scratch copy or call self.stop(err) + evict/fail the frame whenever Pool::redo
    returns Err(PoolError::Redo(..)) so a half-applied page is never left cached or written to pages/main.db.
    F3. Interface misuse checks miss foreign Pin/Permit/WalCredit, redo after attach, and duplicate attach
    • Location: crates/buffer/src/pool.rs:608-677, crates/buffer/src/pool.rs:1010-1043, crates/wal/src/writer.rs:237-243
    • Severity: Major (Question 12, rule C4)
    • Scenario:
        1. Foreign Pin, Permit, or WalCredit: Pool::write_group never checks Rc::ptr_eq(&pin.share.0.pool.0, &self.0) (nor new in with_new), indexing self's state.frames[pin.frame] and silently corrupting whichever frame happens to sit at that index in self. Similarly,
        Pool::redo does not check Rc::ptr_eq(&permit.0.pool.0, &self.0), and Wal::begin does not check Rc::ptr_eq(&self.0, &credit.wal.0) (so foreign credit places records into credit.wal while stamping self's pages with credit.wal's LSNs and self.wal().
        insert_position()).
        2. Pool::redo after Pool::attach: Pool::redo asserts matches!(state.log, Log::Recovering(_)) at line 1035 — after running decode(...) (line 1025) and permit.try_pin / permit.create / permit.load (lines 1028–1033). Calling redo after attach therefore
        allocates/evicts frames and performs disk reads on the live attached pool, and returns Err(...) without panicking whenever decode, create, or load fails.
        3. Duplicate Pool::attach: Pool::attach (crates/buffer/src/pool.rs:1010-1012) overwrites state.log without asserting matches!(state.log, Log::Recovering(_)).
    • Evidence: Both pin_from_another_pool_panics and redo_after_attach_always_panics in crates/buffer/src/pool/tests.rs fail on the unchanged code (test did not panic as expected).
    • Suggested fix: Assert Rc::ptr_eq on every Pin (and Allocation) in write_group and on Permit in Pool::redo; assert Rc::ptr_eq(&self.0, &credit.wal.0) in Wal::begin; move assert!(matches!(state.log, Log::Recovering(_)), "redo after recovery") to the start of
    Pool::redo (before decode and pinning); and assert matches!(state.log, Log::Recovering(_)) in Pool::attach.
    F4. PoolError::NoMorePages returns SQLSTATE 54000 instead of 53100
    • Location: crates/buffer/src/pool/error.rs:129
    • Severity: Minor (Question 10)
    • Scenario: When the 32-bit slot space or 3-level mapping page-ID space is exhausted, PoolError::NoMorePages.sqlstate() returns SqlState::PROGRAM_LIMIT_EXCEEDED (54000). However, docs/format/page.md:14-15 ("Running out of slots is not: it is handled like a full
    disk (SQLSTATE 53100, writes refused, reads continue)"), P1-A14 (docs/design/05-phase-1-decisions.md:439), and P1-A16 (docs/design/05-phase-1-decisions.md:538) all specify SQLSTATE 53100 (SqlState::DISK_FULL).
    • Evidence: Direct code trace of crates/buffer/src/pool/error.rs:128-130 and crates/buffer/src/pool/tests.rs:656-660 against docs/format/page.md:14-15.
    • Suggested fix: Map Self::NoMorePages => SqlState::DISK_FULL (53100) in PoolError::sqlstate (keeping its distinct Display text and "move tables to another database" hint), or amend page.md, P1-A14, and P1-A16 if 54000 is intentionally preferred.
    F5. Unit tests in pool/tests.rs miss violations of Questions 2–5, and pages misses two Q4/Q5 mutations
    • Location: crates/buffer/src/pool/tests.rs:120-353, testing/sim/src/pages.rs:190-343
    • Severity: Minor (Lens B test adequacy for Questions 1–5; defense-in-depth in crates/buffer/src/access.rs:150-153)
    • Scenario & Empirical Mutation Evidence:
        • Q1 (skip wal.wait_durable(lsn) at crates/buffer/src/pool.rs:788-789): pages caught 63/1,000 seeds (AheadOfLog / Checksum); pool/tests.rs had no durability test and failed only a_page_is_read_once by coincidence (extra background WAL I/Os shifted io_count()).
        • Q2 (< for <= in lsn <= state.image_from at crates/buffer/src/pool.rs:637): pool/tests.rs passed 22/22 (0 failed); pages caught 230/1,000 seeds.
        • Q3 (frame.dirty = None instead of later at crates/buffer/src/pool.rs:845): pool/tests.rs passed 22/22 (0 failed); pages caught 3,567/5,000 seeds.
        • Q4 (retrying fsync once on error at crates/buffer/src/pool.rs:806): pool/tests.rs passed 22/22 (because an_error_stops_everything sets fsync_error_ppm: 1_000_000 permanently); pages caught 67/5,000 seeds via SimDisk's Linux errseq model.
        • Q4 (disabling if let Some(error) = &state.error in Pool::read at crates/buffer/src/pool.rs:923): Both pool/tests.rs (22/22) and pages (1,000/1,000) missed that an in-flight Permit::load returned Ok(Pin) and cached the page after stop().
        • Q5 (set_lsn(ends.of(0)) instead of ends.of(last) at crates/buffer/src/pool.rs:668): Both pool/tests.rs (22/22) and pages (1,000/1,000) missed that pages in multi-record groups were stamped with the first record's end LSN rather than their own last record's
        end LSN.
        • Also, PageMut::restore (crates/buffer/src/access.rs:150-153) relies on its caller passing IMAGE (BODY.end) bytes without asserting assert_eq!(image.len(), BODY.end).
    • Suggested fix: Add the directed regression tests from Section 4 (checkpoint_flushes_concurrent_change_and_logs_boundary_image and tight_pool_dropped_futures_ahead_of_log_and_inflight_read_on_error) to crates/buffer/src/pool/tests.rs, check page_lsn invariants in
    pages/checkers, and add assert_eq!(image.len(), BODY.end) in PageMut::restore.

    F6. Performance traps in writer wakeups, State::dirty scans, and Queue::leave, plus unbudgeted writer buffers

    • Location: crates/buffer/src/pool.rs:117-132, crates/buffer/src/pool.rs:278, crates/buffer/src/pool.rs:418-435, crates/buffer/src/pool.rs:820, crates/buffer/src/pool.rs:848, crates/buffer/src/pool.rs:899, crates/buffer/src/pool.rs:1128,
    crates/buffer/src/pool.rs:1289
    • Severity: Minor (Question 11)
    • Scenario:
        1. State::work (crates/buffer/src/pool.rs:418-433) skips frame.writing and start >= below && frame.pins > 0 without advancing looked; when many older dirty frames are pinned in a large pool (up to 65,536 frames for 1 GiB), every writer wakeup scans O(pinned
        dirty) BTreeSet entries on the single worker thread.
        2. Thundering-herd writer wakeups (state.wake.append(&mut state.writers)): State::unpin (crates/buffer/src/pool.rs:278) wakes all 8 writers whenever !frames_wanted.waiting.is_empty() even when unpinning a clean frame (frame.dirty.is_none(), where edit already
        woke frames_wanted.first()) or a Loading frame, and wakes 8 writers for 1 frame; Waiter::poll (crates/buffer/src/pool.rs:1128) wakes all 8 writers even when waiting in state.permits or state.turns; run_writer (crates/buffer/src/pool.rs:848) wakes all sleeping
        writers after every single write completion even though the finishing writer immediately loops to state.work().
        3. Queue::leave (crates/buffer/src/pool.rs:129-131) uses VecDeque::retain (O(Q) even for front pop, causing O(Q^2) work when wake_all aborts Q queued waiters), and Permit::load (crates/buffer/src/pool.rs:1289) pushes duplicate wakers without Waker::will_wake.
        4. Pool::start allocates 8 * 16 KiB = 128 KiB of writer buffers (crates/buffer/src/pool.rs:820) outside config.budget (and Pool::read allocates 32 KiB temporarily on short reads at crates/buffer/src/pool.rs:899).
    • Evidence: Direct code trace of the cited lines.
    • Suggested fix: Track unpinned non-writing dirty frames in a dedicated index (or separate pinned/writing entries), wake state.writers.pop() in unpin only when frame.dirty.is_some() && !frame.writing, wake writers in Waiter::poll only for frames_wanted, fast-path
    pop_front in Queue::leave, deduplicate frame.waiting with will_wake, and include the 128 KiB writer buffers in config.budget (or document their fixed overhead).
    ──────
    3. Answers
    • Q1: yes — Pool::write copies frame.buf into its private AlignedBuf inside self.with, reads page_lsn from that exact copy, seals it, awaits wal.wait_durable(lsn) when Log::Open (while Log::Recovering runs only after WAL opening has made up to log_end durable),
    and only then calls write_all (crates/buffer/src/pool.rs:774-799).
    • Q2: yes — Pool::start sets image_from = redo, begin_checkpoint updates image_from to wal.insert_position(), write_group sets image = !fresh && lsn <= state.image_from, and Writer::record logs Base::Image(&page.buf[..IMAGE]) before calling apply and then sets
    page.image = false, covering repeated changes in one closure, fresh pages (Base::Empty), and evicted/reloaded pages (crates/buffer/src/pool.rs:628-639, 688-692, 985, 1402-1425).
    • Q3: yes — State::changed sets dirty.get_or_insert(start) and (while frame.writing) later.get_or_insert(start), run_writer assigns frame.dirty = later only on Ok, and State::work dispatches Work::Fsync(id) only when !self.syncing (never reusing an in-flight
    growth fsync) and self.dirty has no entry < below (crates/buffer/src/pool.rs:353-360, 392-409, 838-865).
    • Q4: no (reads/writes/durability after failure), yes (log stopped), no (fsync retried/later fsync trusted) — on any write or fsync error Pool::stop latches state.error and calls wal.stop(operation, "pages/main.db", cause), state.check(), Pool::file() and
    Pool::read reject all subsequent and in-flight reads, writes and flushes, and Pool::fsync stops immediately without clearing state.syncing or retrying (crates/buffer/src/pool.rs:223-234, 481-493, 767-772, 805-817, 850-852, 923-925).
    • Q5: yes — write_group uses an off-log WalGroup and calls group.finish() only if changed (panicking on Err after a change and leaving frame.buf and the WAL untouched on Err or no-op Ok), sets page_lsn to ends.of(last), and records start = wal.insert_position()
    before finish(), which is the filler start < first_record.start when a segment-end filler precedes the group (crates/buffer/src/pool.rs:626-676, crates/wal/src/buffer.rs:244-260).
    • Q6: no (permits/pins/frame waits cannot deadlock; dropped permit/load/flush_before are clean), yes for close — state.permitted <= frames.len() and Permit::create/load acquire a Share before occupy, guaranteeing at least one pins == 0 frame whenever frames_wanted
    is non-empty while writers skip pins > 0 frames without advancing LOOK_AHEAD, and Waiter::drop/Pin::drop/Pool::read/Flushing::drop clean up dropped permit/load/flush_before futures, but state.closer is a single Option<Waker> that deadlocks the first of two
    concurrent Pool::close calls during a read, and dropping close at Pending leaves closing = true with writers emptied (crates/buffer/src/pool.rs:217, 418-435, 504-529, 744-764, 1084-1179).
    • Q7: no — Pool::read properly restores frame.buf, removes failed and AheadOfLog pages from state.table, wakes all frame.waiting tasks with the error and lets later loads retry (crates/buffer/src/pool.rs:890-954, 1284-1298), but Pool::redo fails to verify
    PageHeader::read_from on Base::Image (caching and writing corrupt-header images as Contents::Ready) and mutates already-cached Ready frames in place before returning Err(PoolError::Redo) without uncaching them (crates/buffer/src/pool.rs:1040-1068).
    • Q8: no — once state.closing = true no new tasks are spawned and a single Pool::close awaits all 8 writers and state.reads == 0, but std::mem::take(&mut *self.0.writers.borrow_mut()) empties the handles on the first close() call so a concurrent or retried
    Pool::close returns Ok(()) while writer I/O (write, fsync, allocate) is still in flight (crates/buffer/src/pool.rs:744-764, 1221, 1280-1283).
    • Q9: yes — PageMut::body enforces BODY bounds on put, fill and both source and destination of copy_within (and header setters accept only valid PageType and Owner), clear, restore (for IMAGE-byte decoded slices) and PageCodec::seal never leave a set byte in
    16320..16384, and change::decode rejects every body encode cannot produce (crates/buffer/src/access.rs:143-225, crates/buffer/src/change.rs:81-119, crates/buffer/src/page.rs:387-398).
    • Q10: no — TooManyPins and OutOfMemory (53200), Closed (57P01), InUse (XX000), Page (naming page ID, slot and pages/main.db with XX001/0A000) and all hints (none advising deletion of WAL or manifest files) are right, except PoolError::NoMorePages uses 54000
    (PROGRAM_LIMIT_EXCEEDED) instead of 53100 (DISK_FULL) specified in docs/format/page.md:14-15, P1-A14 and P1-A16 (crates/buffer/src/pool/error.rs:68-153).
    • Q11: yes — State::work scans arbitrarily many pinned/writing frames in State::dirty without counting toward LOOK_AHEAD, State::unpin (even on clean/loading frames), Waiter::poll (even on permits/turns) and run_writer wake all 8 writers at once, Queue::leave is
    O(n) (O(n^2) under wake_all), Permit::load pushes duplicate wakers, and while frames obey max_frames and config.budget, 8 writer buffers (128 KiB) and short-read buffers (32 KiB) are outside config.budget (crates/buffer/src/pool.rs:117-132, 278, 284-305, 370-382,
    418-435, 820, 848, 899, 1128, 1289).
    • Q12: yes — duplicate pins, re-entering the pool from with_write, undersized credit, and with_write before attach all panic, but passing a foreign Pin or WalCredit to with_write or a foreign Permit to redo silently corrupts the wrong pool/WAL without panicking,
    redo after attach runs decode and permit.create/load before asserting Log::Recovering (returning Err and doing I/O without panicking), and attach can be called twice (crates/buffer/src/pool.rs:550-555, 608-677, 1010-1043, crates/wal/src/writer.rs:237-243).
    ──────
    4. Tests
    Baseline runs on unchanged code before adding tests:
    • cargo test -p columnite-buffer → test result: ok. 75 passed; 0 failed (exit code 0).
    • cargo run -q -p columnite-sim --profile sim -- pages --from 0 --seeds 100000 → pages: 100000 seeds from 0, 0 failed (exit code 0).
    Adversarial tests added in crates/buffer/src/pool/tests.rs (verified both on macOS cargo test -p columnite-buffer pool:: and Linux COLUMNITE_TARGET_VOLUME=columnite-target-review-05 sh docker/test.sh cargo nextest run -p columnite-buffer --no-fail-fast):
    1. second_close_does_not_return_while_writes_are_in_flight (F1 / Q8)
        • What it tries: Starts a slow page write via flush_before, starts one pool.close() that suspends on writer.await, and awaits a second pool.close().await, asserting the writer task finished before the second close() returned.
        • Mutation: None — fails on unchanged code.
        • Output (macOS cargo test, exit code 101; Linux nextest, exit code 100):
          thread 'pool::tests::second_close_does_not_return_while_writes_are_in_flight' panicked at crates/buffer/src/pool/tests.rs:790:9:
          second Pool::close() returned while writer I/O was still in flight
          test result: FAILED. 0 passed; 1 failed

    2. concurrent_close_during_read_wakes_every_closer (F1 / Q6)
        • What it tries: Starts a slow disk Permit::load (state.reads == 1) and spawns two tasks both awaiting pool.close().await.
        • Mutation: None — fails on unchanged code.
        • Output (macOS cargo test, exit code 101; Linux nextest, exit code 100):
          thread 'pool::tests::concurrent_close_during_read_wakes_every_closer' panicked at crates/buffer/src/pool/tests.rs:36:34:
          called `Result::unwrap()` on an `Err` value: Deadlock
          test result: FAILED. 0 passed; 1 failed
    3. redo_rejects_corrupt_image_header_and_uncaches_failed_page (F2 / Q7)
        • What it tries: Passes Pool::redo a validly stamped page record carrying a Base::Image with format = 0 and invalid owner = 0x8000_0000, asserting redo rejects it and does not cache it.
        • Mutation: None — fails on unchanged code.
        • Output (macOS cargo test, exit code 101; Linux nextest, exit code 100):
          thread 'pool::tests::redo_rejects_corrupt_image_header_and_uncaches_failed_page' panicked at crates/buffer/src/pool/tests.rs:878:9:
          Pool::redo accepted and cached a corrupt page image header: Ok(())
          test result: FAILED. 0 passed; 1 failed
    4. pin_from_another_pool_panics (F3 / Q12)
        • What it tries: Passes a Pin created by pool_a into pool_b.with_write(&[&pin_a], credit_b, ...), expecting a rule-C4 panic.
        • Mutation: None — fails on unchanged code.
        • Output (macOS cargo test, exit code 101; Linux nextest, exit code 100):
          ---- pool::tests::pin_from_another_pool_panics stdout ----
          note: test did not panic as expected at crates/buffer/src/pool/tests.rs:895:4
          test result: FAILED. 0 passed; 1 failed

    5. redo_after_attach_always_panics (F3 / Q12)
        • What it tries: Calls pool.redo(&permit, &rec).await on an already-attached pool for an unloaded page, expecting "redo after recovery" panic.
        • Mutation: None — fails on unchanged code.
        • Output (macOS cargo test, exit code 101; Linux nextest, exit code 100):
          ---- pool::tests::redo_after_attach_always_panics stdout ----
          note: test did not panic as expected at crates/buffer/src/pool/tests.rs:928:4
          test result: FAILED. 0 passed; 1 failed

    6. checkpoint_flushes_concurrent_change_and_logs_boundary_image (F5 / Q2, Q3, Q5)
        • What it tries: Modifies a page while its prior version is mid-write (frame.writing == true), runs begin_checkpoint + flush_before and verifies the newer bytes on disk; then modifies a page whose page_lsn == image_from in a multi-page group and verifies per-
        page GroupEnds LSNs and WAL page_images flags.
        • Unchanged code: test pool::tests::checkpoint_flushes_concurrent_change_and_logs_boundary_image ... ok (exit code 0).
        • Mutations (each applied to crates/buffer/src/pool.rs, tested, and reverted):
            • frame.dirty = None; for frame.dirty = later; (crates/buffer/src/pool.rs:845), exit code 101:
              panicked at crates/buffer/src/pool/tests.rs:1002:9:
              assertion `left == right` failed
                left: 6
               right: 20
              test result: FAILED. 0 passed; 1 failed
          • lsn < state.image_from for lsn <= state.image_from (crates/buffer/src/pool.rs:637), exit code 101:
          panicked at crates/buffer/src/pool/tests.rs:1066:13:
          assertion `left == right` failed: page at page_lsn == image_from lacked image
            test result: FAILED. 0 passed; 1 failed
          • set_lsn(ends.of(0)) for set_lsn(ends.of(last)) (crates/buffer/src/pool.rs:668), exit code 101:
          panicked at crates/buffer/src/pool/tests.rs:1033:13:
          assertion failed: lsn5 > boundary_redo && lsn5 < lsn6
          test result: FAILED. 0 passed; 1 failed
    7. tight_pool_dropped_futures_ahead_of_log_and_inflight_read_on_error (F5 / Q4, Q6, Q7)
        • What it tries: Exercises a non-growing 3-frame pool under 4 tasks and short I/O; drops permit, load, and flush_before at their first Pending and verifies all counters/queues/buffers recover; checks concurrent AheadOfLog waiters and uncached retry; and
        verifies an in-flight load completing after an fsync error fails without caching.
        • Unchanged code: test pool::tests::tight_pool_dropped_futures_ahead_of_log_and_inflight_read_on_error ... ok (exit code 0).
        • Mutations (each applied to crates/buffer/src/pool.rs, tested, and reverted):
            • Disable if let Some(error) = &state.error in Pool::read (crates/buffer/src/pool.rs:923), exit code 101:
              panicked at crates/buffer/src/pool/tests.rs:1248:9:
              assertion `left == right` failed
                left: Ok(())
               right: Err(Io { operation: "fsync", cause: Io })
          test result: FAILED. 0 passed; 1 failed
          • Comment out state.table.remove(&id); in Pool::read (crates/buffer/src/pool.rs:945), exit code 101:
          panicked at crates/buffer/src/pool/tests.rs:1205:9:
          assertion failed: pool.with(|s| !s.table.contains_key(&ahead_id))
          test result: FAILED. 0 passed; 1 failed



    Full test diff (git diff):
      diff --git a/crates/buffer/src/pool/tests.rs b/crates/buffer/src/pool/tests.rs
      index 4cdfa16..74b0448 100644
      --- a/crates/buffer/src/pool/tests.rs
      +++ b/crates/buffer/src/pool/tests.rs
      @@ -755,3 +755,510 @@ fn redo_refuses_a_page_without_an_image() {
               }
           });
       }
      +
      +#[test]
      +fn second_close_does_not_return_while_writes_are_in_flight() {
      +    run(1, |e| async move {
      +        let (pool, wal) = start(&e, 4, unlimited()).await;
      +        make(&pool, 5).await;
      +        wal.wait_durable(wal.insert_position()).await.unwrap();
      +        e.sim_disk().set_faults(DiskFaults {
      +            slow_io_ppm: 1_000_000,
      +            ..DiskFaults::default()
      +        });
      +        let flushing = {
      +            let p = pool.clone();
      +            e.spawn(async move { p.flush_before(Lsn::new(u64::MAX)).await })
      +        };
      +        e.sleep(Duration::from_micros(1)).await;
      +        assert!(pool.with(|s| s.frames.iter().any(|f| f.id == page(5).0 && f.writing)));
      +
      +        let first_done = Rc::new(Cell::new(false));
      +        let first_close = {
      +            let (p, done) = (pool.clone(), Rc::clone(&first_done));
      +            e.spawn(async move {
      +                let r = p.close().await;
      +                done.set(true);
      +                r
      +            })
      +        };
      +        e.sleep(Duration::from_micros(1)).await;
      +
      +        // A second caller awaits `close()` to completion: all pool I/O must be
      +        // over before `close()` returns.
      +        pool.close().await.unwrap();
      +        assert!(
      +            first_done.get(),
      +            "second Pool::close() returned while writer I/O was still in flight"
      +        );
      +        let _ = (first_close.await, flushing.await);
      +        wal.close().await.unwrap();
      +    });
      +}
      +
      +#[test]
      +fn concurrent_close_during_read_wakes_every_closer() {
      +    run(1, |e| async move {
      +        let (pool, wal) = start(&e, 2, unlimited()).await;
      +        make(&pool, 5).await;
      +        make(&pool, 6).await;
      +        make(&pool, 7).await;
      +        pool.flush_before(pool.begin_checkpoint()).await.unwrap();
      +        let evicted = (5..=7)
      +            .find(|&n| !pool.with(|s| s.table.contains_key(&page(n).0)))
      +            .unwrap();
      +        e.sim_disk().set_faults(DiskFaults {
      +            slow_io_ppm: 1_000_000,
      +            ..DiskFaults::default()
      +        });
      +        let permit = pool.permit(1).await.unwrap();
      +        let mut load = Box::pin(permit.load(page(evicted).0, page(evicted).1));
      +        assert!(poll_fn(|cx| Poll::Ready(load.as_mut().poll(cx).is_pending())).await);
      +        assert_eq!(pool.with(|s| s.reads), 1);
      +
      +        let c1 = {
      +            let p = pool.clone();
      +            e.spawn(async move { p.close().await })
      +        };
      +        e.sleep(Duration::from_micros(1)).await;
      +        let c2 = {
      +            let p = pool.clone();
      +            e.spawn(async move { p.close().await })
      +        };
      +        assert_eq!(c2.await, Ok(()));
      +        assert_eq!(c1.await, Ok(()));
      +        drop(load);
      +        drop(permit);
      +        wal.close().await.unwrap();
      +    });
      +}
      +
      +#[test]
      +fn redo_rejects_corrupt_image_header_and_uncaches_failed_page() {
      +    use crate::page::{PAGE_FORMAT, PageHeader};
      +    use columnite_wal::record::{Record, Seed, stamp};
      +    run(1, |e| async move {
      +        let (pool, wal) = start(&e, 4, unlimited()).await;
      +        let redo = pool.begin_checkpoint();
      +        close(pool, wal).await;
      +
      +        let log = LogId {
      +            cluster_id: [3; 16],
      +            timeline: 1,
      +            geometry: Geometry::new(128 << 10).unwrap(),
      +        };
      +        let seed = Seed::new(&log);
      +        let (id, slot) = page(5);
      +        let mut raw_img = vec![0u8; IMAGE];
      +        PageHeader::new(PageType::HotRow, id, Owner::SYSTEM).write_to(&mut raw_img);
      +        // Corrupt the header in the image: invalid owner 0x8000_0000 (index 0)
      +        // and invalid format 0.
      +        raw_img[6..8].copy_from_slice(&0u16.to_le_bytes());
      +        raw_img[24..28].copy_from_slice(&0x8000_0000_u32.to_le_bytes());
      +        assert_ne!(PAGE_FORMAT, 0);
      +
      +        let body = encode(id, slot, Base::Image(&raw_img), &42_u64.to_le_bytes());
      +        let mut bytes = Vec::new();
      +        header(9, 2, true).append_to(&body, &mut bytes).unwrap();
      +        stamp(seed, &mut bytes, redo, 0, redo);
      +        let rec = Record::decode(seed, &bytes, redo).unwrap();
      +
      +        let file = e.disk().open(FILE).await.unwrap();
      +        let config = Config {
      +            file,
      +            codec: PageCodec::new([3; 16]),
      +            budget: unlimited(),
      +            max_frames: 4,
      +            grow_by: 4 * PAGE_SIZE as u64,
      +            apply,
      +        };
      +        let pool = Pool::start(&e, config, redo, Lsn::new(redo.get() + (1 << 20)));
      +        let permit = pool.permit(1).await.unwrap();
      +        let res = pool.redo(&permit, &rec).await;
      +        assert!(
      +            res.is_err(),
      +            "Pool::redo accepted and cached a corrupt page image header: {res:?}"
      +        );
      +        assert!(permit.try_pin(id).is_none());
      +        drop(permit);
      +        let _ = pool.close().await;
      +        e.disk().close(file).await.unwrap();
      +    });
      +}
      +
      +#[test]
      +#[expect(
      +    clippy::should_panic_without_expect,
      +    reason = "any panic rejecting a foreign pin satisfies the contract"
      +)]
      +#[should_panic]
      +fn pin_from_another_pool_panics() {
      +    let e_a = SimEnv::new(1, SimConfig::default());
      +    let (_pool_a, _wal_a, _permit_a, pin_a) = e_a
      +        .block_on({
      +            let e = e_a.clone();
      +            async move {
      +                let (pool, wal) = start(&e, 4, unlimited()).await;
      +                make(&pool, 1).await;
      +                let permit = pool.permit(1).await.unwrap();
      +                let pin = permit.try_pin(page(1).0).unwrap();
      +                (pool, wal, permit, pin)
      +            }
      +        })
      +        .unwrap();
      +
      +    let e_b = SimEnv::new(2, SimConfig::default());
      +    e_b.block_on({
      +        let e = e_b.clone();
      +        async move {
      +            let (pool_b, _wal_b) = start(&e, 4, unlimited()).await;
      +            make(&pool_b, 1).await;
      +            let credit_b = pool_b.credit(change_len(8).unwrap(), 1).await.unwrap();
      +            let _ = pool_b.with_write(&[&pin_a], credit_b, |w| {
      +                w.change(0, 9, 2, &999_u64.to_le_bytes());
      +                Ok::<_, ()>(())
      +            });
      +        }
      +    })
      +    .unwrap();
      +}
      +
      +#[test]
      +#[should_panic(expected = "redo after recovery")]
      +fn redo_after_attach_always_panics() {
      +    use columnite_wal::record::{Record, Seed, stamp};
      +    run(1, |e| async move {
      +        let (pool, _wal) = start(&e, 4, unlimited()).await;
      +        let log = LogId {
      +            cluster_id: [3; 16],
      +            timeline: 1,
      +            geometry: Geometry::new(128 << 10).unwrap(),
      +        };
      +        let seed = Seed::new(&log);
      +        let at = Lsn::new(128 << 10);
      +        let body = encode(page(9).0, page(9).1, Base::Page, &7_u64.to_le_bytes());
      +        let mut bytes = Vec::new();
      +        header(9, 2, false).append_to(&body, &mut bytes).unwrap();
      +        stamp(seed, &mut bytes, at, 0, at);
      +        let rec = Record::decode(seed, &bytes, at).unwrap();
      +        let permit = pool.permit(1).await.unwrap();
      +        std::mem::forget(permit.0.clone());
      +        let _ = pool.redo(&permit, &rec).await;
      +    });
      +}
      +
      +#[test]
      +#[expect(clippy::too_many_lines, reason = "end-to-end checkpoint and WAL scan")]
      +fn checkpoint_flushes_concurrent_change_and_logs_boundary_image() {
      +    use columnite_wal::scan::LogScanner;
      +    run(1, |e| async move {
      +        let (pool, wal) = start(&e, 2, unlimited()).await;
      +        make(&pool, 5).await;
      +        make(&pool, 6).await;
      +        wal.wait_durable(wal.insert_position()).await.unwrap();
      +
      +        // Force page 5 to start writing its old value (5) slowly, then modify
      +        // it to 20 while `frame.writing` is true, before `begin_checkpoint`.
      +        e.sim_disk().set_faults(DiskFaults {
      +            slow_io_ppm: 1_000_000,
      +            ..DiskFaults::default()
      +        });
      +        let waiter_task = {
      +            let p = pool.clone();
      +            e.spawn(async move { make(&p, 7).await })
      +        };
      +        e.sleep(Duration::from_micros(1)).await;
      +        let target = pool
      +            .with(|s| {
      +                s.frames
      +                    .iter()
      +                    .find(|f| f.writing)
      +                    .map(|f| (f.id, f.slot))
      +            })
      +            .unwrap();
      +        {
      +            let permit = pool.permit(1).await.unwrap();
      +            let pin = permit.try_pin(target.0).unwrap();
      +            let credit = pool.credit(change_len(8).unwrap(), 1).await.unwrap();
      +            pool.with_write(&[&pin], credit, |w| {
      +                w.change(0, 9, 2, &20_u64.to_le_bytes());
      +                Ok::<_, ()>(())
      +            })
      +            .unwrap()
      +            .unwrap();
      +        }
      +        e.sim_disk().set_faults(DiskFaults::default());
      +        waiter_task.await;
      +
      +        let redo = pool.begin_checkpoint();
      +        pool.flush_before(redo).await.unwrap();
      +
      +        // Read `target` directly from disk: `flush_before` must have written 20.
      +        let check_file = e.disk().open(FILE).await.unwrap();
      +        let (r, raw) = e
      +            .disk()
      +            .read_at(check_file, slot_offset(target.1), AlignedBuf::zeroed(PAGE_SIZE))
      +            .await;
      +        assert_eq!(r.unwrap(), PAGE_SIZE);
      +        e.disk().close(check_file).await.unwrap();
      +        PageCodec::new([3; 16])
      +            .verify(target.1, &raw, target.0)
      +            .unwrap();
      +        assert_eq!(Page::from_bytes(&raw).unwrap().u64_at(32), 20);
      +
      +        // Now place a change on page 6 so its `page_lsn` equals `boundary_redo`
      +        // (`page_lsn == image_from`), then change pages 5 and 6 together.
      +        {
      +            let permit = pool.permit(2).await.unwrap();
      +            let p5 = permit.load(page(5).0, page(5).1).await.unwrap();
      +            let p6 = permit.load(page(6).0, page(6).1).await.unwrap();
      +            let credit = pool.credit(change_len(8).unwrap(), 1).await.unwrap();
      +            pool.with_write(&[&p6], credit, |w| {
      +                w.change(0, 9, 2, &61_u64.to_le_bytes());
      +                Ok::<_, ()>(())
      +            })
      +            .unwrap()
      +            .unwrap();
      +            let boundary_redo = pool.begin_checkpoint();
      +            assert_eq!(p6.read(|p| p.page_lsn()).unwrap(), boundary_redo);
      +
      +            let credit = pool.credit(3 * change_len(8).unwrap(), 2).await.unwrap();
      +            let ((), group_end) = pool
      +                .with_write(&[&p5, &p6], credit, |w| {
      +                    w.change(0, 9, 2, &55_u64.to_le_bytes());
      +                    w.change(1, 9, 2, &62_u64.to_le_bytes());
      +                    w.change(1, 9, 2, &63_u64.to_le_bytes());
      +                    Ok::<_, ()>(())
      +                })
      +                .unwrap()
      +                .unwrap();
      +            let group_end = group_end.unwrap();
      +            let lsn5 = p5.read(|p| p.page_lsn()).unwrap();
      +            let lsn6 = p6.read(|p| p.page_lsn()).unwrap();
      +            assert!(lsn5 > boundary_redo && lsn5 < lsn6);
      +            assert_eq!(lsn6, group_end);
      +
      +            let ckpt = wal.checkpoint(Vec::new).await.unwrap();
      +            let geometry = Geometry::new(128 << 10).unwrap();
      +            let log = LogId {
      +                cluster_id: [3; 16],
      +                timeline: 1,
      +                geometry,
      +            };
      +            let anchor = Anchor {
      +                redo: boundary_redo,
      +                end: ckpt.end,
      +                crc: ckpt.crc,
      +            };
      +            let mut scanner = LogScanner::new(log, anchor).unwrap();
      +            let seg_file = e.disk().open("wal/0000000000000001.wal").await.unwrap();
      +            let (sr, seg_bytes) = e
      +                .disk()
      +                .read_at(seg_file, 0, AlignedBuf::zeroed(128 << 10))
      +                .await;
      +            assert_eq!(sr.unwrap(), 128 << 10);
      +            e.disk().close(seg_file).await.unwrap();
      +            let mut records = Vec::new();
      +            scanner
      +                .segment(1, &seg_bytes, &mut |r| {
      +                    if r.header().rm == 9 {
      +                        records.push((r.header().page_images, r.end()));
      +                    }
      +                })
      +                .unwrap();
      +            assert_eq!(records.len(), 3);
      +            assert_eq!(records[0], (true, lsn5));
      +            assert!(
      +                records[1].0,
      +                "page at page_lsn == image_from lacked image"
      +            );
      +            assert_eq!(records[2], (false, lsn6));
      +        }
      +        close(pool, wal).await;
      +    });
      +}
      +
      +#[test]
      +#[expect(clippy::too_many_lines, reason = "end-to-end liveness, drop and error phases")]
      +fn tight_pool_dropped_futures_ahead_of_log_and_inflight_read_on_error() {
      +    use crate::page::PageHeader;
      +    run(1, |e| async move {
      +        let budget = MemoryBudget::root("tight", Limit::Bytes(3 * PAGE_SIZE));
      +        let (pool, wal) = start(&e, 3, budget).await;
      +
      +        // 1. Tight pool (cannot grow past 3 frames) under short I/O and 4 tasks.
      +        for n in 3..=8 {
      +            make(&pool, n).await;
      +        }
      +        pool.flush_before(pool.begin_checkpoint()).await.unwrap();
      +        e.sim_disk().set_faults(DiskFaults {
      +            short_io_ppm: 1_000_000,
      +            ..DiskFaults::default()
      +        });
      +        let mut workers = Vec::new();
      +        for t in 0..4_u64 {
      +            let p = pool.clone();
      +            workers.push(e.spawn(async move {
      +                for step in 0..4_u64 {
      +                    let n = 3 + ((t * 2 + step) % 6);
      +                    let permit = p.permit(if step % 2 == 0 { 3 } else { 1 }).await.unwrap();
      +                    let pin = match permit.try_pin(page(n).0) {
      +                        Some(pin) => pin,
      +                        None => permit.load(page(n).0, page(n).1).await.unwrap(),
      +                    };
      +                    let credit = p.credit(change_len(8).unwrap(), 1).await.unwrap();
      +                    let v = 100 + t * 10 + step;
      +                    p.with_write(&[&pin], credit, |w| {
      +                        w.change(0, 9, 2, &v.to_le_bytes());
      +                        Ok::<_, ()>(())
      +                    })
      +                    .unwrap()
      +                    .unwrap();
      +                }
      +            }));
      +        }
      +        for w in workers {
      +            w.await;
      +        }
      +        pool.flush_before(pool.begin_checkpoint()).await.unwrap();
      +        assert!(pool.with(|s| s.frames.iter().all(|f| f.buf.is_some())));
      +
      +        // 2. Drop permit, frame-wait load, in-flight I/O load, and flush_before at first Pending.
      +        e.sim_disk().set_faults(DiskFaults {
      +            slow_io_ppm: 1_000_000,
      +            ..DiskFaults::default()
      +        });
      +        {
      +            let hold = pool.permit(3).await.unwrap();
      +            let mut dropped_permit = Box::pin(pool.permit(1));
      +            assert!(poll_fn(|cx| Poll::Ready(dropped_permit.as_mut().poll(cx).is_pending())).await);
      +            drop(dropped_permit);
      +
      +            // Dirty all 3 frames and hold pins on 3 frames so a 4th load waits in `frames_wanted`.
      +            let p1 = hold.load(page(3).0, page(3).1).await.unwrap();
      +            let p2 = hold.load(page(4).0, page(4).1).await.unwrap();
      +            let p3 = hold.load(page(5).0, page(5).1).await.unwrap();
      +            drop((p1, p2, p3, hold));
      +        }
      +        {
      +            let permit = pool.permit(1).await.unwrap();
      +            let evicted = (3..=8)
      +                .find(|&n| permit.try_pin(page(n).0).is_none())
      +                .unwrap();
      +            let mut dropped_load = Box::pin(permit.load(page(evicted).0, page(evicted).1));
      +            assert!(poll_fn(|cx| Poll::Ready(dropped_load.as_mut().poll(cx).is_pending())).await);
      +            drop(dropped_load);
      +            drop(permit);
      +        }
      +        {
      +            make(&pool, 9).await;
      +            let mut dropped_flush = Box::pin(pool.flush_before(pool.begin_checkpoint()));
      +            assert!(poll_fn(|cx| Poll::Ready(dropped_flush.as_mut().poll(cx).is_pending())).await);
      +            drop(dropped_flush);
      +        }
      +        e.sim_disk().set_faults(DiskFaults::default());
      +        e.sleep(Duration::from_millis(50)).await;
      +        pool.with(|s| {
      +            assert_eq!(s.permitted, 0);
      +            assert!(s.permits.waiting.is_empty());
      +            assert!(s.frames_wanted.waiting.is_empty());
      +            assert!(s.flush.is_none());
      +            assert_eq!(s.reads, 0);
      +            assert!(s.frames.iter().all(|f| f.buf.is_some()));
      +        });
      +        pool.flush_before(pool.begin_checkpoint()).await.unwrap();
      +
      +        // 3. AheadOfLog page with two concurrent waiters is never cached and can be retried.
      +        let (ahead_id, ahead_slot) = page(12);
      +        let ahead_lsn = Lsn::new(wal.insert_position().get() + 8192);
      +        let write_slot = |lsn: Lsn, val: u64| {
      +            let mut raw = vec![0u8; PAGE_SIZE];
      +            let mut h = PageHeader::new(PageType::HotRow, ahead_id, Owner::SYSTEM);
      +            h.page_lsn = lsn;
      +            h.write_to(&mut raw);
      +            raw[32..40].copy_from_slice(&val.to_le_bytes());
      +            PageCodec::new([3; 16]).seal(ahead_slot, &mut raw);
      +            AlignedBuf::from_slice(&raw)
      +        };
      +        let f = e.disk().open(FILE).await.unwrap();
      +        write_all(
      +            e.disk(),
      +            &|| Ok(f),
      +            &|err| err,
      +            slot_offset(ahead_slot),
      +            write_slot(ahead_lsn, 123),
      +        )
      +        .await
      +        .0
      +        .unwrap();
      +
      +        e.sim_disk().set_faults(DiskFaults {
      +            slow_io_ppm: 1_000_000,
      +            ..DiskFaults::default()
      +        });
      +        let w1 = {
      +            let p = pool.clone();
      +            e.spawn(async move { value(&p, 12).await })
      +        };
      +        let w2 = {
      +            let p = pool.clone();
      +            e.spawn(async move { value(&p, 12).await })
      +        };
      +        let expected_ahead = Err(PoolError::AheadOfLog {
      +            id: ahead_id,
      +            slot: ahead_slot,
      +            lsn: ahead_lsn,
      +        });
      +        assert_eq!(w1.await, expected_ahead);
      +        assert_eq!(w2.await, expected_ahead);
      +        assert!(pool.with(|s| !s.table.contains_key(&ahead_id)));
      +
      +        e.sim_disk().set_faults(DiskFaults::default());
      +        write_all(
      +            e.disk(),
      +            &|| Ok(f),
      +            &|err| err,
      +            slot_offset(ahead_slot),
      +            write_slot(Lsn::ZERO, 777),
      +        )
      +        .await
      +        .0
      +        .unwrap();
      +        e.disk().close(f).await.unwrap();
      +        assert_eq!(value(&pool, 12).await, Ok(777));
      +
      +        // 4. An in-flight read completing after an fsync error must also fail and not cache.
      +        let evicted = (3..=9)
      +            .find(|&n| !pool.with(|s| s.table.contains_key(&page(n).0)))
      +            .unwrap();
      +        e.sim_disk().set_faults(DiskFaults {
      +            slow_io_ppm: 1_000_000,
      +            ..DiskFaults::default()
      +        });
      +        let permit_r = pool.permit(1).await.unwrap();
      +        let mut inflight_load = Box::pin(permit_r.load(page(evicted).0, page(evicted).1));
      +        assert!(poll_fn(|cx| Poll::Ready(inflight_load.as_mut().poll(cx).is_pending())).await);
      +        e.sleep(Duration::from_micros(1)).await;
      +        assert_eq!(pool.with(|s| s.reads), 1);
      +
      +        e.sim_disk().set_faults(DiskFaults {
      +            fsync_error_ppm: 1_000_000,
      +            ..DiskFaults::default()
      +        });
      +        let fsync_err = PoolError::Io {
      +            operation: "fsync",
      +            cause: SysError::Io,
      +        };
      +        assert_eq!(
      +            pool.flush_before(pool.begin_checkpoint()).await,
      +            Err(fsync_err.clone())
      +        );
      +        assert_eq!(pool.with(|s| s.reads), 1);
      +        assert_eq!(inflight_load.await.map(|_| ()), Err(fsync_err.clone()));
      +        drop(permit_r);
      +        assert!(pool.with(|s| !s.table.contains_key(&page(evicted).0)));
      +        assert!(matches!(wal.check(), Err(WalError::Stopped { .. })));
      +        assert_eq!(pool.close().await, Err(fsync_err));
      +        assert!(wal.close().await.is_err());
      +    });
      +}
    ──────
    5. Limits

    • Out-of-scope components: Per the brief, step 6 (columnite-storage's recovery/checkpoint orchestration calling Pool::redo, begin_checkpoint, and flush_before) and step 7 (mapping.rs and pool/mapping.rs) were not audited as targets beyond checking how pool.rs
    interacts with Work::Grow and RM_MAPPING; multi-threaded latch/memory-model checks under Shuttle, Loom, and Miri are deferred to Phase 3 by P1-A19.
    • Real-device io_uring behavior: Tests ran against SimEnv/SimDisk (including 100,000 seeds of pages and Linux cargo nextest in Docker), so real kernel io_uring errseq_t / block-layer timing could not be directly observed in this review.
    • Rule 1 confirmation: Confirmed. Before and while writing these findings, I read only the code, the brief (docs/review/phase-1/step-05-buffer-manager.md), and the documents named by the brief (docs/review/s4-review-prompt.md, docs/review/wal-buffer-s4.md,
    docs/design/05-phase-1-decisions.md, docs/format/wal.md, and docs/format/page.md). I did not read docs/review/reports/, docs/review/audits/, commit messages, or git history (git log, git show), and I left all reviewed code unchanged and uncommitted.
````

## Disposition

The review read `192deb5`; reviews 5A, 6A and 7A had already changed most of what it found on `phase1-close`. Each finding
was checked against the current code with the reviewer's tests. The performance points went through an EGM review
(`egm-design`, `egm-inventive-catalyst`, `egm-zoom-out`); the pool's decisions in `05-phase-1-decisions.md` record the
outcome under "Review 5B".

| Finding | Outcome | Commit |
| --- | --- | --- |
| F1 a second `close` returns while writers run; two closers during a read deadlock | Already fixed by review 5A: the state counts the writer tasks, `close` waits until none is left and no read runs, and every waiting closer is woken. The reviewer's test of two closers passes. Its test of a second close failed on the current code only because it asked that the first call had run before the second returned, which is up to the scheduler; it now checks that every writer task has ended. | `e5a5bef` (5A), `c852a5d` |
| F2 `redo` caches an image with a bad header, and a half-applied frame | Already fixed: redo refuses an image whose header the format does not allow (6A), and any redo error stops the pool so that no writer writes the frame (7A). The reviewer's test passes. | `17e7b5a` (6A), `0d9e24b` (7A) |
| F3 a pin, permit or credit of another pool or log; `redo` after `attach`; `attach` twice | A pin or permit of another pool already panicked (5A). Fixed: `Wal::begin` panics on a credit of another log, `attach` on a second call, and `redo` after `attach` before it reads or pins anything. | `e5a5bef` (5A), `693ffbb` |
| F4 `NoMorePages` is 54000, not 53100 | Already fixed by review 7A: it is 53100, as the format says, with its own text and hint. | `0d9e24b` (7A) |
| F5 tests of questions 1 to 5; `restore` trusts its caller | The reviewer's two directed tests are kept; they catch the mutations the report lists. `PageMut::restore` asserts a whole image. | `693ffbb`, `c852a5d` |
| F6 wakeups, scans, `Queue::leave`, memory outside the budget | After the EGM review: `Permit::load` keeps one waker per task (one line, with a test); the memory outside the budget is documented, per short read; the scan of `State::work` stays, because counting skipped pinned frames could hide the one writable frame from a waiting task; an index of unpinned dirty frames, waking writers one at a time or only for the queue of frames, and a faster `Queue::leave` are deferred to Phase 3, to be decided by a profile of the long runs. | `693ffbb` |

The reviewer's seven tests are kept (`c852a5d`). Changes: `Pool::start` takes the log's geometry, and the test of a second close
asks for ended writer tasks, as above. On `dc99774`, before this round's fixes, five of them passed and two failed: the second
close (for the reason above) and `redo` after `attach`. On `c852a5d` all pass. `693ffbb` adds tests of a foreign credit, a
second `attach` and a load polled often; mutation of the dedupe and of the early `redo` check is caught.
