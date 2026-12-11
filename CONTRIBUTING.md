# Contributing to Columnite

Thank you for helping. Before the first pull request, please read this page and the
engineering rules in [Architecture and rules](docs/design/02-architecture-and-rules.md).
External contributions require the [CLA](CLA.md).

## Workflow

1. Open an issue for anything larger than a small fix, so the design can be agreed first.
2. Keep commits small and finished: each one builds, passes `cargo xtask ci`, and does one
   thing. Write commit messages in English, in the imperative ("Add WAL segment header").
3. Decisions that are hard to reverse (persistent formats, durability, `unsafe`, security,
   performance trade-offs) get an ADR in `docs/adr/` (start from `0000-template.md`).

## The rules, in short

| Group | Examples |
| --- | --- |
| **M** architecture | Layers L0–L4 only depend downwards (`cargo xtask check-layers`); OS access only in `columnite-sys` (clippy `disallowed-methods`); no global mutable state; no tokio. |
| **C** code | `unsafe` only in the crates listed in C1, each block with a `// SAFETY:` comment; no `unwrap`/`expect` outside tests; overflow checks on in release; no `dyn` or allocation on hot paths; code and docs in English. |
| **T** testing | Every bug gets a test first; failing simulation seeds go to `testing/sim/regressions.txt` and are never removed; line coverage stays at or above 95%. |
| **P** performance | Changes on hot paths come with a benchmark; complexity is documented. |
| **S** security | Untrusted input is fuzzed; vulnerabilities go through [SECURITY.md](SECURITY.md). |

## Code style

- `cargo fmt` (max width 100) and `cargo clippy --all-targets -- -D warnings` (pedantic).
- Every source file starts with an SPDX header: `// SPDX-License-Identifier: AGPL-3.0-only`
  (`Apache-2.0` in `crates/gem-api`). `cargo xtask check-spdx` checks it.
- Public items have rustdoc with Google-style sections where relevant: a summary line, then
  `# Arguments`, `# Returns`, `# Errors`, `# Panics`, `# Safety`, `# Complexity`,
  `# Examples` (examples run as doctests).
- Default to `pub(crate)`; make an item `pub` only when another crate needs it.

## Tests

```sh
cargo xtask ci            # everything CI runs, on this machine
cargo xtask docker-test   # the same on Linux with the io_uring backend
cargo nextest run -p columnite-sys
cargo run -p columnite-sim --profile sim -- crash-durability --from 0 --seeds 100000
```

A failing simulation seed prints a reproduction command. Fix the bug, add the seed line to
`testing/sim/regressions.txt`, and the regression test replays it forever.

## Documentation

Diagrams are Mermaid blocks inside Markdown; image files are not accepted.
