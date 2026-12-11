# Second follow-up S4 review: hardware CRC32C in its own crate, Lens B (fix ede23d9, checkout 16948e5)

Second follow-up by the same Claude Opus 5.5 reviewer session (agent, own checkout). Saved unchanged.

## 1. Verdict: `reject`

The arithmetic is unchanged and correct, and the new crate closes every route I reported last time. One new route remains: a crate that forbids `unsafe` can still **export a macro** containing it. A second local crate that also forbids `unsafe` can then expand that macro. The full `cargo xtask ci` passed with exit 0. ADR 0019 does not list this gap, so Q6 is "no", which the brief makes blocking.

No crate exports a macro today, so this is a hole in the guard, not a live soundness bug.

## 2. Findings

### F1. Blocking: an exported macro carries `unsafe` between two crates that forbid it
**Location:** `xtask/src/main.rs:109` (exported macros are checked only in `UNSAFE_CRATES`); claims at `xtask/src/lib.rs:249-251` ("Local crates are therefore closed as a source of such macros") and `docs/adr/0019-hardware-crc32c.md:42`.

`forbid` does not fire on a macro *definition*, and the lint does not report code expanded from another crate's macro. I added:

```rust
// crates/base/src/lib.rs, under #![forbid(unsafe_code)]
#[macro_export]
macro_rules! peek {
    ($p:expr) => {{
        // SAFETY: none, this is a demonstration.
        unsafe { *$p }
    }};
}

// crates/types/src/lib.rs, under #![forbid(unsafe_code)]
pub fn read_anywhere(address: usize) -> u8 {
    let p: *const u8 = std::ptr::with_exposed_provenance(address);
    columnite_base::peek!(p)
}
```

This gives safe code a read of any address. Result: `check-unsafe: ok`, 143 tests passed, coverage 98.35%, `ci exit 0`.

**Suggested fix:** run the exported-macro check on every local package, not only the two with `unsafe`. I tried that by changing the condition on line 109, and it catches this case (exit 1). It also flags `xtask/src/lib.rs`, whose own source contains the text `macro_export`, so that needs a small exemption or a split string literal.

### F2. Medium (part of Q6): the macro check reads only `.rs` files under `src`
**Location:** `xtask/src/main.rs:112`, `xtask/src/lib.rs:285`.

I put the exported macro in `crates/crc32c/src/m.inc`, pulled in with `include!("m.inc")`, and used it from `columnite-types` through the re-export. fmt and clippy with `-D warnings` passed, and check-unsafe reported ok, all exit 0. By code trace, a `#[path]` module outside `src` has the same effect.

**Fix:** have the two `unsafe` crates refuse `include!` and `#[path]`, or scan every file in the package directory. If F1 is fixed by a text scan, it needs the same care.

### F3. Medium (part of Q6): a fuzz path dependency outside `testing/fuzz` is not checked
**Location:** `xtask/src/main.rs:103`; the comment above it says the fuzz workspace "has only its own package".

`--no-deps` hides such a dependency. With a new package `testing/helper` containing an `unsafe` block and used by `columnite-fuzz`, check-unsafe, fmt and the fuzz `cargo check --locked` step all exited 0. A helper *inside* `testing/fuzz` is caught. This code is not in the product, but it is a local package.

**Fix:** drop `--no-deps` for the fuzz manifest and add `--locked`.

### Earlier findings

| Earlier finding | Status |
| --- | --- |
| F1: `target` directory, multi-line `allow`, comment containing `deny(`, `unsafe trait`, `#[unsafe(no_mangle)]` | **Resolved** by design: `forbid` at each crate root does not depend on spelling or file names. I tested `unsafe extern` with a `safe fn`, and the compiler rejects it. I did not re-run the older forms. |
| F2: exception not confined to `hw` | **Resolved as a claim.** The text check is gone, and the whole crate is now the reviewed unit. A second `allow` inside `columnite-crc32c` would still pass; the ADR relies on review there. |
| F3: Miri samples missed tails | **Resolved.** The oracle test now covers all tails 0 to 7, each also after a full chunk (`crates/crc32c/src/lib.rs:441`). `edge_registers…` whole slices cover tails 0 to 4 (`:327`), and its split pieces add others. |
| F4: "dispatch" comment, proptest settings | **Resolved.** The special settings now apply under Miri only. |

## 3. Answers

References are to `crates/crc32c/src/lib.rs` unless noted.

