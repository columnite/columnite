# S4 review, lens B (Linux I/O and the kernel)

- **Reviewer:** Claude Opus 5.5, fresh agent session started with the verbatim prompt
- **Author model:** Claude Opus 5.5
- **Reviewed commit:** `052de3d`, in its own worktree
- **Prompt commit:** `052de3d`
- **Verdict:** `reject` (one soundness issue, the same as lens A's F1)

This is the report as delivered, condensed. The tests the maintainer kept are now in the
repository: `a_queued_read_never_reaches_a_reused_descriptor` in `uring/tests.rs` and
`rounding_overflow_never_yields_a_short_buffer` in `buf.rs`. This review's F1 and F2 tests
duplicate lens A's, which are kept instead.

## 1. Verdict

**reject.** In unwinding builds, safe code can make `Drop for Ring` unwind before the drain
finishes: the ring descriptor closes and the slots are freed while operations are in flight.
A second test shows a descriptor leak after `mem::forget`. Ownership, descriptors and
generations are otherwise sound, by trace and by test.

## 2. Findings

### F1. Soundness: a panic payload whose destructor panics cuts the drain short

- **Location:** `ring.rs:543-547`.
- **Scenario:**
  1. Three reads are pending, each with a waker that panics with a `Bomb` payload.
  2. The second caught payload is dropped by `get_or_insert`, outside `catch_unwind`.
  3. Its panic unwinds out of `Ring::drop`.
  4. The drop then closes `uring` and frees `slots` while `in_flight > 0`.
- **Harm:** an operation that cannot be cancelled once issued (an O_DIRECT read or write, or
  `fsync`) can write into freed memory. `io_ring_exit_work` runs asynchronously after `close()`.
- **Evidence:** the test fails on the unchanged code: 2 of 3 completions processed.
- **Fix:** keep the first payload and `mem::forget` every later one. Checked by the reviewer:
  the test passes with this change, which was then reverted.
- **Defence in depth:** `ManuallyDrop` for `uring` and `slots`.

### F2. Leak: a forgotten operation leaks the data directory and every open file

- **Location:** `mod.rs:376`, `337`.
- **Problem:** `Op` holds `Rc<Runtime>`, so `Runtime` is never dropped. The docs at
  `mod.rs:448-451`, `fd.rs:10-12` and D6 say otherwise.
- **Evidence:** the test fails (5 open descriptors instead of 4). The leaked one is the data
  directory.
- **Fix:** `Weak<Runtime>` in `Op`, or close `root` and `files` explicitly.

### F3. Robustness: `Op::drop` on a ring that is already borrowed skips `abandon`

- **Location:** `mod.rs:403`.
- **Scenario:** a waker or destructor drops a read future while the ring is borrowed.
  `borrow_mut` then panics before `abandon` runs.
- **Consequences:** memory stays alive, so this is not unsound. But `abandoned_read` is never
  set, and the next read can submit a second `Recv`.
- **Fix:** use `try_borrow_mut` with a list of abandons to process later.

### F4. Doc and latent issues

- **a)** The Stacked Borrows retag of `Box<statx>` and `Box<SockAddr>` is a known gap. The
  reviewer agrees with the Phase 1 plan to use `Box::into_raw`.
- **b)** `buf.rs:61` casts an integer to a pointer. Use `without_provenance`.
- **c)** `IORING_REGISTER_RESTRICTIONS` does not cover:
  - the arguments of allowed opcodes;
  - `io_uring_enter` flags;
  - CQEs that another ring posts into this one through `MSG_RING`. `process_completions`
    trusts every CQE.

  Exploiting this needs code inside the process. The Security text should say so.
- **d)** O_DIRECT alignment is fixed at 4 KiB. It could be read from `statx`
  (`stx_dio_*_align`).
- **e)** Liveness: a CQE dropped under `NODROP` (`EBADR`), or an operation that never finishes,
  makes the drain hang or leak. That is safe, but `Drop` can block.

## 3. Answers

- **Q1: yes.** `cap` is set only in `zeroed`, and `Drop` uses `layout(self.cap)`
  (`buf.rs:58,74,132`). `clone` keeps the capacity (`buf.rs:139`).
