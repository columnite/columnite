# S4 follow-up review, lens B (Linux I/O and the kernel), Gemini

- **Reviewer:** Gemini (model version not recorded by the operator), run by the maintainer in
  a fresh session with the verbatim prompt plus the follow-up paragraph
- **Author model:** Claude Opus 5.5
- **Scope:** diff `bbc36c4..a28ab8e` in `crates/sys/` and every function it touches, in its own
  worktree at `a28ab8e`
- **Verdict:** `approve with findings`

The report below is the reviewer's output as pasted by the maintainer, unedited apart from
Markdown formatting. Its tests were ported into the main tree; see the sign-off table in
[`README.md`](README.md) for how each finding was handled.

## Report

### 1. Verdict

`approve with findings`

No memory-safety or descriptor-safety soundness issue (UB, use-after-free, double close, or Stacked/Tree Borrows violation) was found in `bbc36c4..a28ab8e` or the functions it touches. Every pointer and file descriptor handed to io_uring stays alive at a stable, non-retagged heap address until its own CQE is processed (or is leaked if draining fails). However, four non-soundness issues remain in the touched paths—two demonstrated by new tests that fail on the unchanged code.

### 2. Findings

**F1. Waker panic during full-SQ `Op::drop` loses `ASYNC_CANCEL`, keeping the socket fd open after `drop(UringStream)` and wedging `Stream::read`**

- Location: `crates/sys/src/uring/ring.rs:471-478`, `ring.rs:489-495`, `crates/sys/src/uring/mod.rs:410-419`
- Scenario:
  1. Using safe calls, start `s_victim.read(buf)` and `s_panic.read(buf)` (polled with a panicking `Waker`), submit both `IORING_OP_RECV` SQEs to the kernel via `rt.block_on(async {})`, and have `peer_panic` write 1 byte so `s_panic`'s CQE sits in the CQ.
  2. Poll 256 (`ENTRIES`) `idle.accept()` futures once, filling the user-space SQ.
  3. Drop `s_victim`'s read future inside `catch_unwind`. `Op::drop` -> `Ring::abandon` runs `slot.on_abandon.on_drop()` (`s_victim.state.abandoned_read = true`) and sets `slot.state = State::Abandoned`, then calls `self.cancel(key)` -> `self.push(&AsyncCancel)`. Because the SQ is full, `push` calls `self.enter(0, None)` -> `process_completions()` before pushing `AsyncCancel`; `s_panic`'s waker panics and unwinds out of `Op::drop` without ever queueing `AsyncCancel`.
  4. Resume using `rt` (enabled by the `Running` guard in `crates/sys/src/uring/mod.rs:545`): `s_victim`'s kernel Recv was never cancelled, any later `s_victim.read(...)` hangs forever in `UringStream::settle` (`crates/sys/src/uring/net.rs:257-267`), and `drop(s_victim)` fails to close the TCP socket (retaining the slot's `Vec<u8>` and `Rc<Fd>` until `drop(rt)` and withholding TCP FIN from the peer). Additionally, if `Op::drop` ran during an outer stack unwind, the uncaught waker panic inside `Op::drop` aborts the process.
- Severity: leak / robustness (not UB: slot stays `State::Abandoned`, keeping its buffer and `Rc<Fd>` alive until `Ring::drain`).
- Evidence: Test `uring::tests::waker_panic_during_full_sq_cancel_on_drop_does_not_lose_async_cancel` fails on the unchanged code.
- Suggested fix: Queue `key` onto a `pending_cancels: Vec<u64>` on `Ring` before attempting push, retry draining `pending_cancels` at the top of `Ring::poll`/`Ring::enter`, and wrap `Ring::cancel`'s push in `catch_unwind` + `resume_unless_panicking`.

**F2. `Ring::poll` enters the kernel before draining a full CQ ring, failing to flush `NODROP` overflow or submit queued SQEs**

- Location: `crates/sys/src/uring/ring.rs:300-311`, `ring.rs:265-284`
- Scenario:
  1. 2,112 operations complete between polls: 2,048 CQEs fill the shared CQ ring (`ENTRIES * 8`) and 64 spill onto the kernel's `NODROP` overflow list (`IORING_SQ_CQ_OVERFLOW`), while 1 new SQE is queued in user space.
  2. `Ring::poll()` sees `idle == false` and calls `self.enter(0, None)` before `self.process_completions()`.
  3. In Linux `io_uring_enter`, `__io_cqring_overflow_flush` finds 0 free CQ slots, leaves all 64 overflow CQEs on `cq_overflow_list`, and rejects the queued SQE submission with `-EBUSY`.
  4. `Ring::enter` ignores `EBUSY` (`is_busy`) and drains only the 2,048 user-space CQEs. `Ring::poll()` returns `Ok(())` with the queued SQE still unsubmitted in user space and all 64 overflowed CQEs still stranded in the kernel, violating `crates/sys/src/uring/ring.rs:286-287`.