- **Q1: yes** — Each call is directly inside its own check: `crc` (`:130`, callee `:146`) and `sse4.2` (`:136`, callee `:160`).
- **Q2: yes** — Call and callee share the same `cfg` (`:129/145`, `:135/159`); other targets and Miri fall through to `None` (`:141`). I built and ran macOS AArch64, Linux AArch64, Linux x86-64 and Miri on AArch64. `columnite-crc32c` has no 64-bit guard of its own; that stays in `columnite-base`.
- **Q3: yes** — All non-test code from `POLY` to the test module is **byte-identical** to af4ce0b, apart from one doc-example path (checksums match). Truncation (`:169`) and little-endian loads (`:151`, `:166`) are as reviewed before. The new linear-basis test checks `hw::update` alone for lengths 0 to 39.
- **Q4: yes** — Inversion happens once on each side (`:85`). RFC, append and streaming tests pass on the hardware path on both architectures and on the software path under Miri.
- **Q5: yes, it can fail; no, it does not silently pass on AArch64 or x86-64** — It fails at `:280` if the hardware path is not taken. It runs through the workspace test runs in the Linux x86-64, Linux AArch64 and macOS jobs. On any other architecture it returns early by design.
- **Q6: no (blocking)** — See F1 to F3. Reading: "every way" includes macros exported by a *local* crate, since the ADR excludes only external macros and doctests.
- **Q7: yes** — Detection runs once per call (`:130`, `:136`), and `TABLES` is immutable (`:33`). The move adds no new state. Not benchmarked.

## 4. Test evidence

**Unchanged code**

| Run | Result | Exit |
| --- | --- | --- |
| Linux x86-64 (Docker), nextest | 13 passed | 0 |
| Linux AArch64 (Docker), nextest | 13 passed | 0 |
| macOS AArch64, unit tests and doctests | 13 + 2 passed | not captured |
| macOS AArch64, unit tests with my test added | 14 passed | 0 |
| Miri, strict provenance | 10 passed, 1 ignored | 0 |
| `cargo xtask check-unsafe` | ok | 0 |

**Release build through the re-export.** I built a small example calling `columnite_base::crc32c::crc32c` with the release profile. The instructions are present on all three platforms:
- macOS AArch64: `crc32cx` and `crc32cb`, inlined.
- Linux AArch64: a call to `update_aarch64`, containing `crc32cx` and `crc32cb`.
- Linux x86-64: a call to `update_x86_64`, containing `crc32q`.

**Mutations.** My test, `review_b3_page_split_near_both_ends`, checks a 16 KiB page cut near both ends against the bit-at-a-time definition. Every run below exited 101.

| Mutation | Tests failed | My test fails |
| --- | --- | --- |
| AArch64: `from_be_bytes` | 9 of 14 | yes |
| AArch64: drop a tail byte | 12 of 14 | yes |
| AArch64: detection disabled | 3 of 14 | no (the software fallback is correct) |
| x86-64: `from_be_bytes` | 9 of 14 | yes |
| Miri: software path drops the last byte of 3-byte tails | 5 of 10 | not run under Miri |

In the Miri run, `hw_and_soft…` now fails; it passed under the same mutation last time. That confirms the sampling fix.

```diff
diff --git a/crates/crc32c/src/lib.rs b/crates/crc32c/src/lib.rs
index bd7f77b..affaa72 100644
--- a/crates/crc32c/src/lib.rs
+++ b/crates/crc32c/src/lib.rs
@@ -526,6 +526,23 @@ mod tests {
         assert_eq!(compared, 40 * 33 + 8 * (39 * 40 / 2));
     }
 
+    /// Review B3: a 16 KiB page, cut at every offset of its first and last 24
+    /// bytes, through the public API, against the bit-at-a-time definition.
+    #[test]
+    #[cfg(not(miri))]
+    fn review_b3_page_split_near_both_ends() {
+        let page: Vec<u8> = (0..16_384u32)
+            .map(|i| i.wrapping_mul(0x9E37_79B9).to_be_bytes()[0])
+            .collect();
+        let want = reference(&page);
+        assert_eq!(crc32c(&page), want);
+        for cut in (0..24).chain(16_384 - 24..=16_384) {
+            let (a, b) = page.split_at(cut);
+            assert_eq!(crc32c_append(reference(a), b), want, "cut {cut}");
+            assert_eq!(crc32c_append(crc32c(a), b), want, "cut {cut}");
+        }
+    }
+
     proptest! {
         // No failure file: under Miri, reading the working directory needs
         // isolation off. Fewer cases under Miri, which is slow.
```

## 5. Limits

- Only F1 was run through the complete `cargo xtask ci`, on macOS and so without the `uring` backend. F2 and F3 were run only through the steps listed.
- x86-64 ran in Docker emulation on an Apple CPU. No CPU without the instructions and no big-endian target was available.
- I did not test lifting the lint through compiler flags, such as `--cap-lints` in `.cargo/config.toml`.
- Miri ran on my installed nightly, not necessarily the one pinned in `nightly.yml`.
- I read no commit messages and no report contents. I listed the file names and line counts changed between ede23d9 and 16948e5, which showed that commit only touches `docs/review/reports/`.

Everything is reverted, the checkout is clean at 16948e5, nothing was committed, and the Docker volumes I created are removed.
