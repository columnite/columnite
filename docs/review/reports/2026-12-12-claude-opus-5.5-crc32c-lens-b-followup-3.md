# Third follow-up S4 review: hardware CRC32C, Lens B (fix cdf47be, checkout c4ee47c)

Third follow-up by the same Claude Opus 5.5 reviewer session (agent, own checkout). Saved unchanged.

## Verdict: `approve with findings`

F1 to F3 are resolved. No file under `crates/` changed, so the arithmetic, `cfg` and Miri answers stand. One gap remains that ADR 0019 should name. I judge it non-blocking, but this depends on how you read Q6.

## Findings

**N1. Medium: a package with its own workspace is never checked.** `xtask/src/main.rs:107` reads two fixed manifests, while ADR 0019 (decision 3) says "every local package". I added `testing/fuzz-crc`, with its own `[workspace]` like `testing/fuzz`, an `unsafe` block and no `forbid`. No existing file changed. It built and ran, and the full `cargo xtask ci` exited 0.

This can happen by mistake: a second fuzz package would do it. I do not call it blocking, for two reasons:
- It needs a new Cargo manifest, and the ADR leaves manifest changes to review.
- Nothing in the product can depend on the package without the check seeing it (F3 replay).

If you read "Cargo manifests" as existing ones only, Q6 is "no" and this blocks.
**Fix:** find every `Cargo.toml` with `files()` and fail on packages missing from the metadata, or name the gap.

**N2. Low: code behind a `cfg` that CI does not build passes.** An `unsafe` function under `#[cfg(windows)]` in `columnite-types` passed check-unsafe, clippy and fmt. It is harmless, because the compiler rejects it when built for Windows. The ADR should say so.

**N3. Low: a symbolic link to a directory breaks the check.** It is listed as a file, and reading it fails with "Is a directory" (exit 1). It fails safely, but untracked links in a developer's checkout also trigger it.
**Fix:** skip links that point to directories.

## Is the ADR statement honest?

Yes. It names the purpose, says review is not enforced automatically, and calls this an accepted risk. It is incomplete on N1 and N2. "Proves that it does" is slightly strong: the canary tests only `xtask`, on the host configuration.

## Changed answers

- **Q6: yes, for the stated purpose**, reading a new manifest as a change to the Cargo manifests (N1).
- **Q1 to Q5, Q7:** unchanged.

## Evidence

| Case | Result | Exit |
| --- | --- | --- |
| Unchanged tree, full `cargo xtask ci` | 143 passed | 0 |
| F1: macro exported by `columnite-base` | caught | 1 |
| F2: exported macro in an included `.inc` file | caught | 1 |
| F3: fuzz path dependency in `testing/helper` | caught | 1 |
| `--cap-lints allow` in `.cargo/config.toml` | caught by the canary | 1 |
| `allow` in a module directory named `target` | rejected by rustc | not captured |
| `global_asm!` in a crate that forbids `unsafe` | rejected by rustc | 101 |
| N1, full `cargo xtask ci` | **passes** | 0 |
| N2, check-unsafe, clippy, fmt | **passes** | 0 |

**Mutation:** making `check_no_exported_macro` never match fails `no_file_exports_a_macro` (8 passed, 1 failed, exit 101). With it, the F1 bypass passes again (exit 0). Reverted, 9 passed, exit 0.

## Limits

- I did not rerun Linux, x86-64 or Miri, because `crates/` is unchanged.
- The full CI runs were on macOS, without the `uring` backend.
- My first two CI runs failed on a leftover file of my own; I removed it and reran both.
- I read no commit messages or report contents, only the names of the files changed after cdf47be.

Everything is reverted, the checkout is clean at c4ee47c, and nothing was committed.
