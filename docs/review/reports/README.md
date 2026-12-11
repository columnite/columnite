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

Both reviews are `reject` for `c685a9a`. Per ADR 0015 item 5, each lens reviews the fixes in a
follow-up. Both reviews are by the author's model family, and none from another family yet:
a Gemini review (prompt in `../unsafe-review-prompt.md`) is outstanding. Neither reviewer could
read `docs/review/audits/` after its findings, because the agent permission system blocked the
read. The audit's fixes are covered by the follow-ups instead.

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