- Severity: robustness.
- Evidence: Test `uring::tests::single_ring_poll_under_full_cq_overflow_submits_sqes_and_drains_overflow` fails on the unchanged code (`in_flight` stays 65 instead of 0).
- Suggested fix: Call `self.process_completions()` at the start of `Ring::poll`, then loop `self.enter(0, None)?` while `!sq.is_empty() || sq.cq_overflow()`.

**F3. `UringRuntime::drop` leaves `drop(tasks)` and `timers.clear()` unguarded against destructor panics and drained payload drops**

- Location: `crates/sys/src/uring/mod.rs:602-613`
- Scenario: `drop(ring)` at line 606 catches a waker panic whose payload panics on `Drop` (`drained = Err(Bomb)`), or `UringRuntime::drop` runs during an outer unwind. If a task destructor in `drop(tasks)` (line 608) or a custom `Waker::drop` in `timers.clear()` (line 609) panics, either (a) an outer unwind aborts on double panic, or (b) unwinding from line 608/609 drops `drained` (`Err(Bomb)`), running `Bomb::drop` during unwind and aborting—the exact hazard `crates/sys/src/uring/ring.rs:620` and `ring.rs:634` avoid via `mem::forget`.
- Severity: robustness (ring is already drained and closed at line 606, so no kernel buffer is freed early).
- Evidence: Code trace of `crates/sys/src/uring/mod.rs:606-612`.
- Suggested fix: Drop each task and timer inside `catch_unwind`, keeping the first panic, `mem::forget`ting later panic payloads, and finishing with `resume_unless_panicking`.

**F4. `TaskSlab::insert` pushes before asserting `i < u32::MAX`, allowing `take_all` to push duplicate `u32::MAX` indices**

- Location: `crates/sys/src/task.rs:186-195`, `task.rs:256-263`
- Scenario: At `self.slots.len() == u32::MAX as usize`, `TaskSlab::insert` pushes slot `u32::MAX` before `assert!(i < u32::MAX, "task slab full")`. If caught and followed by `TaskSlab::take_all()` (e.g. `SimRuntime::kill_all_tasks` at `crates/sys/src/sim/runtime.rs:296`), line 262 pushes saturated `u32::MAX` onto `self.free`; later `insert` calls pop `u32::MAX` from `self.free` without hitting the assertion and alias slot `u32::MAX`.
- Severity: robustness (safe indexing only; requires 2^32 slots).
- Evidence: Code trace comparing `crates/sys/src/task.rs:186-195` with `crates/sys/src/uring/ring.rs:387-397`.
- Suggested fix: Check `assert!(self.slots.len() < u32::MAX as usize, "task slab full")` before `self.slots.push(...)`.

### 3. Answers

All changed files (`buf.rs`, `ring.rs`, `disk.rs`, `net.rs`, `mod.rs`) span Q1–Q15 (`fd.rs` is unchanged; slot/fallback sides of Q13 are included):

