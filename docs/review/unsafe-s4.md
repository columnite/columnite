# Rule S4 review: `unsafe` code in `kars-sys`

Rule S4 says code an agent wrote that touches `unsafe` needs **two human reviews**, by people
other than the author. Every `unsafe` in the workspace was written by an agent and is in
`kars-sys`. This page is the reviewer's brief: what to read, which questions to answer, how to
try to break the code, and where to record the result.

Reviews by AI agents (the EGM reviews in decision D6 and the audit below) do not count toward
S4. They are listed so the human reviewers know what was already checked, not so they skip it.

## Who should review

- **Reviewer A, Rust memory model.** Is comfortable with raw pointers, `Layout`, `Send`/`Sync`,
  drop order, and what a dropped or forgotten future can leave behind.
- **Reviewer B, Linux I/O.** Knows io_uring semantics: when the kernel reads SQE pointers, when
  it writes buffers, what cancellation does and does not guarantee, and how descriptors are reused.

One person may cover both areas. S4 still needs two separate approvals.

## Scope

| File | What its `unsafe` does |
| --- | --- |
| `crates/sys/src/buf.rs` | `AlignedBuf`: aligned `alloc_zeroed` and `dealloc`, `Deref`/`DerefMut` over raw parts, `Send`/`Sync` impls |
| `crates/sys/src/uring/ring.rs` | Pushes SQEs whose pointers refer to memory owned by a slot; cancels; drains on drop |
| `crates/sys/src/uring/mod.rs` | `Runtime::submit` and `run` forward the contract; `getrandom` for the seed |
| `crates/sys/src/uring/disk.rs` | Builds file SQEs (`openat`, `read`, `write`, `statx`, …); `ftruncate` fallback |
| `crates/sys/src/uring/net.rs` | Builds socket SQEs; `socket`, `setsockopt` |
| `crates/sys/src/uring/fd.rs` | `close` on drop and on explicit close |

To list every site: `grep -rn 'unsafe' crates/sys/src --include='*.rs' | grep -v tests.rs`.

The safe code these sites depend on is part of the review too: the slot state machine in
`ring.rs` (`submit`, `poll_op`, `abandon`, `process_completions`, `release`, `drain`), the `Op`
future and its `Drop` in `mod.rs`, and the `Owned` enum. Unsound code is often safe code
that breaks an invariant an `unsafe` block relies on.

Use `git log --format='%h %s' -- crates/sys/src/buf.rs crates/sys/src/uring` to list the commits
to review. Record the commit you reviewed (see "Recording the result").

## Preparation (about 30 minutes)

1. Read decision D6 in `docs/design/04-phase-0-decisions.md`, from "Safety invariants" through
   "C2 substitute". These are the claims you are checking.
2. Run the tests yourself instead of relying on the gate report:

   ```sh
   sh docker/test.sh                                    # full Linux suite incl. the uring tests
   cargo +nightly miri test -p kars-sys --lib buf::     # AlignedBuf under Miri
   cargo clippy -p kars-sys --all-targets -- -D warnings  # SAFETY comments are enforced
   ```

   `undocumented_unsafe_blocks` and `multiple_unsafe_ops_per_block` are `deny` in the workspace,
   so every `unsafe` block holds exactly one unsafe operation and carries a `// SAFETY:` comment.
3. Know which builds unwind. `release` uses `panic = "abort"`; the `dev`, `test` and `sim`
   profiles unwind. A bug that needs a panic to unwind is therefore real in tests and in the
   simulator, but in production it turns into an abort.

## Questions to answer

For each question, record yes, no or unsure, with a short reason. An "unsure" answer is a
valid result. It becomes an issue to resolve, not a reason to block the review.

### `AlignedBuf` (`buf.rs`)

1. Does every allocation use the same `Layout` that is later passed to `dealloc`, including
   after `set_len` and `clone`?
2. Is the zero-capacity case right? It must never `dealloc` a pointer that was not allocated.
3. Is `len <= cap` upheld by every safe method, so that `from_raw_parts` never covers more than
   the allocation?
4. Are `Send` and `Sync` justified? The buffer has no interior mutability.

### Memory handed to the kernel (`ring.rs`, `disk.rs`, `net.rs`)

5. **Ownership.** For every SQE builder in `disk.rs` and `net.rs`, does each pointer in the
   entry point into the `Owned` value passed with it, or into `'static` memory? Check the
   lengths too. A pointer into a stack local, or a length longer than the buffer, is a bug.
6. **Address stability.** Is every `Owned` variant's pointee on the heap, so that moving the
   value into the slot leaves the address in the SQE unchanged? (`AlignedBuf`, `Vec<u8>`,
   `CString`, `Box<…>`.) Can anything reallocate a `Vec` while it is in flight?
7. **Lifetime.** Is a slot's `owned` released only after its completion has been processed?
   Trace every path that writes `slot.owned` or frees a slot: `poll_op` (`Done`), `abandon`
   (`Done`), `release` (from a completion or the drain), and the error path in `submit`.
8. **Dropped future.** If an `Op` is dropped while `Pending`, the slot must stay alive until the
   completion arrives. Check `Op::drop` and `Ring::abandon`.
9. **Forgotten future.** If an `Op` is passed to `mem::forget`, the slot stays `Pending` until
   the runtime drops. Is that only a leak, with no memory freed under the kernel?
