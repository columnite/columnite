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

## CRC32C hardware path in `columnite-base` (ADR 0019)

| Date | Reviewer: model and version, or human | Author model | Lens | Reviewed commit | Prompt commit | Fresh session | Tests run | Unsure answers | Verdict | Report | Findings handled |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 2026-12-11 | Claude Opus 5.5, agent | Claude Opus 5.5 | A | `7f2b375` | `7f2b375` | yes | yes | 0 | `reject` | [lens A](2026-12-11-claude-opus-5.5-crc32c-lens-a.md) | F1 fixed in `a60be79`: `cargo xtask check-unsafe` (in `ci`) confines lifting `unsafe_code` to `crc32c.rs`, once, with at most two blocks; ADR 0019 §3 corrected. F2 fixed: the differential test fails when the hardware path is not taken (mutation `crc` → `sve2` now fails it). F3: nightly Miri runs the crc32c tests with isolation off; the Miri claims are corrected. The edge-register test is kept |
| 2026-12-11 | Gemini (version not recorded), run by the maintainer | Claude Opus 5.5 | B | `7f2b375` | `7f2b375` | yes | yes | 0 | `approve with findings` | [Gemini lens B](2026-12-11-gemini-crc32c-lens-b.md) | All handled in the commit that adds this row: F1 proptest keeps no failure file and runs 16 cases under Miri, so Miri runs with isolation on (nightly flag dropped); F2 already fixed by lens A F2, plus Gemini's boundary-register tests kept; F3 `forbid(unsafe_code)` on every sibling module and on the benchmark, and `check-unsafe` now also refuses `unsafe` code in any unlisted file (benchmarks and integration tests are separate crates). All three tests kept. Q2 and Q6 differ from lens A: cross-examination |
| 2026-12-12 | Claude Opus 5.5, agent | Claude Opus 5.5 | cross-examination of Q2, Q6 | `7f2b375`, `af4ce0b` | `af4ce0b` | yes | yes | 0 | Q2: two readings of one fact, safe on every supported platform; Q6: no (lens A was right) | [cross-examination](2026-12-12-claude-opus-5.5-crc32c-cross-examination.md) | Q2 reworded in the brief. Q6 fixed in `ede23d9`, see below |
| 2026-12-12 | Claude Opus 5.5, agent | Claude Opus 5.5 | A, follow-up | `af4ce0b` (diff since `7f2b375`) | `af4ce0b` | yes | yes | 0 | `reject` | [lens A follow-up](2026-12-12-claude-opus-5.5-crc32c-lens-a-followup.md) | No defect in the checksum code. F1 to F4 (the source scan can be evaded) fixed in `ede23d9` by removing the scan: CRC32C is its own crate, and the compiler forbids `unsafe` elsewhere. F5 (test fails by design on a CPU without SSE4.2): no change. Basis test kept |
| 2026-12-12 | Claude Opus 5.5, agent | Claude Opus 5.5 | B, follow-up | `af4ce0b` (diff since `7f2b375`) | `af4ce0b` | yes | yes | 0 | `reject` | [lens B follow-up](2026-12-12-claude-opus-5.5-crc32c-lens-b-followup.md) | No defect in the arithmetic. F1 and F2 (same evasions) fixed in `ede23d9`. F3: the Miri samples cover every tail length. F4: workflow comment corrected; failing proptest inputs are saved again outside Miri |
| 2026-12-12 | Claude Opus 5.5, agent | Claude Opus 5.5 | A, second follow-up | `ede23d9` (diff since `af4ce0b`) | `af4ce0b` | no, the session of the first follow-up | yes | 0 | `reject` | [lens A follow-up 2](2026-12-12-claude-opus-5.5-crc32c-lens-a-followup-2.md) | No defect in the checksum code; its earlier findings are resolved. G1 to G6 (ways around `check-unsafe`) fixed in `cdf47be` after EGM review; G1 to G3, G5 and G6 were replayed and are refused, G4 is caught by a canary. ADR 0019 now names the accepted risk (edits to the gates themselves), and Q6 refers to it |
| 2026-12-12 | Claude Opus 5.5, agent | Claude Opus 5.5 | B, second follow-up | `ede23d9` (diff since `af4ce0b`) | `af4ce0b` | no, the session of the first follow-up | yes | 0 | `reject` | [lens B follow-up 2](2026-12-12-claude-opus-5.5-crc32c-lens-b-followup-2.md) | No defect in the arithmetic, byte-identical after the move. F1 to F3 are lens A's G1 to G3: fixed in `cdf47be` |
| 2026-12-12 | Claude Opus 5.5, agent | Claude Opus 5.5 | A, third follow-up | `cdf47be` (diff since `ede23d9`) | `af4ce0b` | no, the session of the first follow-up | yes | 0 | `reject` | [lens A follow-up 3](2026-12-12-claude-opus-5.5-crc32c-lens-a-followup-3.md) | G1 to G6 resolved; the purpose statement is honest. H1 (a package with its own workspace was not checked) and H2 (symbolic link named `target`) fixed in `f70ec6f` |
| 2026-12-12 | Claude Opus 5.5, agent | Claude Opus 5.5 | B, third follow-up | `cdf47be` (diff since `ede23d9`) | `af4ce0b` | no, the session of the first follow-up | yes | 0 | `approve with findings` | [lens B follow-up 3](2026-12-12-claude-opus-5.5-crc32c-lens-b-followup-3.md) | F1 to F3 resolved. N1 is lens A's H1. N2 (code behind a `cfg` that CI does not build) and the wording on the canary: named in ADR 0019, `fa0fe97`. N3: fixed for `target`; any other symbolic link to a directory still stops the check, on purpose, because the check would not look behind it |
| 2026-12-12 | Claude Opus 5.5, agent | Claude Opus 5.5 | A, fourth follow-up | `fa0fe97` (diff since `cdf47be`) | `af4ce0b` | no, the session of the first follow-up | yes | 0 | `approve` | [lens A follow-up 4](2026-12-12-claude-opus-5.5-crc32c-lens-a-followup-4.md) | No findings |
| 2026-12-12 | Claude Opus 5.5, agent | Claude Opus 5.5 | B, fourth follow-up | `fa0fe97` (diff since `cdf47be`) | `af4ce0b` | no, the session of the first follow-up | yes | 0 | `approve` | [lens B follow-up 4](2026-12-12-claude-opus-5.5-crc32c-lens-b-followup-4.md) | No findings |

