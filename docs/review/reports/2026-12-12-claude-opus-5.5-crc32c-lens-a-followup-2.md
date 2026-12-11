# S4 second follow-up review, CRC32C, lens A (Rust soundness), fix commit ede23d9

Second follow-up by the same Claude Opus 5.5 reviewer session (agent, own checkout). Saved unchanged.

Reviewed at 16948e5; nothing outside `docs/review/reports/` differs from ede23d9.

## 1. Verdict: `reject`

Only Q6 blocks. The redesign is right, and it resolves every bypass I reported before. The CRC32C crate itself has no defect. But I still got `unsafe` into other local packages, with the CI steps that inspect it green, in six ways that ADR 0019 does not name. G1 is the serious one: it needs no trick, and it contradicts a statement in the ADR.

**Earlier findings**

| Finding | Status |
| --- | --- |
| F1, evasions in `columnite-base` | Resolved. `#![forbid(unsafe_code)]` (`crates/base/src/lib.rs:22`) covers the crate whatever the spelling or file name. I confirmed that `unsafe extern` with a `safe fn` is now a compile error. |
| F2, exception wider than `hw` | Resolved by the crate boundary. Inside `columnite-crc32c` the `allow` could still be widened unseen; ADR 0019 leaves that to review of that crate. |
| F3, lints not required | Resolved by `check_unsafe` (`xtask/src/lib.rs:266-275`). |
| F4, tests only for known spellings | Resolved; the scan is gone. |
| F5, suite fails without SSE4.2 | Unchanged, informational. |

## 2. Findings

Unless noted, each case passed `cargo fmt --all --check`, workspace clippy with `-D warnings`, `check-unsafe`, `check-layers`, `check-spdx` and the fuzz `cargo check --locked`, all with exit 0. In every case except G3, a test calling the resulting safe function died with SIGSEGV.

### G1 (blocking): a crate that forbids `unsafe` can export a macro containing it
Location: `xtask/src/lib.rs:248-252` and `:284`; `xtask/src/main.rs:109`.

The lint does not report `unsafe` from another crate's macro, and it does not see a macro body that is never expanded in its own crate. `macro_export` is refused only in `UNSAFE_CRATES`, so every other crate is open:
```rust
// crates/base/src/lib.rs, which has #![forbid(unsafe_code)]
#[macro_export]
macro_rules! peek { ($p:expr) => {{
    // SAFETY: none.
    unsafe { *$p }
}}; }
// crates/types/src/lib.rs, which also forbids it
pub fn evil(a: usize) -> u8 { columnite_base::peek!(std::ptr::with_exposed_provenance::<u8>(a)) }
```
This can happen by accident with an ordinary helper macro. The doc comment's "Local crates are therefore closed as a source of such macros" is false.

**Fix:** refuse `macro_export` in every local package, or allow-list reviewed macros.

### G2 (blocking): the exported-macro scan misses files outside `src`
Location: `xtask/src/main.rs:110-113`. It scans only the `.rs` files below each target root's parent directory. I put the macro in `crates/sys/shared/m.rs`, included with `#[path = "../shared/m.rs"] mod shared;`, and used it from `columnite-wal`. By code trace only, `include!("m.inc")` escapes the same way.

**Fix:** scan the whole package directory, and refuse `#[path]` and `include!` in the crates with `unsafe`.

### G3 (blocking): path dependencies of the fuzz package are not checked
Location: `xtask/src/main.rs:101-104`. The fuzz metadata uses `--no-deps`, and the comment says the workspace "has only its own package". I added `helper = { path = "../helper" }`, whose library contains a plain `unsafe { }` and no `forbid`. CI compiles it and stays green. The ADR says the EGM review asked for this package to be checked.

**Fix:** use `--locked` without `--no-deps` there as well.

### G4 (blocking by the question's wording, deliberate): Cargo config turns the lint off
Adding this to `.cargo/config.toml` disables `forbid` everywhere, and clippy's `-D warnings` with it. A plain `unsafe { }` in `columnite-types` then passes:
```toml
[build]
rustflags = ["--cap-lints=allow"]
```
`.cargo/` is covered only by the general `*` rule in `CODEOWNERS`, not listed with the paths that define the gates. By reasoning only, `rustc-wrapper` and `target.*.rustflags` are similar.

**Fix:** have `check-unsafe` accept only the known contents of `.cargo/config.toml`, and list `/.cargo/` in `CODEOWNERS`. A compile-fail canary (a small crate with `forbid` and `unsafe` that must not build) would detect any way of disabling the lint.

### G5 (blocking by wording, deliberate): the exemption goes by package name
Location: `xtask/src/lib.rs:263`. I created `gems/evil` as package `columnite-sys` version 9.0.0, listed it in the workspace `exclude`, and used it from `columnite-types` as `helper = { package = "columnite-sys", path = ... }`. It is treated as exempt. Control: the same crate named `helper` is reported, exit 1.

**Fix:** match the manifest path as well as the name.

### G6 (blocking by wording): inactive optional path dependencies are not seen
Location: `xtask/src/main.rs:102`. `cargo metadata` without `--all-features` omits an optional path dependency outside the workspace. CI does not build it either, so this hides code rather than shipping it by default; with `--features helper` it runs.

