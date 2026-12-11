# ADR 0007: Distribution (K7)

- **Status:** Accepted (derived from the owner decisions)
- **Date:** 2026-12-11
- **Source:** decision K7 in [Architecture and rules](../design/02-architecture-and-rules.md)

## Context

Distribution is one of the ten decisions that shape the rest of the architecture of Columnite.

## Decision

Single node. Replicas via WAL streaming in Phase 7. Sharding is out of scope.

## Consequences

No distributed transaction complexity.
