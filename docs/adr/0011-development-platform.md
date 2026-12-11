# ADR 0011: Development platform: simulation everywhere, io_uring on Linux

- **Status:** Accepted (project owner, Dec 11, 2026)
- **Date:** 2026-12-11
- **Source:** Phase 0 planning; K2 ([ADR 0002](0002-linux-only-io-uring.md))

## Context

The product runs on Linux only (K2), but development happens on macOS arm64. A portability
layer for production use is explicitly not wanted.

## Decision

- The engine talks to the operating system only through the `Env` trait of `columnite-sys`.
- Two backends: `sim` (deterministic simulation, every platform) and `uring` (production,
  compiled only with `cfg(target_os = "linux")`). There is no third, "portable" backend.
- On macOS, everything except `uring` is developed and tested through `sim`.
- `uring` is tested in Docker (`cargo xtask docker-test`, aarch64 locally) and on native
  x86-64 and aarch64 CI runners. The same `Env` contract tests (`crates/sys/src/contract.rs`)
  run on both backends.
- Docker uses `docker/seccomp-columnite.json` (Docker's default profile plus `io_uring_setup`,
  `io_uring_enter`, `io_uring_register`), never `seccomp=unconfined`, and keeps the target
  directory and test files on a named volume, because macOS bind mounts do not support
  `O_DIRECT`.

## Consequences

- K2 is unchanged: no portability layer ships.
- Coverage is measured on both platforms; the macOS figure excludes `uring`, the Linux figure
  includes it. Both must stay at or above 95%.
- `uring` cannot be iterated on natively on macOS; `cargo check --target
  aarch64-unknown-linux-gnu` gives fast type and lint feedback before a Docker run.
