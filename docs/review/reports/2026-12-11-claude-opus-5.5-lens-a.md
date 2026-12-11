# S4 review, lens A (Rust memory model)

- **Reviewer:** Claude Opus 5.5, a fresh agent session started with the verbatim prompt
- **Author model:** Claude Opus 5.5
- **Reviewed commit:** `c685a9a`, in its own worktree
- **Prompt commit:** `c685a9a`
- **Verdict:** `reject` (one soundness issue)

The report is reproduced as delivered, except that the test diff is left out. The tests are
now in the repository under the same names (`buf.rs`, `uring/tests.rs`).

## 1. Verdict

**reject.** One soundness issue: in unwinding builds (`dev`, `test`, `sim`), safe code can make a
panic escape `Ring::drop` before the drain finished, so the ring is closed and slot memory is
freed while operations may still be in flight. A test that fails on the unchanged code shows
it. `release` (`panic = "abort"`) is not affected. The review also found a descriptor leak that
contradicts the docs, and a strict-provenance nit.

## 2. Findings

### F1 (soundness): a panic payload whose destructor panics escapes `Ring::drop`

- **Location:** `crates/sys/src/uring/ring.rs:543-547`. Field order at `ring.rs:211-216`:
  `uring` drops before `slots`.
- **Scenario:**
  1. Two in-flight receives are polled with a waker that calls
     `std::panic::panic_any(Bomb)`, where `Bomb`'s `Drop` panics.
  2. The runtime is dropped. The first waker panic is caught and kept in `first_panic`.
  3. The second waker panic is also caught, but `first_panic.get_or_insert(panic)` drops the
     new payload, and `Bomb::drop` panics.
  4. That panic is outside any `catch_unwind`, so it unwinds out of `Ring::drop` while
     `in_flight > 0`.
  5. The fields then drop. First `uring`: the ring descriptor closes and the rings are
     unmapped. Then `slots`: buffers, `Vec`s and `Box`es are freed, and the `Rc<Fd>`s of
     unprocessed operations are dropped.
  6. The kernel tears the ring down asynchronously after the close. An in-flight O_DIRECT read
     or receive can therefore write into freed memory.
- **Evidence:** `a_panicking_panic_payload_does_not_escape_the_drain` fails on the unchanged
  code: the third operation's waker was never woken (left 0, right 1). The panic "panic payload
  destructor panicked" escapes the drop.
  - Limit: in this run all cancellations had already posted their CQEs. The test therefore
    proves that the drain stopped early and the slots were freed unprocessed. It does not show
    an actual kernel write into freed memory.
- **Fix:** do not drop a later payload inside the loop: keep the first payload and
  `mem::forget` any later one. With that one-line change, the test passes.

### F2 (leak / doc): a forgotten operation leaks the runtime's shared state, the data-directory descriptor and every registered file

- **Location:** `mod.rs:376`, where `Op` holds an `Rc<Runtime>`. The docs at `mod.rs:448-451` and
  `fd.rs:9-12` say otherwise.
- **Scenario:** poll `s.read(..)` once, `mem::forget` it, then drop the runtime and every
  handle. The `Rc<Runtime>` that `Op` holds keeps `Runtime` alive, so `root` and the `files` map
  stay open.
- **Evidence:** `a_forgotten_read_does_not_leak_descriptors_past_shutdown` fails (left 5,
  right 4). The leaked descriptor is the data directory.
- **Severity:** a leak, not a memory-safety issue. The ring is taken out explicitly in
  `UringRuntime::drop`.
- **Fix:** make `Op` hold `Weak<Runtime>`, or clear `files` on drop, and correct the docs.

### F3 (robustness): `AlignedBuf::zeroed(0)` makes a pointer from an integer

- **Location:** `buf.rs:61`.
- **Problem:** `ALIGN as *mut u8` is an integer-to-pointer cast. `-Zmiri-strict-provenance`
  rejects it.
- **Severity:** not UB today, because zero-size accesses need no provenance.
- **Fix:** `ptr::without_provenance_mut(ALIGN)`.

### F4 (robustness): a panic inside `Ring::submit` loses a slot index

- **Location:** `ring.rs:357-380`.
- **Scenario:** with the queue full, `push` calls `enter`, which calls
  `process_completions`. A panicking waker there unwinds after the index was popped from the
  free list and before it is returned.
- **Severity:** memory-safe. Only one slab entry leaks.
- **Fix:** return the index to the free list on unwind.

### F5 (doc): the Stacked Borrows retag gap covers `CString` as well

- **Location:** `disk.rs:104`, `215`, `314`, `328`. The SAFETY comment at `disk.rs:108` does not
  mention it.
- **Problem:** a `CString` (a `Box<[u8]>` inside) is retagged when it moves into the slot,
  exactly like `Box<statx>` and `Box<SockAddr>`. That affects every `*at` path.
