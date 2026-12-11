# ADR 0001: Compatibility (K1)

- **Status:** Accepted (project owner)
- **Date:** 2026-12-11
- **Source:** decision K1 in [Architecture and rules](../design/02-architecture-and-rules.md)

## Context

Compatibility is one of the ten decisions that shape the rest of the architecture of Columnite.

## Decision

Postgres wire protocol v3 and an SQL dialect that is close to Postgres but independent. Exact Postgres compatibility is not a goal.

## Consequences

Postgres drivers connect. There is no full `pg_catalog`, no PL/pgSQL and no Postgres extensions.

The model is Spanner's PostgreSQL interface: drivers work, applications are not guaranteed to port unchanged. Differences are listed in [docs/sql/postgres-differences.md](../sql/postgres-differences.md).
