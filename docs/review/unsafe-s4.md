# Review brief: `unsafe` code in `columnite-sys`

This is the brief for the two independent reviews that rule S4 requires. The rules for those
reviews are in [ADR 0015](../adr/0015-s4-independent-agent-reviews.md). Reviewers get the
[prompt](unsafe-review-prompt.md), which points here, and results go to the
[sign-off record](reports/README.md). This page says what to read, which questions to answer,
how to try to break the code, and which gaps are already known.

## Scope

| File | What its `unsafe` does |
| --- | --- |
| `crates/sys/src/buf.rs` | `AlignedBuf`: aligned `alloc_zeroed` and `dealloc`, `Deref`/`DerefMut` over raw parts, `Send`/`Sync` impls |
| `crates/sys/src/uring/ring.rs` | Pushes SQEs whose pointers refer to memory owned by a slot; cancels; drains on drop |
| `crates/sys/src/uring/mod.rs` | `Runtime::submit` and `run` forward the contract; `getrandom` for the seed |
| `crates/sys/src/uring/disk.rs` | Builds file SQEs (`openat2`, `read`, `write`, `statx`, …); `ftruncate` fallback |
| `crates/sys/src/uring/net.rs` | Builds socket SQEs; `socket`, `setsockopt` |
| `crates/sys/src/uring/fd.rs` | `close` on drop and on explicit close |

To list every site, run `grep -rn 'unsafe' crates/sys/src --include='*.rs' | grep -v tests.rs`.

The safe code these sites depend on is in scope as well:
- the slot state machine in `ring.rs`: `submit`, `poll_op`, `abandon`, `process_completions`,
  `release`, `drain` and `Drop for Ring`;
- the `Op` future and its `Drop` in `mod.rs`;
- the `Owned` enum.

Unsound code is often safe code that breaks an invariant an `unsafe` block relies on.

## Preparation

1. Read decision D6 in `docs/design/04-phase-0-decisions.md`, from "Safety invariants" up to and
   including "C2 substitute". These are the author's claims: try to refute them.
2. Run the tests with the commands in the prompt (rule 3 there). Lints make sure every `unsafe`
   block holds exactly one unsafe operation and has a `// SAFETY:` comment
   (`undocumented_unsafe_blocks` and `multiple_unsafe_ops_per_block` are `deny`). A comment that
   is present can still be wrong.
3. Know which builds unwind. `release` uses `panic = "abort"`; the `dev`, `test` and `sim`
   profiles unwind. A defect that needs unwinding is real in tests and in the simulator, and
   becomes an abort in production.

## Questions

Answer each one with yes, no or unsure, and a reason that cites `file:line`.

### `AlignedBuf` (`buf.rs`)

1. Is `dealloc` always called with the same `Layout` that `alloc_zeroed` used, on every path
   (`zeroed`, `from_slice`, `set_len`, `clone`, `drop`)?
2. What happens for a zero-capacity buffer, from creation to drop?
3. Can any sequence of safe calls make `len` exceed the allocated capacity?
4. Are the `Send` and `Sync` impls justified by what the type allows through `&self` and
   `&mut self`?

### Memory handed to the kernel (`ring.rs`, `disk.rs`, `net.rs`)

5. **Ownership.** For each SQE built in `disk.rs` and `net.rs`, where does each pointer in the
   entry point? What keeps that memory alive and unmoved until the kernel is done with it? Do
   the lengths match the buffers?
6. **Address stability.** When an `Owned` value moves into a slot, do the addresses in the SQE
   stay valid? Can anything reallocate or move the pointee while the operation is in flight?
7. **Lifetime.** List every path that takes `slot.owned` out or frees a slot. For each one, can
   it run before the kernel has finished with the memory?
8. **Dropped future.** What happens to the slot, its memory and its descriptors when an `Op` is
   dropped before it completes?
9. **Forgotten future.** What happens to the slot, its memory and its descriptors when an `Op`
   is passed to `mem::forget`, before and after the runtime drops?
10. **Runtime drop.** Follow `Drop for Ring` and `drain` in three cases:
    - normal shutdown;
    - `io_uring_enter` fails during the drain;
    - a waker or destructor panics during the drain.

    Can the `IoUring` or any slot memory be freed while the kernel may still use it? Can a
    completion be processed twice?
11. **Completions per slot.** How many CQEs can each opcode in `OPCODES` post, with the flags
    the code sets? Does the slot logic hold for that number?
12. **Generations.** Can a completion or a key from an earlier use of a slot affect a later use,
    including when the `u32` generation wraps?

### Descriptors (`fd.rs`, slots)

13. Is every descriptor closed exactly once? Check `Fd::close`, `Fd::drop`, `CloseResult` and
    the `ftruncate` fallback.
14. Does every SQE keep each descriptor it names open until its completion arrives? This
    includes the data-directory descriptor used by `*at` calls.

### Re-entrancy

15. Which user code runs while the ring's `RefCell` is borrowed (wakers, destructors)? What
    happens if that code panics or calls back into the runtime?

## How to try to break it

Write the attempts as tests in `crates/sys/src/uring/tests.rs` (or in `buf.rs` for
`AlignedBuf`). Starting points:

- Submit a socket `read`, poll it once, `mem::forget` the future, have the peer send data, then
  drop the runtime and count descriptors.
- Drop a future between `submit` and its first `poll`.
- Fill the submission and completion queues at the same time, then drop half of the futures.
- Close a file while a `read` on it is in flight, open a new file, and check that it never
  receives the stale read.
- Use a waker that panics, and one that calls into the runtime.
- Run under AddressSanitizer. This needs nightly with `rust-src` in the container and is not
  part of `docker/test.sh`:
  `RUSTFLAGS=-Zsanitizer=address cargo +nightly test -Zbuild-std --target <host triple> -p columnite-sys`.
  ASan does not see the kernel's writes directly. It does catch Rust code reusing memory that
  is freed while still in flight.

## Known gaps

D6 records these as accepted. You may challenge them:
- **No Miri for `uring`:** Miri cannot run system calls (see "C2 substitute").
- **Stacked Borrows retag:** applies to `Box` pointers handed to the kernel.
- **Symbolic links:** links inside the data directory are followed until Phase 1.
