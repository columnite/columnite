# S4 final follow-up, CRC32C, lens A: fa0fe97

Fourth follow-up by the same Claude Opus 5.5 reviewer session (agent, own checkout). Saved unchanged.

Reviewed at 416b97d (no differences from fa0fe97 outside `docs/review/reports/`).

## Verdict: `approve`

H1 and H2 are resolved. I found no new defect and no false sentence that matters.

## Findings

None. `files()` still skips a directory named `target` beside a `Cargo.toml`, so a package committed there would not be seen. That is a build directory by convention, so I count it as concealment, which ADR 0019 already leaves to review.

## Changed answers

- **Q6: yes** (was no), within the purpose and gaps that ADR 0019 states. `unsafe_violations` now starts from every `Cargo.toml` in the repository.
- **Q1 to Q5 and Q7: yes**, unchanged; the CRC32C code is not in the diff.

## Evidence

Exit codes of `cargo xtask check-unsafe`:

| Case | Exit |
| --- | --- |
| Clean tree | 0 |
| H1, `testing/fuzz2` with its own workspace and lock file | 1, root file reported |
| H1 without a lock file | 1, metadata error |
| H1, package as a member of a separate virtual workspace | 1, reported |
| Separate workspace nested in `crates/sys/n` | 1, reported |
| Package in `gems/o`, in no workspace | 1, metadata error |
| H2, root `target` as a symbolic link | 0 |
| H2, `testing/fuzz/target` as a symbolic link | 0 |
| Another symbolic link (dangling) | 1, stops as intended |
| G1, G3 and G4 replayed | 1 each |

**Mutation:** limiting the loop to the root manifest makes the H1 case pass (exit 0), so the new loop is what closes it.

On the unchanged code, the 9 `xtask` tests pass, and fmt, clippy for `xtask` with `-D warnings`, and `check-spdx` are clean.

**Limits:** macOS AArch64 only, and not the full `cargo xtask ci`. I did not replay G2, G5 and G6 this round. Rule 1 was followed. Everything is reverted, the checkout is clean, and nothing was committed.
