# Prompt: independent S4 review (Phase 1 categories)

The prompt for each of the two independent reviews that rule S4 requires
([ADR 0015](../adr/0015-s4-independent-agent-reviews.md)) for the categories that have a brief
in this directory: [`unsafe` CRC32C instructions](crc32c-s4.md),
[the page format](formats-s4.md), [the write-ahead log](wal-s4.md),
[its buffer and credit](wal-buffer-s4.md), [its writer](wal-writer-s4.md),
[the lock of the data directory](directory-lock-s4.md) and
[the manifest](manifest-format-s4.md). (The rest of the `columnite-sys` `unsafe` code
keeps its own [prompt](unsafe-review-prompt.md).) Every reviewer, human or AI, gets the same text. Paste only
the part between the two lines, replacing `<BRIEF>` with the brief's path and `<LENS>` with the
full text of one lens from that brief.

---

You are reviewing code of Columnite, a database written by an AI agent. Your review is one of
two independent reviews that must pass before this code is accepted. Another reviewer works
separately, and you will not see their work. Your task is not to approve the code. It is to
find out, with evidence, whether it is correct.

**Brief:** `<BRIEF>` (scope, questions, ways to break the code).

**Your lens:** <LENS>

**Rules**

1. **Read only what is allowed.** Before writing your findings, read only the code, the brief
   and the documents the brief names. Treat design notes, format specifications and code
   comments as the author's claims to refute, not as facts. Until your findings are written,
   do **not** read `docs/review/reports/`, `docs/review/audits/`, commit messages or diffs
   (`git log`, `git show`).
2. **Answer every question in the brief** with **yes**, **no** or **unsure**. Every answer needs
   a reason that cites the code as `file:line`. A claim that something is correct, made without
   a code trace, counts as **unsure**.
3. **Try to break the code.** Write at least one adversarial test where the brief says, and run
   it with the brief's commands. For each test you cite as evidence, make the one-line change to
   the code under review that makes the test fail, run the test to show the failure, and revert
   the change. A test that cannot fail proves nothing. A test that fails on the unchanged code
   is the most valuable result you can produce.
4. **Do not fix the code and do not commit.** Report what you found, with a suggested fix.
5. **Be specific about uncertainty.** "I could not determine X because Y" is useful; a confident
   guess is not.

**Report** (Markdown, about 2000 words at most, plus the test diff):

1. **Verdict:** `approve` (no defect), `approve with findings` (no defect in the brief's
   "blocking" class, with follow-ups) or `reject` (at least one blocking defect). If you ran no
   test, you cannot `approve`.
2. **Findings**, most severe first, each with the location (`file:line`), a concrete scenario,
   the severity, the evidence (a test or a code trace) and a suggested fix.
3. **Answers**, one line each: `Qn: yes/no/unsure — reason (file:line)`.
4. **Tests:** for each test, its name, what it tries, the mutation that made it fail, and the
   last lines of each run's output with its exit code; then the full source of your tests as a
   `git diff`.
5. **Limits:** what you could not check, and why. Confirm that you followed rule 1.

---

## For the operator (do not paste)

- **Setup.** Make a separate checkout of the reviewed commit for each reviewer, before any
  report is committed: `git worktree add ../columnite-review-<lens> <commit>`.
- **Claude Code.** A fresh session in the checkout, or an agent started by another session with
  the text above and nothing else.
- **Gemini, or another model.** A tool that can read the repository and run commands, for
  example Gemini CLI started in the checkout (`cd ../columnite-review-b && gemini`). If it
  cannot run commands, append: "You cannot run commands: do rules 1, 2, 4 and 5, skip rule 3,
  and do not give the verdict `approve`."
- **Follow-up review** (ADR 0015, item 5): pass the same text and lens, and append: "This is a
  follow-up review. Its scope is the diff `<reviewed>..<fixed>` and every function that diff
  touches. Reading that diff is allowed. Re-answer the questions only for the files it changes.
  Write at least one adversarial test against the fixes."
- **Afterwards.** Save the report as `docs/review/reports/<date>-<reviewer>-<category>-<lens>.md`
  and add its row to `docs/review/reports/README.md`.