**S4 status:** the conditions of ADR 0015 are met for `fa0fe97`: both lenses approve, lens B
was first reviewed by another model family (Gemini), and every finding is handled. Nothing but
review records has changed since. The maintainer signed off on 2026-12-12, including the risk
accepted in ADR 0019, decision 3.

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
| 2026-12-12 | Claude Opus 5.5, agent | Claude Opus 5.5 | A, reserved bytes | `fc11a90` (diff since `ce45d03`) | `fc11a90` | yes | yes | 0 | `approve with findings` | [lens A follow-up 4](2026-12-12-claude-opus-5.5-formats-lens-a-followup-4.md) | All in `1779c4c`: `dump-page` reports set reserved bytes when the checksum cannot be checked (F1), the reviewer's tests pin every reserved bit in `seal` (F2), wording (F3). The reviewer saw five commit subjects before reading rule 1 |
| 2026-12-12 | Gemini 4 Carbon, high effort, run by the maintainer | Claude Opus 5.5 | B, reserved bytes | `fc11a90` (diff since `ce45d03`) | `fc11a90` | yes | yes | 0 | `approve with findings` | [Gemini lens B follow-up](2026-12-12-gemini-formats-lens-b-followup.md) | F1 fixed in `91cc9ec` after a review by `egm-design`: what the file format fixes is checked before the page type's format, and format 0 is corruption. Both tests kept, changed to the new order |
| 2026-12-12 | Claude Opus 5.5, agent | Claude Opus 5.5 | A, reserved bytes, second follow-up | `91cc9ec` (diff since `fc11a90`) | `fc11a90` | no, the session of the previous row of this lens | yes | 0 | `approve with findings` | [lens A follow-up 5](2026-12-12-claude-opus-5.5-formats-lens-a-followup-5.md) | F4: wording fixed. F5: another page size stays `0A000`, and `page.md` says why (superseded by P1-A28 after review 2B: another size is damage). Tests kept, one with fewer cases |
| 2026-12-12 | Claude Opus 5.5, agent | Claude Opus 5.5 | B, reserved bytes, follow-up | `91cc9ec` (diff since `fc11a90`) | `fc11a90` | yes | yes | 0 | `approve with findings` | [lens B follow-up 4](2026-12-12-claude-opus-5.5-formats-lens-b-followup-4.md) | F1, F3, F5: wording fixed; the code keeps format 0 as damage, so the test that expected otherwise is not kept. F2, the common header of a page with a newer type format, existed before: step 11, because no such format exists yet. F4 as lens A's F5. The WAL's format 0: step 3b. Two tests kept, one with fewer cases |

The two reviews cover different commits, so there is no disagreement to cross-examine: lens A saw
the unseeded checksum, whose value for an all-zero page is a fixed non-zero number (Q3 yes). The
seed added after it brought in the defects of Gemini's F1 and F2.

**S4 status:** the conditions of ADR 0015 are met for `a65801a`: both lenses approve with
findings, lens B was first reviewed by another model family (Gemini), and every finding is
handled. Since `a65801a`, `abc50ea` changes two sentences of `page.md` as both reviewers proposed
and extends one test; no reviewer has seen that diff. The maintainer signed
off on 2026-12-12, knowing this.

**S4 status of the reserved bytes (P1-A16):** both lenses approve with findings at `91cc9ec`, lens B
was first reviewed by another model family (Gemini), and every finding is handled or has a step. The
commit after `91cc9ec` changes wording in `page.md` and P1-A16, one code comment and tests; no
reviewer has seen that diff. The maintainer signed off on 2026-12-12, knowing this.

## Persistent formats: write-ahead log (`docs/format/wal.md`)

