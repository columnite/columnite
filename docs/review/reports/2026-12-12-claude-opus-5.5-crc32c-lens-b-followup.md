# Follow-up S4 review: hardware CRC32C, Lens B (commit af4ce0b)

Follow-up review by Claude Opus 5.5 (agent, fresh session, own checkout). Saved unchanged.

## 1. Verdict: `reject`

The CRC arithmetic is correct on both architectures. I found no defect in it, and the tests catch every wrong instruction, load order and tail mutation I tried.

The rejection rests only on Q6, which the brief lists as blocking. ADR 0019 now says `cargo xtask check-unsafe` enforces the `unsafe` boundary. I added `unsafe` elsewhere in `columnite-base`, and the complete `cargo xtask ci` passed with exit 0.

## 2. Findings

### F1. Blocking: `unsafe` outside `crc32c.rs` passes the full `cargo xtask ci`
**Location:** `xtask/src/lib.rs:201-245` and `:264`; claims at `docs/adr/0019-hardware-crc32c.md:35-36` and `crates/base/src/lib.rs:18-21`.

I added both of these to `crates/base/src/lib.rs` in one run. All steps passed, and the log shows `check-unsafe: ok` … `ci exit 0`.

- **Directory named `target`.** `pub mod target;` with `src/target/mod.rs` containing `#![allow(unsafe_code)]` and a real `unsafe { *ptr }` block. `rust_files` skips every directory named `target` at any depth (`:264`), so the file is never scanned. `.gitignore` has only `/target`, so git still tracks it.
- **Attribute on several lines**, which rustfmt leaves as written:
  ```rust
  #[allow(
      unsafe_code,
      reason = "..."
  )]
  mod evade { #[unsafe(no_mangle)] pub extern "C" fn columnite_review_symbol() {} }
  ```
  The check needs `#` and `unsafe_code` on the same line (`:215-218`), so it misses the attribute. `#[unsafe(...)]` is not a recognised form either.

Other gaps:
- `#[allow(unsafe_code)] // lifts deny(unsafe_code)` is excused, because `deny(` is searched for in the whole line, comment included (`:218`).
- `unsafe trait` is missing from the pattern list (`:223`).
- `unsafe trait` and `#[unsafe(no_mangle)]` need no `allow` at all in a new integration test or benchmark, where the library's lint does not apply.
- By code trace only: code pulled in with `include!` from a file not ending in `.rs` is not scanned.

An ordinary `unsafe { }` block in a scanned file is still caught, even under a multi-line `allow`. The seven modules marked `#[forbid]` are protected by the compiler. The hole is `lib.rs` itself, any new module, and `crc32c.rs` (F2).

**Severity:** blocking by the brief's definition. No such code exists today, so this is a failed guard, not a live soundness bug.

**Suggested fix:**
- Add `unsafe_code = "forbid"` (or `deny`) to the lints of every crate except `sys`, so tests and benches are covered too.
- Make the check token-based: strip comments and strings, then flag any `unsafe` token, and any `unsafe_code` token not directly inside `forbid(...)` or `deny(...)`.
- Skip `target` only at the workspace root.
- Alternatively, move `hw` to its own small crate, so `columnite-base` can return to `#![forbid(unsafe_code)]`. That removes the need for a text check in this crate.

### F2. Medium (part of Q6): the check does not confine the exception to `hw`
**Location:** `crates/base/src/lib.rs:20-21` says check-unsafe "confines that to its `hw` module"; `xtask/src/lib.rs:236-241`.

For the excepted file, only the number of attributes and of `unsafe {` blocks is checked. `other` (`unsafe fn`, `impl`, `extern`) is counted but never used.

I replaced the attribute on `hw` with a file-wide `#![allow(unsafe_code)]` and added `unsafe impl Sync for Raw {}` outside `hw`. fmt, `clippy --workspace --all-targets -D warnings` and check-unsafe all exited 0.

**Fix:** require `other == 0`, and require the attribute to be the outer attribute directly on `mod hw`. Otherwise correct the doc comment.

### F3. Low: one Miri sample misses tails of 1 to 3 bytes
**Location:** `crates/base/src/crc32c.rs:435-439`.

Under Miri, `hw_and_soft_match_bit_oracle_at_extremes` uses lengths 0, 7, 14, 21, 28, 56, 63 and 70, so its tails are 0, 4, 5, 6 and 7 bytes. The comment "every tail length" holds only outside Miri. In `edge_registers…`, every whole-slice length under Miri is a multiple of 8 (`:323`). Its tails come only from the split pieces.

The suite as a whole still covers every tail. For each tail length from 1 to 7, dropping its last byte failed at least two non-random tests. A 3-byte tail that follows a full chunk is caught by only one non-random test, `append_and_streaming…`, plus the proptests.

**Fix:** use a step of 9 or so in `edge_registers…`, and choose lengths covering all eight tails in the other test.