- **Q1: yes** — `zeroed` is the sole constructor, allocates with `Self::layout(cap)` for `cap > 0`, never mutates `self.cap` in `from_slice`/`set_len`/`clone`, and `Drop` calls `dealloc` with `Self::layout(self.cap)` when `self.cap > 0` (`buf.rs:65-156`).
- **Q2: yes** — `zeroed(0)` skips allocation, stores `NonNull::without_provenance(ALIGN_NZ)` (0x1000) with `cap=0` and `len=0`, forms valid 0-byte slices in `Deref`/`DerefMut`, transfers 0 bytes safely in O_DIRECT, and skips `dealloc` in `Drop` (`buf.rs:24-27`, `71-79`, `126-146`).
- **Q3: no** — `zeroed` rejects rounding/isize overflow via `checked_next_multiple_of` and `Layout::from_size_align`, initializes `len=cap`, and `set_len`/`from_slice`/`clone` enforce `len <= self.cap` (`buf.rs:68-102`, `113-120`).
- **Q4: yes** — `AlignedBuf` uniquely owns its buffer without interior mutability, `Clone` allocates fresh storage, `&self` exposes only `&[u8]`/`usize`, and mutation requires `&mut self` (`buf.rs:33-43`, `123-156`).
- **Q5: yes** — every SQE pointer targets heap data in `Slot.owned` (NUL-terminated `Vec<u8>` paths, 1-element `Vec<statx>`, `AlignedBuf`, 1-element `Vec<SockAddr>` via `&raw const *a`, or `Vec<u8>` socket buffers) with lengths bounded by `buf.len().min(MAX_IO)` or struct/NUL size and held until CQE arrival (`disk.rs:46-50`, `106-207`, `net.rs:62-75`, `161-344`).
- **Q6: yes** — `Owned` contains only `AlignedBuf` (`NonNull`) and `Vec` (never `Box`/`CString`), so moving `Owned` into `Slot` or reallocating `Ring::slots` neither moves heap bytes nor retags them under Stacked/Tree Borrows (`ring.rs:69-92`, `390-424`).
- **Q7: no** — `slot.owned` is taken only after the slot's CQE sets `Done` or completes `Abandoned` (`poll_op`, `process_completions`->`release`, `abandon` on `Done`, `drain` after `in_flight==0`), returned on submit error before SQ push, or leaked via `mem::forget` if drain fails (`ring.rs:353-356`, `408-410`, `441-483`, `531-547`).
- **Q8: yes** — `Op::drop` marks `Pending` slots `Abandoned` (keeping owned memory and `Rc<Fd>`s until CQE arrival, closing late OpenAt/Accept fds, salvaging reads, poisoning writes) and queues `ASYNC_CANCEL` for socket ops, though F1 shows a full-SQ waker panic can drop that cancel (`mod.rs:410-419`, `ring.rs:148-181`, `462-495`).
- **Q9: yes** — a forgotten `Op` holds only `Weak<Runtime>`, leaks its slot/buffer/fds/Busy claim safely until `UringRuntime::drop` drains and releases all slots, and resolves inertly to `-ECANCELED` afterwards (`mod.rs:337-342`, `381-419`, `ring.rs:520-548`).
- **Q10: no** — `UringRuntime::drop` takes `Ring` first; `drain` waits until `in_flight==0` before `IoUring`/slots drop, leaks `self.slots` if enter fails (since `close(ring_fd)` exits asynchronously in kernel io-wq), and updates CQ head and slot state before waking so panics retry drain without double-processing (`mod.rs:602-613`, `ring.rs:344-358`, `520-548`, `610-638`).
- **Q11: yes** — all allowed opcodes are built single-shot (no multishot ioprio, no `SEND_ZC`, and restrictions block `IOSQE_CQE_SKIP_SUCCESS`), CANCEL CQEs are ignored, and dropped or duplicate CQEs abort without unwinding (`mod.rs:166-180`, `ring.rs:322-359`, `560-583`).
- **Q12: no** — slots return to free only after CQE arrival, slab size `< u32::MAX` prevents colliding with `CANCEL` (`u64::MAX`), and no live `Op` with `done==false` can survive slot release across 2^32 wraparound (`ring.rs:384-402`, `mod.rs:391-419`).
- **Q13: yes** — (`fd.rs` unchanged) `Fd::close` forgets self before `close(2)`, `Fd::drop` closes once on last `Rc<Fd>`, `Abandon::CloseResult` closes unobserved OpenAt/Accept fds >= 0 once, and ftruncate borrows `Rc<Fd>` (`fd.rs:34-51`, `ring.rs:159`, `541-547`, `disk.rs:278-292`).
- **Q14: yes** — every SQE clones each named `Rc<Fd>` (including `self.rt.root` for `*at` calls) into `slot.fds`, which is dropped only after CQE arrival or leaked if drain fails (`disk.rs:61-64`, `115-206`, `net.rs:114`, `ring.rs:444`, `592-596`).
- **Q15: yes** — `Waker::wake` and `Owned::drop` run while `rt.ring.borrow_mut()` is held (except during `UringRuntime::drop`, where `rt.ring` is `None`); re-entrant runtime calls hit `RefCell` borrow panic or shut-down error without corrupting pre-updated slot state (`ring.rs:344-358`, `589-597`, `mod.rs:331-334`, `604-609`).

### 4. Tests