| Date | Reviewer: model and version, or human | Author model | Lens | Reviewed commit | Prompt commit | Fresh session | Tests run | Unsure answers | Verdict | Report | Findings handled |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 2026-12-12 | Claude Opus 5.5, agent | Claude Opus 5.5 | A | `a34b258` | `a34b258` | yes | yes | 0 | `reject` | [lens A](2026-12-12-claude-opus-5.5-wal-lens-a.md) | All in `c0b3b84`. F1 fixed after a review by `egm-design`: the manifest holds the checkpoint record's CRC, and the reader requires it. The second suggestion (a wrong link with a claim equal to the end) was not needed. F2 fixed in the specification. F3: the unused bytes are specified as ignored. F4: candidates that break a rule are refused first, and the comment states the cost. F5: the specification follows the code's order; another segment size is now corruption. F6: clarified. The tests and the crash simulator were kept. The reviewer saw five commit subjects and one table row outside the reading list |
| 2026-12-12 | Claude Opus 5.5, agent | Claude Opus 5.5 | A, follow-up | `c0b3b84` (diff since `a34b258`) | `a34b258` | no, the session of the first review | yes | 0 | `reject` | [lens A follow-up](2026-12-12-claude-opus-5.5-wal-lens-a-followup.md) | Both fixed in `f472cfe`. G1: instead of the partial check the reviewer tried, the case was removed after a review by `egm-design`: fewer than 32 bytes at a segment's end stay unused, so an open record never follows a filler that repeats. G2: the rule check in the look-ahead was taken out again. The lost-write probes were kept; they find G1 with the old rule, and nothing in 100,000 seeds (2.0 million probes) with the new one |
| 2026-12-12 | Gemini (version not recorded), run by the maintainer | Claude Opus 5.5 | B | `a34b258` | `a34b258` | yes | yes | 0 | `reject` | [Gemini lens B](2026-12-12-gemini-wal-lens-b.md) | F1: another segment size is corruption since `c0b3b84`; the order of the checks is kept, and the specification follows it, because a later format may have files of another length. The rest in `f472cfe`. F2: the 24-byte case cannot occur any more; padding after the open record is specified. F3: `txn` and `prev` are separate rows; a `space` other than 0 is refused; new flags, spaces and log kinds raise the format number. Flag bit 1 is still decoded, and no release that writes format 1 sets it. F4, F6, F7: fixed, with tests. F5: segment 0 is refused; timeline 0 is left to the manifest decoder (step 4), because the reader only compares. F8: documented. The reviewer's tests for F1, F4, F5, F6 and F7 were rewritten in shorter form |
| 2026-12-12 | Claude Opus 5.5, agent | Claude Opus 5.5 | A, second follow-up | `f472cfe` (diff since `c0b3b84`) | `a34b258` | no, the session of the first review | yes | 0 | `approve with findings` | [lens A follow-up 2](2026-12-12-claude-opus-5.5-wal-lens-a-followup-2.md) | H1, what the redo position is, fixed in `0ce279b`. The simulation of several lost writes and two tests were kept; the third passed positions in the unused bytes, which a manifest may no longer hold |
| 2026-12-12 | Claude Opus 5.5, agent | Claude Opus 5.5 | B, follow-up | `f472cfe` (diff since `a34b258`) | `a34b258` | yes | yes | 0 | `approve with findings` | [lens B follow-up](2026-12-12-claude-opus-5.5-wal-lens-b-followup.md) | All in `0ce279b`. N1 as H1. N2: one rule for raising the format number, only at a segment's start; the transaction flag is refused. N3: positions that are not normal are refused. N4, N5: the manifest's inputs and the first segment are specified. N6: documented. N7: the wording is fixed; the rule stays guarded by the tests the reviewer names |
| 2026-12-12 | Claude Opus 5.5, agent | Claude Opus 5.5 | B, second follow-up | `0ce279b` (diff since `f472cfe`) | `a34b258` | no, the session of the first follow-up | yes | 0 | `approve with findings` | [lens B follow-up 2](2026-12-12-claude-opus-5.5-wal-lens-b-followup-2.md) | R1 and R2, one sentence each in `wal.md`, fixed in `f5549c4` as the reviewer proposed |

**S4 status:** both lenses approve with findings, lens B was first reviewed by another model family
(Gemini), and every finding is handled. Lens A saw `f472cfe` and lens B `0ce279b`; since then
`f5549c4` changes two sentences of `wal.md` as lens B proposed, and no reviewer has seen that diff.
This covers the format and the reader. The writer (step 3b) gets its own reviews. The maintainer
signed off on 2026-12-12, on the condition that the reviews are clean.

## Persistent formats: log buffer, credit and format additions (step 3b-2)

| Date | Reviewer: model and version, or human | Author model | Lens | Reviewed commit | Prompt commit | Fresh session | Tests run | Unsure answers | Verdict | Report | Findings handled |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 2026-12-12 | Claude Opus 5.5, agent | Claude Opus 5.5 | A | `b90e883` | `b90e883` | yes | yes | 0 | `reject` | [lens A](2026-12-12-claude-opus-5.5-wal-buffer-lens-a.md) | All in `1a96744`. F1 fixed as proposed, also for checkpoints: a request made after a failed attempt is refused only after another one. F2: the exception is documented. F3: a checkpoint's group has no room for another record. F4: sizes saturate, and the buffer limit has an upper bound. `cancel` is in the list of events that need `settle`. The tests were kept. The reviewer saw five commit subjects before reading the rule |
| 2026-12-12 | Gemini 4 Carbon, high effort, run by the maintainer | Claude Opus 5.5 | B | `b90e883` | `b90e883` | yes | yes | 0 | `reject` | [Gemini lens B](2026-12-12-gemini-4-carbon-wal-buffer-lens-b.md) | F1, F5 and the sizes in F2 were fixed before in `1a96744` (lens A found them too). The rest in `d43346b`. F2: a start in no possible segment is refused. F3: `keep_until` instead of more state in `progress`. F4: the reserve is 144 KiB; the log of one 128 KiB segment is the documented exception. F6: only formats above 1 are unsupported; running out of segment numbers is specified for step 3b-3. Four of the seven tests were kept, changed to the new interface. The other three repeat tests of lens A or of these fixes |
| 2026-12-12 | Claude Opus 5.5, fresh agent | Claude Opus 5.5 | A, follow-up | `d43346b` (diff since `b90e883`) | `d43346b` | yes | yes, but its startup context showed five commit titles | 0 | `reject`, on the wording of one exception | [Claude lens A, follow-up](2026-12-12-claude-opus-5.5-wal-buffer-lens-a-followup.md) | No defect in the code. F1 (exception for a log with one segment), F2 (memory of the opener) and F3 (rustdoc) are corrected in `c193be8`; all five tests were kept, the two that failed now check the corrected statements |
| 2026-12-12 | Claude Opus 5.5, fresh agent | Claude Opus 5.5 | B, follow-up | `d43346b` (diff since `b90e883`) | `d43346b` | yes | yes, but its startup context showed five commit titles | 0 | `reject`, on the wording of the same exception | [Claude lens B, follow-up](2026-12-12-claude-opus-5.5-wal-buffer-lens-b-followup.md) | No defect in the code. F1 (the exception, also found by lens A) was corrected in `c193be8`, its numbers in `e104369`, like F2 to F5 (design note and rustdoc). One test was kept and now checks the corrected numbers, and one was added for F2; the other two repeat tests of lens A |
| 2026-12-12 | Claude Opus 5.5, agent | Claude Opus 5.5 | A, second follow-up | `e104369` (diff since `d43346b`) | `d43346b` | no, the session of the first follow-up | yes | 0 | `approve with findings` | [Claude lens A, second follow-up](2026-12-12-claude-opus-5.5-wal-buffer-lens-a-followup-2.md) | N1 (fillers in the memory estimate) and N2 (the reserve with a checkpoint under way) are corrected in `5e3d399`. Its three tests were kept; one replaces a computed test |
| 2026-12-12 | Claude Opus 5.5, agent | Claude Opus 5.5 | B, second follow-up | `e104369` (diff since `d43346b`) | `d43346b` | no, the session of the first follow-up | yes | 0 | `approve with findings` | [Claude lens B, second follow-up](2026-12-12-claude-opus-5.5-wal-buffer-lens-b-followup-2.md) | G1 and G2 are the same two points, corrected in `5e3d399`. One of its two tests was kept, the other repeats one of lens A |