### F4. Informational
- `.github/workflows/nightly.yml:75` says Miri covers "the dispatch". Under Miri, `hw::update` is just `None`, so only the fallback arm runs.
- `failure_persistence: None` (`crc32c.rs:501`) also applies outside Miri, so failing proptest inputs are no longer saved. The explicit `cases` should also override `PROPTEST_CASES`; I did not test that.
- On an x86-64 CPU without SSE4.2 the differential test now fails, although the product code would work. This is deliberate (`:271-276`).

## 3. Answers

- **Q1: yes** — Each call sits directly inside its own feature check: `crc` (`crc32c.rs:126-129`, callee `:142`) and `sse4.2` (`:132-135`, callee `:156`). Feature names match.
- **Q2: no** — Reading: "can any build go wrong?", so "no" is the good answer and is not blocking. Calls and callees share the same `cfg` (`:125/141`, `:131/155`); other targets and Miri reach `None` (`:137-138`). I built macOS and Linux AArch64, Linux x86-64, Windows x86-64 (check only) and Miri. A 32-bit target is rejected at `lib.rs:25-26`. No third architecture was built.
- **Q3: yes**
  - AArch64: `__crc32cd`/`__crc32cb` are the Castagnoli forms, with no inversion inside. Release assembly shows `ldr x` + `crc32cx` and `ldrb` + `crc32cb`, with `mvn` only at entry and exit.
  - x86-64: `_mm_crc32_u64` uses the low 32 bits of its first operand and zero-extends its result, so `wide as u32` (`:165`) loses nothing.
  - `from_le_bytes` (`:147`, `:162`) puts the first byte in the low bits, matching `:98-99`.
  - The single-bit basis test agrees with a bit-at-a-time oracle for both paths.
- **Q4: yes** — Inversion happens once on each side (`:81`), so appends cancel. The RFC vectors (`:235-243`) and split tests pass on the hardware path on both architectures, and on the software path under Miri.
- **Q5: yes, it can fail; no, it does not silently pass on AArch64 or x86-64**
  - Every hardware mutation below fails it.
  - It runs in the `ci` job on both Linux architectures and in the `macos` job (`pr.yml`).
  - Without the instructions it fails at `:276`; on any other architecture it returns early by design.
- **Q6: no (blocking)** — Reading: the first sentence asks whether `unsafe` elsewhere always fails `cargo xtask ci`. It does not (F1). To the second sentence, the answer is **yes**, the check can be evaded.
- **Q7: yes** — Detection happens once per call, not per chunk (`:126`, `:132`). It is a compile-time constant on Apple targets (no check in the assembly) and, from knowledge of `std`, a cached atomic load elsewhere. Columnite has no mutable state here; `TABLES` is immutable (`:29`). I did not benchmark it.

## 4. Tests

**Unchanged code**

| Run | Result |
| --- | --- |
| macOS AArch64 | 12 passed, exit 0 |
| Linux AArch64 (Docker, with my test) | 13 passed |
| Linux x86-64 (Docker, with my test) | 13 passed, exit 0 |
| Miri, strict provenance | 10 passed, 1 ignored |
| `cargo xtask check-unsafe` | ok, exit 0 |

**`review_b2_check_unsafe_evasions` fails on the unchanged code**, so no mutation was needed:
```
not detected: [ "multi-line allow", "allow with a comment naming deny(", "unsafe trait",
  "unsafe attribute", "unsafe impl in the excepted file", "file-wide allow in the excepted file" ]
test result: FAILED. 7 passed; 1 failed
```
**End-to-end evasion (F1):** `140 tests run: 140 passed`, coverage 98.33%, `ci exit 0`.

**`review_b2_single_bit_basis`** checks every single-bit register against every single-bit input, for lengths 0 to 23. It passes unchanged. The table shows how many of the 13 tests failed per mutation; every run exited 101.

| Mutation | AArch64 | x86-64 | My test fails | Differential test fails |
| --- | --- | --- | --- | --- |
| Wrong polynomial, 8-byte (`__crc32d`) | 8 | – | yes | yes |
| Wrong polynomial, tail (`__crc32b`) | 10 | – | yes | yes |
| `from_be_bytes` | 8 | 8 | yes | yes |
| Drop a tail byte | 11 | 11 | yes | yes |
| Reverse the tail | 8 | – | yes | yes |
| Use the high half of the 64-bit result | – | 11 | yes | yes |
| `_mm_crc32_u32` on the low half only | – | 9 | yes | yes |
| Detection disabled (`false &&`) | 3 | 3 | yes | yes |
| Process only the first 1500 chunks | 1 | – | no | yes |
| Drop the entry inversion (`!update(crc, …)`) | 6 | – | no | no |

The entry inversion is outside what the last two columns test; the RFC and append tests catch it.

**Software path, Miri sampling.** I ran the sampled sizes natively with detection off. Swapping a table index failed 7 tests, not counting the two detection tests that fail in that setup anyway. One real Miri run dropping the last byte of 3-byte tails gave `5 passed; 4 failed; 1 ignored`, exit 101. `hw_and_soft…` still passed in that run (F3).

