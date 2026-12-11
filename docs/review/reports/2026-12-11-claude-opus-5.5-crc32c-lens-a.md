# S4 review: CRC32C hardware path, Lens A (Rust soundness)

Reviewed checkout: `/private/tmp/claude-501/s/926675888846/scratchpad/review-crc-a`, toolchain 1.98.1 (aarch64-apple-darwin), nightly Miri 2026-12-09, Docker on aarch64 Linux and x86-64 Linux (amd64 emulated).

## 1. Verdict: **reject**

The arithmetic and the soundness of the two `unsafe` calls hold up under every test and code trace I ran. The rejection rests on one finding in the brief's blocking class: question 6 is **no**. The brief's question and ADR 0019 §3 say that `unsafe` anywhere else in `columnite-base` "is still a compile error". It is not. `deny` can be overridden, unlike the `forbid` it replaced. One `#[allow(unsafe_code)]` on any item in the crate lets `unsafe` through clippy `-D warnings`, and nothing in `cargo xtask ci` detects it. Today the crate has no other `unsafe`, so no CRC value is wrong. The fix is small.

## 2. Findings (most severe first)

### F1 (blocking class, Q6): `deny(unsafe_code)` does not confine `unsafe` to `crc32c::hw`
- **Location:** `crates/base/src/lib.rs:21` (`#![deny(unsafe_code)]`), `crates/base/src/crc32c.rs:118` (`#[allow(unsafe_code)]` on `mod hw`). The claim is in ADR 0019 Decision 3 and in `lib.rs:18-19` ("every other module denies it").
- **Scenario:** a later change adds `#[allow(unsafe_code)]` (or `#[expect(unsafe_code)]`) to any function in, say, `hash.rs` and adds an `unsafe` block there. The crate compiles. It also passes clippy with the workspace lints and `-D warnings`. No xtask step (`check-layers`, `check-spdx`, coverage) looks for it. I grepped `xtask/` for `unsafe` and `forbid` and found no matches. The 19 other crates use `forbid` (`crates/*/src/lib.rs:8`), which cannot be overridden. So this change weakened the guarantee for exactly the L0 crate every other crate depends on. Inside `hw` the exception is also module-wide, not per call. Any number of extra `unsafe` blocks in `hw` are allowed. `multiple_unsafe_ops_per_block` limits operations per block, not the number of blocks.
- **Evidence:** I made two temporary edits to `crates/base/src/hash.rs` and reverted both.
  1. Plain `unsafe { *p }` gave `error: usage of an \`unsafe\` block` (the `deny` works).
  2. The same kind of block with `#[allow(unsafe_code)]` on the function (`unsafe { *x.get_unchecked(0) }` behind an emptiness check) passed `cargo clippy -p columnite-base --lib -- -D warnings` (`Finished`).
- **Severity:** blocking class per the brief (Q6 "no"). No current miscomputation.
- **Suggested fix:** add an xtask check, run by `ci`, that fails if `columnite-base` contains any `allow(unsafe_code)` or `expect(unsafe_code)` other than the one at `crc32c.rs:118`, and any `unsafe` token outside `mod hw`. Alternative: move `hw` into a separate tiny L0 crate, so `columnite-base` can return to `forbid`. Also correct ADR 0019 §3 and `lib.rs:18-19` so they describe what is actually enforced.

### F2 (non-blocking, Q5): the differential test passes vacuously when the hardware path is not taken
- **Location:** `crates/base/src/crc32c.rs:270-272` (`let Some(_) = hw::update(0, &[]) else { return; }`).
- **Scenario:** a broken detection makes the test return at once and report `ok`. Examples: a wrong feature name, a cfg typo, `not(miri)` turned into something always true, or a runner whose CPU or emulator does not report SSE4.2 or CRC. The ADR's C2 substitute then checks nothing, and CI stays green.
- **Evidence:** mutation M3 below. Changing `is_aarch64_feature_detected!("crc")` to `("sve2")` (absent on this M-series CPU) makes `hardware_equals_software_for_every_length_and_alignment` **pass in 0.00 s**. My guard test `review_hardware_path_is_taken_on_hardware_arches` fails under the same change.
- **Suggested fix:** on `cfg(all(any(target_arch="aarch64", target_arch="x86_64"), not(miri)))`, assert that the hardware path is present instead of returning, like my guard test. Add an opt-out environment variable only if a runner without the instructions ever appears.

