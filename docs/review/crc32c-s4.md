# Review brief: the CRC32C instructions (`columnite-crc32c`)

The brief for the S4 reviews of the only `unsafe` code outside `columnite-sys` and
`columnite-buffer` ([ADR 0019](../adr/0019-hardware-crc32c.md)). Reviewers get the
[prompt](s4-review-prompt.md) with this brief and one lens below.

## Scope

- `crates/crc32c/src/lib.rs`: the `hw` module (two `unsafe` calls, one per architecture, into
  `#[target_feature]` functions), `update`, `update_soft`, and the tests.
- `xtask/src/lib.rs`: `check_unsafe`, `check_no_exported_macro`,
  `targets_from_metadata` and `files`; `xtask/src/main.rs`: `unsafe_violations` and
  `lint_is_enforced`. They keep `unsafe` out of every other
  crate (ADR 0019, decision 3).
- Documents you may read: ADR 0019 and ADR 0012 (the author's claims).

Every CRC32C in Columnite's persistent formats goes through this code; a wrong value is
silent data loss (a valid page rejected) or a missed corruption.

## Questions

1. Is each `unsafe` call reached only when the CPU supports every feature its callee is
   compiled with (`crc` on AArch64, `sse4.2` on x86-64)?
2. Does every build that compiles the hardware path keep the run-time check, and does every
   supported target (decision K2; also macOS, and any target under `miri`) compile?
3. Does the hardware path compute exactly the reflected Castagnoli register update of
   `update_soft` for every length, alignment and starting value, including the x86-64 truncation
   from the 64-bit instruction result?
4. Do `crc32c`, `crc32c_append` and `Crc32c` keep their documented results (RFC 3720 vectors,
   `append(crc(a), b) == crc(a ++ b)`) on both paths?
5. Is the differential test able to fail? On which runners does it run, and would it silently
   pass on a CPU without the instructions?
6. Does `cargo xtask ci` fail when `unsafe` code is added, by mistake or without being declared,
   to a local package other than `columnite-sys` and `columnite-crc32c`? Judge it against what
   ADR 0019 (decision 3) says the check is for and the gaps it names; say if that statement is
   not honest or leaves out a gap. Attack the check as it is in this change; a later edit to the
   gates themselves is the accepted risk named there.
7. Is the run-time detection cheap enough for the hot path, and free of global mutable state of
   Columnite's own (rule M7)?

**Blocking:** a "no" to 1, 2, 3, 4 or 6.

## How to try to break it

- Tests go in the `tests` module of `crates/crc32c/src/lib.rs` and of `xtask/src/lib.rs`.
- Commands: `cargo test -p columnite-crc32c` (the development machine is AArch64);
  x86-64 and AArch64 Linux: `sh docker/test.sh cargo nextest run -p columnite-crc32c`;
  Miri: `cargo +nightly miri test -p columnite-crc32c --lib`; the unsafe check:
  `cargo xtask check-unsafe`.
- Ideas: lengths around multiples of 8, unaligned starts, a non-zero starting register across
  many `append` splits, `u32::MAX` registers, comparing against the bit-at-a-time `reference`.

## Lenses

**Lens A, Rust soundness.** `#[target_feature]` rules in Rust 1.98 (which calls are safe where),
what the feature detection macros guarantee, `cfg` combinations, inlining of target-feature
functions into callers without the feature, and the lint scoping.

**Lens B, arithmetic and hardware.** What `__crc32cd`/`__crc32cb` and `_mm_crc32_u64`/
`_mm_crc32_u8` compute (bit order, register inversion, operand widths), byte order of the
8-byte loads, and whether the tests would catch a wrong instruction, a wrong load order or a
dropped tail byte.