- **Severity:** no miscompilation path was found.
- **Fix:** covered by the Phase 1 item for raw allocations. The docs should say so.

## 3. Answers

- **Q1: yes.** Allocation and deallocation both use `layout(cap)` (`buf.rs:68-70`, `132`). `cap`
  is written only in `zeroed`. Miri catches the `layout(len)` mutation.
- **Q2: sound.** The zero-capacity buffer has a dangling aligned pointer and skips `dealloc`
  (`buf.rs:59-66`, `130`). See F3 for provenance.
- **Q3: no.** `set_len` asserts `len <= cap` (`buf.rs:102`), and the fields are private.
- **Q4: yes.** No interior mutability, and the buffer is uniquely owned (`buf.rs:114-118`).
- **Q5: yes.** Every SQE pointer points into heap memory owned by the slot: `AlignedBuf`,
  `Vec`, `CString`, `Box<statx>`, `Box<SockAddr>`. Accept passes null pointers. Lengths are
  bounded by `MAX_IO` (`disk.rs:173-183`, `net.rs:298-299`, `324-325`, `61-74`, `203-204`).
- **Q6: yes,** in the concrete machine. A Miri test that moves an `AlignedBuf` through a
  reallocating `Vec` passes under Stacked Borrows and Tree Borrows. See F5 for the model gap.
- **Q7: no, except for F1.** Every path that frees a slot runs after its CQE, or before the
  entry was queued, or leaks. The exception is the unwinding drop in F1.
- **Q8: memory-safe.** The slot is marked `Abandoned` and cancelled, the completion releases
  it, and a late descriptor is closed (`ring.rs:436-441`, `329-331`, `157`).
- **Q9: memory-safe, but it leaks (F2).**
- **Q10:** a normal shutdown is sound. A failed `enter` forgets the slots, which leaks their
  descriptors. Panics are retried, and the CQ head is stored on drop (io-uring 0.7.17,
  `cqueue.rs:284-288`), so no completion is processed twice. However, the payload drop in F1
  escapes.
- **Q11: yes.** No multishot and no zero-copy. `Send` and `Accept` set only plain flags, so
  each operation posts one CQE (`net.rs:326`, `206`; `ring.rs:309`, `333-334`).
- **Q12: unsure, probably no.** A slot is reused only after its `Op` saw `Done` or was dropped.
  A generation wrap would need 2³² reuses while a cancel is still queued, and that cancel is
  submitted at the next `enter`.
- **Q13: yes.** `Fd::close` and `Drop` close once each. `UringDisk::close` closes only when it
  holds the only reference. `CloseResult` applies only when the `Op` is gone
  (`fd.rs:34-50`, `disk.rs:244-246`, `ring.rs:157`).
- **Q14: yes.** Every SQE's descriptor is in `sub.fds`, and the root outlives the ring by field
  order (`disk.rs:58-60`, `111`, `187`, `195`, `202`; `net.rs:113`; `mod.rs:212`, `222`).
- **Q15:** wakers, `on_complete`, waker drops in `poll_op`, and `Rc` destructors all run while
  the ring is borrowed. A re-entrant call panics with `BorrowMutError`, which is memory-safe.
  A panic there is safe except during the drain (F1) and inside `submit` (F4).

## 4. Tests

- `buf::tests::raw_pointer_survives_moves_and_shrunk_len` (Miri):
  - Passes under Stacked Borrows and Tree Borrows.
  - Mutation `buf.rs:132` `layout(self.cap)` → `layout(self.len)`: Miri reports "Undefined
    Behavior: incorrect layout on deallocation".
- `uring::tests::a_panicking_panic_payload_does_not_escape_the_drain`:
  - Fails on the unchanged code.
  - Passes with the one-line F1 fix.
- `uring::tests::a_forgotten_read_does_not_leak_descriptors_past_shutdown`: fails on the
  unchanged code.
- Full run, `KARS_TARGET_VOLUME=kars-target-lens-a sh docker/test.sh cargo nextest run -p kars-sys
  --no-fail-fast`: 86 tests run, 84 passed, 2 failed (the two above), `EXIT=100`.

## 5. Earlier audit

Not done. The permission system denied reading `docs/review/audits/` after the findings were
written, and the reviewer did not try another way.

## 6. Limits

- **No kernel write into freed memory was shown:** the cancellations completed before the
  unwind. ASan was not run.
- **The `Box`/`CString` retag consequences are reasoning, not tool output:** Miri cannot run
  the uring code.
- **The behaviour when `NODROP` overflow allocation fails was not checked.** That case would
  hang the drain, which is not UB.
- **Rule 1 followed:** the reviewer read only the code, `docs/review/unsafe-s4.md` and D6
  lines 172–219. It made no commits and did not change the code under review.