### F3 (low, Q2/Q5): the brief's Miri command fails on the unchanged code, Miri does not run `columnite-base` in CI, and the "Miri cannot run the instructions" claim is false on AArch64
- `cargo +nightly miri test -p columnite-base crc32c` exits 1 on the unchanged code: `append_is_concatenation ... unsupported operation: getcwd not available when isolation is enabled`. That is proptest's failure persistence. The command passes with `MIRIFLAGS=-Zmiri-disable-isolation` (7 passed, 1 ignored).
- `.github/workflows/nightly.yml:72-81` runs Miri only on `columnite-sys`, so the `cfg(miri)` branch at `crc32c.rs:124,130,140,154` is never exercised in CI.
- I removed `not(miri)` from the AArch64 cfgs (temporarily). `crc32c::tests::rfc3720_vectors` then **passed under Miri through the hardware path**. On aarch64-apple-darwin, `crc` is a baseline feature, so detection is the compile-time constant `true`, and Miri emulates `__crc32cd`/`__crc32cb`. The comments at `crc32c.rs:121,259` and ADR 0012:21 are therefore inaccurate for AArch64. I did not check x86-64 under Miri.
- **Suggested fix:** fix the brief's command (or set proptest persistence off under Miri). Consider adding a nightly Miri step for `columnite-base`. On AArch64, Miri could check the hardware path directly rather than excluding it.

### Checked and found sound (no finding)
- **`target_feature` rules (Rust 1.98, edition 2024):** `update_aarch64`/`update_x86_64` (`crc32c.rs:140-169`) are safe `#[target_feature]` fns. Calling the intrinsics inside them needs no `unsafe`, because the callee's features cover them. Calling the fns from `hw::update` (which has no feature attribute) needs `unsafe`, and each such call sits in its own `if is_*_feature_detected!(…)` branch (`:125-128`, `:131-134`). Each checked feature is exactly the attribute's feature (`"crc"`/`"crc"`, `"sse4.2"`/`"sse4.2"`). `sse4.2` implies SSE4.1, SSSE3 and SSE3 in codegen, and any CPU that reports SSE4.2 has them.
- **Inlining:** in release asm for aarch64-unknown-linux-gnu (where `crc` is *not* baseline), `crc32cx`/`crc32cb` appear only inside the out-of-line `hw::update_aarch64`. `crc32c_append` loads `std_detect::…::CACHE`, branches on it (`cbz` to initialise, `tbnz w8,#6` to the call), and otherwise runs the table loop. On x86_64-unknown-linux-gnu (built with nightly `-Zbuild-std`), `crc32q`/`crc32b` appear only in `hw::update_x86_64`, reached by `callq` from `crc32c_append`. LLVM did not inline either feature function into a feature-less caller.
- **cfg combinations:** `cargo clippy --lib -- -D warnings` is clean for aarch64-unknown-linux-gnu and x86_64-pc-windows-msvc (1.98.1). It is also clean for aarch64-pc-windows-msvc, arm64ec-pc-windows-msvc (`target_arch="arm64ec"` gets the software path), aarch64-unknown-freebsd, x86_64-unknown-linux-gnu and riscv64gc-unknown-linux-gnu (nightly `-Zbuild-std`). `let _ = (reg, data)` (`:136`) keeps targets without a hardware path free of warnings. Under Miri the software path compiles and passes.
- **x86-64 truncation** (`:159-164`): `_mm_crc32_u64` with a zero-extended 32-bit register yields a value below 2^32, so `as u32` is exact. The x86-64 run in Docker passes. A mutation of the truncation fails my test (M4).

## 3. Answers

