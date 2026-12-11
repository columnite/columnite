# ADR 0005: Runtime (K5)

- **Status:** Accepted (derived from the owner decisions)
- **Date:** 2026-12-11
- **Source:** decision K5 in [Architecture and rules](../design/02-architecture-and-rules.md)

## Context

Runtime is one of the ten decisions that shape the rest of the architecture of Columnite.

## Decision

Its own thin runtime: one worker per core and one io_uring ring per worker. There is no tokio in the core crates.

## Consequences

For deterministic simulation, the clock, disk, network and scheduling are fully under control.

Phase 0 starts with one ring on one thread (decision D6, amendment A2 in [04-phase-0-decisions.md](../design/04-phase-0-decisions.md)); one worker per core arrives with the Phase 1 runtime measurements.
