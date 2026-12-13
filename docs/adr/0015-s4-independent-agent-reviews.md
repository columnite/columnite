# ADR 0015: Rule S4 is met by two independent reviews, which may be AI reviews

- **Status:** Accepted; *when* the reviews take place is changed by [ADR 0021](0021-reviews-per-milestone.md)
- **Date:** 2026-12-11
- **Source:** maintainer decision. Columnite has one maintainer, so it cannot find two human
  reviewers for every agent-written change to `unsafe` code, persistent formats or transaction
  logic.

## Context

Rule S4 required two human reviews for agent PRs that touch a persistent format, `unsafe` code
or transaction logic. The project has a single maintainer and no second human reviewer, so the
rule could never be met. Such a rule ends up either bypassed silently, which the rules forbid, or
blocking the work forever. The `unsafe` code in `columnite-sys` has waited on it since Phase 0.

The two reviews exist to bring in two looks that are independent of the author and of each
other, from reviewers who try to break the change. Two AI reviews can serve that purpose, but
their weaknesses differ from human ones:

- **Correlated blind spots:** between the two reviewers, and between the reviewers and the
  author when the same model family wrote the code.
- **Anchoring:** a reviewer that sees the author's reasoning, an earlier verdict or the other
  review tends to agree with it.
- **Unbacked claims:** a model can say "this is sound" confidently and without proof.
- **Verdict shopping:** reruns until one says `approve`.

This ADR is the single source of the rules. The [review brief](../review/unsafe-s4.md) and
the [prompt](../review/unsafe-review-prompt.md) apply them to `unsafe` code. The
[sign-off record](../review/reports/README.md) records the results.

## Decision

1. **New rule S4.** AI agents open PRs but cannot merge them. Agent PRs that touch a persistent
   format, `unsafe` code or transaction logic need **two independent reviews** with different
   lenses. Each review is done by a human who is not the author, or by an AI reviewer that
   follows the rules below. The maintainer decides on every finding, records the sign-off and
   merges.
2. **Scope.** This applies to a category only once its brief and prompt exist in
   `docs/review/`. Today that is `unsafe` code. Persistent formats and transaction logic get
   their own briefs before their first S4 review (Phase 1). Cryptography was added to rule
   S4 by [ADR 0020](0020-cryptography-policy.md); its brief comes with the first such code (Phase 2).
3. **Independence.**
   - Each AI review runs in a fresh session. It works in its own checkout of the reviewed
     commit, made before any report is committed.
   - The session that starts a reviewer passes the prompt verbatim plus one lens, and
     nothing else. That session may be the authoring session only under this restriction. The
     record names the prompt's commit.
   - Before writing its findings, the reviewer does not read:
     - `docs/review/reports/` (other reports and the sign-off record);
     - `docs/review/audits/`, or the "Unsafe audit" part of D6;
     - commit messages or diffs.
     The author's claims (D6 invariants, `SAFETY` comments) are given to the reviewer as claims
     to refute. Nothing enforces these limits except the instruction. The report states that
     the reviewer followed them.
   - At least one of the two reviews comes from a model family other than the author's (the
     author model is recorded). If that is not possible, the maintainer records why.
4. **Evidence.**
   - Every answer cites code as `file:line`. A soundness claim without such a trace counts as
     **unsure**.
   - Every review runs at least one adversarial test. For each test it cites as evidence, it
     shows the one-line change to the code under review that makes the test fail, applies the
     change, shows the failure, and reverts it.
   - The report contains the test source (as a diff) and the end of each command's output,
     with its exit code.
   - A review that ran no test cannot `approve`. It still counts for the findings it reports.