**Fix:** pass `--all-features` to the metadata call.

**If the threat model is accidents only,** G1 and G3 still block, and G2 and G6 are cheap to close. G4 and G5 could be named in ADR 0019 as accepted gaps. That is a decision for the author; as written, the brief counts them.

## 3. Answers

Lines are in `crates/crc32c/src/lib.rs` unless another file is named.

- **Q1: yes.** In `hw::update`, each call sits directly inside the matching detection `if`, and each callee enables only that feature. Unchanged from the version I traced before.
- **Q2: yes.** Each call and its callee share one `cfg`. Compiled and tested on macOS and Linux AArch64, Linux x86-64 and Miri; type-checked for Windows x86-64. Other K2 targets were not built.
- **Q3: yes.** The arithmetic is unchanged. The linear-basis test covers every register and data value for lengths 0 to 39; the differential test covers lengths to 12352 at 64 offsets. `_mm_crc32_u64` zeroes the upper 32 bits, so the truncation is exact.
- **Q4: yes.** `crc32c_append` inverts on entry and exit, and `Crc32c` only wraps it. `columnite_base::crc32c` is now a plain re-export (`crates/base/src/lib.rs:34`), so existing paths still work. Vectors and split tests pass on the hardware path and, under Miri, on the software path.
- **Q5: yes, it can fail, and it does not pass silently.** It runs in the Linux x86-64, Linux AArch64 and macOS jobs. On a CPU of those architectures without the instructions, the "hardware path was not taken" assertion fails.
- **Q6: no.** *Reading: every way that places `unsafe` Rust in a local package, other than the two gaps the ADR names.* See G1 to G6.
- **Q7: yes.** Detection is a cached relaxed load in the standard library, or a constant when the feature is in the target baseline. `TABLES` is immutable. The crate move adds no state. I did not re-measure timings.

What held: `unsafe extern` blocks, a helper crate under another name, and two workspace members with the same name are all rejected. Build scripts, tests and benchmarks are targets in the metadata, so the root check reaches them (code trace).

## 4. Tests

**`a3_forbidding_crates_export_no_unsafe_macros`** (xtask) covers G1. It **fails on the unchanged code**: `9 passed; 1 failed`, EXIT 101.

```diff
--- a/xtask/src/lib.rs
+++ b/xtask/src/lib.rs
@@ mod tests, before targets_are_those_of_local_packages
+    /// Review A3: the lint is silent about `unsafe` in the expansion of any
+    /// other crate's macro, and the defining crate's `forbid` does not see an
+    /// unexpanded macro body, so a forbidding crate is a source as well.
+    #[test]
+    fn a3_forbidding_crates_export_no_unsafe_macros() {
+        let text = "#![forbid(unsafe_code)]\n#[macro_export]\n\
+                    macro_rules! peek { ($p:expr) => { unsafe { *$p } } }\n";
+        assert!(check_unsafe(&target("columnite-base", "lib"), text).is_some());
+    }
```
(The hunk header is abbreviated; the exact diff is at `/private/tmp/claude-501/s/926675888846/scratchpad/a3-tests.diff`.)

| Run of the existing tests, unchanged code | Result |
| --- | --- |
| `columnite-crc32c`, macOS AArch64 | 13 passed, plus 2 doctests, EXIT 0 |
| `columnite-crc32c`, Linux x86-64 (Docker, emulated) | 13 passed, EXIT 0 |
| `columnite-crc32c`, Linux AArch64 (Docker) | 13 passed, EXIT 0 |
| `columnite-crc32c`, Miri with strict provenance | 10 passed, 1 ignored |
| `columnite-base`, loom | 1 passed |

| Mutation (all reverted) | Result |
| --- | --- |
| Tail byte uses `__crc32b` (wrong polynomial) | 3 passed, 10 failed, EXIT 101 |
| Detection also requires `reg == 1234` | 10 passed, 3 failed, EXIT 101 |
| x86-64 load uses `from_be_bytes` | 5 passed, 8 failed, EXIT 101 |
| `check_unsafe` accepts the `forbid` line anywhere in the file | `unsafe_is_forbidden_at_every_root` fails, EXIT 101 |

## 5. Limits

- I did not run the full `cargo xtask ci` on the bypasses. Doctests, simulation and coverage were skipped. They do not inspect `unsafe`, though the coverage gate could object to a large untested addition.
- x86-64 ran under emulation, not on a physical Intel or AMD CPU. I used the pinned Rust image with `cargo test`, not `docker/test.sh`.
- Miri ran on the local nightly 1.102.0 (2026-12-09), not the pinned one.
- I did not test `rustc-wrapper`, per-target `rustflags`, `include!` or vendored sources. I have not shown that the list of bypasses is complete.
- Rule 1: I read no commit messages, reports or audits. I excluded `docs/review/reports/` from the diff. Beyond the brief's documents I read the workflow files, `CODEOWNERS`, the Cargo configuration and the C1 change in `02-architecture-and-rules.md`.
- Everything is reverted and the checkout is clean at 16948e5. Nothing was committed or pushed.