10. **Runtime drop.** `Ring::drain` cancels everything in flight and waits for it. If
    `io_uring_enter` fails during the drain, the slots are leaked on purpose, never freed. If a
    waker or destructor panics during the drain, `Drop for Ring` resumes the drain until it
    finishes and then re-raises the first panic. Is there any path where the `IoUring` (and so
    the mapped rings) or the slots are dropped while the kernel still holds a pointer into slot
    memory? Does every panic point leave the slot consistent, so that resuming never processes
    a completion twice (`process_completions`, and `release`, which frees the slot before its
    rule runs)?
11. **One completion per slot.** The code assumes exactly one CQE per submission. Check that no
    opcode in `OPCODES` can post two: no multishot, no `SEND_ZC`, and `IOSQE_CQE_SKIP_SUCCESS`
    is never set.
12. **Generations.** Can a completion for an old generation ever touch a reused slot? Consider
    a `u32` generation wrapping while an old key is still held by a future that was forgotten.

### Descriptors (`fd.rs`, slots)

13. Is every descriptor closed exactly once? Check `Fd::close`, `Fd::drop`, `CloseResult` and
    the `ftruncate` fallback.
14. Does each SQE hold an `Rc<Fd>` for every descriptor it names, so the fd number cannot be
    closed and reused while the operation is in flight? Include the data-directory fd used by
    the `*at` calls.

### Re-entrancy

15. `process_completions` calls `Waker::wake` and drops values (`Rc<Fd>`, `StreamState`,
    buffers) while the ring's `RefCell` is mutably borrowed. Can any of those drops or wakes
    re-enter the ring? That would be a `BorrowMutError` panic, or worse, a slot freed twice.

## How to try to break it

Write the attempts as tests in `crates/sys/src/uring/tests.rs` and run them with
`sh docker/test.sh`. A failing test you add is the most useful thing a review can produce.
Some starting points:

- Submit a large `read` on a socket, poll it once, `mem::forget` the future, have the peer send
  data, then drop the runtime. Compare the fd count before and after; this should leak only.
- Drop a future between `submit` and the first `poll`.
- Fill the submission queue (`ENTRIES`) and the completion queue at the same time, then drop
  half of the futures.
- Close a file with `close` while a `read` on it is in flight, then open a new file and check
  that it does not receive the stale read.
- Run the suite under AddressSanitizer (needs a nightly toolchain with `rust-src` in the
  container; not part of `docker/test.sh` yet): `RUSTFLAGS=-Zsanitizer=address cargo +nightly
  test -Zbuild-std --target aarch64-unknown-linux-gnu -p kars-sys`. ASan has blind spots of its
  own: it does not see the kernel's writes directly. It does catch a buffer that is freed and
  then reused by Rust code while still in flight.

## Known, accepted gaps

These are recorded in D6. They are not findings, but a reviewer may challenge them:

- **No Miri for `uring`.** Miri cannot run system calls. The C2 substitute is the shared
  contract suite, the drop and cancellation tests, and `/proc/self/fd` leak checks.
- **Stacked Borrows retag.** Moving a `Box` into a slot formally invalidates the pointer taken
  before the move. Only the kernel uses that pointer, but no tool checks it. Phase 1 moves
  kernel-shared memory to raw allocations.
- **Symbolic links inside the data directory are followed** until Phase 1 uses `openat2` with
  `RESOLVE_BENEATH`, so the data directory must be trusted.

## Agent audit already done

An independent agent audit of these files ran on 2026-12-11, before the human reviews. Its
findings and how each was handled are in the section below. Check that the fixes are right
rather than assuming they are.

| # | Finding | Severity | Handling |
| --- | --- | --- | --- |
| F1 | A waker or destructor that panics during the shutdown drain unwound out of `Ring::drop`: the ring closed, then the slots were freed while the kernel could still write into them | Soundness (unwinding builds) | Fixed: the drain resumes after a panic and re-raises it afterwards; `release` frees the slot before its rule runs. Test: `a_panicking_waker_does_not_stop_the_shutdown_drain` |
| F2 | A panic inside `release` left a half-released slot; a waker that touches the runtime panics with `BorrowMutError` | Robustness | `release` reordered; the waker rule is documented in `ring.rs`. Running wakers after the borrow is a Phase 1 item |
| F3 | A `mem::forget` of an operation future keeps its buffer, descriptor and stream claim until the runtime drops | Leak, not UB | Documented on `Fd` and `UringRuntime` and in D6 |
| F4 | Raw pointers into a `Box` (`statx`, `connect`) are taken before the box moves into the slot (Stacked Borrows retag) | Model question | SAFETY comments extended; raw allocations are a Phase 1 item (D6) |
| F5 | `AlignedBuf::zeroed` could wrap when rounding a size near `usize::MAX` | None | Not a bug: `overflow-checks = true` in every profile panics first |
| F6 | Comments promised more than the code did | Doc | Corrected |

The EGM review of the F1 fix and the choices it made are recorded in D6 under "Unsafe audit".

## Recording the result

Each reviewer adds one row, in a commit or pull request of their own. Findings go into issues
(or a list in the pull request), linked from the row. The S4 requirement is met when there are
two `approve` rows for the same commit, or for a later commit whose `unsafe` diff the
reviewers have also seen.

| Reviewer | Area | Commit reviewed | Date | Verdict | Findings |
| --- | --- | --- | --- | --- | --- |
| | | | | | |

Verdict is one of `approve`, `approve with findings` (no soundness issue; the findings are
follow-ups) or `reject` (a soundness issue was found). Once the repository is on GitHub, a
`CODEOWNERS` entry for `crates/sys/` that names both reviewers makes the rule enforced instead
of remembered.
