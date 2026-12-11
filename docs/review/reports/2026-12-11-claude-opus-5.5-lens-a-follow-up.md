# S4 follow-up review, lens A (Rust memory model)

- **Reviewer:** Claude Opus 5.5, in a fresh agent session started with the verbatim prompt
  plus the follow-up paragraph
- **Author model:** Claude Opus 5.5
- **Scope:** the diff `c685a9a..2cc9685` in `crates/sys/` and the functions it touches, in its
  own worktree
- **Verdict:** `approve with findings`

## Verdict

None of the four fixes adds a soundness issue:

- the free-list order in `submit`;
- `Weak<Runtime>` in `Op`;
- leaking the panic payloads after the first;
- the zero-capacity pointer without provenance.

The reviewer wrote a test for each fix, then showed that the test fails under a one-line
mutation.

## Findings

- **F-A1 (robustness):** `AlignedBuf::zeroed` depended on `overflow-checks`. It is the same
  issue as lens B's F-B1.
- **F-A2 (robustness):** `Op::drop` under the ring borrow panics with `BorrowMutError`, and the
  process aborts if this happens while already unwinding. The slot then leaks until shutdown.
  The reviewer suggests `try_borrow_mut`.
- **F-A3 (doc):** the `unwrap_or(NonNull::dangling())` fallback was dead code, and it has
  alignment 1.
- **F-A4 (robustness):** found under a mutation. If a live slot were handed out twice,
  `process_completions` would only `debug_assert` and continue, and the drain would then wait
  forever. The reviewer suggests treating a generation mismatch as fatal.
- **F-A5:** the known `Box` retag gap. It is unchanged.

## Answers (changed files only)

| Question | Answer |
| --- | --- |
| Q1 | yes |
| Q2 | sound under strict provenance |
| Q3 | no |
| Q4 | yes |
| Q5 | yes, for `ring.rs` |
| Q6 | yes |
| Q7 | sound: memory is taken out only after the CQE, or for entries never queued; slots are leaked on an `enter` error |
| Q8 | sound, apart from F-A2 |
| Q9 | a leak until shutdown; `Weak` no longer keeps `root` or `files` alive |
| Q10 | no free under the kernel; dropping during an unwind aborts |
| Q11 | yes |
| Q12 | yes |
| Q13 | yes, for `ring.rs` |
| Q14 | yes |
| Q15 | `BorrowMutError` on re-entry (F-A2); a panic inside `push` no longer loses the index |

## Tests (kept in the repository, without the `lens_a_` prefix)

- **`waker_panic_in_a_full_queue_keeps_the_index`**
  - Mutation: back to pop-before-push.
  - Fails: "the index chosen by the panicked submit was lost" (exit 100).
- **`release_during_push_does_not_hand_out_a_live_slot`**
  - Mutation: `rposition(|_| true)`.
  - Fails: "a live slot was handed out twice". The drain then hung, which is F-A4.
- **`an_op_outliving_the_runtime_is_inert`**
  - Mutation: restore the strong reference.
  - Fails: "the op kept the runtime alive".
- **`zero_capacity_buffer_on_every_path`**
  - Run under Miri strict provenance.
  - Fails with `without_provenance_mut(1)`, and with the old integer cast.
- **`zeroed_panics_on_rounding_overflow_in_every_profile`**
  - Fails on the reviewed code when built with `-C overflow-checks=off`.
- **Full Linux suite on the reviewed code:** 93 passed. **Miri, strict provenance:** 9 passed.

## Earlier audit (read after the findings)

| Audit finding | Reviewer's view |
| --- | --- |
| F1 | correct; the payload leak closes the remaining hole |
| F2 | partly fixed: `BorrowMutError` on re-entry remains, which is robustness |
| F3 | correct, and improved by `Weak` |
| F4 | fair classification |
| F5 | the reasoning is wrong (see F-A1) |

## Limits

- No ASan run.
- `disk.rs`, `net.rs` and `fd.rs` were checked only along the paths the diff touches.
- Rule 1 was followed.