**S4 status:** both lenses approve `e104369`. `5e3d399` came after that and was not reviewed again: it
changes two statements of the design note and tests, no other code. The maintainer, told of this,
signed off on 2026-12-12.

## Persistent formats: log files, opening and the writer (step 3b-3)

| Date | Reviewer: model and version, or human | Author model | Lens | Reviewed commit | Prompt commit | Fresh session | Tests run | Unsure answers | Verdict | Report | Findings handled |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 2026-12-12 | Claude Opus 5.5, agent | Claude Opus 5.5 | A | `7c7cb51` | `7c7cb51` | yes | yes | 2 (Q10, Q11, both of lens B) | `approve with findings` | [lens A](2026-12-12-claude-opus-5.5-wal-writer-lens-a.md) | All in `ea36bc4`. F1 and F2 fixed as proposed; a fault still counts for ever, which is now documented. F3: some openings use the older manifest copy; ignoring *K* now fails 890 of 20,000 seeds. F4: a unit test for the directory sync in `clean` instead of a rarer scenario; the nonce has one. F5: comment and design note corrected. F6: a refusal is accepted only where the format asks for one. All four tests were kept. The reviewer saw five commit subjects before reading the rule |
| 2026-12-12 | Gemini 4 Carbon, high effort, run by the maintainer | Claude Opus 5.5 | B | `7c7cb51` | `7c7cb51` | yes | yes | 0 | `reject` | [Gemini lens B](2026-12-12-gemini-4-carbon-wal-writer-lens-b.md) | F1 and most of F4 were fixed before in `ea36bc4` and `c1a5a78` (lens A and long runs found them too). The rest in `b84565e`. F2: `replay` reports the groups up to the end that the first read found. F3: every file is closed, also after an error; `must_use` instead of an assertion in `Drop`, which a killed process would trigger. F4: the checker compares open records, explains every damaged record and checks length and SQLSTATE. F5: the reader copies only at a segment's end, after the memory is reserved, without metadata for each record; creation is reserved; `close` frees everything. F6: status and the duty of callers documented; a checkpoint epoch is left to step 5. All six tests were kept; the limit in the memory test follows the new accounting |
| 2026-12-12 | Claude Opus 5.5, fresh agent | Claude Opus 5.5 | B, follow-up | `b84565e` (diff since `7c7cb51`) | `7c7cb51` | yes | yes, but its startup context showed five commit titles | 0 | `reject` | [Claude lens B, follow-up](2026-12-12-claude-opus-5.5-wal-writer-lens-b-followup.md) | All in `c376f86`. F1: every error ends the second read for good; its test now checks that. F2: the scenario compares the position of every record; carried records at a wrong place fail 5,222 of 10,000 seeds. F3: the buffer is allocated in one step. F4: both statements corrected. All four tests were kept |
| 2026-12-12 | Claude Opus 5.5, fresh agent | Claude Opus 5.5 | A, follow-up | `b84565e` (diff since `7c7cb51`) | `7c7cb51` | yes | yes, but its startup context showed five commit titles | 0 | `reject`, on one narrow point | [Claude lens A, follow-up](2026-12-12-claude-opus-5.5-wal-writer-lens-a-followup.md) | All but F3 in `701042d`. F1: the file is asked for before every write, also before the rest of a short one. F2: a directed test for the link of a stale record; the other rules have unit tests. F3: not added to the scenario, whose disk cannot know that the log has stopped; the reviewer's test F1 checks it. F4: the model gives up durable groups only if the failed opening had begun to write. Both tests were kept |
| 2026-12-12 | Claude Opus 5.5, the agent of the first follow-up, resumed | Claude Opus 5.5 | A, second follow-up | `701042d` (diff since `b84565e`) | `7c7cb51` | yes | yes | 0 | `approve with findings` | [Claude lens A, second follow-up](2026-12-12-claude-opus-5.5-wal-writer-lens-a-followup-2.md) | Fixed in `6ae637d`: the reads of the checker no longer skip a planned crash. The three tests were kept |
| 2026-12-12 | Claude Opus 5.5, the agent of the first follow-up, resumed | Claude Opus 5.5 | B, second follow-up | `701042d` (diff since `b84565e`) | `7c7cb51` | yes | yes | 0 | `approve` | [Claude lens B, second follow-up](2026-12-12-claude-opus-5.5-wal-writer-lens-b-followup-2.md) | Both notes fixed in `6ae637d`: the reason for the rule in the comment, the form of some doc comments. Both tests were kept |

**S4 status:** both lenses approve `701042d`. Lens B was first reviewed by another model family
(Gemini, `reject`, all findings handled); its follow-ups, like those of lens A, are by the author's
model family. `6ae637d` came after that and was not reviewed again: it changes the simulator's checker,
tests, comments and the wording of the design note, not the code of the log. The maintainer
signed off on 2026-12-12.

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

## `unsafe`: the lock of the data directory (step 4, first part)

