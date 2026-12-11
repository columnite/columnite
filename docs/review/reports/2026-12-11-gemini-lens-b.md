# S4 review, lens B (Linux I/O and the kernel), Gemini

- **Reviewer:** Gemini (model version not recorded by the operator), run by the maintainer in
  a fresh session with the verbatim prompt from `docs/review/unsafe-review-prompt.md`
- **Author model:** Claude Opus 5.5
- **Reviewed commit:** `bbc36c4`, in its own worktree (`../kars-review-gemini`)
- **Verdict:** `reject`

The report below is the reviewer's output as pasted by the maintainer, unedited apart from
Markdown headings. Its tests were ported into the main tree; see the sign-off table in
[`README.md`](README.md) for how each finding was handled.

## Report

### 1. Verdict

`reject`

Two soundness defects exist (`Ring::submit` 32-bit slot-index saturation overwriting an in-flight slot's kernel buffer and file descriptors, and Stacked Borrows provenance invalidation when moving `Box`/`CString` into `Owned` prior to kernel writes/reads), alongside two kernel/runtime robustness defects reproduced by safe-Rust tests that fail on the unchanged code (`NODROP` completion-queue overflow starvation when the submission queue is empty, and `UringRuntime::drop` unwinding out of `drop(tasks)` before `Ring::drop` drains in-flight operations).

### 2. Findings

**F1. 32-bit slot-index saturation (`unwrap_or(u32::MAX)`) and CANCEL key collision overwrite in-flight slot memory and descriptors**

- Location: `crates/sys/src/uring/ring.rs:369-375` (with `ring.rs:42`, `ring.rs:309`, `ring.rs:390-396`, `ring.rs:495`, `ring.rs:517`)
- Scenario: On a 64-bit host with sufficient RAM/swap (>= ~380 GiB), safe code calls `std::mem::forget` on `u32::MAX` (4_294_967_295) completed operations (e.g. `env.disk().fsync(f)`). Each CQE moves its slot to `State::Done`, decrements `in_flight` to 0, and frees all kernel io_uring resources while keeping the ~88-byte user-space `Slot` occupied (`self.free` remains empty). Submission `u32::MAX + 1` places an in-flight kernel write (`stream.read(vec![0; 4096])` or `disk.read_at(f, 0, AlignedBuf::zeroed(4096))`) into `self.slots[u32::MAX as usize]`. While that read is still in flight in the kernel, one more submission grows `self.slots` to `u32::MAX as usize + 2`: `u32::try_from(self.slots.len() - 1).unwrap_or(u32::MAX)` pushes `u32::MAX` onto `self.free`, and `slot.owned = sub.owned; slot.fds = sub.fds;` overwrites `self.slots[u32::MAX as usize]`. That immediately drops and deallocates the in-flight `Vec<u8>`/`AlignedBuf` while the kernel still holds its raw pointer and writes incoming TCP or O_DIRECT DMA bytes into freed heap memory (and drops its `Rc<Fd>`, allowing `disk.close(f)` + a new open to reuse the raw fd number under a queued SQE). Independently, at `index == u32::MAX` and `generation == u32::MAX`, `pack(index, generation) == u64::MAX == CANCEL`, causing `process_completions` (`if key == CANCEL { continue; }`) to discard the operation's CQE and deadlock `Ring::drain`.
- Severity: soundness (use-after-free of in-flight kernel buffers, premature fd close/reuse, and CQE loss).
- Evidence: Code trace of `crates/sys/src/uring/ring.rs:361-397` and `crates/sys/src/task.rs:137-139`.
- Suggested fix: Before `self.slots.push(...)`, reject slab growth at `u32::MAX`: `let Ok(index) = u32::try_from(self.slots.len()) else { return Err((SysError::Os(libc::ENOMEM), sub.owned)); }; if index == u32::MAX { return Err((SysError::Os(libc::ENOMEM), sub.owned)); }`. Enforcing `index < u32::MAX` eliminates both u32 truncation aliasing and any collision with `CANCEL = u64::MAX`.

**F2. Moving `Box` and `CString` into `Owned` retags and invalidates raw pointers handed to the kernel under Stacked Borrows**

- Location: `crates/sys/src/uring/disk.rs:126-155` (also `disk.rs:104-112`, `disk.rs:214-219`, `disk.rs:313-316`, `disk.rs:327-330`, `net.rs:161-185`)
- Scenario: Any safe call to `disk.len(f)`, `disk.rename(a, b)`, `disk.create(p)`, `disk.open(p)`, `disk.create_dir(p)`, `disk.remove(p)`, or `net.connect(addr)` derives a raw pointer from a `Box` (`(&raw mut *stat)` on `Box<libc::statx>`, `addr.as_ptr()` on `Box<SockAddr>`, or `p.as_ptr()` on `CString`, which wraps `Box<[u8]>`), builds an SQE storing that address, and then moves the `Box`/`CString` by value into `Owned` -> `Submission` -> `Ring::submit` -> `slot.owned`. In `statx`, the kernel mutates `*stat` through the raw pointer, after which `poll_op` moves `Owned::Statx(stat, _)` out and line 153 reads `Ok(*stat)` through the `Box`. Under Stacked Borrows, moving `Box<T>` performs a `Unique` retag that invalidates previously derived raw pointers; the kernel's foreign write through the invalidated `statxbuf` pointer (followed by `*stat` reading mutated bytes through a `Unique` `Box` whose retag claimed exclusive access since the move) is Undefined Behavior, refuting the `// SAFETY:` claim at `crates/sys/src/uring/disk.rs:137-141` that "no Rust access is affected".
- Severity: soundness (Stacked Borrows aliasing UB).
- Evidence: Code trace of `crates/sys/src/uring/disk.rs:126-155` and `crates/sys/src/uring/ring.rs:75-90`.
- Suggested fix: Store kernel-shared allocations in `Owned` behind raw pointers (`Box::into_raw`/`NonNull<T>` for `libc::statx` and `SockAddr`, and `CString::into_raw` reclaimed with `CString::from_raw` on drop after CQE arrival), matching `AlignedBuf`.

**F3. `Ring::poll` ignores `IORING_SQ_CQ_OVERFLOW`, starving `NODROP` overflowed completions behind any runnable task when the SQ is empty**

- Location: `crates/sys/src/uring/ring.rs:289-296` (with `crates/sys/src/uring/mod.rs:561-568`)
- Scenario: Safe code opens 2,112 TCP streams (> `ENTRIES * 8` = 2048 CQ entries), spawns 2,112 `stream.read(...)` tasks, yields so all 2,112 Recv SQEs are submitted (`submission().is_empty() == true`), and closes the peers while a busy task yields without submitting new SQEs. Under `IORING_FEAT_NODROP`, the kernel posts 2,048 CQEs to the shared CQ mmap ring, holds the remaining 64 CQEs on `ctx->cq_overflow_list`, and sets `IORING_SQ_CQ_OVERFLOW`. Updating `cq.head` in user space (`process_completions`) does not flush `ctx->cq_overflow_list`; an `io_uring_enter(..., IORING_ENTER_GETEVENTS)` syscall is required. Because `Ring::poll` checks only `if self.uring.submission().is_empty()` without checking `!sq.cq_overflow()` (or `!sq.taskrun()`), `run_until` never enters the kernel while any task is runnable: 2,048 reads complete and 64 already-completed reads livelock forever, pinning their slots, buffers, and descriptors.
- Severity: robustness (livelock and indefinite retention of slots/buffers/fds, refuting `crates/sys/src/uring/mod.rs:65-67` and `mod.rs:562-563`).
- Evidence: Test `cq_overflow_with_empty_sq_does_not_starve_behind_busy_task` (fails on unchanged code: 2048/2112 finish, 64 starved).
- Suggested fix: Guard the fast path in `Ring::poll` with `{ let sq = self.uring.submission(); sq.is_empty() && !sq.cq_overflow() && !sq.taskrun() }`.

**F4. `UringRuntime::drop` destroys tasks outside `Ring::drop`'s `catch_unwind`, bypassing the shutdown drain (or aborting on a second waker panic)**

- Location: `crates/sys/src/uring/mod.rs:584-595` (with `ring.rs:244-252`, `ring.rs:448-450`, `ring.rs:462-468`)
- Scenario: Safe code retains an `UringEnv` (or `UringStream`), spawns 257 (`ENTRIES + 1`) `listener.accept()` tasks, polls two external `stream.read(...)` futures with a panicking waker (the first ready to complete), and drops `UringRuntime`. `UringRuntime::drop` runs `drop(tasks)` at line 589 before `self.rt.ring.borrow_mut().take()` (line 591). Dropping tasks 1..=256 fills the SQ with `AsyncCancel` SQEs; dropping task 257 overflows the SQ inside `Op::drop` -> `Ring::cancel` -> `Ring::push`, invoking `Ring::enter(0, None)` -> `process_completions()` outside `Ring::drop`'s `catch_unwind`. The panicking waker (or any panicking task destructor) unwinds `UringRuntime::drop` at line 589: `rt.ring` remains `Some` with 258 operations still in flight in the kernel after `drop(rt)` returns (and with 514 tasks + two panicking wakers, a second SQ flush panics while `Vec<LocalTask>::drop` is unwinding, aborting the process). Memory is kept alive only because surviving `Rc<Runtime>` handles retain `Ring` until they drop.
- Severity: robustness (shutdown drain skipped on `drop(rt)`, fds/ring left open with kernel I/O in flight, or double-panic abort; refutes `crates/sys/src/uring/mod.rs:452-455`).
- Evidence: Test `waker_panic_during_full_sq_task_teardown_still_drains_the_ring` (fails on unchanged code: `in_flight = 258` after `drop(rt)`).
- Suggested fix: In `UringRuntime::drop`, drop each task (and clear timers) individually inside `catch_unwind` while recording `first_panic` and `mem::forget`ting extra panic payloads, then always take and drop `ring` (catching and forgetting any panic if `first_panic.is_some()`) before calling `resume_unwind`. Also reset `self.rt.running` with a drop guard in `block_on` (`crates/sys/src/uring/mod.rs:540-546`).

**F5. `UringDisk::transfer` (and `SimDisk`) omits `check_range`, violating D6's shared `i64::MAX` range check**

- Location: `crates/sys/src/uring/disk.rs:158-174` (and `crates/sys/src/sim/disk.rs:515-527`, `sim/disk.rs:553-591`)
- Scenario: Safe code calls `disk.write_at(f, 0xFFFF_FFFF_FFFF_F000, AlignedBuf::zeroed(4096))` or `disk.write_at(f, 0x7FFF_FFFF_FFFF_F000, AlignedBuf::zeroed(4096))`. Both pass `check_aligned`; uring fails in Linux VFS (`EINVAL`/`EFBIG`), whereas sim panics on u64 overflow at `(first + sectors) * SECTOR_U64` on the first and succeeds past `MAX_FILE_LEN` on the second.
- Severity: robustness.
- Evidence: Code trace of `crates/sys/src/uring/disk.rs:165-174`, `crates/sys/src/path.rs:78-90`, and `crates/sys/src/sim/disk.rs:591`.
- Suggested fix: Call `check_range(offset, len as u64)` in `UringDisk::transfer` and `check_range(offset, buf.len() as u64)` in `SimDisk::read_at`/`write_at`.

**F6. `SysError::Poisoned` docs and Display text blame a cancelled read instead of a dropped write**

- Location: `crates/sys/src/error.rs:33-35` and `error.rs:60`
- Scenario: Dropping an in-flight `UringStream::write` poisons the stream so the next write returns `SysError::Poisoned`, which formats as "stream is out of sync after a cancelled read" even though dropped reads are salvaged without poisoning.
- Severity: doc.
- Evidence: Code trace of `crates/sys/src/error.rs:33-35`, `crates/sys/src/uring/ring.rs:146-177`, and `crates/sys/src/uring/net.rs:316-318`.
- Suggested fix: Update the comment and Display string to describe a dropped/cancelled write.

### 3. Answers

- **Q1: yes** — `AlignedBuf::zeroed` rounds size via `checked_next_multiple_of(ALIGN)` into private `self.cap` and allocates with `Self::layout(cap)` when `cap > 0`, `from_slice` and `clone` allocate solely via `Self::zeroed`, `set_len` mutates only `self.len`, and `Drop` calls `dealloc(self.ptr.as_ptr(), Self::layout(self.cap))` iff `self.cap > 0` (`buf.rs:27-30`, `58-95`, `107-114`, `135-149`).
- **Q2: yes** — zero-capacity buffers are sound from creation to drop: `zeroed(0)` skips `alloc_zeroed` and stores `{ ptr: without_provenance_mut(ALIGN), cap: 0, len: 0 }`, `set_len` only accepts 0, `deref`/`deref_mut` pass a non-null ALIGN-aligned pointer with length 0 to `from_raw_parts[_mut]`, and `Drop` skips `dealloc` when `self.cap == 0` (`buf.rs:64-73`, `108-139`).
- **Q3: no** — `ptr`, `cap`, and `len` are private; `zeroed` panics on rounding/layout overflow and sets `len = cap`; `set_len` asserts `len <= self.cap`; and `from_slice`/`clone` pass lengths `<= cap` (`buf.rs:26-30`, `61-95`, `107-114`, `144-149`).
- **Q4: yes** — `AlignedBuf` uniquely owns a global-allocator heap block of `u8` with no thread-affine fields (`Send`), allows only read-only access without interior mutability through `&self` (`Sync`), and requires `&mut self` for `set_len` and `DerefMut` (`buf.rs:26-36`, `99-132`, `143-167`).
- **Q5: yes** — every SQE pointer targets heap storage in `Owned` with matching lengths (OpenAt/MkDirAt/UnlinkAt -> NUL-terminated `Owned::Path(CString)`; RenameAt -> `Owned::Paths(CString, CString)`; Statx -> `Owned::Statx(Box<statx>, CString)`; Read/Write -> `Owned::Buf(AlignedBuf)` with `buf.len().min(MAX_IO) <= buf.len() <= cap`; Connect -> `Owned::Addr(Box<SockAddr>)` with `size_of::<sockaddr_in[6]>()`; Recv/Send -> `Owned::Bytes(Vec<u8>)` with `buf.len().min(MAX_IO) <= buf.len()`; Accept/Fsync/Ftruncate/Fallocate -> null/no pointers), retained in `Slot.owned` until CQE arrival barring F1's `u32::MAX` slot overwrite (`disk.rs:104-204`, `269-369`, `net.rs:60-74`, `169-219`, `298-339`, `ring.rs:390-396`).
- **Q6: no** — physical heap addresses never move or reallocate while in `Slot.owned` (even when `Ring.slots` reallocates, only wrapper headers move and `slot.owned` is untouched mid-flight), but under Stacked Borrows moving `Box<libc::statx>`, `Box<SockAddr>`, and `CString` (`Box<[u8]>`) into `Owned` and `slot.owned` retags the `Box` and invalidates the SQE's raw pointer provenance (F2), unlike `AlignedBuf` and `Vec<u8>` (`ring.rs:75-90`, `362`, `393`, `disk.rs:126-154`, `net.rs:161-182`).
- **Q7: yes** — the normal completion paths (`Ring::poll_op` on `State::Done`, `release` via `process_completions` on `State::Abandoned`, `Ring::abandon` on `State::Done`, `Ring::drain` on `State::Done`, and `Drop for Ring` dropping `self.slots` after `in_flight == 0` or `mem::forget` on enter failure) all run after the CQE arrives, but `Ring::submit` overwrites `slot.owned = sub.owned` and can free an in-flight buffer early when `self.slots.len() - 1 > u32::MAX` saturates `unwrap_or(u32::MAX)` onto an active `slots[u32::MAX]` (F1) (`ring.rs:329-332`, `369-395`, `414-421`, `452-456`, `500-537`).
- **Q8: yes** — dropping an incomplete `Op` preserves memory/fd safety: `Op::drop` calls `Ring::abandon`, which on `State::Pending` runs `on_abandon.on_drop()` (setting `abandoned_read` or `poisoned`), marks `State::Abandoned` while keeping `owned` and `fds` in the slot, queues `AsyncCancel` for socket ops, and defers `release` (closing `CloseResult` fds >= 0 or salvaging Read bytes, then dropping `owned`/`fds`) until `process_completions` reaps the CQE (or calls `release` immediately if already `State::Done`) (`mod.rs:409-418`, `ring.rs:145-179`, `329-332`, `435-459`, `529-537`).
- **Q9: yes** — a `mem::forget`ten `Op` leaks its slot, owned memory, fds, and any enclosing Busy stream claim until shutdown without keeping `Runtime` alive (`Op.rt` is `Weak<Runtime>`), moving Pending -> Done when its CQE arrives; on `Ring::drop`, `drain` cancels and awaits Pending slots (leaking `self.slots` if enter fails) and runs `on_drop()` + `release` on Done slots (subject to F1 if > `u32::MAX` ops are forgotten before shutdown) (`mod.rs:337`, `380-385`, `net.rs:289`, `ring.rs:321-328`, `489-522`).
- **Q10: no** — once inside `Ring::drop`, neither slot memory is freed under the kernel nor is any CQE processed twice: `drain` cancels active keys and loops while `self.in_flight > 0` before fields drop; on enter failure it leaks `self.slots` via `mem::forget(mem::take(&mut self.slots))` (while the kernel retains its own page pins on `IoUring`'s SQ/CQ mmaps during async exit); and on waker/destructor panic `CompletionQueue::drop` flushes `cq.head` while `State::Done`/`in_flight -= 1`/`release` transitions precede user code, with `Ring::drop` retrying `drain` under `catch_unwind` and `mem::forget`ting extra panic payloads (noting F4 where `UringRuntime::drop` can unwind in `drop(tasks)` before `Ring::drop`, and F1's CANCEL hang) (`ring.rs:307-337`, `489-566`, `mod.rs:584-595`).
- **Q11: yes** — every opcode in `OPCODES`, `FTRUNCATE_OPCODE`, and `CANCEL_OPCODE` is built without multishot or bundle ioprio flags (Accept and Recv keep `ioprio = 0`), `SendZc` is excluded, and `IORING_REGISTER_RESTRICTIONS` blocks all `sqe->flags` including `IOSQE_CQE_SKIP_SUCCESS`, so each kernel-consumed SQE posts 1 CQE under `NODROP`, matching the 1-CQE slot state machine (though `Ring::poll` fails to flush `NODROP` overflowed CQEs when SQ is empty, F3) (`ring.rs:47-68`, `290`, `320-336`, `mod.rs:158-178`, `net.rs:201-207`, `299`).
- **Q12: yes** — for `slots.len() <= u32::MAX` (`index < u32::MAX`), no earlier key or CQE can affect a later use even across u32 generation wraparound because a slot is freed only after its sole CQE is reaped and non-Clone `Op` marks `done = true` (or has dropped) leaving no live stale `Op`, but when `slots.len() > u32::MAX + 1`, `unwrap_or(u32::MAX)` reuses `slots[u32::MAX]` while its earlier Op/CQE is still live (and `(u32::MAX, u32::MAX)` collides with `CANCEL = u64::MAX`, F1) (`mod.rs:380-418`, `ring.rs:42`, `309-319`, `370-374`, `405-459`).
- **Q13: no** — no descriptor is ever closed more than once (`Fd::close` `mem::forget`s self before one `libc::close`, `Fd::drop` closes once, `Abandon::CloseResult` wraps `res >= 0` only for unobserved OpenAt/Accept, and `libc::ftruncate` only borrows `fd.raw()`), but descriptors can be closed zero times (leaked) when `Ring::drain` forgets `self.slots` on enter failure or if F1's `unwrap_or(u32::MAX)` overwrite orphans an in-flight OpenAt/Accept CQE (`fd.rs:34-51`, `ring.rs:156`, `315`, `370`, `504`, `disk.rs:111-112`, `237-248`, `283`, `net.rs:217-221`).
- **Q14: no** — every SQE builder clones an `Rc<Fd>` for each descriptor it names (including `self.rt.root` for OpenAt, MkDirAt, UnlinkAt, RenameAt naming root twice, and Statx) into `Submission.fds` held until CQE arrival, except when `slots.len() > u32::MAX + 1` causes `Ring::submit` (`unwrap_or(u32::MAX)`) to overwrite `slots[u32::MAX].fds` mid-flight (F1) (`disk.rs:58-60`, `111`, `146`, `187-202`, `323-329`, `net.rs:113`, `ring.rs:370`, `394`).
- **Q15: yes** — only Waker vtable calls (wake in `process_completions` and `Abandon::on_complete`, clone/drop in `poll_op`, and drop of `State::Pending(Some(w))` in `abandon`; `Owned` and `Fd` run no user destructors) run while `rt.ring` is mutably borrowed; re-entering submit/`Op::poll`/`Op::drop` panics safely on `rt.ring.borrow_mut()` (`block_on` panics on `rt.running`), and `Ring` updates slot/`in_flight`/`cq.head` state before calling wakers so no memory is freed under the kernel, though a full-SQ waker panic inside `UringRuntime::drop`'s `drop(tasks)` bypasses `Ring::drop` (F4) (`mod.rs:330`, `396`, `413`, `540-546`, `588-593`, `ring.rs:174`, `321-327`, `425`, `447`).

### 4. Tests

1. `uring::tests::cq_overflow_with_empty_sq_does_not_starve_behind_busy_task` (`crates/sys/src/uring/tests.rs:1101`): Submits 2,112 TCP reads (2048 CQ size + 64), flushes the SQ (`submission().is_empty() == true`), closes all peers so 64 completions spill into the kernel's `NODROP` overflow list, and yields 64 times in a busy task.
   - Mutation: None needed — fails on unchanged code (proving F3).
   - Output (exit code 100):
     ```
     thread 'uring::tests::cq_overflow_with_empty_sq_does_not_starve_behind_busy_task' (683) panicked at crates/sys/src/uring/tests.rs:1137:9:
     assertion `left == right` failed: only 2048/2112 reads completed; 64 overflowed CQEs were starved while SQ was empty
       left: 2048
      right: 2112
     Summary [   0.147s] 94 tests run: 92 passed, 2 failed, 0 skipped
     ```
2. `uring::tests::waker_panic_during_full_sq_task_teardown_still_drains_the_ring` (`crates/sys/src/uring/tests.rs:1157`): Spawns 257 (`ENTRIES + 1`) `listener.accept()` tasks plus two external reads with a panicking waker (the first ready to complete), then drops `UringRuntime` inside `catch_unwind` and checks that `rt.ring` was taken and drained.
   - Mutation: None needed — fails on unchanged code (proving F4).
   - Output (exit code 100):
     ```
     thread 'uring::tests::waker_panic_during_full_sq_task_teardown_still_drains_the_ring' (726) panicked at crates/sys/src/uring/tests.rs:371:9:
     waker panicked
     thread 'uring::tests::waker_panic_during_full_sq_task_teardown_still_drains_the_ring' (726) panicked at crates/sys/src/uring/tests.rs:1198:5:
     UringRuntime::drop unwound before taking and draining the ring (in_flight = 258)
     ```
3. `uring::tests::reentrant_waker_and_peer_write_to_forgotten_read_preserve_invariants` (`crates/sys/src/uring/tests.rs:1255`): `mem::forget`s an active 4 KiB socket read while the peer writes 4 KiB into the slot-owned buffer during heap churn; floods 300 file creates (> `ENTRIES`) and drops 150 mid-flight; and triggers a custom `Waker` that re-entrantly submits and drops an `Op` while `rt.ring` is borrowed, verifying completion survival and zero leaked descriptors after shutdown.
   - Unchanged run (exit code 0): `PASS [ 0.013s] (1/1) kars-sys uring::tests::reentrant_waker_and_peer_write_to_forgotten_read_preserve_invariants`; `Summary [ 0.013s] 1 test run: 1 passed, 93 skipped`
   - Mutation (exit code 100, reverted): Replacing `Self::CloseResult if res >= 0 => drop(Fd::new(res)),` with `Self::CloseResult if res >= 0 => {},` at `crates/sys/src/uring/ring.rs:156`:
     ```
     thread 'uring::tests::reentrant_waker_and_peer_write_to_forgotten_read_preserve_invariants' (508) panicked at crates/sys/src/uring/tests.rs:1360:5:
     assertion `left == right` failed: descriptors leaked after shutdown
       left: 154
      right: 4
     Summary [   0.035s] 1 test run: 0 passed, 1 failed, 93 skipped
     ```
4. `buf::tests::shrunk_len_dealloc_layout_and_send_sync_under_miri` (`crates/sys/src/buf.rs:273`): Under Miri, shares `&AlignedBuf` across scoped threads (`Sync`), shrinks `set_len(0)` on a `2 * ALIGN` buffer, sends it to another thread (`Send`), and drops it there to check dealloc layout.
   - Unchanged Miri run (exit code 0): `test buf::tests::shrunk_len_dealloc_layout_and_send_sync_under_miri ... ok`; `test result: ok. 8 passed; 0 failed; 0 ignored; 0 measured; 48 filtered out; finished in 1.37s`
   - Mutation (exit code 1, reverted): Replacing `Self::layout(self.cap)` with `Self::layout(self.len)` at `crates/sys/src/buf.rs:138`:
     ```
     test buf::tests::shrunk_len_dealloc_layout_and_send_sync_under_miri ... error: Undefined Behavior: incorrect layout on deallocation: alloc46503 has size 8192 and alignment 4096, but gave size 0 and alignment 4096
       --> crates/sys/src/buf.rs:138:22
     error: aborting due to 1 previous error
     ```

Test diff against `bbc36c4`:

```diff
diff --git a/crates/sys/src/buf.rs b/crates/sys/src/buf.rs
index 82f867f..32059b7 100644
--- a/crates/sys/src/buf.rs
+++ b/crates/sys/src/buf.rs
@@ -266,4 +266,29 @@ mod tests {
         assert_eq!((e.len(), e.capacity()), (0, 0));
         assert_eq!(e.clone().capacity(), 0);
     }
+
+    /// Exercises `Drop` layout fidelity after `set_len(0)` / unaligned `set_len`,
+    /// and concurrent `Sync` reads + cross-thread `Send` deallocation under Miri.
+    #[test]
+    fn shrunk_len_dealloc_layout_and_send_sync_under_miri() {
+        let mut b = AlignedBuf::zeroed(2 * ALIGN);
+        b.fill(0x5A);
+        b.set_len(3);
+        let shared = &b;
+        std::thread::scope(|s| {
+            let h1 = s.spawn(|| assert_eq!(&**shared, &[0x5A, 0x5A, 0x5A]));
+            let h2 = s.spawn(|| assert_eq!(shared.capacity(), 2 * ALIGN));
+            h1.join().unwrap();
+            h2.join().unwrap();
+        });
+        // Deallocate on another thread while `len == 0` and `cap == 2 * ALIGN`:
+        // `dealloc` must use `cap`, never `len`.
+        b.set_len(0);
+        std::thread::spawn(move || {
+            assert_eq!((b.len(), b.capacity()), (0, 2 * ALIGN));
+            drop(b);
+        })
+        .join()
+        .unwrap();
+    }
 }
diff --git a/crates/sys/src/uring/tests.rs b/crates/sys/src/uring/tests.rs
index b8df7d8..b170547 100644
--- a/crates/sys/src/uring/tests.rs
+++ b/crates/sys/src/uring/tests.rs
@@ -1086,3 +1086,278 @@ fn a_waker_panic_inside_a_full_queue_push_loses_no_slot() {
     drop(guard);
     drop((rfd, wfd));
 }
+
+// ---- adversarial review (lens B: kernel & io_uring) -------------------------
+
+/// Overflows the 2048-entry completion queue (`ENTRIES * 8`) while the
+/// submission queue is empty, then keeps a runnable task yielding. Under
+/// `IORING_FEAT_NODROP`, the kernel holds the excess completions on its
+/// internal overflow list (`IORING_SQ_CQ_OVERFLOW`) and only flushes them
+/// into the shared CQ ring when user space calls `io_uring_enter` with
+/// `IORING_ENTER_GETEVENTS`. `Ring::poll` must still flush those overflowed
+/// completions when `submission().is_empty()` is true, so a busy task cannot
+/// starve already-completed I/O.
+#[test]
+fn cq_overflow_with_empty_sq_does_not_starve_behind_busy_task() {
+    let (rt, _d) = runtime();
+    let env = rt.env();
+    rt.block_on(async move {
+        let cq_cap = (ENTRIES * 8) as usize;
+        let total = cq_cap + 64;
+        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
+        let addr = l.local_addr().unwrap().to_string();
+        let mut streams = Vec::with_capacity(total);
+        let mut peers = Vec::with_capacity(total);
+        for _ in 0..total {
+            let s = env.net().connect(&addr).await.unwrap();
+            let (peer, _) = l.accept().unwrap();
+            streams.push(s);
+            peers.push(peer);
+        }
+        let handles: Vec<_> = streams
+            .into_iter()
+            .map(|s| env.spawn(async move { s.read(vec![0; 8]).await.0 }))
+            .collect();
+        // Let every task poll once and let `Ring::poll` submit all 2112 Recv
+        // SQEs to the kernel, leaving the submission queue empty.
+        yield_now().await;
+        yield_now().await;
+        assert_eq!(env.rt.ring.borrow().as_ref().unwrap().in_flight(), total);
+        // Close all 2112 peers synchronously (plain `close(2)`, no SQEs
+        // pushed). Every `Recv` completes with EOF: 2048 fill the CQ ring and
+        // 64 spill into the kernel's `NODROP` overflow list.
+        drop(peers);
+        std::thread::sleep(Duration::from_millis(30));
+        // A busy task keeps yielding without submitting new SQEs. `run_until`
+        // takes the `ready` branch and calls `Ring::poll` on each turn.
+        for _ in 0..64 {
+            yield_now().await;
+        }
+        let finished = handles.iter().filter(|h| h.is_finished()).count();
+        assert_eq!(
+            finished, total,
+            "only {finished}/{total} reads completed; {} overflowed CQEs were starved while SQ was empty",
+            total - finished
+        );
+        for h in handles {
+            assert_eq!(h.await, Ok(0));
+        }
+    })
+    .unwrap();
+}
+
+/// `UringRuntime::drop` destroys all spawned tasks (`drop(tasks)`) before it
+/// takes `Ring` out of `rt.ring` and enters `Ring::drop`'s `catch_unwind`
+/// drain loop. When more than `ENTRIES` (256) tasks abandon cancellable socket
+/// operations during `drop(tasks)`, the 257th `AsyncCancel` push finds the SQ
+/// full and calls `Ring::enter(0, None)` -> `process_completions()` outside
+/// `catch_unwind`. If a ready completion's waker panics there, `UringRuntime`
+/// must still drain and close the ring before propagating the panic.
+#[test]
+fn waker_panic_during_full_sq_task_teardown_still_drains_the_ring() {
+    let (rt, d) = runtime();
+    let env = rt.env();
+    let e2 = env.clone();
+    let (streams, mut peers, idle_listener) = rt
+        .block_on(async move {
+            let idle = Rc::new(e2.net().listen("127.0.0.1:0").await.unwrap());
+            for _ in 0..=(ENTRIES as usize) {
+                let l = Rc::clone(&idle);
+                e2.spawn(async move {
+                    let _ = l.accept().await;
+                });
+            }
+            let a = pair(&e2).await;
+            let b = pair(&e2).await;
+            e2.sleep(Duration::from_millis(5)).await;
+            (vec![a.0, b.0], vec![a.1, b.1], idle)
+        })
+        .unwrap();
+    let wake = std::sync::Arc::new(PanicWake(AtomicU32::new(0)));
+    let waker = Waker::from(std::sync::Arc::clone(&wake));
+    let mut reads: Vec<_> = streams
+        .iter()
+        .map(|s| Box::pin(s.read(vec![0; 8])))
+        .collect();
+    for read in &mut reads {
+        assert!(
+            read.as_mut()
+                .poll(&mut Context::from_waker(&waker))
+                .is_pending()
+        );
+    }
+    // Flush the two `Recv` SQEs into the kernel, then make the first one
+    // ready so the first `io_uring_enter` during `drop(tasks)` reaps it and
+    // triggers `PanicWake`.
+    rt.rt.ring.borrow_mut().as_mut().unwrap().poll().unwrap();
+    peers[0].write_all(b"x").unwrap();
+    std::thread::sleep(Duration::from_millis(5));
+
+    let dropped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(rt)));
+    assert!(dropped.is_err(), "waker panic must propagate");
+    assert!(
+        env.rt.ring.borrow().is_none(),
+        "UringRuntime::drop unwound before taking and draining the ring (in_flight = {})",
+        env.rt
+            .ring
+            .borrow()
+            .as_ref()
+            .map_or(0, super::ring::Ring::in_flight)
+    );
+    assert_eq!(
+        wake.0.load(Ordering::Relaxed),
+        2,
+        "shutdown drain stopped early before cancelling and reaping the second read"
+    );
+    drop(reads);
+    drop((streams, peers, idle_listener, env, waker, d));
+}
+
+type TestFuture = Pin<Box<dyn Future<Output = ()>>>;
+
+thread_local! {
+    static REENTRANT_SLOT: RefCell<Option<(UringEnv, TestFuture)>> =
+        const { RefCell::new(None) };
+}
+
+/// A waker that re-entrantly touches the runtime while `process_completions`
+/// holds `rt.ring.borrow_mut()` (attempting both a new submission and an `Op`
+/// drop). The `RefCell` borrow check must reject the re-entrant access without
+/// corrupting `in_flight` or leaking descriptors past shutdown.
+struct ReentrantWake {
+    ran: AtomicU32,
+}
+
+impl std::task::Wake for ReentrantWake {
+    fn wake(self: std::sync::Arc<Self>) {
+        self.wake_by_ref();
+    }
+
+    fn wake_by_ref(self: &std::sync::Arc<Self>) {
+        self.ran.fetch_add(1, Ordering::SeqCst);
+        let slot = REENTRANT_SLOT.with(|s| s.borrow_mut().take());
+        if let Some((env, other_op)) = slot {
+            // 1. Try to submit a new operation while `rt.ring` is borrowed.
+            let mut create = pin!(env.disk().create("reentrant"));
+            let r1 = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
+                let _ = poll_once(create.as_mut());
+            }));
+            assert!(r1.is_err(), "re-entrant submit must panic on RefCell borrow");
+            // 2. Drop an in-flight `Op` while `rt.ring` is borrowed; `Op::drop`
+            //    panics at `rt.ring.borrow_mut()`, and that panic unwinds out
+            //    of `wake_by_ref` into `process_completions`.
+            drop(other_op);
+        }
+    }
+}
+
+#[test]
+fn reentrant_waker_and_peer_write_to_forgotten_read_preserve_invariants() {
+    let before = open_fds();
+    let (rt, d) = runtime();
+    let env = rt.env();
+
+    // Part 1: forgotten socket read receives 4 KiB from the peer while heap
+    // allocations churn, plus half-dropped file-open burst across a full SQ.
+    let e2 = env.clone();
+    let (s_forget, mut peer_forget, s_a, mut peer_a, s_b, peer_b) = rt
+        .block_on(async move {
+            let (s1, p1) = pair(&e2).await;
+            let (s2, p2) = pair(&e2).await;
+            let (s3, p3) = pair(&e2).await;
+            (s1, p1, s2, p2, s3, p3)
+        })
+        .unwrap();
+
+    let mut forgotten = Box::pin(s_forget.read(vec![0x11; ALIGN]));
+    assert!(poll_once(forgotten.as_mut()).is_pending());
+    rt.rt.ring.borrow_mut().as_mut().unwrap().poll().unwrap();
+    std::mem::forget(forgotten);
+    // Peer writes 4 KiB into the forgotten future's buffer while it is owned
+    // solely by the ring slot; stream read claim stays locked.
+    peer_forget.write_all(&[0xAB; ALIGN]).unwrap();
+    let churn: Vec<Vec<u8>> = (0..64).map(|i| vec![u8::try_from(i).unwrap(); ALIGN]).collect();
+    assert!(matches!(
+        poll_once(pin!(s_forget.read(vec![0; 8]))),
+        Poll::Ready((Err(SysError::InvalidInput(_)), _))
+    ));
+    drop(churn);
+
+    // Flood 300 file creates (> ENTRIES = 256) and drop half mid-flight.
+    let mut opens: Vec<_> = (0..300)
+        .map(|i| {
+            let disk = env.disk().clone();
+            Box::pin(async move { disk.create(&format!("flood-{i}")).await })
+        })
+        .collect();
+    for o in &mut opens {
+        let _ = poll_once(o.as_mut());
+    }
+    let kept = opens.split_off(150);
+    drop(opens);
+    let e3 = env.clone();
+    rt.block_on(async move {
+        for k in kept {
+            let id = k.await.unwrap();
+            e3.disk().close(id).await.unwrap();
+        }
+    })
+    .unwrap();
+
+    // Part 2: re-entrant waker called while `rt.ring` is mutably borrowed in
+    // `process_completions`.
+    let e_wake = env.clone();
+    let mut other_read: Pin<Box<dyn Future<Output = ()>>> = Box::pin(async move {
+        let _ = s_b.read(vec![0; 8]).await;
+    });
+    assert!(
+        other_read
+            .as_mut()
+            .poll(&mut Context::from_waker(Waker::noop()))
+            .is_pending()
+    );
+    REENTRANT_SLOT.with(|s| *s.borrow_mut() = Some((e_wake, other_read)));
+
+    let reentrant = std::sync::Arc::new(ReentrantWake {
+        ran: AtomicU32::new(0),
+    });
+    let waker = Waker::from(std::sync::Arc::clone(&reentrant));
+    let mut read_a = Box::pin(s_a.read(vec![0; 8]));
+    assert!(
+        read_a
+            .as_mut()
+            .poll(&mut Context::from_waker(&waker))
+            .is_pending()
+    );
+    rt.rt.ring.borrow_mut().as_mut().unwrap().poll().unwrap();
+    peer_a.write_all(b"hi").unwrap();
+    std::thread::sleep(Duration::from_millis(5));
+    let poll_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
+        rt.rt.ring.borrow_mut().as_mut().unwrap().poll().unwrap();
+    }));
+    assert!(poll_res.is_err(), "re-entrant Op::drop must panic");
+    assert_eq!(reentrant.ran.load(Ordering::SeqCst), 1);
+
+    // Even after the re-entrant waker panic, `read_a` transitioned cleanly to
+    // `Done` and `drop(rt)` drains `other_read` + `forgotten` and closes every fd.
+    let (res_a, buf_a) = match poll_once(read_a.as_mut()) {
+        Poll::Ready(out) => out,
+        Poll::Pending => panic!("read_a completion was lost when its waker panicked"),
+    };
+    assert_eq!(&buf_a[..res_a.unwrap()], b"hi");
+
+    drop(read_a);
+    drop(rt);
+    drop((
+        s_forget,
+        peer_forget,
+        s_a,
+        peer_a,
+        peer_b,
+        env,
+        waker,
+        reentrant,
+        d,
+    ));
+    assert_eq!(open_fds(), before, "descriptors leaked after shutdown");
+}
```

### 5. Earlier audit

Evaluating `docs/review/audits/2026-12-11-unsafe-audit.md:9-14`:

- **Audit F1** (`Ring::drop` panic unwind during drain): Partially correct. `Ring::drop` itself (`ring.rs:550-566`) is sound — it loops `catch_unwind(|| self.drain())` until `in_flight == 0` and `mem::forget`s extra panic payloads so a panicking payload destructor cannot escape `Ring::drop`. However, `UringRuntime::drop` (`mod.rs:588-593`) still runs `drop(tasks)` outside `catch_unwind` before taking `rt.ring`, leaving the full-SQ cancel-flush waker panic (and task destructor panic) hole in our F4.
- **Audit F2** (`release` half-released slot & `BorrowMutError` on waker re-entrancy): Correct. `release` (`ring.rs:529-537`) moves `owned`, `on_abandon`, and `fds` into locals and marks `State::Free` before running `on_complete`, and `Ring::submit` (`ring.rs:358-389`) keeps `index` on `self.free` across `push`.
- **Audit F3** (`mem::forget` leaks until runtime drop): Incomplete. `Op` holding `Weak<Runtime>` and `drain` releasing `State::Done` slots work for bounded leaks, but the audit missed > `u32::MAX` forgotten `State::Done` slots overflowing `u32::try_from(self.slots.len() - 1).unwrap_or(u32::MAX)` and overwriting an active `slots[u32::MAX]` (our F1).
- **Audit F4** (`Box` Stacked Borrows retag deferred to Phase 1 via `// SAFETY:` comments): Incorrect. Documenting UB in a `// SAFETY:` comment does not make the code sound; the comment's claim that "no Rust access is affected" is false for `statx` (where the kernel mutates `*stat` through a retag-invalidated pointer and Rust reads `*stat` through the `Unique` `Box`), and `CString` (`Box<[u8]>`) in `Path`/`Paths` suffers the same retag without even carrying a comment in `disk.rs` (our F2).
- **Audit F5** (`AlignedBuf::zeroed` rounding overflow): Correct. `size.checked_next_multiple_of(ALIGN)` (`buf.rs:61`) and `Layout::from_size_align` (`buf.rs:92`) prevent wraparound regardless of caller overflow-checks.
- **Audit F6** (Comments promising more than code): Incomplete. `SysError::Poisoned` (`error.rs:33-35`), `UringRuntime`'s busy-poll/shutdown docs (`mod.rs:65-67`, `mod.rs:452-455`), and D6's `check_range` claim remain out of sync with the implementation (our F3–F6).

### 6. Limits

- **No Miri or AddressSanitizer on uring:** Miri cannot execute io_uring syscalls, and the pinned test container (`docker/test.sh`) carries stable Rust 1.98.1 without nightly rust-src for `-Zsanitizer=address`.
- **No runtime execution of F1 (> 2^32 slots) or u32 generation wraparound:** Growing `Ring.slots` to `u32::MAX as usize + 2` requires ~380 GiB of memory, and wrapping a single slot's u32 generation requires 2^32 sequential ring round-trips; both were verified by code trace rather than live execution.
- **Kernel `GFP_ATOMIC` OOM on CQ overflow and pre-6.9 kernel `IORING_OP_FTRUNCATE` absence:** The container runs Linux 7.0.12-linuxkit (where `IORING_OP_FTRUNCATE` is supported; the `libc::ftruncate` fallback is only exercised via the `ring_ftruncate` toggle). If extreme kernel memory pressure caused `kmalloc(GFP_ATOMIC)` for an overflowed CQE to fail, the kernel would increment `cq.overflow` and drop the CQE (`Ring` never checks `cq.overflow()`, so drain would block forever rather than free memory early).
- **Rule 1 confirmation:** Confirmed. Before writing Items 1–4 in full, I read only the code (and io-uring 0.7.17 dependency source), `docs/review/unsafe-s4.md`, and D6 lines 172–228 of `docs/design/04-phase-0-decisions.md:172-228`. I read `docs/review/audits/2026-12-11-unsafe-audit.md` only after Items 1–4 were written, and I never read `docs/review/reports/`, the "Unsafe audit" section of D6, or git history (`git log`/`git show`).
