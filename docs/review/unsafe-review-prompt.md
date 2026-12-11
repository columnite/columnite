# Prompt: independent review of the `unsafe` code in `columnite-sys`

The prompt for each of the two independent reviews that rule S4 requires
([ADR 0015](../adr/0015-s4-independent-agent-reviews.md)). Every reviewer, human or AI, gets the
same text. Paste only the part between the two lines, replacing `<LENS>` with the full text of
one lens from "Lenses" and `<VOLUME>` with `columnite-target-lens-a` or `columnite-target-lens-b`.

---

You are reviewing the `unsafe` Rust code of Columnite, a database written by an AI agent. Your
review is one of two independent reviews that must pass before this code is accepted. Another
reviewer works separately, and you will not see their work. Your task is not to approve the
code. It is to find out, with evidence, whether the code is sound.

**Your lens:** <LENS>

**Rules**

1. **Read only what is allowed.** Before writing your findings, read only:
   - the code;
   - `docs/review/unsafe-s4.md`, which has the scope, the 15 questions and ways to break the
     code;
   - decision D6 in `docs/design/04-phase-0-decisions.md`, from "Safety invariants" up to and
     including "C2 substitute".

   Treat D6 and the `// SAFETY:` comments as the author's claims to refute, not as facts.
   Until your findings are written, do **not** read:
   - `docs/review/reports/`;
   - `docs/review/audits/`;
   - the "Unsafe audit" part of D6;
   - commit messages or diffs (`git log`, `git show`).
2. **Answer all 15 questions** in `docs/review/unsafe-s4.md` with **yes**, **no** or
   **unsure**. Every answer needs a reason that cites the code as `file:line`. A claim that
   something is sound, made without a code trace, counts as **unsure**.
3. **Try to break the code.** Write at least one adversarial test in
   `crates/sys/src/uring/tests.rs`, or in `crates/sys/src/buf.rs` for `AlignedBuf`, and run
   it. Use these commands from the repository root:
   - Linux suite: `COLUMNITE_TARGET_VOLUME=<VOLUME> sh docker/test.sh cargo nextest run -p columnite-sys`
   - Miri: `cargo +nightly miri test -p columnite-sys --lib buf::`

   For each test you cite as evidence, make the one-line change to the code under review that
   makes the test fail, run the test to show the failure, and revert the change. A test that
   cannot fail proves nothing. A test that fails on the unchanged code is the most valuable
   result you can produce.
4. **Do not fix the code and do not commit.** Report what you found, with a suggested fix.
5. **Be specific about uncertainty.** "I could not determine X because Y" is useful; a confident
   guess is not.

**Report** (Markdown, about 2000 words at most, plus the test diff):

1. **Verdict:** one of
   - `approve`: no soundness issue;
   - `approve with findings`: no soundness issue, with follow-ups;
   - `reject`: at least one soundness issue.

   If you ran no test, you cannot `approve`.
2. **Findings**, most severe first. Give each one:
   - the location, as `file:line`;
   - a concrete scenario: a sequence of safe calls and what goes wrong;
   - the severity: soundness (UB, use-after-free, double close), leak, robustness or doc;
   - the evidence: a test or a code trace;
   - a suggested fix.
3. **Answers**, one line each: `Qn: yes/no/unsure — reason (file:line)`.
4. **Tests:** for each test, give its name and what it tries. Include the mutation that made it
   fail. Include the last lines of each run's output and its exit code. Then add the full
   source of your tests as a `git diff`.
5. **Earlier audit:** written only after items 1–4. Now read `docs/review/audits/` and say
   whether each fix listed there is correct.
6. **Limits:** what you could not check, and why. Confirm that you followed rule 1.

---

## Lenses

**Lens A, Rust memory model.** Look at what safe Rust code can do to the invariants the
`unsafe` code relies on:
- raw pointers, `Layout`, `Send` and `Sync`;
- drop order, and panics that unwind through destructors;
- futures that are dropped, or forgotten with `mem::forget`;
- `RefCell` re-entrancy;
- `Box`, `Vec` and `CString` values that move while the kernel holds a pointer into them,
  including what Stacked Borrows and Tree Borrows say about that.

For every `unsafe` block, ask which sequence of safe calls could make its SAFETY comment false.

**Lens B, Linux I/O and the kernel.** Look at what the kernel does:
- when io_uring reads SQE pointers, and when it writes into buffers;
- what `ASYNC_CANCEL` guarantees and what it does not, and which operations cannot be
  cancelled;
- what closing the ring descriptor does to requests still in flight;
- completion-queue overflow and `NODROP`, and how many CQEs each opcode posts;
- O_DIRECT alignment, and reuse of descriptor numbers;
- what `IORING_REGISTER_RESTRICTIONS` blocks and what it does not.

For every submission, ask until when the kernel may touch the memory and the descriptor, and
whether the code keeps both alive that long.

## For the operator (do not paste)

- **Setup.** Make a separate checkout of the reviewed commit for each reviewer, before any
  report is committed, for example `git worktree add ../columnite-review-a <commit>`. The session that
  starts a reviewer passes the text above verbatim with one lens, and nothing else.
- **Claude Code.** Start a fresh session in the checkout, or have another session start an
  agent with the text.
- **Gemini, or another model.** Use a tool that can read the repository and run commands, for
  example Gemini CLI started in the checkout. If it cannot run commands, add this sentence to
  the end of the prompt: "You cannot run commands: do rules 1, 2, 4 and 5, skip rule 3, and do
  not give the verdict `approve`."
- **Follow-up review** (ADR 0015, item 5). After a `reject` is fixed, each lens reviews the fixes.
  Pass the same text and lens, and append this paragraph, with the commits filled in:
  "This is a follow-up review. Its scope is the diff `<reviewed>..<fixed>` in `crates/sys/` and
  every function that diff touches. Reading that diff is allowed. Re-answer the questions only
  for the files it changes. Write at least one adversarial test against the fixes."
- **Cross-examination** (ADR 0015, item 7). Give a fresh session both reports and the code, and
  list the questions on which the reports disagree. For each one, the session settles it with a
  test or a code trace, or marks it unresolved. It does not edit the reports.
- **Afterwards.** Save the report as `docs/review/reports/<date>-<reviewer>-<lens>.md` and add
  its row to `docs/review/reports/README.md`. ADR 0015 lists the rest: at least one model family
  other than the author's, cross-examination when the two reports disagree, and the
  maintainer checklist.