| Date | Reviewer: model and version, or human | Author model | Lens | Reviewed commit | Prompt commit | Fresh session | Tests run | Unsure answers | Verdict | Report | Findings handled |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 2026-12-12 | Claude Opus 5.5, fresh agent | Claude Opus 5.5 | A | `604bf89` | `604bf89` | yes | yes, but its first command showed five commit titles | 2 (Q4, Q8, both of lens B) | `approve with findings` | [Claude lens A](2026-12-12-claude-opus-5.5-directory-lock-lens-a.md) | In `9e77c38`. F1, F2: the cases in which the lock lasts until the process ends are documented. F3: test kept. F4: test kept; that `new` passes all random bytes on has no test. F5: mode 0700 documented, to be enforced when the server starts. F6: contents checked first, polling every millisecond in tests. F7: tested, `ENOLCK` is reported as it is; the message still does not name the directory |
| 2026-12-12 | Gemini 4 Carbon, high effort, run by the maintainer | Claude Opus 5.5 | B | `604bf89` | `604bf89` | yes | yes | 0 | `reject` | [Gemini lens B](2026-12-12-gemini-4-carbon-directory-lock-lens-b.md) | In `11abe70`, after EGM review. F1: the lock has its own descriptor. F2: only known local file systems are accepted, by name; errors of `flock` are passed on as they are. F3: the clock starts before the kill, the lock is polled every 100 µs and everything is open before; that throttling acts before the device is stated in the note. F4: `O_DIRECTORY`. Four tests kept, the rest repeats kept tests of lens A |
| 2026-12-12 | Claude Opus 5.5 (agent) | Claude Opus 5.5 | A, follow-up | `604bf89..11abe70` | `11abe70` | yes | yes | 0 | `approve with findings` | [follow-up lens A](2026-12-12-claude-opus-5.5-directory-lock-followup-lens-a.md) | In `404f6c0`. F1: a foreign mount whose path is not UTF-8 no longer stops the start. F2: errors name the file in `/proc`. F3: the comment of the test says what it checks, the part that repeated another test is gone. F4: tighter bound. F5: done. Two tests kept. Saw five commit subjects before reading rule 1 |
| 2026-12-12 | Claude Opus 5.5 (agent) | Claude Opus 5.5 | B, follow-up | `604bf89..11abe70` | `11abe70` | yes | yes | 0 | `approve with findings` | [follow-up lens B](2026-12-12-claude-opus-5.5-directory-lock-followup-lens-b.md) | In `404f6c0`. F1: ext2 and ext3 are refused. F2: the lock is compared with the end of the process. F3: as lens A, F1. F4: the message and the note name the way out of a `chroot`. F5: as lens A, F2. F6: in the note, not verified. Saw five commit subjects before reading rule 1 |

**S4 status:** complete. Both lenses approve; the first review of lens B is by another model family
(Gemini, `reject`, all findings handled), the follow-ups are by the author's model. The small fixes
after the follow-ups (`404f6c0`) were checked by tests only. The maintainer signed off on 2026-12-12.

## The manifest format (step 4, second part)

| Date | Reviewer: model and version, or human | Author model | Lens | Reviewed commit | Prompt commit | Fresh session | Tests run | Unsure answers | Verdict | Report | Findings handled |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 2026-12-12 | Claude Opus 5.5, fresh agent | Claude Opus 5.5 | A | `627b247` | `627b247` | yes, but its context showed five commit titles of `main` | yes | 1 (Q4, second half: the upgrade rule did not exist) | `reject` | [Claude lens A](2026-12-12-claude-opus-5.5-manifest-format-lens-a.md) | In `a8ff72d`, after EGM review. F1: the contents decide, not the name of the file. F2: no longer applies. F3: upgrade rule in `manifest.md`. F4: text fixed. Four of the five tests kept; the fifth tested the rule that is gone |
| 2026-12-12 | Gemini 4 Carbon, high effort, run by the maintainer | Claude Opus 5.5 | B | `627b247` | `627b247` | yes | yes | 1 (Q6, second half: needs the history) | `approve with findings` | [Gemini lens B](2026-12-12-gemini-4-carbon-manifest-format-lens-b.md) | F1: gone with the rule about names (`a8ff72d`). The rest in `06c37ac`. F2: text of format 0 fixed (`a8ff72d`); impossible sizes stay `0A000`, as in the page file, and the specification says so. F3: `encode` asserts. F4, F5: done. Three of the four tests kept, without the parts about names; the fourth repeats one of lens A |
| 2026-12-12 | Claude Opus 5.5, fresh agent | Claude Opus 5.5 | A, follow-up | `627b247..06c37ac` | `627b247` | yes, but its context showed five commit titles of `main` | yes | 0 | `approve with findings` | [Claude lens A, follow-up](2026-12-12-claude-opus-5.5-manifest-format-followup-lens-a.md) | In `1bb3d64` and `1c9920e`. F1: recorded in P1-A18 as open, to be decided with the implementation; the suggested number *n* + 2 has a fault of its own. F2, F3: text. F4: the helpers are killed when a test fails. One of the three tests kept |
| 2026-12-12 | Claude Opus 5.5, fresh agent | Claude Opus 5.5 | B, follow-up | `627b247..06c37ac` | `627b247` | yes, but its context showed five commit titles of `main` | yes | 0 | `approve with findings` | [Claude lens B, follow-up](2026-12-12-claude-opus-5.5-manifest-format-followup-lens-b.md) | In `1bb3d64` and `1c9920e`. F1: the upgrade rule first makes both copies good. F2, F4, F5: text. F3: rule in P1-A18, its code comes with `Manifests`. The upgrade test kept |

**S4 status:** complete. Both lenses approve; the first review of lens B is by another model family (Gemini),
the follow-ups are by the author's model. The small fixes after the follow-ups (`1bb3d64`, `1c9920e`) were checked by
tests only. The maintainer signed off on 2026-12-12.

## The two files of the manifest (step 4, fourth part)

Brief: [`manifest-files-s4.md`](../manifest-files-s4.md).

