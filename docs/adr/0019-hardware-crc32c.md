# ADR 0019: Hardware CRC32C in its own crate (amends rule C1)

- **Status:** Accepted
- **Date:** 2026-12-11; decision 3 revised 2026-12-12 after the S4 reviews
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

1. The crate `columnite-crc32c` uses the CPU instructions when the CPU reports them at run
   time (`is_x86_feature_detected!("sse4.2")`, `is_aarch64_feature_detected!("crc")`), and the
   software path otherwise and under Miri.
2. The instructions run inside `#[target_feature]` functions, where Rust 1.98 makes them safe
   to call. The only `unsafe` is entering those functions: one call per architecture, directly
   after the feature check, each with a `// SAFETY:` comment.
3. **Rule C1 is amended: CRC32C is a crate of its own**, `columnite-crc32c` (L0, no
   dependencies), which `columnite-base` re-exports as `columnite_base::crc32c`. The new crate
   is the only addition to the crates that may contain `unsafe`; inside it, `deny(unsafe_code)`
   is lifted for the private module `hw` only. `columnite-base` keeps
   `#![forbid(unsafe_code)]`, which no `allow` further in can lift.
   - `cargo xtask check-unsafe` (part of `ci`) requires `#![forbid(unsafe_code)]` as the first
     line after the comments in the root file of every target (library, binary, test,
     benchmark, build script) of every Cargo package in the repository, with a workspace of its
     own or not, and of path dependencies, except the packages in `crates/sys` and `crates/crc32c`. The compiler does the
     rest. As a test that nothing has switched the lint off, the check compiles a function with
     `unsafe` in `xtask`, for the host only, and requires that to fail.
   - Neither the crate that defines a macro nor the one that expands it reports `unsafe` in the
     macro's body, even if both forbid it (verified on 1.98.1). The check therefore refuses
     exported macros in every file of the repository, and procedural macro crates. A crate that
     needs one changes this rule by an ADR.
   - **What the check is for:** `unsafe` code that is added by mistake or without being
     declared. Deliberate concealment, and any change to the gates themselves (`xtask`, the
     Cargo manifests, `.cargo`, `.github`, `clippy.toml`, `deny.toml`,
     `rust-toolchain.toml`), are left to the maintainer's review before a pull request is
     queued; nothing enforces that automatically. This is an accepted risk: a check cannot
     defend against edits to itself.
   - Code behind a `cfg` that CI does not build (another operating system, for example) is not
     seen until it is built; the compiler then refuses it.
   - Also not covered: macros of external dependencies, which rule C7 keeps few and reviewed,
     and doctests, which are not product code.
4. **C2 substitute**, as ADR 0012 prescribed. The hardware path is compiled out under Miri, so
   Miri (nightly) checks the software path only. A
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

- **The module inside `columnite-base`**, with `deny(unsafe_code)`, one `allow`, and a scan of
  the sources for other uses. This was the first version. Each S4 review found ways past the
  scan with a green CI: a second `allow`, then a comment inside `unsafe /* */ {`, an attribute
  over several lines, a directory named `target`. A text scan has to know every spelling;
  `forbid` does not.
- **The function in `columnite-sys`**, which already contains `unsafe`. Rejected: `sys` holds
  dozens of system-call sites, and a pure function there would lose its small unit of review.
- **`unsafe_code = "forbid"` in the workspace lints.** It reaches every target, but a crate
  cannot override one inherited lint, so each crate with `unsafe` would copy the whole table.

## Consequences

Page and WAL checksums cost about 1.4 µs per 16 KiB page. The server has 26 crates. The S4
reviews (ADR 0015) cover the two `unsafe` calls and the check; a new `unsafe` call in
`columnite-crc32c` is a change to reviewed code and needs a new review.

## EGM review

The design was reviewed with ADR 0012 (`egm-design`, `egm-inventive-catalyst`,
`egm-zoom-out`), which fixed the shape implemented here, including the differential test as
the C2 substitute. The implementation is reviewed with the Phase 1 decisions (P1-D1).

Decision 3 was revised after EGM review (`egm-design`, `egm-zoom-out`,
`egm-codebase-details`). They asked for the macro gap to be closed, for path dependencies
outside the workspace and the fuzz package to be checked, and for a check that needs no parser. A second
round (`egm-design`, `egm-zoom-out`) judged what the check is for, after the S4 reviewers had
passed it with an exported macro, hidden path dependencies, a reused package name and
`--cap-lints` in the Cargo configuration. All of these are closed. It asked that the limit be
recorded as an accepted risk and not be presented as enforced.