1. `uring::tests::waker_panic_during_full_sq_cancel_on_drop_does_not_lose_async_cancel` (`crates/sys/src/uring/tests.rs:1623`)
   - What it tries: Submits two TCP `Stream::read` operations via safe public calls, fills the 256-entry SQ with accepts, drops one read future while the other's `PanicWake` panics inside `Ring::cancel` -> `Ring::push`, resumes the runtime, drops the victim `UringStream`, and checks that the peer receives TCP FIN (EOF).
   - Mutation: None required — fails on the unchanged code (exposes F1).
   - Run output (`KARS_TARGET_VOLUME=kars-target-gemini sh docker/test.sh cargo nextest run -p kars-sys --no-fail-fast`, exit code 100):
     ```
     thread 'uring::tests::waker_panic_during_full_sq_cancel_on_drop_does_not_lose_async_cancel' (745) panicked at crates/sys/src/uring/tests.rs:1687:5:
     socket stayed open after drop(s_victim) because AsyncCancel was lost: Err(Os { code: 11, kind: WouldBlock, message: "Resource temporarily unavailable" })
     ```
2. `uring::tests::single_ring_poll_under_full_cq_overflow_submits_sqes_and_drains_overflow` (`crates/sys/src/uring/tests.rs:1698`)
   - What it tries: Arms 2,112 Recvs on a Unix socket, closes the peer so 2,048 CQEs fill the CQ ring and 64 spill onto the kernel's `NODROP` overflow list, queues 1 ready SQE, and runs one `Ring::poll()`.
   - Mutation: None required — fails on the unchanged code (exposes F2).
   - Run output (same Linux suite run, exit code 100):
     ```
     thread 'uring::tests::single_ring_poll_under_full_cq_overflow_submits_sqes_and_drains_overflow' (743) panicked at crates/sys/src/uring/tests.rs:1734:5:
     assertion `left == right` failed: one Ring::poll() left 65 ready/queued operations unprocessed under CQ overflow
       left: 65
      right: 0
     Summary [   0.148s] 105 tests run: 103 passed, 2 failed, 0 skipped
     ```
3. `uring::tests::runtime_drop_during_unwind_drains_live_tasks_and_leaks_bomb_without_abort` (`crates/sys/src/uring/tests.rs:1752`)
   - What it tries: Tests 0-capacity `AlignedBuf::zeroed(0)` (`without_provenance(ALIGN_NZ)`) through O_DIRECT `write_at`/`read_at` (including at `0x7FFF_FFFF_FFFF_F000`), `Vec`-backed connect and statx, >256 live tasks, an unobserved completed accept (`Abandon::CloseResult`), and `BombWake` while dropping `UringRuntime` during an outer unwind (`std::thread::panicking() == true`).
   - Unchanged run (exit code 0): `PASS [ 0.029s] (100/105) kars-sys uring::tests::runtime_drop_during_unwind_drains_live_tasks_and_leaks_bomb_without_abort`
   - Mutation (reverted): In `crates/sys/src/uring/ring.rs:633`, `if std::thread::panicking()` -> `if false`.
   - Mutated run (exit code 100):
     ```
     panic in a destructor during cleanup
     thread caused non-unwinding panic. aborting.
     (test aborted with signal 6: SIGABRT)
     Summary [   0.025s] 1 test run: 0 passed, 1 failed, 104 skipped
     ```
4. `buf::tests::zero_cap_cross_thread_provenance_and_isize_max_boundary` (`crates/sys/src/buf.rs:337`)
   - What it tries: Exercises `AlignedBuf::zeroed(0)` (`NonNull::without_provenance(ALIGN_NZ)`) across threads (`Send` + `Sync`) under Miri strict provenance, plus sizes (`isize::MAX as usize + 1` and `isize::MAX as usize - ALIGN + 2`) where `checked_next_multiple_of(ALIGN)` succeeds in `usize` but `Layout::from_size_align` must panic.
   - Unchanged run (`cargo +nightly miri test -p kars-sys --lib buf::`, exit code 0): `test buf::tests::zero_cap_cross_thread_provenance_and_isize_max_boundary ... ok`; `test result: ok. 11 passed; 0 failed; 0 ignored; 0 measured; 48 filtered out; finished in 1.86s`
   - Mutation (reverted): In `crates/sys/src/buf.rs:73`, `let ptr = NonNull::without_provenance(ALIGN_NZ);` -> `let ptr = NonNull::dangling();`.
   - Mutated run (exit code 101):
     ```
     thread 'buf::tests::zero_cap_cross_thread_provenance_and_isize_max_boundary' (1013) panicked at crates/sys/src/buf.rs:339:9:
     assertion `left == right` failed
       left: 1
      right: 4096
     test result: FAILED. 8 passed; 3 failed; 0 ignored; 0 measured; 48 filtered out; finished in 1.88s
     ```