- **Q2: sound.** The pointer is dangling but aligned, with `len = cap = 0`, and `Drop` skips
  `dealloc` (`buf.rs:59-66,130`). Sent to the kernel, the SQE has length 0. See F4b.
- **Q3: no.** `set_len` asserts the bound (`buf.rs:102`). The rounding overflow panics because
  `overflow-checks = true` in every profile (`Cargo.toml:76,80`).
- **Q4: yes.** No interior mutability, and the buffer is uniquely owned (`buf.rs:32-36,114`).
- **Q5: yes.** For every opcode the SQE pointers and lengths are backed by an `Owned` variant
  and the fds the slot holds. Per opcode: `disk.rs:104-111,126-149,173-187,215,270-328` and
  `net.rs:69-74,169,201-207,298-299,324-325`. `statx` is 256 bytes in libc 0.2.191, which
  matches the kernel copy.
- **Q6: yes.** Every `Owned` variant is on the heap. `slots.push` moves only the handles
  (`ring.rs:75-90,360`).
- **Q7: yes, except F1.** Every path that takes the memory out or frees the slot runs after the
  CQE, or before the push succeeded (`ring.rs:377-380,405-412,443-447,329-332,501-512`).
- **Q8: yes.** The slot becomes `Abandoned` and is freed at its CQE. Network operations are
  cancelled. A future that is never polled never submits (`mod.rs:356-363,400-407`,
  `ring.rs:436-441`).
- **Q9: memory yes, descriptors no (F2).**
- **Q10: no, because of F1.** Normal shutdown is correct, and `enter` errors leak the slots.
  No completion is processed twice: io-uring 0.7.17 advances `head` in `pop` and stores it on
  drop (`cqueue.rs:274-288`).
- **Q11: yes.** No multishot or zero-copy operations, and SQE flags are forbidden by the
  restrictions. `CANCEL` cannot collide with a slot key.
- **Q12: yes, safe.** A slot is freed only after its CQE, and a key cannot outlive its
  operation (`mod.rs:393-395`). A wrap needs 2^32 reuses while no stale key or CQE exists.
- **Q13: yes.** See `fd.rs:34-51`, `ring.rs:157` and `disk.rs:283`.
- **Q14: yes.** The slot keeps `sub.fds` until it is released (`ring.rs:385,408,527`), and the
  `*at` calls hold the root fd (`disk.rs:58-60,111,202`). Tested with descriptor-number reuse.
- **Q15: robustness, not soundness, except F1 and F3.** User code runs inside `poll_op`,
  `process_completions`, `on_complete` and `release`. Calling back into the runtime panics with
  `BorrowMutError`.

## 4. Tests

| Test | Unchanged code | Mutation or fix check |
| --- | --- | --- |
| payload destructor cuts the drain short (F1) | FAIL, `left: 2 right: 3` | passes with the F1 fix |
| queued read never reaches a reused descriptor | PASS | `disk.rs:187` drops the fd from the slot: FAIL "stale read hit the new file" |
| forgotten read leaks no descriptor (F2) | FAIL, `left: 5 right: 4` | — |
| rounding overflow never yields a short buffer | PASS, on Linux and under Miri | `buf.rs:58` changed to `wrapping_mul`: FAIL "gave capacity 0" |

The final full Linux run on the unchanged code ran 87 tests: 85 passed, 2 failed (F1 and F2),
exit 100. Miri on `buf::`: 6 passed, with a provenance warning at `buf.rs:61`.

## 5. Earlier audit

Not done. The permission system blocked the read of `docs/review/audits/` after the findings
were written, and the reviewer did not work around the block.

## 6. Limits

- **ASan:** not run.
- **F1 not observed end to end:** no actual kernel write after free was observed for F1.
- **Not checked:**
  - whether `EBADR` stays set;
  - whether `MSG_RING` injection works in practice;
  - the kernel version of the Docker VM;
  - behaviour after `fork()`.
- **Rule 1:** followed. Before writing the findings, the reviewer read only the code,
  `docs/review/unsafe-s4.md` and D6 lines 172–221.
