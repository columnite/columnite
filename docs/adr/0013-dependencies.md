# ADR 0013: Phase 0 dependencies

- **Status:** Accepted
- **Date:** 2026-12-11
- **Source:** decision D7 in [Phase 0 decisions](../design/04-phase-0-decisions.md)

## Context

Every dependency is code we ship, audit and keep compatible with the AGPL. The architecture
keeps external dependencies few, and M9 bans tokio, async-std and smol from the core.

## Decision

| Dependency | Where | Why |
| --- | --- | --- |
| `io-uring` | `columnite-sys`, Linux only | Kernel interface (K2, K5) |
| `libc` | `columnite-sys`, Linux only | System calls not covered by `std` |
| `serde_json` | `xtask` only | Reads `cargo metadata` |
| `proptest` | dev only | Property tests (T1) |
| `criterion` | dev only | Benchmarks (P1) |
| `loom` | dev only, `cfg(loom)` | Model checking of atomics (T3) |

Written in-house by decision: the PRNG (deterministic simulation needs a pinned,
versioned generator), the configuration parser (a small TOML subset), the hash function.

Deferred to their first users: `shuttle` (Phase 1 latches), a global allocator (Phase 1,
chosen by measurement), `libfuzzer-sys` (in the separate `testing/fuzz` workspace),
benchmark drivers.

## Consequences

A new dependency needs an ADR amendment; `cargo deny` checks licenses and bans.
