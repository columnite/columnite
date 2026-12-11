# Cross-examination: CRC32C S4, Q2 and Q6

Cross-examination by Claude Opus 5.5 (agent, fresh session, own checkout). Saved unchanged.

Checkout at `af4ce0b`; `7f2b375` extracted with `git archive`. Host is aarch64 macOS, pinned toolchain 1.98.1. All changes are reverted; `git status` is clean.

| Question | Kind of difference | `7f2b375` | `af4ce0b` |
| --- | --- | --- | --- |
| Q2, "can any build…" (**no** is the good answer) | Two readings; same facts | **No** for supported platforms | **No** for supported platforms |
| Q6, is `unsafe` impossible elsewhere | Two readings; same facts | **No** (lens A is right) | **No** against the reworded question: full `cargo xtask ci` passes with new `unsafe` |

**Open item:** Q6 "no" is in the brief's blocking class, so S4 is not met until the check or the claim changes. No current code is wrong: the only `unsafe` blocks in `columnite-base` are `crc32c.rs:129` and `:135`.

## Q2

**Kind.** Lens A wrote "yes, sound… (so 'no' to the defect)"; lens B wrote "no". Both mean that there is no unchecked path and no compile failure. The wording invites this: for Q2 "yes" is the defect, yet the brief blocks on a "no" to 2. The brief should be reworded.

**Experiment 1, compile matrix** (`cargo check --lib`, `-D warnings`). Results were identical for both commits.
- **1.98.1:** aarch64-apple-darwin, aarch64-unknown-linux-gnu and x86_64-pc-windows-msvc pass.
- **Nightly `-Zbuild-std`:** these pass:
  - x86_64 Linux, x86_64 macOS and SGX
  - aarch64 UEFI, Windows and Android
  - arm64ec, aarch64_be, riscv64gc and s390x
- **Miri:** `rfc3720_vectors` passes.
- **Failure:** x86_64-unknown-uefi on nightly, which made the matrix script exit 1. Neither reviewer tested this target:
  ```text
  error: enabling the `sse` target feature on the current target is unsupported due to LLVM backend issues
     --> crates/base/src/crc32c.rs:156:22
  = note: `#[deny(x86_softfloat_sse)]` (part of `#[deny(future_incompatible)]`) on by default
  ```
  - 1.98.1 does not have this lint, and it accepted the same attribute for UEFI in a minimal `no_core` crate. I did not build the library for UEFI on 1.98.1.
  - K2 (`02-architecture-and-rules.md:14`) supports Linux x86-64 and aarch64 only, so this does not change the answer.
- 32-bit targets (tried i686 Linux, `af4ce0b`) stop at the intended `compile_error!` (`lib.rs:26`; `:24` at `7f2b375`).
- **Mutation:** adding `target_endian = "little"` to the callee's cfg only (`:141`) makes aarch64_be fail with `E0425: cannot find function update_aarch64`, exit 101.

**Experiment 2, run-time check in release asm.** On aarch64-unknown-linux-gnu `crc` is not baseline, so `crc32c_append` must consult `std_detect`.
```text
functions with CRC instructions: [...crc32c2hw14update_aarch64]
append reads std_detect: True  calls hw: True
PASS   (exit 0, both commits)
```
**Mutation:** `if is_aarch64_feature_detected!("crc")` changed to `if true` gives `append reads std_detect: False … FAIL`, exit 1. I did not repeat the asm check for x86-64; that rests on the trace and on lens A's asm.

**Trace.**
- `af4ce0b`: check and call cfgs at `crc32c.rs:125-126` and `:131-132`, callees at `:141-142` and `:155-156`.
- `7f2b375`: `:124-125`, `:130-131`, `:140-141`, `:154-155`.

## Q6

**Kind.** Both reviewers state the same facts: bare `unsafe` in the library is an error, and a local `allow` lifts `deny`. Lens B answered about *bare* `unsafe`; lens A answered "impossible". The question and ADR 0019 §3 at that commit said "anywhere else… still a compile error", so lens A's reading is the literal one.

**At `7f2b375`: no** (`lib.rs:21`).

| Edit | fmt | clippy `--all-targets -D warnings` |
| --- | --- | --- |
| `unsafe` in `hash.rs`, no attribute | 0 | 101 |
| same, with `#[allow(unsafe_code)]` on the fn | 0 | **0** |
| same, plus `#[forbid(unsafe_code)]` on `mod hash` (mutation) | 0 | 101 (`E0453`) |
| `unsafe {` in a new `crates/base/tests/` file, no attribute | 0 | **0** |

The last row confirms lens B's point that the library lint does not reach other targets.

**At `af4ce0b`: no.** The `hash.rs` edit is now refused twice (clippy 101, `check-unsafe` 1), and every sibling module is under `forbid` (`lib.rs:28-43`). But `check_unsafe` (`xtask/src/lib.rs:201`) matches text line by line, and rustfmt-stable forms get past it:
- **`unsafe /* c */ {`**: only `"unsafe {"` is counted (`:222`).
- **A multi-line `#[allow(⏎ unsafe_code, …)]`**: only lines that start with `#` and also contain `unsafe_code` count.
- **`#[allow(unsafe_code)] // not deny(`**: the trailing comment matches the `deny(` exemption (`:218`).
- **`unsafe trait`, `#[unsafe(no_mangle)]`**: not in the pattern list (`:223`).
- **In the excepted file**, `unsafe fn`, `unsafe impl` and `unsafe extern` are counted but never reported.

