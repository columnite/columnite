# S4 follow-up review, CRC32C, lens A (Rust soundness), commit af4ce0b

Follow-up review by Claude Opus 5.5 (agent, fresh session, own checkout). Saved unchanged.

## 1. Verdict: `reject`

The only blocking answer is Q6. `check_unsafe` does not enforce the boundary that ADR 0019 claims. Code with `unsafe` outside `crc32c::hw` passes fmt, clippy `-D warnings` and `cargo xtask check-unsafe`.

I found no defect in the CRC32C code itself: Q1 to Q4 are all "yes", tested on AArch64 and x86-64. The committed tree contains no misplaced `unsafe`. The defect is in the guard, not in the shipped checksum path.

## 2. Findings

For F1 and F2 I edited the real crate, then ran `cargo fmt --all --check`, `cargo clippy -p columnite-base --all-targets -- -D warnings` and `cargo xtask check-unsafe`. All three exited 0 in every case marked "passes".

### F1 (blocking, Q6): `unsafe` elsewhere in `columnite-base` passes the check
Location: `xtask/src/lib.rs:211-227`. `crates/base/src/lib.rs` is the exposed file, because it has only `deny` (`lib.rs:23`). The other modules are protected by the compiler through `forbid`.

Ways to lift the lint unseen:
- **Multi-line attribute.** Line 215 needs `#` and `unsafe_code` on the same line. rustfmt itself produces this form when there is a long `reason`:
  ```rust
  #[allow(
      unsafe_code,
      reason = "a reason long enough that rustfmt itself puts every argument on its own line"
  )]
  ```
- **Trailing comment.** `#[allow(unsafe_code)] // ADR 0019: lifts the crate-wide deny(unsafe_code)` is not counted, because lines 217-218 search the whole line for `deny(` and `forbid(`. By code trace only, `#[cfg_attr(x, allow(unsafe_code), deny(y))]` escapes the same way.

Unsafe forms that are not recognised (lines 222-223):
- `#[unsafe(no_mangle)]` and `unsafe trait`. Neither needs unusual formatting. With the multi-line `allow` they pass.
- `unsafe /* c */ {`, and `unsafe // why` with `{` on the next line. Both are stable under rustfmt.
- `unsafe{`, inside a `macro_rules!` body or under `#[rustfmt::skip]`.

Together these let real pointer dereferences in `lib.rs` pass all three gates.

Files never scanned (`rust_files`, `xtask/src/lib.rs:264`):
- Any directory named `target` is skipped. `crates/base/src/target/mod.rs`, with `#![allow(unsafe_code)]` and an ordinary `unsafe { }`, passes when declared as `pub mod target;`.
- By code trace only: `include!` of a file without the `.rs` extension, and `#[path]` into the exempt `crates/sys/`.

**Severity:** blocking by the brief's rule. The multi-line attribute and the trailing comment can happen by accident; the spacing tricks are deliberate.

**Suggested fix**, in order of value:
1. Stop matching lines. Parse with `syn` (an xtask-only dependency; rule C7 needs an ADR) or use a small lexer that drops comments and strings. Then allow the token `unsafe` only in listed files, and treat any `unsafe_code` token outside `forbid`/`deny` as an exception. Any `unsafe` keyword token is then caught, whatever its form or spacing.
2. Let the compiler do most of the work. Move `hw` to its own file, put `#![forbid(unsafe_code)]` on everything else, and keep `lib.rs` to module declarations plus the one exception. `lib.rs` cannot `forbid` while a child module needs `allow`, so it still needs the check.
3. Skip only the workspace-root `target`, and reject `#[path]` and `include!` in linted crates.

### F2 (blocking, Q6): inside `crc32c.rs` the exception is not confined to `hw`, and most unsafe forms are ignored
Location: `xtask/src/lib.rs:236-242`.

