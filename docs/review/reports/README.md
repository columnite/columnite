# S4 sign-off record

Reports of S4 reviews and their sign-off ([ADR 0015](../../adr/0015-s4-independent-agent-reviews.md)).
**Reviewers do not read this directory before writing their own findings.** The maintainer
adds the rows, not the reviewers.

Commit hashes in this directory refer to the published history. Before the repository was
first published (2026-12-11), the history was rewritten once to change the author email; every
hash, including those quoted in the reviewers' reports, was mapped to its rewritten commit.
Tree contents are unchanged.

The project was named Kars until 2026-12-11. The reports keep the name and paths they were
written with (`kars-sys`, `tools/karsctl`, ...); today these are `columnite-sys`,
`tools/columnitectl` and so on.

Each report is saved here as `<date>-<reviewer>-<lens>.md`. Every run gets a row, including
discarded runs (ADR 0015, item 6).

## `unsafe` code in `columnite-sys`

| Date | Reviewer: model and version, or human | Author model | Lens | Reviewed commit | Prompt commit | Fresh session | Tests run | Unsure answers | Verdict | Report | Findings handled |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 2026-12-11 | Claude Opus 5.5, agent | Claude Opus 5.5 | A | `052de3d` | `052de3d` | yes | yes | 1 (Q12) | `reject` | [lens A](2026-12-11-claude-opus-5.5-lens-a.md) | F1–F4 fixed in `2194ee9`; F5 documented in D6 (Phase 1 raw allocations); Q12 to cross-examination |
| 2026-12-11 | Claude Opus 5.5, agent | Claude Opus 5.5 | B | `052de3d` | `052de3d` | yes | yes | 0 | `reject` | [lens B](2026-12-11-claude-opus-5.5-lens-b.md) | F1, F2, F4b same as lens A, fixed in `2194ee9`; F3, F4d, F4e Phase 1 items in D6 (not soundness); F4a known gap; F4c documented under Security in D6; tests kept |
| 2026-12-11 | Claude Opus 5.5, agent (cross-examination) | Claude Opus 5.5 | A/B | `da789bc` | `da789bc` | yes | yes | 0 | Q7 and Q12 settled: both reports agree (opposite readings of the question), safe | [cross-examination](2026-12-11-claude-opus-5.5-cross-examination.md) | stale-key test kept; N3 (`Op` polled again) fixed in `bbc36c4` |
| 2026-12-11 | Claude Opus 5.5, agent (follow-up) | Claude Opus 5.5 | B | `052de3d..da789bc` | `da789bc` | yes | yes | 0 | `approve with findings` | [lens B follow-up](2026-12-11-claude-opus-5.5-lens-b-follow-up.md) | F-B1 fixed in `bbc36c4` (checked rounding); F-B2 test kept; F-B3 doc fixed; F-B4 Phase 1 (D6) |
| 2026-12-11 | Claude Opus 5.5, agent (follow-up) | Claude Opus 5.5 | A | `052de3d..da789bc` | `da789bc` | yes | yes | 0 | `approve with findings` | [lens A follow-up](2026-12-11-claude-opus-5.5-lens-a-follow-up.md) | F-A1 = F-B1; F-A2 Phase 1 (same as lens B F3/F-B4, D6); F-A3 and F-A4 fixed (const pointer; a completion that matches no operation aborts); tests kept; F-A5 known gap |
| 2026-12-11 | Gemini (version not recorded), run by the maintainer | Claude Opus 5.5 | B | `bbc36c4` | `da789bc` | yes | yes | 0 | `reject` | [Gemini lens B](2026-12-11-gemini-lens-b.md) | All fixed in the commit that adds this row: F1 slab capped below `u32::MAX`; F2 kernel-shared memory moved from `Box`/`CString` to `Vec`, confirmed as UB by a new Miri test (fails with `Box`); F3 poll enters the kernel on CQ overflow; F4 runtime drains the ring before destroying tasks; F5 range check in `check_aligned`; F6 text. All four tests kept |
| 2026-12-11 | Gemini (version not recorded), run by the maintainer (follow-up) | Claude Opus 5.5 | B | `bbc36c4..a28ab8e` | `da789bc` | yes | yes | 0 | `approve with findings` | [Gemini lens B follow-up](2026-12-11-gemini-lens-b-follow-up.md) | All fixed in the commit that adds this row, after EGM review: F1 dropping a future no longer enters the kernel, a cancel that does not fit is deferred and queued by the next poll, wait or drain; F2 poll reaps before entering; F3 each task and timer destructor dropped under `catch_unwind`; F4 task slab checked before the push. All four tests kept (F1's adjusted: the drop no longer panics); one test added for F3 |

The first two reviews were `reject` for `052de3d`. Both lenses approved the fixes in follow-ups, and the
cross-examination settled the only disagreement. Neither Claude reviewer could read
`docs/review/audits/` after its findings, because the agent permission system blocked the read;
the audit's fixes are covered by the follow-ups instead.

The Gemini review (another model family, ADR 0015 item 4) was `reject` for `bbc36c4`: one
soundness defect that Miri now confirms (F2), one unreachable one (F1), two robustness defects
with failing tests (F3, F4). The fixes went through EGM review (`egm-design`, `egm-zoom-out`,
`egm-inventive-catalyst`, `egm-codebase-details`), which changed the F4 fix from per-task
`catch_unwind` to draining the ring before destroying tasks, and added the dropped-completion
abort, the task slab cap, the descriptor limit in the overflow test and the Miri test.
The Gemini follow-up of those fixes (`bbc36c4..a28ab8e`) was `approve with findings`: no
soundness issue, four robustness findings, all fixed after a second EGM review. That review
replaced the first F1 fix (retrying a cancel lost to a waker panic) with one that removes the
cause: dropping a future no longer enters the kernel.

**S4 status:** both lenses have an `approve` or `approve with findings` from the author's model
family, and lens B also from another model family (ADR 0015 item 4). Every finding is fixed or
recorded. The conditions of ADR 0015 are met for the `unsafe` code in `columnite-sys` as of
`4755c60`.

**Signed off:** 2026-12-11, by the maintainer, for the `unsafe` code in `columnite-sys` at
`4755c60`. Changes to that code after `4755c60` are not covered by this sign-off.

Verdicts are `approve`, `approve with findings` (both count) or `reject` (soundness issue).

## Persistent formats: page file (`docs/format/page.md`)

| Date | Reviewer: model and version, or human | Author model | Lens | Reviewed commit | Prompt commit | Fresh session | Tests run | Unsure answers | Verdict | Report | Findings handled |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 2026-12-11 | Claude Opus 5.5, agent | Claude Opus 5.5 | A | `03c1b20` | `03c1b20` | yes | yes | 2 (Q6, Q8) | `reject` | [lens A](2026-12-11-claude-opus-5.5-formats-lens-a.md) | F1 fixed in `503c8c8` after EGM review (`egm-design`, `egm-inventive-catalyst`, `egm-zoom-out`): the checksum is seeded with the cluster ID and the slot, which also covers copy-on-write branches (one page ID in several slots). F2 documented in `page.md` (lost writes need the mapping's expected LSN, P1-A7). F3 and F5 fixed in `bf5ab85`, with Q2's owner value `0x8000_0000` and the bit range. F4 recorded in `page.md` for the opener (step 4). Q6 needs the writer (step 5); Q8: the decision note was on another branch (PR #8). Tests kept in `b9aa84c` |
| 2026-12-12 | Gemini (version not recorded), run by the maintainer | Claude Opus 5.5 | B | `9bbc7c1` | `9bbc7c1` | yes | yes | 0 | `reject` | [Gemini lens B](2026-12-12-gemini-formats-lens-b.md) | The three failing tests were reproduced. All fixed in the commit before the one that adds this row, after EGM review (P1-A14). F1: slots bounded to 1..=2^32 − 1 by the type `Slot`, which also refuses slot 0. F2: all-zero is tested before the checksum. F3: slot 0 is never written only if all 16,384 bytes are zero. F4: the frozen part of slot 0 is specified (narrower than suggested: not page size and cluster ID), and version mismatches get their own hint and SQLSTATE. F5: the reader adds file, slot and page ID, enforced by `PageError` not being an `SqlError`. F6: rustdoc and proptest fixed. The six tests are kept, ported |
| 2026-12-12 | Claude Opus 5.5, agent | Claude Opus 5.5 | A, follow-up | `b573b3b` (diff since `03c1b20`) | `b573b3b` | yes | yes | 0 | `approve with findings` | [lens A follow-up](2026-12-12-claude-opus-5.5-formats-lens-a-followup.md) | All fixed in `212e921`: the burst limit across the checksum field (F1) and the opener's comparison (F5) are specified; `dump-page` F2 to F4; documentation and the length check in `seal` (F6). Nine tests kept |
| 2026-12-12 | Claude Opus 5.5, agent | Claude Opus 5.5 | B, follow-up | `b573b3b` (diff since `9bbc7c1`) | `b573b3b` | yes | yes | 0 | `approve with findings` | [lens B follow-up](2026-12-12-claude-opus-5.5-formats-lens-b-followup.md) | All fixed in `212e921`: `dump-page` F1, F6, F7; how a format is raised (F2) and what a type format may change (F3) are specified; P1-D2 corrected (F4); a test ties page types to `FILE_FORMAT` (F5); text (F8). Its tests are kept where lens A's do not repeat them |
| 2026-12-12 | Claude Opus 5.5, agent | Claude Opus 5.5 | A, second follow-up | `212e921` (diff since `b573b3b`) | `b573b3b` | no, the session of the first follow-up | yes | 0 | `approve with findings` | [lens A follow-up 2](2026-12-12-claude-opus-5.5-formats-lens-a-followup-2.md) | Both fixed in `a65801a`: the damage guarantee is stated in bytes, true in any bit order (N1), with an exhaustive test; an empty slot of a newer file names the format (N2) |
| 2026-12-12 | Claude Opus 5.5, agent | Claude Opus 5.5 | B, second follow-up | `212e921` (diff since `b573b3b`) | `b573b3b` | no, the session of the first follow-up | yes | 0 | `approve with findings` | [lens B follow-up 2](2026-12-12-claude-opus-5.5-formats-lens-b-followup-2.md) | All four (texts) fixed in `a65801a`; a test kept |
| 2026-12-12 | Claude Opus 5.5, agent | Claude Opus 5.5 | A, third follow-up | `a65801a` (diff since `212e921`) | `b573b3b` | no, the session of the first follow-up | yes | 0 | `approve with findings` | [lens A follow-up 3](2026-12-12-claude-opus-5.5-formats-lens-a-followup-3.md) | The one finding (a guarantee stated too weakly) fixed in `abc50ea` with the reviewer's wording; the test covers it |
| 2026-12-12 | Claude Opus 5.5, agent | Claude Opus 5.5 | B, third follow-up | `a65801a` (diff since `212e921`) | `b573b3b` | no, the session of the first follow-up | yes | 0 | `approve with findings` | [lens B follow-up 3](2026-12-12-claude-opus-5.5-formats-lens-b-followup-3.md) | Same finding, and one sentence on empty slots; both fixed in `abc50ea` |

The two reviews cover different commits, so there is no disagreement to cross-examine: lens A saw
the unseeded checksum, whose value for an all-zero page is a fixed non-zero number (Q3 yes). The
seed added after it brought in the defects of Gemini's F1 and F2.

**S4 status:** the conditions of ADR 0015 are met for `a65801a`: both lenses approve with
findings, lens B was first reviewed by another model family (Gemini), and every finding is
handled. Since `a65801a`, `abc50ea` changes two sentences of `page.md` as both reviewers proposed
and extends one test; no reviewer has seen that diff. Awaiting the maintainer's sign-off.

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
