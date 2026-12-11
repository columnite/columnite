# ADR 0019: Hardware CRC32C in `columnite-base` (amends rule C1)

- **Status:** Accepted
- **Date:** 2026-12-11
- **Source:** [ADR 0012](0012-crc32c-software-first.md), which planned this step for Phase 1;
  Phase 1 decision P1-D1 in [Phase 1 decisions](../design/05-phase-1-decisions.md)

## Context

ADR 0012 shipped a safe slicing-by-8 CRC32C and deferred the CPU instructions (SSE4.2 on
x86-64, the CRC extension on AArch64) to Phase 1, to be adopted by measurement. Phase 1 puts a
CRC on every page read and write and every WAL record, so the checksum is on the hot path.

Measured on the development machine (Apple M-series, `cargo bench -p columnite-base --bench
base -- crc32c`, criterion, release profile):

| Input | Software | Hardware | Speed-up |
| --- | --- | --- | --- |
| 64 B | 11.9 ns | 2.1 ns | 5.6× |
| 4 KiB | 1.54 µs | 0.34 µs | 4.5× |
| 16 KiB (a page) | 6.21 µs | 1.39 µs | 4.5× |
| 1 MiB | 400 µs | 89 µs | 4.5× |

## Decision

1. `columnite-base/src/crc32c.rs` uses the CPU instructions when the CPU reports them at run
   time (`is_x86_feature_detected!("sse4.2")`, `is_aarch64_feature_detected!("crc")`), and the
   software path otherwise and under Miri.
2. The instructions run inside `#[target_feature]` functions, where Rust 1.98 makes them safe
   to call. The only `unsafe` is entering those functions: one call per architecture, directly
   after the feature check, each with a `// SAFETY:` comment.
3. **Rule C1 is amended:** `columnite-base` may contain `unsafe` in the private `crc32c::hw`
   module only. The crate changes from `#![forbid(unsafe_code)]` to `#![deny(unsafe_code)]`
   with `#[allow(unsafe_code)]` on that module. Because `deny` (unlike `forbid`) can be lifted
   again by any `allow`, `cargo xtask check-unsafe` (part of `ci`) enforces the boundary: only
   `crc32c.rs` may lift the lint, exactly once, with at most two `unsafe` blocks. (Found by
   the S4 review: the attribute alone did not make `unsafe` elsewhere a compile error.)
4. **C2 substitute**, as ADR 0012 prescribed. The hardware path is compiled out under Miri, so
   Miri (nightly, `-Zmiri-disable-isolation` for proptest) checks the software path only. A
   test compares the hardware and software paths for every length from 0 to 3×4096+64 at every
   start offset from 0 to 63, with a non-zero starting register. It runs on the x86-64 and
   AArch64 CI runners and on the development machine, and fails there if the hardware path is
   not taken, so a broken feature check cannot make it pass vacuously.
5. The function's value never changes; only its speed. No persistent format is affected.

## Options considered

- **Keep software only.** Rejected: 6.2 µs per page checksum is about the cost of an SSD page
  read's CPU side, paid on every read and write.
- **Three-way interleaved hardware loop** (three independent CRC streams combined at the end):
  about 2–3× more throughput on long inputs, but needs a combination step (carry-less
  multiplication or tables) and more `unsafe`-adjacent code. Deferred until a profile shows
  the checksum above a few percent of page I/O cost.
- **Compile-time feature only** (`-C target-feature`): safe with no `unsafe`, but would drop
  CPUs without SSE4.2 or require separate builds. Rejected; detection is a cached atomic load.

## Consequences

Page and WAL checksums cost about 1.4 µs per 16 KiB page. `columnite-base` is no longer
`forbid(unsafe_code)`; the amendment is confined to one private module, and its S4 reviews
(ADR 0015) cover the two `unsafe` calls.

## EGM review

The design was reviewed with ADR 0012 (`egm-design`, `egm-inventive-catalyst`,
`egm-zoom-out`), which fixed the shape implemented here, including the differential test as
the C2 substitute. The implementation is reviewed with the Phase 1 decisions (P1-D1).