`lib.rs:20-21` says the check "confines that to its `hw` module", and ADR 0019 item 3 says "`crc32c::hw` module only". Neither holds:
- **The attribute's position is not checked.** I replaced the `allow` on `hw` with a file-level `#![allow(unsafe_code)]` and put one of the two permitted blocks in a public function outside `hw`. It passes.
- **`other` is computed but never read for a listed file.** Any number of `unsafe fn`, `unsafe impl` and `unsafe extern` items is accepted. I added `unsafe extern "C" { pub(super) safe fn atoi(p: usize) -> i32; }` and `unsafe impl Sync for Racy {}` to `hw`, called from a safe `pub fn evil()` outside it. It passes all three gates, and calling `evil()` from a test died with SIGSEGV. No `unsafe` block is added, so the limit of two never applies.

**Severity:** blocking, same question. **Suggested fix:** for the listed file, require `other == 0`, require the attribute to be directly on `mod hw`, and require both blocks to lie inside that module.

### F3 (low): the check does not require the lints it relies on
Location: `xtask/src/lib.rs:229-243`. Deleting `#![deny(unsafe_code)]` or any per-module `#[forbid]` from `lib.rs` is not reported (code trace). Suggested fix: require a crate-level `forbid`, or `deny` for `base`, in every non-exempt crate root.

### F4 (low): `unsafe_rules` tests only the recognised spellings
Location: `xtask/src/lib.rs:409-457`. Every input is a single-line, rustfmt-normal form, so the test passes while F1 and F2 exist. My table test can be added as the regression test.

### F5 (informational): the differential test fails on x86-64 CPUs without SSE4.2
Location: `crc32c.rs:274-276`. This is deliberate, and fine for CI. On an old machine the suite fails although the product is correct: under `qemu -cpu core2duo` the software fallback was right and only the "hardware path was not taken" assertions failed. The message could say that.

## 3. Answers

- **Q1: yes.** The calls at `crc32c.rs:129` and `:135` are directly inside the matching detection `if` (`:126`, `:132`). Each callee enables only the feature tested (`:142`, `:156`). In the local nightly's standard library source, the intrinsics need only `crc` and `sse4.2`. The macro is `cfg!(target_feature) || runtime check`, so it is true without a runtime test only when the whole build already assumes the feature. Residual: `sse4.2` implies older SSE features that the macro does not test separately; a CPU reporting SSE4.2 without them would be non-conforming.
- **Q2: yes, safe.** *Reading: "yes" means no build compiles the hardware path unchecked or fails to compile.* The call and its callee share the same `cfg` (`:125`/`:141`, `:131`/`:155`). Other architectures and Miri reach `:137-138`. Checked: macOS and Linux AArch64, Linux x86-64, Windows x86-64 with `target-cpu=generic` and with `+sse4.2`, `--cfg loom`, and Miri. Not checked: other targets.
- **Q3: yes.** `:145-152` and `:159-169` match `update_soft` (`:96-112`). The update is linear over GF(2), so my basis test covers every register and data value for each length from 0 to 39. The existing test covers lengths to 12352 at 64 offsets. The truncation at `:165` is exact, because `_mm_crc32_u64` zeroes the upper 32 bits. Inputs are slices, so there is no raw-pointer alignment requirement.
- **Q4: yes.** `crc32c_append` inverts on entry and exit (`:81`), so splits compose; `Crc32c` only wraps it (`:195-197`). The vectors and split tests pass on hardware (AArch64, x86-64) and on software (Miri, and x86-64 emulated without SSE4.2).
- **Q5: yes, it can fail, and it does not pass silently.** Wrong load order, wrong polynomial and broken detection each make it fail. It runs on the x86-64 and AArch64 Linux jobs and on macOS (`.github/workflows/pr.yml`). Without the instructions it fails on those two architectures (`:276`) and returns early on others (`:277`). It is ignored under Miri.
- **Q6: no.** *Reading: can a change put `unsafe` outside `crc32c::hw` while every gate that inspects it stays green?* Yes, see F1 and F2. On the narrower reading, that the plain forms `#[allow(unsafe_code)]` and `unsafe { }` are caught, the answer is yes: `lib.rs` is caught by the check, and `hash.rs` is also stopped by the compiler (E0453).
- **Q7: yes.** After the first call, detection is a relaxed atomic load and a bit test in the standard library's cache, or a constant when the feature is in the target baseline (as on Apple Silicon). Columnite has no mutable state here; `TABLES` is an immutable `static` (`:29`). In the Linux AArch64 release build `update_aarch64` stays a separate function, so there is one call per `append`, not per chunk. I did not re-measure ADR 0019's timings.