| Date | Reviewer: model and version, or human | Author model | Lens | Reviewed commit | Prompt commit | Fresh session | Tests run | Unsure answers | Verdict | Report | Findings handled |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 2026-12-13 | Claude Opus 5.5, fresh agent | Claude Opus 5.5 | A | `d49efa5` | `d49efa5` | yes, but its context showed five commit titles of `main` | yes | 3 (Q9 to Q11, of lens B) | `reject` | [Claude lens A](2026-12-13-claude-opus-5.5-manifest-files-lens-a.md) | F1: the limit of two copies is stated in P1-D12 and P1-A18. F2: a newer copy with the lower *M* is refused. F3: test added; the other read-back is marked as a precaution. F4: the hint first asks for the other copy to be checked, and only for errors of the device. F5: text. The exhaustive model and two of the directed tests kept |

**S4 status:** review pending (ADR 0021). Lens B by another model family and the follow-up of lens A come with
the review of Phase 1. Creation (`crates/storage/src/create.rs`, fifth part) has had no review yet.

## Phase 1: two Gemini reviews of every step (ADR 0021)

Each step is reviewed twice by Gemini 4 Carbon, high effort, run by the maintainer, each time in a
fresh session with the [prompt](../s4-review-prompt.md), the step's brief and one lens. The reviews
of the parts above that are marked **review pending** are covered by these. No gate of Phase 1
closes while a row here is pending.

| Step | Part | Brief | Lens | Status | Reviewed commit | Verdict | Report |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 1 | simulator faults and the checker skeleton | [step-01-sim-faults-checker.md](../phase-1/step-01-sim-faults-checker.md) | A | done | `192deb5` | reject; fixed | [report](2026-12-13-gemini-phase-1-step-01-lens-a.md) |
| 1 | simulator faults and the checker skeleton | [step-01-sim-faults-checker.md](../phase-1/step-01-sim-faults-checker.md) | B | done | `3fe8960` | reject; fixed | [report](2026-12-13-gemini-phase-1-step-01-lens-b.md) |
| 2 | page format | [step-02-page-format.md](../phase-1/step-02-page-format.md) | A | done | `192deb5` | reject; fixed | [report](2026-12-13-gemini-phase-1-step-02-lens-a.md) |
| 2 | page format | [step-02-page-format.md](../phase-1/step-02-page-format.md) | B | done | `e581ecb` | reject; fixed | [report](2026-12-13-gemini-phase-1-step-02-lens-b.md) |
| 3 | write-ahead log | [step-03-wal.md](../phase-1/step-03-wal.md) | A | done | `192deb5` | reject; fixed | [report](2026-12-13-gemini-phase-1-step-03-lens-a.md) |
| 3 | write-ahead log | [step-03-wal.md](../phase-1/step-03-wal.md) | B | done | `86a74b7` | reject; fixed | [report](2026-12-13-gemini-phase-1-step-03-lens-b.md) |
| 4 | manifest, creation and the directory lock | [step-04-manifest.md](../phase-1/step-04-manifest.md) | A | done | `192deb5` | reject; fixed | [report](2026-12-13-gemini-phase-1-step-04-lens-a.md) |
| 4 | manifest, creation and the directory lock | [step-04-manifest.md](../phase-1/step-04-manifest.md) | B | done | `9a49b29` | reject; fixed | [report](2026-12-13-gemini-phase-1-step-04-lens-b.md) |
| 5 | buffer manager | [step-05-buffer-manager.md](../phase-1/step-05-buffer-manager.md) | A | done | `192deb5` | reject; fixed | [report](2026-12-13-gemini-phase-1-step-05-lens-a.md) |
| 5 | buffer manager | [step-05-buffer-manager.md](../phase-1/step-05-buffer-manager.md) | B | done | `192deb5` | reject; fixed | [report](2026-12-14-gemini-phase-1-step-05-lens-b.md) |
| 6 | recovery and checkpoints | [step-06-recovery-and-checkpoints.md](../phase-1/step-06-recovery-and-checkpoints.md) | A | done | `192deb5` | reject; fixed, one gap documented | [report](2026-12-13-gemini-phase-1-step-06-lens-a.md) |
| 6 | recovery and checkpoints | [step-06-recovery-and-checkpoints.md](../phase-1/step-06-recovery-and-checkpoints.md) | B | done | `192deb5` | reject; fixed | [report](2026-12-14-gemini-phase-1-step-06-lens-b.md) |
| 7 | page mapping with high-water allocation | [step-07-page-mapping.md](../phase-1/step-07-page-mapping.md) | A | done | `192deb5` | reject; fixed, one limit documented | [report](2026-12-13-gemini-phase-1-step-07-lens-a.md) |
| 7 | page mapping with high-water allocation | [step-07-page-mapping.md](../phase-1/step-07-page-mapping.md) | B | done | `192deb5` | reject; fixed | [report](2026-12-14-gemini-phase-1-step-07-lens-b.md) |
| 8 | B+tree with splits | [step-08-btree.md](../phase-1/step-08-btree.md) | A | done | `192deb5` | reject; fixed | [report](2026-12-13-gemini-phase-1-step-08-lens-a.md) |
| 8 | B+tree with splits | [step-08-btree.md](../phase-1/step-08-btree.md) | B | done | `192deb5` | reject; fixed | [report](2026-12-14-gemini-phase-1-step-08-lens-b.md) |
| 9 | `columnite-types` and the key encoding | [step-09-types-and-keys.md](../phase-1/step-09-types-and-keys.md) | A | done | `192deb5` | approve with findings; fixed | [report](2026-12-13-gemini-phase-1-step-09-lens-a.md) |
| 9 | `columnite-types` and the key encoding | [step-09-types-and-keys.md](../phase-1/step-09-types-and-keys.md) | B | done | `192deb5` | reject; fixed | [report](2026-12-14-gemini-phase-1-step-09-lens-b.md) |
| 10 | hot row page, system root, row ID tree, indexes and the table | [step-10-rows-and-tables.md](../phase-1/step-10-rows-and-tables.md) | A | done | `192deb5` | reject; fixed | [report](2026-12-13-gemini-phase-1-step-10-lens-a.md) |
| 10 | hot row page, system root, row ID tree, indexes and the table | [step-10-rows-and-tables.md](../phase-1/step-10-rows-and-tables.md) | B | done | `192deb5` | reject; fixed | [report](2026-12-14-gemini-phase-1-step-10-lens-b.md) |
| 11 | `columnitectl check`, the scenario `storage` and the measurement tools | [step-11-check-and-gate.md](../phase-1/step-11-check-and-gate.md) | A | done | `192deb5` | reject; fixed | [report](2026-12-14-gemini-phase-1-step-11-lens-a.md) |
| 11 | `columnitectl check`, the scenario `storage` and the measurement tools | [step-11-check-and-gate.md](../phase-1/step-11-check-and-gate.md) | B | done | `192deb5` | approve with findings; fixed | [report](2026-12-14-gemini-phase-1-step-11-lens-b.md) |