Test diff against `a28ab8e`:

```diff
diff --git a/crates/sys/src/buf.rs b/crates/sys/src/buf.rs
index 713efdf..99665f5 100644
--- a/crates/sys/src/buf.rs
+++ b/crates/sys/src/buf.rs
@@ -328,4 +328,43 @@ mod tests {
         .join()
         .unwrap();
     }
+
+    /// Exercises the `NonNull::without_provenance(ALIGN_NZ)` empty-buffer
+    /// representation across threads (`Send` + `Sync`) under Miri, and checks
+    /// sizes whose multiple of `ALIGN` fits `usize` (`checked_next_multiple_of`
+    /// succeeds) but exceeds `isize::MAX` (`Layout::from_size_align` must reject).
+    #[test]
+    fn zero_cap_cross_thread_provenance_and_isize_max_boundary() {
+        let z = AlignedBuf::zeroed(0);
+        assert_eq!(z.as_ptr().addr(), ALIGN);
+        let z_ref = &z;
+        std::thread::scope(|s| {
+            let h1 = s.spawn(|| {
+                assert_eq!(z_ref.as_ptr().addr() % ALIGN, 0);
+                assert_eq!(&**z_ref, &[] as &[u8]);
+            });
+            let h2 = s.spawn(|| assert_eq!(z_ref.clone(), AlignedBuf::from_slice(&[])));
+            h1.join().unwrap();
+            h2.join().unwrap();
+        });
+        let moved = std::thread::spawn(move || {
+            let mut z = z;
+            z.set_len(0);
+            assert_eq!(&mut *z, &mut [] as &mut [u8]);
+            z
+        })
+        .join()
+        .unwrap();
+        drop(moved);
+
+        // `0x8000_..._0000` is already a multiple of `ALIGN` (4096), so
+        // `checked_next_multiple_of(ALIGN)` returns `Some(...)`; `layout` must
+        // still panic rather than pass an invalid size past `isize::MAX`.
+        let past_isize = (isize::MAX as usize) + 1;
+        let round_to_past_isize = (isize::MAX as usize) - ALIGN + 2;
+        for huge in [past_isize, round_to_past_isize] {
+            let r = std::panic::catch_unwind(|| AlignedBuf::zeroed(huge).capacity());
+            assert!(r.is_err(), "zeroed({huge:#x}) did not panic");
+        }
+    }
 }
diff --git a/crates/sys/src/uring/tests.rs b/crates/sys/src/uring/tests.rs
index b6f5db3..d63a777 100644
--- a/crates/sys/src/uring/tests.rs
+++ b/crates/sys/src/uring/tests.rs
@@ -1610,3 +1610,248 @@ fn kernel_pointers_survive_moves_into_the_slab() {
         _ => unreachable!(),
     }
 }
+
+// ---- S4 follow-up adversarial review (lens B) -------------------------------
+
+/// Drops an in-flight `UringStream::read` while the 256-entry submission queue
+/// is full and an already-completed operation's waker panics inside
+/// `Ring::cancel` -> `Ring::push`. After catching the panic and resuming the
+/// runtime (via the `Running` guard in `block_on`), the dropped read must have
+/// been cancelled so dropping `UringStream` closes its TCP socket and delivers
+/// `FIN` (EOF) to the peer.
+#[test]
+fn waker_panic_during_full_sq_cancel_on_drop_does_not_lose_async_cancel() {
+    use std::io::Read as _;
+
+    let (rt, _d) = runtime();
+    let env = rt.env();
+    let e2 = env.clone();
+    let (s_victim, mut peer_victim, s_panic, mut peer_panic, idle) = rt
+        .block_on(async move {
+            let (sv, pv) = pair(&e2).await;
+            let (sp, pp) = pair(&e2).await;
+            let idle = e2.net().listen("127.0.0.1:0").await.unwrap();
+            (sv, pv, sp, pp, idle)
+        })
+        .unwrap();
+
+    let mut victim_read = Box::pin(s_victim.read(vec![0; 8]));
+    assert!(poll_once(victim_read.as_mut()).is_pending());
+
+    let wake = std::sync::Arc::new(PanicWake(AtomicU32::new(0)));
+    let panic_waker = Waker::from(std::sync::Arc::clone(&wake));
+    let mut panic_read = Box::pin(s_panic.read(vec![0; 8]));
+    assert!(
+        panic_read
+            .as_mut()
+            .poll(&mut Context::from_waker(&panic_waker))
+            .is_pending()
+    );
+
+    // Submit both `Recv` SQEs to the kernel, leaving the user-space SQ empty.
+    rt.block_on(async {}).unwrap();
+    peer_panic.write_all(b"!").unwrap();
+    std::thread::sleep(Duration::from_millis(5));
+
+    // Fill all 256 user-space SQ slots without entering the kernel.
+    let mut filler: Vec<_> = (0..(ENTRIES as usize))
+        .map(|_| Box::pin(idle.accept()))
+        .collect();
+    for f in &mut filler {
+        assert!(poll_once(f.as_mut()).is_pending());
+    }
+
+    // Dropping `victim_read` marks `s_victim` abandoned and tries to push
+    // `AsyncCancel`, which finds the SQ full, enters the kernel, reaps
+    // `panic_read`, and unwinds when `PanicWake` panics.
+    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
+        drop(victim_read);
+    }));
+    assert!(r.is_err(), "PanicWake must panic inside full-SQ cancel");
+
+    // Clean up the filler accepts and let the runtime process all SQEs/CQEs.
+    drop(filler);
+    drop(panic_read);
+    let e3 = env.clone();
+    rt.block_on(async move { e3.sleep(Duration::from_millis(20)).await })
+        .unwrap();
+
+    // Drop the victim stream handle. If `AsyncCancel` was delivered, the slot
+    // released its `Rc<Fd>` and `s_victim` closes the socket, sending FIN.
+    drop(s_victim);
+    peer_victim
+        .set_read_timeout(Some(Duration::from_millis(50)))
+        .unwrap();
+    let mut byte = [0u8; 1];
+    let eof = peer_victim.read(&mut byte);
+    assert!(
+        matches!(eof, Ok(0)),
+        "socket stayed open after drop(s_victim) because AsyncCancel was lost: {eof:?}"
+    );
+}
+
+/// Overflows the 2048-entry CQ ring (`2048` in user-space CQ + `64` on the
+/// kernel's `NODROP` overflow list) and queues 1 new SQE, then calls
+/// `Ring::poll()` once. Per `Ring::poll`'s contract, one non-blocking poll must
+/// hand queued SQEs to the kernel and process completions already ready.
+#[test]
+fn single_ring_poll_under_full_cq_overflow_submits_sqes_and_drains_overflow() {
+    let (rt, _d) = runtime();
+    let (eof_fd, eof_peer) = unix_pair();
+    let (ready_fd, mut ready_peer) = unix_pair();
+    ready_peer.write_all(b"ok").unwrap();
+
+    let cq_cap = (ENTRIES * 8) as usize;
+    let total = cq_cap + 64;
+    let mut guard = rt.rt.ring.borrow_mut();
+    let ring = guard.as_mut().unwrap();
+
+    let mut keys = Vec::with_capacity(total);
+    for _ in 0..total {
+        // SAFETY: `recv_sub` points into its owned `Vec` and holds `eof_fd`.
+        let k = unsafe { ring.submit(recv_sub(&eof_fd, Abandon::Free)) }
+            .ok()
+            .unwrap();
+        keys.push(k);
+    }
+    // Flush any remaining SQEs in the final batch so all 2112 Recvs are armed
+    // in the kernel and the user-space SQ is empty.
+    ring.enter(0, None).unwrap();
+    assert_eq!(ring.in_flight(), total);
+
+    // Closing `eof_peer` wakes all 2112 Recvs with EOF: 2048 fill the CQ ring
+    // and 64 spill onto the kernel's `NODROP` overflow list.
+    drop(eof_peer);
+    std::thread::sleep(Duration::from_millis(20));
+
+    // Queue 1 new ready SQE in user space while CQ is full + overflowed.
+    // SAFETY: `recv_sub` points into its owned `Vec` and holds `ready_fd`.
+    let ready_key = unsafe { ring.submit(recv_sub(&ready_fd, Abandon::Free)) }
+        .ok()
+        .unwrap();
+
+    ring.poll().unwrap();
+    assert_eq!(
+        ring.in_flight(),
+        0,
+        "one Ring::poll() left {} ready/queued operations unprocessed under CQ overflow",
+        ring.in_flight()
+    );
+    assert!(matches!(
+        ring.poll_op(ready_key, Waker::noop()),
+        Poll::Ready((2, _))
+    ));
+}
+
+/// Drops `UringRuntime` inside a destructor while the thread is already
+/// unwinding (`std::thread::panicking() == true`), with > `ENTRIES` live tasks,
+/// an already-connected unobserved `accept` (`Abandon::CloseResult`), `statx`
+/// and `connect` (`Vec`-backed `Owned` pointers), a `BombWake` whose panic
+/// payload panics if dropped, and zero-capacity `O_DIRECT` transfers.
+#[test]
+fn runtime_drop_during_unwind_drains_live_tasks_and_leaks_bomb_without_abort() {
+    struct DropRtOnUnwind(Option<UringRuntime>);
+    impl Drop for DropRtOnUnwind {
+        fn drop(&mut self) {
+            drop(self.0.take());
+        }
+    }
+
+    let before = open_fds();
+    let (rt, d) = runtime();
+    let env = rt.env();
+
+    // Check zero-capacity `AlignedBuf::zeroed(0)` (`without_provenance(ALIGN_NZ)`)
+    // through `O_DIRECT` read_at / write_at, including at the last aligned offset
+    // below `i64::MAX`.
+    let e_io = env.clone();
+    rt.block_on(async move {
+        let disk = e_io.disk();
+        let f = disk.create("zero-cap").await.unwrap();
+        let (w0, b0) = disk.write_at(f, 0, AlignedBuf::zeroed(0)).await;
+        assert_eq!((w0, b0.capacity()), (Ok(0), 0));
+        let (r0, b1) = disk.read_at(f, 0x7FFF_FFFF_FFFF_F000, b0).await;
+        assert_eq!((r0, b1.capacity()), (Ok(0), 0));
+        disk.close(f).await.unwrap();
+    })
+    .unwrap();
+
+    let e2 = env.clone();
+    let (s_bomb, mut peer_bomb, accept_client, idle_listener, active_listener) = rt
+        .block_on(async move {
+            let idle = Rc::new(e2.net().listen("127.0.0.1:0").await.unwrap());
+            for _ in 0..=(ENTRIES as usize) {
+                let l = Rc::clone(&idle);
+                e2.spawn(async move {
+                    let _ = l.accept().await;
+                });
+            }
+            let active = Rc::new(e2.net().listen("127.0.0.1:0").await.unwrap());
+            let active_addr = active.local_addr();
+            let l_acc = Rc::clone(&active);
+            e2.spawn(async move {
+                let _ = l_acc.accept().await;
+            });
+            // Exercise `Vec`-backed `connect` and `statx` in concurrent tasks.
+            let e_conn = e2.clone();
+            let addr_copy = active_addr.clone();
+            let s_client = e2.spawn(async move { e_conn.net().connect(&addr_copy).await.unwrap() });
+            e2.disk().create("stat-me").await.unwrap();
+            let f = e2.disk().open("stat-me").await.unwrap();
+            assert_eq!(e2.disk().len(f).await.unwrap(), 0);
+            e2.disk().close(f).await.unwrap();
+            let client_stream = s_client.await;
+
+            // Spawn another `accept` on `active` and connect a raw client so a
+            // live task's `Accept` (`Abandon::CloseResult`) completes with a
+            // real fd >= 0 during `Ring::drain`.
+            let l_late = Rc::clone(&active);
+            e2.spawn(async move {
+                let _ = l_late.accept().await;
+            });
+            e2.sleep(Duration::from_millis(5)).await;
+            let raw_client = std::net::TcpStream::connect(&active_addr).unwrap();
+
+            let (sb, pb) = pair(&e2).await;
+            (sb, pb, (client_stream, raw_client), idle, active)
+        })
+        .unwrap();
+
+    let bomb = Waker::from(std::sync::Arc::new(BombWake));
+    let mut bomb_read = Box::pin(s_bomb.read(vec![0; 8]));
+    assert!(
+        bomb_read
+            .as_mut()
+            .poll(&mut Context::from_waker(&bomb))
+            .is_pending()
+    );
+    rt.rt.ring.borrow_mut().as_mut().unwrap().poll().unwrap();
+    peer_bomb.write_all(b"z").unwrap();
+    std::thread::sleep(Duration::from_millis(5));
+
+    BOMB_ARMED.store(true, Ordering::SeqCst);
+    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
+        let _guard = DropRtOnUnwind(Some(rt));
+        panic!("outer unwind while dropping runtime");
+    }));
+    BOMB_ARMED.store(false, Ordering::SeqCst);
+
+    let err = outcome.expect_err("outer panic must propagate without aborting");
+    assert_eq!(
+        err.downcast_ref::<&str>(),
+        Some(&"outer unwind while dropping runtime")
+    );
+
+    drop(bomb_read);
+    drop((
+        s_bomb,
+        peer_bomb,
+        accept_client,
+        idle_listener,
+        active_listener,
+        env,
+        bomb,
+        d,
+    ));
+    assert_eq!(open_fds(), before, "descriptors leaked after unwind shutdown");
+}
```

