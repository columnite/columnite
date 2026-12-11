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

The first two reviews were `reject` for `c685a9a`. Both lenses approved the fixes in follow-ups, and the
cross-examination settled the only disagreement. All reviews so far are by the author's model
family. **Open for the S4 sign-off:**
- either a Gemini review of `d7a7138` (or later), which also covers the small fixes that
  came from the follow-ups;
- or a recorded maintainer decision to accept same-family reviews. Neither reviewer could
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