- Q1: **yes.** Each `unsafe` call (`crc32c.rs:128`, `:134`) is inside an `if` on the macro for exactly the callee's single feature (`:125`/`:141`, `:131`/`:155`). Release asm confirms the gated `bl`/`callq` and that the feature functions are not inlined.
- Q2: **yes, sound everywhere I compiled** (so "no" to the defect the question asks about). Hardware code and checks share identical `cfg(all(target_arch=…, not(miri)))` (`:124/:140`, `:130/:154`). Seven targets plus Miri compile clean. Unrelated to compiling: the brief's Miri command fails on getcwd (F3).
- Q3: **yes.** Both hardware paths equal the bit-at-a-time reference for lengths 0–41 and 4087–4105, starts 0–16, registers {0, 1, `u32::MAX`, `u32::MAX-1`, 0x8000_0000, 0x7FFF_FFFF}, on aarch64 macOS, aarch64 Linux and x86-64 Linux. The existing differential test also passes on all three (`:258-284`). Truncation is exact (`:159-164`).
- Q4: **yes.** RFC 3720 vectors (`:233-243`) and append/hasher splits of piece sizes 1–9 hold on the hardware paths, and the software path is checked under Miri. I did not force the software path on a CPU that has the instructions, except under Miri.
- Q5: **yes, it can fail** (M1, M2 and M4 fail my test, and the existing test compares `hw::update` with `update_soft` directly at `:277-281`). It runs in `cargo xtask ci` on ubuntu-24.04 and ubuntu-24.04-arm, and on macos-15 (`pr.yml:42-46,73-83`). **But it silently passes when the instructions are not detected** (`:270-272`, M3), see F2.
- Q6: **no.** `deny` at `lib.rs:21` is overridable. A second `#[allow(unsafe_code)]` compiled clean under clippy `-D warnings` and nothing in CI catches it, see F1.
- Q7: **yes.** Detection is std's `std_detect` cache: one load and one bit test per `crc32c_append` call (asm above), or a compile-time constant where the feature is baseline (aarch64 Apple). Columnite has no static of its own in `crc32c.rs`.

## 4. Tests

Commands: `cargo test -p columnite-base <filter>` on macOS (aarch64), and `COLUMNITE_TARGET_VOLUME=columnite-target-crc-a sh docker/test.sh …` (aarch64 Linux; `/proc/cpuinfo` lists `crc32`). The x86-64 runs used `DOCKER_DEFAULT_PLATFORM=linux/amd64` with the separate volume `columnite-target-crc-a-amd64`, because the default image on this Mac is arm64; `/proc/cpuinfo` lists `sse4_2`.

**`review_edge_registers_lengths_and_splits`** checks edge registers, lengths around multiples of 8 and around 4096, unaligned starts, and `crc32c_append`/`Crc32c` with split sizes 1–9, against the bit-at-a-time `reference_append`, both through the public API and through `hw::update`.
- Unchanged, macOS: `test result: ok. 2 passed` (with the guard test), exit 0. aarch64 Linux: `PASS [3.994s] … Summary 50 tests run: 50 passed`, exit 0. x86-64 Linux: `PASS [5.375s] … 10 tests run: 10 passed`, exit 0.
- M1, `update_aarch64` tail loop changed to `rest.iter().skip(1)`: `assertion left == right failed: crc 0x0 start 0 len 1 / left: 0 / right: 1383945041 / test result: FAILED`, exit 101. Reverted.
- M2, `u64::from_le_bytes` changed to `from_be_bytes` in `update_aarch64`: `failed: crc 0x0 start 0 len 8 / left: 3071119019 / right: 2819580223 / FAILED`, exit 101. Reverted.
- M4 (x86-64 Docker), `let mut reg = wide as u32` changed to `(wide >> 1) as u32`: `FAIL … crc 0x0 start 0 len 0 / left: 2147483648 / right: 0`, exit 100. Reverted.

**`review_hardware_path_is_taken_on_hardware_arches`** asserts that the hardware path is taken on aarch64 and x86-64 outside Miri.
- Unchanged: passes on macOS, aarch64 Linux and x86-64 Linux (exit 0).
- M3, `is_aarch64_feature_detected!("crc")` changed to `("sve2")`: the existing `hardware_equals_software_for_every_length_and_alignment` gives `... ok / test result: ok. 1 passed … finished in 0.00s`, exit 0, which is the vacuous pass. My test gives `FAILED … panicked at crates/base/src/crc32c.rs:309:9`, exit 101. Reverted.

**Miri** (unchanged code): `cargo +nightly miri test -p columnite-base crc32c` fails with exit 1 on `getcwd` (F3). With `MIRIFLAGS=-Zmiri-disable-isolation PROPTEST_CASES=8` it gives `7 passed; 1 ignored`. With `not(miri)` removed from the AArch64 cfgs, `rfc3720_vectors` gives `ok` under Miri. Reverted.

**Lint scoping** (F1): with plain `unsafe` in `hash.rs`, `error: usage of an \`unsafe\` block`. With `#[allow(unsafe_code)]` on the function, clippy `-D warnings` gives `Finished`. Reverted.

After all mutations, `git diff` against the reviewed commit contains only the added tests (0 removed lines).