### 5. Earlier audit

Review of `docs/review/audits/2026-12-11-unsafe-audit.md` (read after writing sections 1–4):

- **Audit F1** (panic during shutdown drain): Soundness fix is correct; minor unwind-abort gap remains (our F3). Taking `Ring` out first in `UringRuntime::drop` (`mod.rs:604-606`), retrying `self.drain()` inside `catch_unwind` in `Ring::drop`, forgetting secondary panic payloads, and using `resume_unless_panicking` guarantees `IoUring` and slots never drop while `in_flight > 0`. However, `drop(tasks)` and `timers.clear()` in `UringRuntime::drop` remain outside `catch_unwind` (our F3).
- **Audit F2** (panic inside `release` / re-entrant waker): Correct for `release`, incomplete for `abandon` (our F1). `release` (`ring.rs:589-597`) resets the slot to `State::Free` before running `on_complete`, but `Ring::abandon` (`ring.rs:471-478`) still mutates state before `self.cancel(key)` -> `self.push`, allowing a full-SQ waker panic to drop `ASYNC_CANCEL` (our F1).
- **Audit F3** (`mem::forget` of `Op`): Correct. `Op` holds `Weak<Runtime>`, so forgotten futures leak their slot/fd/stream claim only until `UringRuntime::drop` drains the ring, matching the documentation.
- **Audit F4** (Stacked Borrows retag on `Box`/`CString`): Correct. Replacing `Box<statx>`, `Box<SockAddr>`, and `CString` with `Vec` in `Owned` (`ring.rs:77-92`) eliminates move-retagging of kernel pointers.
- **Audit F5** (`AlignedBuf::zeroed` rounding overflow): Correct. `checked_next_multiple_of(ALIGN)` plus `Layout::from_size_align` rejects all overflows independent of profile overflow-checks.
- **Audit F6** (doc/code mismatches): Mostly correct, except `Ring::poll` (our F2). `SysError::Poisoned`, shutdown docs, and `check_aligned`'s `off_t` range check now match the code, whereas `Ring::poll`'s single-call non-blocking contract still fails when the user-space CQ ring is full under `NODROP` overflow (our F2).

