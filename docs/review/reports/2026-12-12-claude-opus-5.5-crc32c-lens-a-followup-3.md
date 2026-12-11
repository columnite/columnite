# S4 third follow-up, CRC32C, lens A: cdf47be

Third follow-up by the same Claude Opus 5.5 reviewer session (agent, own checkout). Saved unchanged.

Reviewed at c4ee47c (no differences from cdf47be outside `docs/review/reports/`).

## Verdict: `reject`, narrowly

G1 to G6 are all resolved, and the CRC32C code is unchanged. One new gap, H1, makes a sentence in ADR 0019 false and Q6 a literal "no", which the brief makes blocking. It cannot reach the server. A small fix, or naming the gap in the ADR, would be enough for me to approve.

## Findings

**H1 (blocking by the brief's rule, low practical risk): a separate workspace is never checked.**
- **Location:** `unsafe_violations` in `xtask/src/main.rs` reads only `Cargo.toml` and `testing/fuzz/Cargo.toml`. ADR 0019 says "every local package".
- **Scenario:** I added `testing/fuzz2` with its own `[workspace]` table, as `testing/fuzz` has, and a plain `unsafe { }` without `forbid`. It compiles. `check-unsafe`, `check-spdx` and `cargo fmt --all --check` all exit 0. No gate file or existing manifest changes, so this can be an honest mistake, for example a second fuzz package.
- **Limit of the harm:** CI does not build such a package. Once either known workspace depends on it, the check sees it.
- **Fix:** `files()` already walks the repository. Run the metadata check for every `Cargo.toml` found, or report any manifest that neither workspace covers. Otherwise, name the gap in the ADR.

**H2 (low): a symlinked `target` breaks the check.** `files()` does not follow links, so it lists the link as a file, and reading it fails: `target: Is a directory (os error 21)`, exit 1. It fails safe, but affects developers who link `target` to another disk. Fix: skip links to directories, or apply the `target` rule before the type test.

**The purpose statement is honest.** A check cannot defend against edits to itself, and the ADR says plainly that only the maintainer's review covers deliberate concealment and gate changes. The named gaps (external macros, doctests) are real. H1 is the only omission I found.

## Changed answers

- **Q6: no**, only because of H1. *Reading: any package in the repository.* For packages that CI builds, my answer is **yes** within the stated purpose.
- **Q1 to Q5 and Q7: yes**, unchanged; `crates/crc32c` is not in the diff.

## Evidence

`cargo xtask check-unsafe` on the clean tree: exit 0.

| Replay | Exit |
| --- | --- |
| G1, macro exported from `base` | 1 |
| G2, macro in `crates/sys/shared/m.inc` | 1 |
| G3, fuzz path dependency | 1 |
| G4, `--cap-lints=allow` (canary) | 1 |
| G4 variant, `--force-warn=unsafe_code` (canary) | 1 |
| G5, reused package name | 1 |
| G6, optional path dependency | 1 |

- **Other unsafe forms:** in `columnite-types`, the compiler rejected naked functions, `global_asm!`, `link_section`, `export_name`, `no_mangle` statics, `unsafe extern` blocks, and `unsafe` functions and trait methods.
- **Mutation 1:** removing `--all-features` makes the G6 replay pass (exit 0), so that flag is what closes G6. No unit test covers it.
- **Mutation 2:** changing `forbid` to `deny` in `xtask/src/lib.rs` and adding an `allow` to the canary gives exit 1, from both the root check and the canary.
- **Unchanged code:** `columnite-crc32c` 13 tests and 2 doctests passed; `xtask` 9 passed; workspace clippy with `-D warnings` finished cleanly.

## Limits

- I did not run the full `cargo xtask ci`. This round ran on macOS AArch64 only; the Linux, x86-64 and Miri results are from the previous round, on the same CRC32C code.
- Rule 1 was followed. Everything is reverted, the checkout is clean, and nothing was committed.
