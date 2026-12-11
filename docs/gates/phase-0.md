# Phase 0 gate report

- **Status:** open. Five of the six gate items are met, on the development machines and in
  GitHub CI on x86-64 and aarch64; the baseline item is deferred (amendment A1). The first
  `nightly` run is still to come.
- **Date:** 2026-12-11
- **Scope and decisions:** [Phase 0 decisions](../design/04-phase-0-decisions.md) (D1–D8,
  amendments A1–A8), [ADR 0014](../adr/0014-ci-and-rule-scope.md) (CI)

Evidence comes from two environments, with the same commit and toolchain (Rust 1.98.1):

- **macOS arm64** (the development machine), with the `sim` backend.
- **Linux arm64 in Docker** (`sh docker/test.sh`; kernel 7.0, ext4 named volume, Columnite seccomp
  profile), with both backends.

- **GitHub Actions** (`columnite/columnite`, `pr` workflow): Linux x86-64 and aarch64 with
  both backends, and macOS arm64. Runs cited below are on `main` and in the merge queue.

## Exit gate

| # | Gate item | Status | Evidence |
| --- | --- | --- | --- |
| 1 | Same seed, byte-identical event trace in two separate runs; in CI | **Met** | `determinism --seeds 1000000 --cross-process 1000`: 0 failures (5.5 s). The 10k-seed run with 100 cross-process seeds is part of `cargo xtask ci`. A pinned digest over seeds 0..1000 matches on macOS arm64 and Linux arm64 (`golden_digest_of_a_thousand_seeds`). |
| 2 | "Write, fsync, crash, read" with the expected semantics across one million seeds | **Met** | `crash-durability --seeds 1000000`: 0 failures (4.5 s on 10 cores). A deliberately broken model (`Bug::SkipFsync`) is caught by the checker. Nightly CI repeats the run on both architectures. |
| 3 | `uring` passes file round trip and TCP echo on both architectures | **Met** | 47 `uring` tests, including the shared contract suite: file round trip, errors and namespace, TCP echo, timers and stream rules. They pass in Docker (Linux arm64) and in CI on x86-64 and aarch64 (run 48780648978 at `df9d87e`, 180 tests each). |
| 4 | PostgreSQL 19 and ClickHouse baselines on both machines, published | **Deferred** | Amendment A1: needs the two fixed measurement machines. |
| 5 | Layer check and forbidden-API lints mandatory in CI | **Met** | `check-layers` and clippy `-D warnings` with the `clippy.toml` bans run in `cargo xtask ci`, which the `required` check runs. The `main` ruleset makes `required` mandatory, with no bypass (ADR 0016). |
| 6 | License files, gem exception and CLA in the repository; SPDX and CLA checks in CI | **Met** | `LICENSE`, `LICENSE-APACHE`, `GEM-EXCEPTION.md` and `CLA.md` are present. `check-spdx` runs in `xtask ci`. The `cla` check is required by the `main` ruleset and passed on pull requests #1 and #2 (ADR 0017). |

## Test and coverage figures

| Run | Tests | Line coverage |
| --- | --- | --- |
| macOS, `cargo xtask ci` | 133 passed | 98.58% |
| Linux arm64, `sh docker/test.sh`, all code | 180 passed | 98.04% |
| Linux arm64, portable code (without `uring`) | (same run) | 98.58% |
| CI Linux x86-64 and aarch64, all code (run 48780648978) | 180 passed each | 98.04% |
| CI Linux x86-64 and aarch64, portable code | (same run) | 98.58% |
| CI macOS arm64 | 133 passed | (not measured) |

The local rows were measured at `4755c60`, the CI rows at `df9d87e`; the code under test is the
same, apart from the rename. `uring` is not compiled on macOS, so the macOS figure covers the same
portable code as the third row.

Other evidence:

- **Miri:** `buf` and `task` clean with `-Zmiri-strict-provenance`; the `uring` test
  `kernel_pointers_survive_moves_into_the_slab` (no system calls) clean under Stacked and Tree
  Borrows. With the former `Box` storage that test reports undefined behaviour.
- **Loom:** the budget rollback model passes.
- **Fuzzing:** the config parser target ran 18.4 million executions in 60 s with no failure.
- **cargo-deny:** bans, licenses, sources and advisories pass for both lockfiles.

## Micro-benchmarks

`cargo bench -p columnite-base` on macOS arm64. Shared or desktop machines give a trend, not a gate
(ADR 0014).

| Benchmark | Result |
| --- | --- |
| CRC32C, 64 B | 12.1 ns (4.9 GiB/s) |
| CRC32C, 4 KiB | 1.63 µs (2.33 GiB/s) |
| CRC32C, 1 MiB | 425 µs (2.30 GiB/s) |
| Memory budget reserve + release, depth 3 | 11.7 ns |
| Memory budget grow + shrink, depth 3 | 7.0 ns |
| Histogram record | 4.5 ns |

The CRC32C numbers are for the safe software implementation (D1). The hardware path is a
Phase 1 item (amendment A6).

## Phase 0 work items

| Item | Status |
| --- | --- |
| 1 Repository skeleton | Done |
| 2 First ADRs, licenses, gem exception, CLA | Done (ADRs 0001–0014) |
| 3 CI | Done: `pr` green on x86-64, aarch64 and macOS, on `main` and in the merge queue; first `nightly` run pending |
| 4 `columnite-base` | Done |
| 5 `columnite-sys` interfaces | Done; object storage deferred to Phase 5 (A3) |
| 6 `sim` backend | Done; Phase 0 faults as in D5 (A5) |
| 7 `uring` backend | One ring, one thread (A2) |
| 8 Simulation runner | Done; shrinking deferred (A4) |
| 9 Measurement harness and baselines | Deferred (A1) |
| 10 Name reservation | Done: GitHub organization `columnite`, domain `columnite.com`, crates.io `columnite` (placeholder 0.0.0 linking to the repository). The project was renamed from Kars first (ADR 0016) |

## Before the gate can close

1. **Repository setup: done** (ADR 0016): `columnite/columnite` is public, `cla-signatures`
   exists with the empty signature record, and the `main`, `cla-signatures` and tag rulesets
   are active. The aarch64 runners are available.
2. **First CI evidence:** the `pr` run is green on both architectures (items 3, 5 and 6 met).
   Still to come: a green `nightly` run.
3. **S4 review: done.** Two independent reviews of the agent-written `unsafe` code in
   `columnite-sys`, as rule S4 requires (ADR 0015: human or AI, with different lenses), plus a
   review from another model family (Gemini). The maintainer signed off on 2026-12-11 at
   `4755c60`; the reports and the sign-off are in `docs/review/reports/`.
4. **Baselines:** item 9, or an explicit decision to close Phase 0 with it carried into
   Phase 1. Names (item 10) are done.