### 6. Limits

- **Miri on live io_uring syscalls:** Miri cannot execute `io_uring_*` syscalls (and uring is `#[cfg(target_os = "linux")]`), so kernel DMA/io-wq concurrency was verified via Linux container tests and kernel code traces rather than Miri.
- **AddressSanitizer and 2^32 slab/generation exhaustion:** Nightly rust-src is not installed in the `docker/test.sh` container for `-Zsanitizer=address`, and allocating `u32::MAX` (~4.29 * 10^9) live Ring or TaskSlab slots requires hundreds of GiB of RAM; those bounds (including F4 and generation wraparound) were verified by code trace.
- **Kernel `NODROP` OOM CQE drop (`cq.overflow() != 0`):** Triggering `GFP_ATOMIC` allocation failure inside `io_cqring_event_overflow` requires kernel failslab injection unavailable in the test container, so `completions_dropped` and `completion_mismatch` were checked by code trace.
- **Rule 1 confirmation:** Confirmed. Before writing sections 1–4, I read only the crate source/config, `docs/review/unsafe-s4.md`, lines 172–239 of `docs/design/04-phase-0-decisions.md` ("Safety invariants" through "C2 substitute"), and `git diff bbc36c4..a28ab8e -- crates/sys/`. I did not read `docs/review/reports/`, the "Unsafe audit" section of D6, or commit logs/messages (`git log`, `git show`), and read `docs/review/audits/2026-12-11-unsafe-audit.md` only after sections 1–4 were written.