## Phase 1: broad reviews of the whole phase (ADR 0021, item 1)

Two lenses over the storage engine end to end, each in two parts, one fresh session per part, with the
[prompt](../s4-review-prompt.md) and the [brief](../phase-1/milestone.md). The reviewed commit is the one that
adds the brief and this table, frozen before the first run; the per-step reviews above are done. Gemini 4
Carbon, high effort, run by the maintainer, is of another model family than the author (ADR 0015, item 4). No
gate of Phase 1 closes while a row here is pending.

| Lens | Part | Status | Reviewed commit | Verdict | Report |
| --- | --- | --- | --- | --- | --- |
| A | 1, the running engine (questions 1–3, 7) | done | `55edbfc` | reject; fixed | [report](2026-12-14-gemini-phase-1-broad-lens-a-part-1.md) |
| A | 2, opening and checking (questions 4–7) | done | `55edbfc` | reject; fixed, two items deferred | [report](2026-12-14-gemini-phase-1-broad-lens-a-part-2.md) |
| B | 1, security and errors (questions 8–10) | done | `55edbfc` | reject; fixed, two limits documented | [report](2026-12-14-gemini-phase-1-broad-lens-b-part-1.md) |
| B | 2, performance, resources and measurement (questions 11–13) | done | `55edbfc` | approve with findings; three fixed, three documented | [report](2026-12-14-gemini-phase-1-broad-lens-b-part-2.md) |

## Phase 2: broad reviews of milestone 2A (ADR 0021, item 1)

Two lenses over transactions end to end, each in two parts, one fresh session per part, with the
[prompt](../s4-review-prompt.md) and the [brief](../phase-2/milestone-2a.md). The code is that of the commit that adds the
brief, `0e9ec20`; what followed before the reviews changes documents only. Lens A by Claude Opus 5.6, of the
author's model family, as agents that the authoring session started with the prompt and one lens only. Lens B by
Codex, another model family (ADR 0015, item 4). Milestone 2A does not close while a row here is pending.

| Lens | Part | Status | Reviewed commit | Verdict | Report |
| --- | --- | --- | --- | --- | --- |
| A | 1, the running engine (questions 1–3, 7, 8, 10, 15) | done | `0e9ec20` | approve with findings; see below | [report](2026-12-25-claude-opus-5.6-phase-2a-lens-a-part-1.md) |
| A | 2, undo, recovery and reuse (questions 4–6, 9, 15) | done | `0e9ec20` (checkout of `028beac`, the same code) | reject; fixed, one gap open; follow-up due | [report](2026-12-25-claude-opus-5.6-phase-2a-lens-a-part-2.md) |
| B | 1, security and errors (questions 11–13) | done, by Claude Opus 5.6 | `0e9ec20` | **reject**; fixed, one limit accepted; follow-up due | [report](2026-12-25-claude-opus-5.6-phase-2a-lens-b-part-1.md) |
| B | 2, performance and resources (question 14) | done | `0e9ec20` | **reject**; fixes in P2-A13; follow-up due | [report](2026-12-25-codex-phase-2a-lens-b-part-2.md) |

**A1.** No defect in the engine; three gaps in the evidence. F1 (nothing tested the second look of the index cleaner): closed by
the reviewer's test. F3 (the simulator checked only for unique keys that an error waits for the commits it has
seen): it does now for `40001` and for changes of tables and indexes that are gone. The two calls that the reviewer thinks are redundant
stay, since that is not proven. F2 (the simulator accepts any deadlock and does not notice a lost wake): fixed for
waits for rows and keys in `lists` (P2-A15), which catches the three defects that the reviewer tried; `table` and `catalog` still accept any deadlock.

**A2.** F1 (blocking): a damaged list of free pages could name the root of a live tree, and the next `CREATE TABLE` stopped the
server. Creating a table or an index now asks whether the record fits before anything is changed, and answers `XX001`.
`storage` seed 5111 passes. A list that names a page in use that is no root is still not noticed; lost writes of
pages are left to Phase 3 (P1-A7). F2 (no scenario noticed that undo reserves too little): `UndoSpace::step` asserts it now; with the
reviewer's defect 499 of 500 seeds of `table` fail and all of `catalog`. F3 (freeing a tree without waiting for permits fails in
2 of 10,000 seeds only): open; four directed tests cover it. The test that failed in the `sim` profile expected an
acceptance that broad review A2 of Phase 1 had already turned into a refusal; the test is corrected.