**Deciding run.** I added a function outside `hw` in `crc32c.rs` (multi-line allow) and a new `crates/base/tests/evade.rs` with no attribute, both using the commented brace. I then ran the whole gate:
```text
$ cargo xtask ci
TOTAL … 98.18% … 98.28%
ci exit 0
```
**Mutation:** the same tree with only the comments removed:
```text
check-unsafe: crates/base/src/crc32c.rs: 3 unsafe blocks, at most 2 allowed (ADR 0019)
check-unsafe: crates/base/tests/evade.rs: contains unsafe code, …
exit 1
```
So the doc claim at `lib.rs:20-21`, that `check-unsafe` confines the exception "to its `hw` module", is also inaccurate: the check knows files and counts, not modules.

The unit test below fails on `af4ce0b` (`6 of 6 accepted`, exit 101) and can serve as the regression test. In its sixth case the compiler's `deny` would still refuse the code; the other five are real gaps.

**Possible fixes (maintainer's choice):**
- Move `hw` to its own small crate, return `columnite-base` to `forbid`, and set `unsafe_code = "forbid"` in its `[lints]`, which also covers tests and benches. I did not test this.
- Tokenise in `check_unsafe` (strip comments, count every `unsafe` token).
- Narrow the claim to "guards against accidents, not evasion".

## Other answers

Q1, Q3, Q4, Q5 and Q7 agree (all yes). From reading the reports, I found no further yes/no disagreement. Differences worth recording:
- **Verdict and severity:** `reject` (lens A F1, blocking) against `approve with findings` (lens B F3, Low). This follows entirely from the Q6 reading.
- **Q5:** both say yes, and both report the vacuous pass when the instructions are not detected.
- **Miri:** lens A adds that Miri can run the AArch64 instructions; lens B does not address it. I did not retest it.

## Limits

- `cargo xtask ci` ran on macOS only, so the Linux `uring` steps were not exercised. They contain no additional `unsafe` check.
- I am Claude Opus 5.5, the same model as the author and lens A. ADR 0015 item 7 prefers a family not yet used.

## Test source

Unit test, in `xtask/src/lib.rs` `mod tests`:
```rust
/// Cross-examination Q6: rustfmt-stable forms that must be refused.
#[test]
fn q6_unsafe_forms_are_refused() {
    let hw = "#[allow(unsafe_code)]\nmod hw { unsafe { a() }; unsafe { b() } }\n";
    let crc = Path::new("crates/base/src/crc32c.rs");
    let bench = Path::new("crates/base/tests/x.rs");
    let cases = [
        (bench, "fn f() {\n    unsafe /* c */ {\n        g()\n    }\n}\n".to_owned()),
        (bench, "unsafe trait T {}\n".to_owned()),
        (bench, "#[unsafe(no_mangle)]\nfn f() {}\n".to_owned()),
        (crc, format!("{hw}#[allow(\n    unsafe_code,\n)]\nfn f() {{}}\n")),
        (crc, format!("{hw}#[allow(unsafe_code)] // not deny(\nfn f() {{}}\n")),
        (crc, format!("{hw}unsafe impl Send for X {{}}\n")),
    ];
    let missed: Vec<&str> = cases
        .iter()
        .filter(|(p, t)| check_unsafe(p, t).is_empty())
        .map(|(_, t)| t.as_str())
        .collect();
    assert!(missed.is_empty(), "{} of {} accepted: {missed:#?}", missed.len(), cases.len());
}
```

Added to `crates/base/src/crc32c.rs`, before `mod tests`:
```rust
/// First byte, or zero.
#[allow(
    unsafe_code,
    reason = "cross-examination: a multi-line attribute outside the hw module, not seen by the line check"
)]
pub fn first(x: &[u8]) -> u8 {
    if x.is_empty() {
        return 0;
    }
    // SAFETY: `x` is not empty.
    unsafe /* evades */ {
        *x.get_unchecked(0)
    }
}
```

`crates/base/tests/evade.rs`:
```rust
// SPDX-License-Identifier: AGPL-3.0-only

//! Cross-examination: unsafe code in an integration test, with no attribute.

/// Reads the first byte.
#[test]
fn first() {
    let x = [7u8];
    // SAFETY: `x` has one element.
    let b = unsafe /* evades */ {
        *x.get_unchecked(0)
    };
    assert_eq!(b, 7);
}
```

Q2 matrix, run from each source tree:
```sh
export RUSTFLAGS="-D warnings"
for T in aarch64-apple-darwin aarch64-unknown-linux-gnu x86_64-pc-windows-msvc; do
  cargo check -q -p columnite-base --lib --target $T; echo "$T $?"; done
for T in x86_64-unknown-linux-gnu x86_64-apple-darwin x86_64-unknown-uefi aarch64-unknown-uefi \
  aarch64-pc-windows-msvc arm64ec-pc-windows-msvc aarch64_be-unknown-linux-gnu \
  riscv64gc-unknown-linux-gnu s390x-unknown-linux-gnu aarch64-linux-android \
  x86_64-fortanix-unknown-sgx; do
  cargo +nightly check -q -Zbuild-std=std,panic_abort -p columnite-base --lib --target $T
  echo "$T $?"; done
RUSTFLAGS= cargo +nightly miri test -q -p columnite-base --lib -- crc32c::tests::rfc3720_vectors
```

Q2 asm check (fresh `CARGO_TARGET_DIR` per run, then a script over the `.s` file). It requires that `crc32c_append` references `std_detect` and `update_aarch64`, and that `crc32cx`/`crc32cb` appear only in `update_aarch64`:
```sh
cargo rustc -q --release -p columnite-base --lib --target aarch64-unknown-linux-gnu \
  --config profile.release.lto=false -- --emit asm
```