**Other changed files**
- `nightly.yml`: the Miri step works. `tee` hides cargo's exit code, but a failing run prints no `test result: ok`, so `grep` fails the step.
- `benches/base.rs` and the per-module `forbid` attributes are sound, and the loom build still compiles and passes.

## 4. Tests

**`a2_unsafe_evasions_are_reported`** (xtask): ten evasions that must be reported. **It fails on the unchanged code**, so it needs no mutation. The strings are shortened forms of what I compiled in the real crate.
```
not reported: [ "multi-line allow", "comment names deny", "unsafe attribute", "unsafe trait",
  "comment before brace", "brace on next line", "no space (macro body)",
  "allow on the whole file", "unsafe impl in hw", "extern block in hw" ]
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 7 filtered out    EXIT 101
```

**`a2_hardware_agrees_on_the_whole_linear_basis`** (base): the hardware path against the bit-at-a-time definition on all basis vectors. Unchanged code, `a2_` filter: `1 passed; 0 failed`, EXIT 0.

Whole `crc32c` test set, including my basis test:

| Run | Result |
| --- | --- |
| macOS AArch64, debug | 13 passed, exit 0 |
| Linux AArch64, release (Docker) | 13 passed |
| Linux x86-64, debug (Docker, emulated) | 13 passed |
| Linux x86-64, `qemu -cpu Nehalem` | 13 passed |
| Linux x86-64, `qemu -cpu core2duo` (no SSE4.2) | 11 passed, 2 failed, both "hardware path not taken" |
| Miri, strict provenance | 10 passed, 1 ignored |

Mutations, all reverted:

| Mutation in `crc32c.rs` | Result |
| --- | --- |
| `:126` add `&& reg == 1234` | `10 passed; 3 failed`, EXIT 101 (basis, differential and dispatch tests) |
| `:147` `from_be_bytes` | `5 passed; 8 failed`, EXIT 101 |
| `:150` `__crc32b` (wrong polynomial) | `3 passed; 10 failed`, EXIT 101 |
| `:162` `from_be_bytes` (x86-64) | `5 passed; 8 failed`, EXIT 101 |

Removing the block count from `check_unsafe` (`xtask/src/lib.rs:222`) makes the existing `unsafe_rules` test fail.