**B1.** Codex was cut off: the provider's filter for cybersecurity stopped the session before a report was written. It left
two tests that fail on the unchanged code, both confirmed by the author: savepoints are not counted against the memory budget
(also B2's F1), and recovery accepts a second compensation that skips a change. Both are fixed with P2-A13, but do not replace the
review. The maintainer has decided that a fresh session of Claude does this part. So no other model family has reviewed the
security part in full; ADR 0015, item 4, is met by B2.

The session of Claude had the same prompt and commit. F1 (a listed page that the same operation uses stops the server) and F2 (the highest ID on the
system root does too): fixed, `XX001`. F3 (undo without end after a crafted compensation): the count of P2-A13 had closed it
already; undo now also refuses a `prev` that does not go back. No test can tell this second check
from the count, which refuses the same log first. F4 (savepoints): fixed before, with P2-A13. F5 (a listed page with rows of
another table is given out, and the rows are lost): accepted as a limit in P2-A10, its test shows that the check of the files finds it.
F6: the unchecked record of `CREATE TABLE` was fixed after A2; the search in redo that is quadratic in one group stays.

**B2.** The author has repeated its measurements on `922e1d1`: 32 MiB of savepoints under a budget of 16 MiB (F1); 2,130,312
bytes of row locks where 2,032,112 are charged (F3); 0.43 s instead of 0.06 s for the same work beside 4,096 idle
transactions (F4). F2, F5 and F6 are findings from reading, without a test.
Fixed with P2-A13: F1, F3, F4, F5, and the filling of an index in F6. Left to 2B, as known limits: the number of open transactions and held
statements (F2, which the reviewer calls blocking), since the sessions that have to bound them come there, and scans that decode
a whole page. Left to 2C: the listing of the catalog. The follow-up review has to accept that.

### Follow-ups of milestone 2A

| Lens | Part | Status | Reviewed diff | Verdict | Report |
| --- | --- | --- | --- | --- | --- |
| A | 1 and 2 | done, by Claude Opus 5.6 | `0e9ec20..2966195` | approve with findings; the simulator extended | [report](2026-12-25-claude-opus-5.6-phase-2a-lens-a-follow-up.md) |
| B | 1 | done, by Claude Opus 5.6 | `0e9ec20..08f207e` | **reject**; fixed with P2-A14; follow-up due | [report](2026-12-25-claude-opus-5.6-phase-2a-lens-b-part-1-follow-up.md) |
| B | 1, P2-A14 | done, by Claude Opus 5.6 | `08f207e..f8a9977` | **reject**; fixed; follow-up due | [report](2026-12-25-claude-opus-5.6-phase-2a-lens-b-part-1-p2-a14.md) |
| B | 1, P2-A14, slots | done, by Claude Opus 5.6 | `f8a9977..ba06f89` | **reject**; fixed; follow-up due | [report](2026-12-25-claude-opus-5.6-phase-2a-lens-b-part-1-slots.md) |
| B | 1, P2-A14, one slot twice | done, by Claude Opus 5.6 | `ba06f89..7c95310` | **reject**; fixed with the amendment of P2-A14; follow-up due | [report](2026-12-25-claude-opus-5.6-phase-2a-lens-b-part-1-one-slot-twice.md) |
| B | 1, amendment of P2-A14 | done, by Claude Opus 5.6 | `7c95310..7932b82` | approve with findings | [report](2026-12-25-claude-opus-5.6-phase-2a-lens-b-part-1-proof.md) |
| B | 2 | cut off, see below; then done by Claude Opus 5.6 | `0e9ec20..6a80ee2` | approve with findings; F1 and F2 left to the start of 2B | [report](2026-12-25-claude-opus-5.6-phase-2a-lens-b-part-2-follow-up.md) |

**A.** No defect in the engine. F1 (no scenario filled an index from a page with more than one portion of rows) and F2 (none released a
savepoint): the scenario `table` does both now, also with older savepoints, and a defect built into each of the two is
seen by it. The scenario `catalog` still fills no such index. In 4,000 seeds the longer scenario then failed twice, for a
rule of the model: a dropped tree that cannot be read because of an injected I/O error stays until the next opening, as designed. F3 (a threshold that was lowered): raised from 10 to 15, but the case still
comes by chance. F4 (the handle of a released savepoint can work again): 2B must not rely on `NoSavepoint` for names of savepoints.

**B1.** F1 (a listed page that an open transaction has changed stops the server or the next opening) shows that the limit accepted after B1 was
worse than its text said: fixed with P2-A14. F2 (an undo position before the first change; a panic with debug assertions only): refused with
`XX001`. F3 (no test sees that the check of `prev` is missing): stays, two checks end the same loop, and the note says so.

**B1, P2-A14.** F1 (a damaged mapping gives a free page the slot of another page, which is overwritten) and F3 (an I/O error counts as free): fixed. F2 (an ID
on the list that cannot be right still blocks allocations): stays, with the reason in P2-A14.

**B1, slots.** F1 (one allocation takes two free pages that have one torn slot): fixed. F2 and F3 (I/O errors keep a dropped tree, or the rest
of the list, from being used): stay, with the reason in P2-A14. F4 (the scenarios excused too much): I/O errors have their own count, and no scenario excuses a
suspicion any more.

**B1, one slot twice.** F1 (the other page is written and leaves memory while the slot is read): fixed with a new rule, a listed page is taken only on
proof that the slot is its own. One of the reviewer's two tests was not taken over: the simulated disk forbids the overlap of read and write that it makes. F2 (what
`distrusted` counts): text corrected. The fixes of the two rows above had been committed without the EGM review that the project asks for; the round for this one covered them.

**B1, amendment.** F1 is exception (c) of P2-A14, now with this example. The reviewer approves only if (c) is accepted as a limit, so the maintainer decides that with the
sign-off. F2 (after a silent fault the scenarios accept any suspicion) and F3 (`check` does not report a damaged free page): open, low. Three of the four tests were taken over; the fourth shows (c).

**B2.** The provider's filter stopped Codex again before a report was written. It left two tests that failed on `2ca72a7`, both confirmed by the
author and fixed: cancelled rollbacks to a savepoint left wakers behind without a bound, and a queue that had become shorter took more
memory than was charged.
The maintainer then approved a fresh session of Claude for this follow-up; the first review of this lens was by Codex, so the rule of another model family is met. F1 (a
list that is partly freed is not charged; bounded, for a short time) and F2 (each rollback to a savepoint resizes the undo list): open, for the start of 2B (P2-A13). F3 (a damaged free page
costs a read for each allocation): written down in P2-A14, and its test was taken over. The tests of F1 and F2 fail until they are fixed; they are in the report.
