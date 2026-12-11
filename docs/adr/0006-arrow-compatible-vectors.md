# ADR 0006: Vector format (K6)

- **Status:** Accepted (derived from the owner decisions)
- **Date:** 2026-12-11
- **Source:** decision K6 in [Architecture and rules](../design/02-architecture-and-rules.md)

## Context

Vector format is one of the ten decisions that shape the rest of the architecture of Columnite.

## Decision

Its own `Vector` types internally, layout-compatible with Arrow. At the boundaries (gems, Parquet, export) the Arrow C Data Interface.

## Consequences

Gems and external tools see a standard format; the core does not depend on the Arrow library.
