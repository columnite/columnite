# S4 Code Review — Hardware CRC32C in columnite-base (Lens B: Arithmetic and Hardware)

Saved by the maintainer as pasted from the Gemini CLI session (model version not recorded).
Reviewed commit `7f2b375`. The text below is the reviewer's, unchanged apart from Markdown
formatting of the terminal output and the test diff, which is replaced by a pointer to the
tests as kept in the code (section 4, "Test diff").

## 1. Verdict

**approve with findings**

The CRC32C arithmetic and hardware intrinsics in crates/base/src/crc32c.rs are mathematically exact on both AArch64 (__crc32cd/__crc32cb) and x86-64 (_mm_crc32_u64/_mm_crc32_u8). Bit reflection, Castagnoli polynomial (0x82F6_3B78), pre/post register inversion across crc32c_append, little-endian 8-byte chunk loads (u64::from_le_bytes), tail byte order, and the x86-64 u64→u32 narrowing cast all match update_soft and the bit-at-a-time RFC 3720 specification. There are no blocking defects, but three non-blocking test/lint findings require follow-up—most notably that the brief's Miri command fails on unchanged code and that the C2 differential test silently passes whenever hw::update(0, &[]) returns None.

### Lens B Arithmetic & Hardware Verification Summary

- Polynomial & bit order: Both ARMv8 CRC32CX/CRC32CB (__crc32cd/__crc32cb, crates/base/src/crc32c.rs:143-150) and SSE4.2 CRC32 r64, r/m64 / CRC32 r32, r/m8 (_mm_crc32_u64/_mm_crc32_u8, crates/base/src/crc32c.rs:157-167) reflect the 32-bit accumulator and 8/64-bit source operand (LSB processed first, RefIn = RefOut = true) modulo 0x11EDC6F41 (reflected POLY = 0x82F6_3B78, crates/base/src/crc32c.rs:26). Emitted rustc 1.98.1 -O assembly confirms crc32cx/crc32cb on AArch64 and crc32q/crc32b on x86-64, with no target-feature instructions inlined into crc32c_append when the feature is not statically enabled.
- Register inversion: Neither architecture's instruction inverts its input or output accumulator. Both operate on the raw pre-inverted reflected register, matching update_soft (crates/base/src/crc32c.rs:95-113). Pre- and post-inversion happen once in crc32c_append (!update(!crc, data), crates/base/src/crc32c.rs:80-82); because bitwise ! on u32 is an involution, !update(!(!update(!0, a)), b) == !update(!0, a ++ b) for all register values including 0 and u32::MAX.
- Operand widths & x86-64 truncation: _mm_crc32_u64 takes and returns u64 only because REX.W encodes a 64-bit destination GPR. Per Intel SDM Vol. 2A (CRC32), CRC32 r64, r/m64 reads only DEST[31:0] and clears DEST[63:32] ← 0. let mut wide = u64::from(reg); (crates/base/src/crc32c.rs:159) zero-extends reg (no sign-extension when bit 31 is set), so wide >> 32 == 0 whether chunks runs 0 or k times, making wide as u32 (crates/base/src/crc32c.rs:164) lossless before _mm_crc32_u8(reg: u32, b: u8).
- Byte order of 8-byte loads: data.as_chunks::<8>() + u64::from_le_bytes(*c) (crates/base/src/crc32c.rs:144-146, crates/base/src/crc32c.rs:158-161) places c[0] in bits 0..8 (fed first) through c[7] in bits 56..64 (fed eighth), matching update_soft (crates/base/src/crc32c.rs:98-107) without unaligned pointer casts and independently of host endianness.
- Existing test sensitivity: Existing tests catch a wrong instruction (e.g., ARM IEEE __crc32d/__crc32b or _mm_crc32_u32) and wrong load endianness (from_be_bytes) via rfc3720_vectors (0u8..32, b"123456789"), hardware_equals_software_for_every_length_and_alignment, and matches_reference. However, the deterministic vector tests (rfc3720_vectors, streaming_matches, software_path_matches_vectors) only exercise len % 8 in {0, 1, 4, 5} and miss a dropped 7th tail byte (rest.iter().take(6)), relying solely on the differential test (if not bypassed; see Finding 2) and proptest to catch it.

## 2. Findings

### Finding 1 (Medium): cargo +nightly miri test -p columnite-base crc32c fails on unchanged code

