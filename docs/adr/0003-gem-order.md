# ADR 0003: Gem order (K3)

- **Status:** Accepted (project owner)
- **Date:** 2026-12-11
- **Source:** decision K3 in [Architecture and rules](../design/02-architecture-and-rules.md)

## Context

Gem order is one of the ten decisions that shape the rest of the architecture of Columnite.

## Decision

analytics, then agent (together with vector), then realtime, then search

## Consequences

The core is designed for analytics from day one; the page indirection needed for branches is built in Phase 1.