```diff
diff --git a/crates/base/src/crc32c.rs b/crates/base/src/crc32c.rs
index f514211..81d24ab 100644
--- a/crates/base/src/crc32c.rs
+++ b/crates/base/src/crc32c.rs
@@ -283,6 +283,74 @@ mod tests {
         }
     }
 
+    /// Bit-at-a-time `crc32c_append`, for any starting CRC.
+    fn reference_append(crc: u32, data: &[u8]) -> u32 {
+        let mut reg = !crc;
+        for &b in data {
+            reg ^= u32::from(b);
+            for _ in 0..8 {
+                reg = if reg & 1 == 1 {
+                    (reg >> 1) ^ POLY
+                } else {
+                    reg >> 1
+                };
+            }
+        }
+        !reg
+    }
+
+    /// Review (lens A): on the architectures with a hardware path, a CPU
+    /// without the instructions must not make the differential test pass
+    /// vacuously. Every CI runner (x86-64 with SSE4.2, AArch64 with CRC) and
+    /// the development machine have them.
+    #[test]
+    #[cfg(all(any(target_arch = "aarch64", target_arch = "x86_64"), not(miri)))]
+    fn review_hardware_path_is_taken_on_hardware_arches() {
+        assert!(
+            hw::update(0, &[]).is_some(),
+            "CRC32C instructions not detected: the differential test would pass vacuously"
+        );
+    }
+
+    /// Review (lens A): edge registers, lengths around multiples of 8,
+    /// unaligned starts and many `append` splits, against the bit-at-a-time
+    /// definition, through the public API (whichever path `update` picks)
+    /// and directly through `hw::update`.
+    #[test]
+    fn review_edge_registers_lengths_and_splits() {
+        let data: Vec<u8> = (0u32..4200)
+            .map(|i| {
+                let b = i.wrapping_mul(0x9E37_79B9).rotate_left(7).to_le_bytes();
+                b[0] ^ b[3]
+            })
+            .collect();
+        let regs = [0u32, 1, u32::MAX, u32::MAX - 1, 0x8000_0000, 0x7FFF_FFFF];
+        let lens = (0..=41).chain(4087..=4105);
+        for len in lens {
+            for start in 0..17 {
+                let s = &data[start..start + len];
+                for &crc in &regs {
+                    let want = reference_append(crc, s);
+                    assert_eq!(crc32c_append(crc, s), want, "crc {crc:#x} start {start} len {len}");
+                    if let Some(reg) = hw::update(!crc, s) {
+                        assert_eq!(!reg, want, "hw crc {crc:#x} start {start} len {len}");
+                    }
+                    // Split into pieces of every size 1..=9 and append.
+                    for piece in 1..=9 {
+                        let mut acc = crc;
+                        let mut h = Crc32c { crc };
+                        for p in s.chunks(piece) {
+                            acc = crc32c_append(acc, p);
+                            h.update(p);
+                        }
+                        assert_eq!(acc, want, "split {piece} crc {crc:#x} len {len}");
+                        assert_eq!(h.finish(), want, "hasher split {piece} len {len}");
+                    }
+                }
+            }
+        }
+    }
+
     #[test]
     fn software_path_matches_vectors() {
         assert_eq!(!update_soft(!0, b"123456789"), 0xE306_9283);
```

## 5. Limits

- No test can show that a CPU *without* the feature never reaches the `unsafe` call, because every machine I used has the instructions. Q1 rests on the code trace and the release asm, not on execution. Likewise, a mismatch between the checked feature and the `#[target_feature]` list (for example `enable = "crc,sve2"`) would not be caught by any test on these machines; only review catches it.
- I could not test 1.98.1 stable cross-builds for x86_64-linux or riscv64 (no std installed for them), so those used nightly `-Zbuild-std`. 1.98.1 x86-64 Linux was covered by the Docker run.
- x86-64 ran under amd64 emulation on Apple silicon, not on native hardware. Emulator semantics of `crc32q` are assumed faithful; they agreed with the bit-at-a-time reference.
- `rustfmt` was not run on my test code (`assert_eq!` line length). The tests are for evidence, not for merging as written.
- I did not check x86-64 under Miri.
- Rule 1: before writing these findings I read only the code (`crates/base/src/{crc32c.rs,lib.rs}`, `Cargo.toml`, `xtask/` via grep, `docker/`, `.github/workflows/`), the brief, ADR 0019 and ADR 0012 (grep). I did not read `docs/review/reports/`, `docs/review/audits/`, commit messages or diffs (`git log`/`git show`). `git diff` was used only on my own test edits. Nothing was committed, and no code under review was changed; only the test additions remain in the working tree.
