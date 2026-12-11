# Agent audit of `unsafe` in `kars-sys`, 2026-12-11

One agent audited every `unsafe` site in `kars-sys` before the S4 reviews. Its findings, and
how each one was handled, are below. S4 reviewers read this page only after writing their own
findings. They then check that the fixes are right instead of assuming so.

| # | Finding | Severity | Handling |
| --- | --- | --- | --- |
| F1 | A waker or destructor that panics during the shutdown drain unwound out of `Ring::drop`: the ring closed, then the slots were freed while the kernel could still write into them | Soundness (unwinding builds) | Fixed: the drain resumes after a panic and re-raises it afterwards; `release` frees the slot before its rule runs. Test: `a_panicking_waker_does_not_stop_the_shutdown_drain` |
| F2 | A panic inside `release` left a half-released slot; a waker that touches the runtime panics with `BorrowMutError` | Robustness | `release` reordered; the waker rule is documented in `ring.rs`. Running wakers after the borrow is a Phase 1 item |
| F3 | A `mem::forget` of an operation future keeps its buffer, descriptor and stream claim until the runtime drops | Leak, not UB | Documented on `Fd` and `UringRuntime` and in D6 |
| F4 | Raw pointers into a `Box` (`statx`, `connect`) are taken before the box moves into the slot (Stacked Borrows retag) | Model question | SAFETY comments extended; raw allocations are a Phase 1 item (D6) |
| F5 | `AlignedBuf::zeroed` could wrap when rounding a size near `usize::MAX` | Robustness | First judged not a bug because `overflow-checks = true` in every profile. The S4 lens B follow-up showed that a depending workspace chooses its own profiles, so the check is now in the code (`checked_next_multiple_of`) |
| F6 | Comments promised more than the code did | Doc | Corrected |

The EGM review of the F1 fix and the choices it made are recorded in D6 under "Unsafe audit".
