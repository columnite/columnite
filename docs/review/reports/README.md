# S4 sign-off record

Reports of S4 reviews and their sign-off ([ADR 0015](../../adr/0015-s4-independent-agent-reviews.md)).
**Reviewers do not read this directory before writing their own findings.** The maintainer
adds the rows, not the reviewers.

Each report is saved here as `<date>-<reviewer>-<lens>.md`. Every run gets a row, including
discarded runs (ADR 0015, item 6).

## `unsafe` code in `kars-sys`

| Date | Reviewer: model and version, or human | Author model | Lens | Reviewed commit | Prompt commit | Fresh session | Tests run | Unsure answers | Verdict | Report | Findings handled |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| | | | | | | | | | | | |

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