```diff
diff --git a/crates/base/src/crc32c.rs b/crates/base/src/crc32c.rs
index 5538160..0d4c0a0 100644
--- a/crates/base/src/crc32c.rs
+++ b/crates/base/src/crc32c.rs
@@ -494,6 +494,34 @@ mod tests {
         }
     }
 
+    /// Review A2: the register update is linear over GF(2) in (register, data),
+    /// so agreement on every single-bit basis vector, plus zero, is agreement
+    /// on all 2^(32 + 8·len) inputs of that length. Every tail length is
+    /// covered after zero to four 8-byte chunks, through `hw::update` only.
+    #[test]
+    #[cfg(not(miri))]
+    fn a2_hardware_agrees_on_the_whole_linear_basis() {
+        let mut compared = 0u32;
+        for len in 0..40usize {
+            let mut data = vec![0u8; len];
+            let mut check = |reg: u32, data: &[u8]| {
+                let got = hw::update(reg, data).expect("hardware path not taken");
+                assert_eq!(got, reference_update(reg, data), "reg {reg:#x} {data:?}");
+                compared += 1;
+            };
+            check(0, &data);
+            for bit in 0..32 {
+                check(1 << bit, &data);
+            }
+            for bit in 0..8 * len {
+                data[bit / 8] = 1 << (bit % 8);
+                check(0, &data);
+                data[bit / 8] = 0;
+            }
+        }
+        assert_eq!(compared, 40 * 33 + 8 * (39 * 40 / 2));
+    }
+
     proptest! {
         // No failure file: under Miri, reading the working directory needs
         // isolation off. Fewer cases under Miri, which is slow.
diff --git a/xtask/src/lib.rs b/xtask/src/lib.rs
index 44ff4e3..49da546 100644
--- a/xtask/src/lib.rs
+++ b/xtask/src/lib.rs
@@ -456,6 +456,65 @@ mod tests {
         assert!(check_unsafe(bench, "// unsafe { in a comment }").is_empty());
     }
 
+    /// Review A2: each text compiles, is stable under rustfmt and passes
+    /// clippy when appended to `crates/base/src/lib.rs` (or, for the last
+    /// group, edited into `crc32c.rs`), and must be reported.
+    #[test]
+    fn a2_unsafe_evasions_are_reported() {
+        let lib = Path::new("crates/base/src/lib.rs");
+        let crc = Path::new("crates/base/src/crc32c.rs");
+        let cases = [
+            (
+                lib,
+                "multi-line allow",
+                "#[allow(\n    unsafe_code,\n    reason = \"long\"\n)]\n",
+            ),
+            (
+                lib,
+                "comment names deny",
+                "#[allow(unsafe_code)] // lifts deny(unsafe_code)\n",
+            ),
+            (
+                lib,
+                "unsafe attribute",
+                "#[unsafe(no_mangle)]\npub extern \"C\" fn f() {}\n",
+            ),
+            (lib, "unsafe trait", "pub unsafe trait Evil {}\n"),
+            (
+                lib,
+                "comment before brace",
+                "fn f() { unsafe /* c */ { g() } }\n",
+            ),
+            (lib, "brace on next line", "unsafe // why\n{ g() }\n"),
+            (
+                lib,
+                "no space (macro body)",
+                "macro_rules! m { () => { unsafe{ g() } } }\n",
+            ),
+            (
+                crc,
+                "allow on the whole file",
+                "#![allow(unsafe_code)]\nfn f() { unsafe { g() } }\n",
+            ),
+            (
+                crc,
+                "unsafe impl in hw",
+                "#[allow(unsafe_code)]\nmod hw { unsafe impl Sync for X {} }\n",
+            ),
+            (
+                crc,
+                "extern block in hw",
+                "#[allow(unsafe_code)]\nmod hw { unsafe extern \"C\" { safe fn f(); } }\n",
+            ),
+        ];
+        let missed: Vec<&str> = cases
+            .iter()
+            .filter(|(path, _, text)| check_unsafe(path, text).is_empty())
+            .map(|c| c.1)
+            .collect();
+        assert!(missed.is_empty(), "not reported: {missed:#?}");
+    }
+
     #[test]
     fn lists_rust_files() {
         let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
```

## 5. Limits

- I did not run the full `cargo xtask ci` on the evasions. I ran its fmt step, its clippy step limited to `columnite-base`, and `check-unsafe`. The other steps do not inspect `unsafe`. The coverage gate could object to a large amount of untested code.
- x86-64 ran under emulation (Docker on Apple Silicon, and QEMU), not on a physical Intel or AMD CPU. I used the pinned `rust:1.98.1-bookworm` image with `cargo test`, not `docker/test.sh`, to avoid retagging the shared `columnite-dev` image.
- Miri ran on the local nightly 1.102.0 (2026-12-09), not necessarily the pinned `nightly-2026-12-10`. I read the standard library sources from that nightly, not from 1.98.1.
- **Rule 1:** followed, with the relaxation you gave. I read no commit messages, nothing under `docs/review/reports/` or `docs/review/audits/`, and no diff other than the permitted one and my own. Beyond the brief's documents I read the workflow files, build and lint configuration and the Docker files, to answer Q2, Q5 and Q6. No other reviewer's report was read, but the fix diff contains tests labelled as coming from the earlier lens A and lens B reviews.
- All mutations and tests are reverted, the checkout is clean at af4ce0b, and nothing was committed or pushed. I removed my two Docker volumes; the pulled Rust image remains. The test diff is also at `/private/tmp/claude-501/s/926675888846/scratchpad/a2-tests.diff`.
