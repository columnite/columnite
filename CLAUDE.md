# Columnite — working rules for AI agents

Design sources: `docs/design/01-research.md`, `docs/design/02-architecture-and-rules.md`,
`docs/design/03-phase-plan.md` (Turkish originals in `docs/design/tr/`). The engineering
rules (M1–M9, C1–C10, T1–T5, P1–P4, S1–S8) in `02-architecture-and-rules.md` apply to all code.

## Mandatory rules

1. **EGM review for hard decisions.** Any decision that is undecided or borderline, critical
   (durability, correctness, persistent formats, `unsafe`), security-related, or a
   performance/optimization trade-off must go through EGM review before it is committed:
   write it as a short design note or ADR, run the `egm:egm-design`,
   `egm:egm-inventive-catalyst` and `egm:egm-zoom-out` reviewer agents (add
   `egm:egm-implementation-readiness` / `egm:egm-codebase-details` once code exists),
   and fold the findings back in. Record the outcome in the ADR.
2. **Diagrams are Mermaid.** Documentation diagrams are ```` ```mermaid ```` blocks; no PNG
   or other image files.
3. **Coverage gate.** Line coverage stays at or above 95% (`cargo xtask coverage`).
4. **Docstrings.** Public items use Google-style rustdoc sections: summary, `# Arguments`,
   `# Returns`, `# Errors`, `# Panics`, `# Safety`, `# Complexity`, `# Examples` as relevant.
5. **Commits.** Commit step by step, each commit a finished, tested piece of work. Commits and
   PRs never name Claude as author, co-author or contributor: no `Co-Authored-By` trailers, no
   "Generated with" lines.
6. **Language.** Code, comments, commits and new docs are in English (rule C9).

## Commands

- `cargo xtask ci` — fmt, clippy, tests, layer and SPDX checks, coverage gate.
- `cargo xtask docker-test` — the same plus the Linux `uring` backend, inside Docker.