**`unsafe_rules` (author's test):** removing `"unsafe extern"` from the pattern list makes it fail, exit not captured.

### Test diff
```diff
diff --git a/crates/base/src/crc32c.rs b/crates/base/src/crc32c.rs
index 5538160..3de74e5 100644
--- a/crates/base/src/crc32c.rs
+++ b/crates/base/src/crc32c.rs
@@ -358,6 +358,29 @@ mod tests {
         assert_eq!(!update_soft(!0, b"123456789"), 0xE306_9283);
     }
 
+    /// Review B2: every single-bit register against every single-bit operand,
+    /// at every byte position of 0..=2 chunks plus a 0..=7 byte tail. The
+    /// register update is linear over GF(2), so a wrong bit order, operand
+    /// half, load order or dropped byte cannot hide here.
+    #[test]
+    #[cfg(not(miri))]
+    fn review_b2_single_bit_basis() {
+        for len in 0..=23usize {
+            for rbit in 0..=32u32 {
+                let reg = 1u32.checked_shl(rbit).unwrap_or(0);
+                for dbit in 0..=len * 8 {
+                    let mut d = vec![0u8; len];
+                    if dbit < len * 8 {
+                        d[dbit / 8] = 1 << (dbit % 8);
+                    }
+                    let want = reference_update(reg, &d);
+                    assert_eq!(hw::update(reg, &d), Some(want), "hw {len} {rbit} {dbit}");
+                    assert_eq!(update_soft(reg, &d), want, "soft {len} {rbit} {dbit}");
+                }
+            }
+        }
+    }
+
     // ---- From the S4 lens B review (Gemini) ----
 
     /// Raw reflected Castagnoli register update (bit-at-a-time, no pre/post
diff --git a/xtask/src/lib.rs b/xtask/src/lib.rs
index 44ff4e3..72aab2b 100644
--- a/xtask/src/lib.rs
+++ b/xtask/src/lib.rs
@@ -456,6 +456,49 @@ mod tests {
         assert!(check_unsafe(bench, "// unsafe { in a comment }").is_empty());
     }
 
+    /// Review B2: forms `check_unsafe` should reject. Each is valid Rust
+    /// that rustfmt leaves as written. Prints every form that is missed.
+    #[test]
+    fn review_b2_check_unsafe_evasions() {
+        let lib = "crates/base/src/lib.rs";
+        let crc = "crates/base/src/crc32c.rs";
+        let one = "#[allow(unsafe_code)]\nmod hw { unsafe { a() }; unsafe { b() } }\n";
+        let cases = [
+            (
+                "multi-line allow",
+                lib,
+                "#[allow(\n    unsafe_code,\n    reason = \"x\"\n)]\nmod m {}\n".to_owned(),
+            ),
+            (
+                "allow with a comment naming deny(",
+                lib,
+                "#[allow(unsafe_code)] // lifts deny(unsafe_code)\nmod m {}\n".to_owned(),
+            ),
+            ("unsafe trait", lib, "unsafe trait T {}\n".to_owned()),
+            (
+                "unsafe attribute",
+                lib,
+                "#[unsafe(no_mangle)]\npub extern \"C\" fn malloc() {}\n".to_owned(),
+            ),
+            (
+                "unsafe impl in the excepted file",
+                crc,
+                format!("{one}unsafe impl Sync for X {{}}\n"),
+            ),
+            (
+                "file-wide allow in the excepted file",
+                crc,
+                "#![allow(unsafe_code)]\nmod hw {}\nfn f() { unsafe { a() } }\n".to_owned(),
+            ),
+        ];
+        let missed: Vec<_> = cases
+            .iter()
+            .filter(|(_, p, text)| check_unsafe(Path::new(p), text).is_empty())
+            .map(|c| c.0)
+            .collect();
+        assert!(missed.is_empty(), "not detected: {missed:#?}");
+    }
+
     #[test]
     fn lists_rust_files() {
         let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
```

## 5. Limits

- x86-64 ran in Docker emulation on an Apple CPU, not on real x86-64 hardware.
- No CPU without the instructions was available; I simulated that by disabling detection.
- The big-endian run (s390x under Miri) failed to build because no C cross-compiler was installed. Big-endian correctness of the software path rests on reading `:98-99`.
- `cargo xtask ci` ran on macOS, so without the `uring` backend. That does not affect F1.
- Miri ran on my installed nightly (2026-12-09), not necessarily the one pinned in `nightly.yml`.
- The scratchpad is shared: another agent overwrote my saved copy of the test diff. I regenerated the diff above from my own sources and re-ran both tests.

**Rule 1:** followed, with the one permitted exception (the given `git diff` command). I read no commit messages and nothing under `docs/review/reports/` or `docs/review/audits/`. The brief and the code name earlier reviews in passing.

All mutations and tests are reverted, the checkout is clean at af4ce0b, and nothing was committed or pushed. I removed the two Docker volumes I created.