- Location: crates/base/src/crc32c.rs:291-317 (lines 291–317 prior to added tests; lines 429–455 with test diff) and .github/workflows/nightly.yml:56-83.
- Severity: Medium (broken verification gate on unchanged code; non-blocking under brief's blocking list).
- Scenario: Both crates/base/src/crc32c.rs:11-13 and docs/adr/0019-hardware-crc32c.md:26-28 state that the software path runs under Miri, and crc32c.rs explicitly adds not(miri) (crates/base/src/crc32c.rs:124-154) and #[cfg_attr(miri, ignore)] (crates/base/src/crc32c.rs:259). Yet running the brief's Miri command (cargo +nightly miri test -p columnite-base crc32c) aborts with exit code 1 because proptest! uses the default FileFailurePersistence::SourceParallel, which calls std::env::current_dir() (libc::getcwd) and is rejected by Miri's default isolation. Nightly CI (.github/workflows/nightly.yml:68-82) only runs Miri on columnite-sys, so this never ran in CI.
- Evidence: Direct run on unchanged code (exit code 1):

  ```text
  running 8 tests
  test crc32c::tests::append_is_concatenation ... error: unsupported operation: `getcwd` not available when isolation is enabled
  ...
  error: test failed, to rerun pass `-p columnite-base --lib`
  ```

- Suggested fix: Configure proptest! in crates/base/src/crc32c.rs:291 to disable file persistence (and reduce case count under Miri):

  ```rust
  proptest! {
      #![proptest_config(ProptestConfig {
          failure_persistence: None,
          cases: if cfg!(miri) { 16 } else { 256 },
          .. ProptestConfig::default()
      })]
  ```

  and add cargo "+$NIGHTLY" miri test --locked -p columnite-base --lib -- crc32c:: to .github/workflows/nightly.yml:68-74.

### Finding 2 (Medium): Differential C2 test silently passes when hw::update(0, &[]) returns None, and fixes upper 16 register bits

- Location: crates/base/src/crc32c.rs:270-276 and crates/base/src/crc32c.rs:287-289.
- Severity: Medium (test-oracle blind spot in the rule C2 Miri substitute).
- Scenario:
  1. hardware_equals_software_for_every_length_and_alignment checks hardware availability via let Some(_) = hw::update(0, &[]) else { return; }; (crates/base/src/crc32c.rs:270-272). If a regression makes hw::update return None (unconditionally or on empty slices), or if a CI runner masks sse4.2/crc, the C2 differential test silently returns ok, and every public crc32c* test silently falls back to update_soft and passes with zero hardware instructions executed.
  2. let reg = 0xDEAD_BEEF ^ u32::try_from(len).unwrap(); (crates/base/src/crc32c.rs:276) only varies bits 0..13 (len <= 12352), keeping bits 16..31 fixed to 0xDEAD (bit 31 is always 1; reg is never 0, 0x7FFF_FFFF, or u32::MAX). Meanwhile, software_path_matches_vectors (crates/base/src/crc32c.rs:287-289) checks update_soft against a known vector on only a single 9-byte input (len % 8 == 1).
- Evidence: Mutating crates/base/src/crc32c.rs:125 to if !data.is_empty() && std::arch::is_aarch64_feature_detected!("crc") leaves all 8 original tests passing (exit code 0), whereas the new hw_dispatches_whenever_cpu_reports_feature test catches it (exit code 101). Similarly, mutating crc32c_append at crates/base/src/crc32c.rs:81 to corrupt only crc == u32::MAX (!crc == 0) passes all 8 original tests (exit code 0) and is caught by append_and_streaming_across_every_split_and_max_register (exit code 101).
- Suggested fix: Gate hardware_equals_software_for_every_length_and_alignment on std::arch::is_aarch64_feature_detected!("crc") / std::arch::is_x86_feature_detected!("sse4.2") directly (asserting hw::update returns Some(_) whenever detected, and failing rather than skipping on x86_64/aarch64 CI unless an explicit opt-out is set), include boundary registers (0, 0x7FFF_FFFF, 0x8000_0000, u32::MAX), and test update_soft directly against reference_update across all tail lengths 0..=7.

### Finding 3 (Low): #![deny(unsafe_code)] can be locally overridden in sibling modules and does not cover benches/base.rs

- Location: crates/base/src/lib.rs:21-34, crates/base/benches/base.rs:1-6, and Cargo.toml:54-59.
- Severity: Low (defense-in-depth lint hardening).
- Scenario: #![deny(unsafe_code)] at crates/base/src/lib.rs:21 plus #[allow(unsafe_code)] on private mod hw (crates/base/src/crc32c.rs:118) makes bare unsafe elsewhere in the library crate a compile error, as ADR 0019 claims. However, unlike forbid, deny allows any sibling module (config, error, hash, id, memory, metrics, sync) to add its own #[allow(unsafe_code)] without touching lib.rs (and xtask does not audit allow(unsafe_code)). In addition, crates/base/benches/base.rs is a separate compilation target in columnite-base and does not inherit src/lib.rs's inner #![deny(unsafe_code)].
- Evidence: Verified with rustc 1.98.1 that #[forbid(unsafe_code)] on sibling mod items in lib.rs compiles alongside #[allow(unsafe_code)] in crc32c::hw while rejecting any #[allow(unsafe_code)] inside sibling modules with error[E0453], whereas [workspace.lints.rust] in Cargo.toml:54-59 omits unsafe_code.
- Suggested fix: Annotate config, error, hash, id, memory, metrics, and sync in crates/base/src/lib.rs:26-34 and mod tests in crates/base/src/crc32c.rs:204 with #[forbid(unsafe_code)], and add #![forbid(unsafe_code)] to crates/base/benches/base.rs:6.

## 3. Answers

- Q1: yes — update_aarch64 enables only "crc" (crates/base/src/crc32c.rs:141) and is called solely after is_aarch64_feature_detected!("crc") (crates/base/src/crc32c.rs:125-128); update_x86_64 enables only "sse4.2" (crates/base/src/crc32c.rs:155) and is called solely after is_x86_feature_detected!("sse4.2") (crates/base/src/crc32c.rs:131-134).
- Q2: no — No supported 64-bit std build can bypass the check or fail to compile: non-64-bit targets hit compile_error! (crates/base/src/lib.rs:23-24), each branch and its #[target_feature] callee share identical #[cfg(all(target_arch = "...", not(miri)))] guards (crates/base/src/crc32c.rs:124-155), std::arch unconditionally exports both detection macros on all std targets, and miri/other architectures compile cleanly to let _ = (reg, data); None (crates/base/src/crc32c.rs:136-137).
- Q3: yes — __crc32cd/__crc32cb and _mm_crc32_u64/_mm_crc32_u8 compute the uninverted reflected Castagnoli update over little-endian 8-byte chunks (u64::from_le_bytes(*c)) and byte tails identically to update_soft (crates/base/src/crc32c.rs:95-113, crates/base/src/crc32c.rs:142-169); on x86-64, u64::from(reg) zero-extends reg and CRC32 r64, r/m64 reads DEST[31:0] and zeroes DEST[63:32], so wide as u32 (crates/base/src/crc32c.rs:159-164) is lossless.
- Q4: yes — crc32c(data) calls crc32c_append(0, data) (crates/base/src/crc32c.rs:67-69), crc32c_append cancels pre/post inversion across boundaries via !update(!crc, data) (crates/base/src/crc32c.rs:80-92), and Crc32c folds from 0 == crc32c(b"") via crc32c_append (crates/base/src/crc32c.rs:183-202), preserving RFC 3720 vectors and concatenation on both paths.
- Q5: yes — It panics on any hw::update vs update_soft mismatch when hw::update(0, &[]) is Some (crates/base/src/crc32c.rs:277-281), runs in PR CI on ubuntu-24.04 (x86-64), ubuntu-24.04-arm (aarch64), and macos-15 (aarch64) (.github/workflows/pr.yml:41-46, .github/workflows/pr.yml:70-83, xtask/src/lib.rs:209-222), and yes, silently passes on any CPU without the instructions (or if hw::update(0, &[]) returns None) via early return; (crates/base/src/crc32c.rs:270-272).
- Q6: yes — #![deny(unsafe_code)] at crate root (crates/base/src/lib.rs:21) plus the single #[allow(unsafe_code)] on private mod hw (crates/base/src/crc32c.rs:118) makes bare unsafe anywhere else in the columnite-base library crate a compile error as ADR 0019 claims (though #[forbid(unsafe_code)] on sibling modules and benches/base.rs is recommended to prevent future local #[allow(unsafe_code)] overrides; see Finding 3).
- Q7: yes — crc32c.rs owns only const POLY and immutable .rodata static TABLES with zero global mutable state (crates/base/src/crc32c.rs:26-29), and detection compiles either to constant true (when +crc is statically enabled on aarch64-apple-darwin) or to one Ordering::Relaxed atomic load + bit test in std_detect (~1–2 ns vs 1.39 µs per 16 KiB page, crates/base/src/crc32c.rs:125-131).

## 4. Tests

### Baseline runs (unchanged code + 3 new adversarial tests)

1. Miri on unchanged code (cargo +nightly miri test -p columnite-base crc32c) — FAILED (Finding 1, exit code 1):

   ```text
   test crc32c::tests::append_is_concatenation ... error: unsupported operation: `getcwd` not available when isolation is enabled
   error: aborting due to 1 previous error
   error: test failed, to rerun pass `-p columnite-base --lib`
   ```

2. Host macOS AArch64 (cargo test -p columnite-base crc32c) — exit code 0:

   ```text
   test crc32c::tests::hw_dispatches_whenever_cpu_reports_feature ... ok
   test crc32c::tests::append_and_streaming_across_every_split_and_max_register ... ok
   test crc32c::tests::hw_and_soft_match_bit_oracle_at_extremes ... ok
   test crc32c::tests::hardware_equals_software_for_every_length_and_alignment ... ok

   test result: ok. 11 passed; 0 failed; 0 ignored; 0 measured; 40 filtered out; finished in 10.47s
   ```

3. Linux AArch64 (sh docker/test.sh cargo nextest run -p columnite-base) — exit code 0:

   ```text
           PASS [  16.096s] (51/51) columnite-base crc32c::tests::hardware_equals_software_for_every_length_and_alignment
   ────────────
        Summary [  16.100s] 51 tests run: 51 passed, 0 skipped
   ```

4. Linux x86-64 SSE4.2 (docker run --platform linux/amd64 ... cargo nextest run -p columnite-base crc32c) — exit code 0:

   ```text
           PASS [   0.117s] ( 4/11) columnite-base crc32c::tests::hw_and_soft_match_bit_oracle_at_extremes
           PASS [  18.258s] (11/11) columnite-base crc32c::tests::hardware_equals_software_for_every_length_and_alignment
   ────────────
        Summary [  18.277s] 11 tests run: 11 passed, 40 skipped
   ```

5. Miri on the new deterministic tests (cargo +nightly miri test -p columnite-base -- --exact crc32c::tests::hw_and_soft_match_bit_oracle_at_extremes crc32c::tests::append_and_streaming_across_every_split_and_max_register) — exit code 0:

   ```text
   test crc32c::tests::append_and_streaming_across_every_split_and_max_register ... ok
   test crc32c::tests::hw_and_soft_match_bit_oracle_at_extremes ... ok

   test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 48 filtered out; finished in 345.01s
   ```

### Adversarial tests and mutations (all reverted after testing)

1. hw_dispatches_whenever_cpu_reports_feature
   - What it tries: Queries is_aarch64_feature_detected!("crc") / is_x86_feature_detected!("sse4.2") directly and asserts hw::update returns Some(_) on empty and 1-byte slices across boundary registers (0, 1, 0x7FFF_FFFF, 0x8000_0000, u32::MAX).
   - Mutation (crates/base/src/crc32c.rs:125): if !data.is_empty() && std::arch::is_aarch64_feature_detected!("crc") { (returning None on empty slices).
   - Result without this test (cargo test -p columnite-base crc32c -- --skip hw_dispatches_whenever_cpu_reports_feature, exit code 0 — silent pass!):

     ```text
     test crc32c::tests::hardware_equals_software_for_every_length_and_alignment ... ok
     test result: ok. 10 passed; 0 failed; 0 ignored; 0 measured; 41 filtered out; finished in 0.02s
     ```

   - Result of hw_dispatches_whenever_cpu_reports_feature (exit code 101):

     ```text
     assertion `left == right` failed: empty slice reg 0x0
       left: None
      right: Some(0)
     test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 50 filtered out; finished in 0.00s
     ```

2. hw_and_soft_match_bit_oracle_at_extremes
   - What it tries: Compares both update_soft and hw::update directly against a raw bit-at-a-time reflected Castagnoli oracle (reference_update) over non-palindromic bytes, start offsets 0..16, lengths 0..=33 and 55..=73 (all tail lengths 0..=7 and the 64-byte x86-64 8×-unroll boundary), and extreme registers (0, 1, 0x7FFF_FFFF, 0x8000_0000, u32::MAX, 0x0102_0304, 0x8040_2010).
   - Mutation 2A — Wrong instruction on AArch64 (crates/base/src/crc32c.rs:146): reg = std::arch::aarch64::__crc32d(reg, u64::from_le_bytes(*c)); (IEEE CRC32 instead of Castagnoli). Exit code 101:

     ```text
     assertion `left == right` failed: hw mismatch: start=0 len=8 reg=0x00000000
       left: 2359030138
      right: 960714405
     test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 50 filtered out; finished in 0.00s
     ```

   - Mutation 2B — Wrong 8-byte load order on AArch64 (crates/base/src/crc32c.rs:146): reg = __crc32cd(reg, u64::from_be_bytes(*c));. Exit code 101:

     ```text
     assertion `left == right` failed: hw mismatch: start=0 len=8 reg=0x00000000
       left: 307580064
      right: 960714405
     test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 50 filtered out; finished in 0.00s
     ```

   - Mutation 2C — Dropped 7th tail byte (crates/base/src/crc32c.rs:148): for &b in rest.iter().take(6) { (missed by rfc3720_vectors, streaming_matches, and software_path_matches_vectors, which exit 0 with 3 passed; 0 failed). Exit code 101:

     ```text
     assertion `left == right` failed: hw mismatch: start=0 len=7 reg=0x00000000
       left: 1234032722
      right: 2324747543
     test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 50 filtered out; finished in 0.00s
     ```

   - Mutation 2D — Wrong 8-byte load order on x86-64 SSE4.2 (crates/base/src/crc32c.rs:161): wide = _mm_crc32_u64(wide, u64::from_be_bytes(*c)); run in linux/amd64 container via cargo nextest. Exit code 100:

     ```text
     assertion `left == right` failed: hw mismatch: start=0 len=8 reg=0x00000000
       left: 307580064
      right: 960714405
     Summary [   0.082s] 1 test run: 0 passed, 1 failed, 50 skipped
     error: test run failed
     ```

3. append_and_streaming_across_every_split_and_max_register
   - What it tries: Drives crc32c to u32::MAX (!crc == 0) deterministically via [0xFFu8; 4], then verifies every 2-way crc32c_append split and stepped 3-way Crc32c streaming split (including mid-stream finish() calls and unaligned offset 3..74) against reference.
   - Mutation (crates/base/src/crc32c.rs:81): !update(if crc == u32::MAX { !0 } else { !crc }, data) (mishandling crc == u32::MAX; all 10 other tests pass with exit code 0).
   - Result of append_and_streaming_across_every_split_and_max_register (exit code 101):

     ```text
     assertion `left == right` failed: 2-way split at 4 of 75
       left: 892325495
      right: 370375556
     test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 50 filtered out; finished in 0.00s
     ```

### Test diff

The three tests above, added to the `tests` module of `crates/base/src/crc32c.rs` before
`proptest!`: `reference_update` (bit-at-a-time raw register oracle),
`hw_dispatches_whenever_cpu_reports_feature`, `hw_and_soft_match_bit_oracle_at_extremes` and
`append_and_streaming_across_every_split_and_max_register`. They are kept in the code, under
"From the S4 lens B review (Gemini)", with formatting changes only.

## 5. Limits

- Bare-metal x86-64 silicon: The development machine is Apple Silicon (aarch64). I executed the x86_64-unknown-linux-gnu binary (including update_x86_64) inside a linux/amd64 Docker container under Rosetta 2 (sse4_2 enabled) and verified the rustc 1.98.1 emitted x86-64 assembly (crc32q/crc32b) directly, but could not execute on physical Intel/AMD silicon or measure real x86-64 cycle timings.
- CPUs without CRC32C instructions & big-endian 64-bit targets: I could not run natively on an AArch64 CPU lacking +crc, an x86-64 CPU lacking sse4.2, or a 64-bit big-endian host (aarch64_be, s390x); fallback behavior and endian-independence (from_le_bytes) were verified via Miri, rustc --emit=asm for aarch64-unknown-linux-gnu, and code inspection of std_detect/core_arch.
- Rule 1 confirmation: I confirm that I followed Rule 1 strictly: I read only the code (including build/CI files and Rust sysroot library definitions), docs/review/crc32c-s4.md, docs/adr/0019-hardware-crc32c.md, and docs/adr/0012-crc32c-software-first.md, and did not read docs/review/reports/, docs/review/audits/, commit messages, or git history (git log, git show).
