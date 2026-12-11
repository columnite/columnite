# S4 sign-off record

Reports of S4 reviews and their sign-off ([ADR 0015](../../adr/0015-s4-independent-agent-reviews.md)).
**Reviewers do not read this directory before writing their own findings.** The maintainer
adds the rows, not the reviewers.

Each report is saved here as `<date>-<reviewer>-<lens>.md`. Every run gets a row, including
discarded runs (ADR 0015, item 6).

## `unsafe` code in `kars-sys`

| Date | Reviewer: model and version, or human | Author model | Lens | Reviewed commit | Prompt commit | Fresh session | Tests run | Unsure answers | Verdict | Report | Findings handled |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 2026-12-11 | Claude Opus 5.5, agent | Claude Opus 5.5 | A | `c685a9a` | `c685a9a` | yes | yes | 1 (Q12) | `reject` | [lens A](2026-12-11-claude-opus-5.5-lens-a.md) | F1–F4 fixed in `9b7bc94`; F5 documented in D6 (Phase 1 raw allocations); Q12 to cross-examination |
| 2026-12-11 | Claude Opus 5.5, agent | Claude Opus 5.5 | B | `c685a9a` | `c685a9a` | yes | yes | 0 | `reject` | [lens B](2026-12-11-claude-opus-5.5-lens-b.md) | F1, F2, F4b same as lens A, fixed in `9b7bc94`; F3, F4d, F4e Phase 1 items in D6 (not soundness); F4a known gap; F4c documented under Security in D6; tests kept |
| 2026-12-11 | Claude Opus 5.5, agent (cross-examination) | Claude Opus 5.5 | A/B | `2cc9685` | `2cc9685` | yes | yes | 0 | Q7 and Q12 settled: both reports agree (opposite readings of the question), safe | [cross-examination](2026-12-11-claude-opus-5.5-cross-examination.md) | stale-key test kept; N3 (`Op` polled again) fixed in `d7a7138` |
| 2026-12-11 | Claude Opus 5.5, agent (follow-up) | Claude Opus 5.5 | B | `c685a9a..2cc9685` | `2cc9685` | yes | yes | 0 | `approve with findings` | [lens B follow-up](2026-12-11-claude-opus-5.5-lens-b-follow-up.md) | F-B1 fixed in `d7a7138` (checked rounding); F-B2 test kept; F-B3 doc fixed; F-B4 Phase 1 (D6) |
| 2026-12-11 | Claude Opus 5.5, agent (follow-up) | Claude Opus 5.5 | A | `c685a9a..2cc9685` | `2cc9685` | yes | yes | 0 | `approve with findings` | [lens A follow-up](2026-12-11-claude-opus-5.5-lens-a-follow-up.md) | F-A1 = F-B1; F-A2 Phase 1 (same as lens B F3/F-B4, D6); F-A3 and F-A4 fixed (const pointer; a completion that matches no operation aborts); tests kept; F-A5 known gap |
| 2026-12-11 | Gemini (version not recorded), run by the maintainer | Claude Opus 5.5 | B | `d7a7138` | `2cc9685` | yes | yes | 0 | `reject` | [Gemini lens B](2026-12-11-gemini-lens-b.md) | All fixed in the commit that adds this row: F1 slab capped below `u32::MAX`; F2 kernel-shared memory moved from `Box`/`CString` to `Vec`, confirmed as UB by a new Miri test (fails with `Box`); F3 poll enters the kernel on CQ overflow; F4 runtime drains the ring before destroying tasks; F5 range check in `check_aligned`; F6 text. All four tests kept |
| 2026-12-11 | Gemini (version not recorded), run by the maintainer (follow-up) | Claude Opus 5.5 | B | `d7a7138..921f826` | `2cc9685` | yes | yes | 0 | `approve with findings` | [Gemini lens B follow-up](2026-12-11-gemini-lens-b-follow-up.md) | All fixed in the commit that adds this row, after EGM review: F1 dropping a future no longer enters the kernel, a cancel that does not fit is deferred and queued by the next poll, wait or drain; F2 poll reaps before entering; F3 each task and timer destructor dropped under `catch_unwind`; F4 task slab checked before the push. All four tests kept (F1's adjusted: the drop no longer panics); one test added for F3 |

The first two reviews were `reject` for `c685a9a`. Both lenses approved the fixes in follow-ups, and the
cross-examination settled the only disagreement. Neither Claude reviewer could read
`docs/review/audits/` after its findings, because the agent permission system blocked the read;
the audit's fixes are covered by the follow-ups instead.

The Gemini review (another model family, ADR 0015 item 4) was `reject` for `d7a7138`: one
soundness defect that Miri now confirms (F2), one unreachable one (F1), two robustness defects
with failing tests (F3, F4). The fixes went through EGM review (`egm-design`, `egm-zoom-out`,
`egm-inventive-catalyst`, `egm-codebase-details`), which changed the F4 fix from per-task
`catch_unwind` to draining the ring before destroying tasks, and added the dropped-completion
abort, the task slab cap, the descriptor limit in the overflow test and the Miri test.
The Gemini follow-up of those fixes (`d7a7138..921f826`) was `approve with findings`: no
soundness issue, four robustness findings, all fixed after a second EGM review. That review
replaced the first F1 fix (retrying a cancel lost to a waker panic) with one that removes the
cause: dropping a future no longer enters the kernel.

**S4 status:** both lenses have an `approve` or `approve with findings` from the author's model
family, and lens B also from another model family (ADR 0015 item 4). Every finding is fixed or
recorded. The conditions of ADR 0015 are met for the `unsafe` code in `kars-sys` as of
`a60c3d8`.

**Signed off:** 2026-12-11, by the maintainer, for the `unsafe` code in `kars-sys` at
`a60c3d8`. Changes to that code after `a60c3d8` are not covered by this sign-off.

Verdicts are `approve`, `approve with findings` (both count) or `reject` (soundness issue).

## Maintainer checklist, per report

- [ ] Independence is recorded: fresh session, own checkout, the prompt passed verbatim, and the
      report confirms the reading limits.
- [ ] At least three cited `file:line` references were spot-checked against the code.
- [ ] The test diff and the command output are in the report, and each cited test has a
      mutation that made it fail.
- [ ] Every finding is fixed (with commit) or its reason is recorded; soundness findings are
      downgraded only with a refuting test or trace.
- [ ] Every unsure answer about memory or descriptors is resolved by a test or a trace.
- [ ] Disagreements between the two reports are settled by cross-examination (ADR 0015, item 7).