5. **Verdicts.**
   - `approve` and `approve with findings` both count toward S4. `reject` means a soundness
     issue was found.
   - An `approve` that has an **unsure** answer about memory or descriptors counts only after
     the maintainer resolves each unsure answer with a test or a code trace.
   - The maintainer may downgrade a soundness finding only with a test or a trace that refutes
     it. If the reviewer's evidence still stands, a third independent review decides.
   - After a fix, a **follow-up review** by each lens covers:
     - the fix diff and every function it touches;
     - the questions again, for the changed files.
     It gets its own row and verdict.
6. **Every run counts.** Every review run is saved and listed in the record, including runs
   that are discarded. Only the maintainer can discard a run, and the reason is recorded. The
   soundness findings of a discarded run must still be handled.
7. **Cross-examination.** When the two reviews disagree on any question (yes against no or
   unsure), a third fresh session settles it. It gets both reports and the code, and should
   preferably come from a model family not used yet. For each disagreement it writes a test
   that decides the question, or it marks the question unresolved for the maintainer. It does
   not edit the reports.
8. **Sign-off.** S4 is met for a commit when all of the following hold:
   - two reviews with different lenses count for that commit (item 5);
   - every finding and every unsure answer is handled;
   - every disagreement is settled (item 7).

   A review of an earlier commit also counts if the reviewer has seen the diff of every file
   in the brief's scope since that commit. The record lists that diff.
9. **Human review remains preferred.** When a second maintainer joins, at least one of the two
   reviews of `unsafe` code should be human again, and this ADR is revisited.

## Consequences

- The `unsafe` code in `columnite-sys` can be signed off without a second human, which closes the S4
  item on the Phase 0 gate's open list.
- The guarantee is weaker than two expert humans. Two models can share a misconception about
  io_uring or the Rust memory model. The mitigations are:
  - tests that are shown to fail when the invariant is removed;
  - a model family other than the author's;
  - separate lenses;
  - cross-examination of disagreements;
  - the maintainer's decision on every finding.
- Each such PR costs two or three review runs. The brief and the prompt make reruns cheap.
- Rule S3 (every PR is reviewed by a human other than its author) is unchanged: the maintainer
  is that human for agent-written PRs.

## EGM review

Reviewers: `egm-design`, `egm-zoom-out`, `egm-inventive-catalyst`.

**Adopted:**
- **From `egm-design`:**
  - Every run is recorded and only the maintainer discards a run, against verdict shopping
    (item 6).
  - Reviewers do not read reports, the sign-off record, audits or commit history; the sign-off
    table moved out of the brief (item 3).
  - The author's claims are given as claims to refute.
  - The starting session passes the prompt verbatim.
  - At least one review uses a model family other than the author's.
  - The rule on reviews that ran no tests is now consistent.
  - The test diff and the command output go in the report.
  - Unsure answers must be resolved before an `approve` counts.
  - Soundness findings can be downgraded only with evidence; follow-up reviews have a defined
    scope (item 5).
  - The sign-off condition can now be checked, and the record has more columns.
  - The scope is limited to categories that have a brief (item 2).
  - The maintainer has a checklist.
- **From `egm-zoom-out`:**
  - Questions are neutral, not answered in advance.
  - One test command, with a target volume per lens.
  - The exact sentence for tools that cannot run commands.
  - The ASan target is the host triple, not a fixed architecture.
  - Each rule lives in one place: the ADR for the rules, the prompt for lenses and the report
    format, the record for verdicts; D6 points to the audit file instead of repeating it.
  - The operator section of the prompt is marked as not to be pasted.
- **From `egm-inventive-catalyst`:**
  - Each cited test comes with a mutation that makes it fail (item 4).
  - Cross-examination settles disagreements between the reviews (item 7).

**Not adopted now:** seeded faults, meaning defects planted in the reviewer's checkout to show
that the reviewer finds them. They cost the maintainer real work for every review and need new
defects each time. A full `cargo mutants` run over `uring/` and `buf.rs` is also left out: it is
slow in Docker and needs triage of equivalent mutants. Both are reconsidered if the reviews
miss a defect that is found later.
