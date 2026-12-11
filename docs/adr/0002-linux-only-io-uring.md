# ADR 0002: Platform (K2)

- **Status:** Accepted (project owner)
- **Date:** 2026-12-11
- **Source:** decision K2 in [Architecture and rules](../design/02-architecture-and-rules.md)

## Context

Platform is one of the ten decisions that shape the rest of the architecture of Columnite.

## Decision

Linux only (x86-64 and aarch64), kernel 6.1 and above

## Consequences

Single I/O backend: io_uring and O_DIRECT. No portability layer is written.

Phase 0 implements this as two backends behind one `Env` trait: `uring` (production) and `sim` (deterministic simulation). The development platform that follows from it is in [ADR 0011](0011-development-platform.md).
