# Differences from PostgreSQL

Columnite speaks the PostgreSQL wire protocol (v3) and an SQL dialect close to PostgreSQL, but
exact compatibility is not a goal (K1, [ADR 0001](../adr/0001-postgres-wire-compatibility.md)):
PostgreSQL drivers connect; applications may need changes.

This page lists every known difference. It is filled in as the SQL surface is built
(Phases 2–3); each entry names the PostgreSQL behaviour, the Columnite behaviour and the reason.

## Not supported, by design

- The full `pg_catalog`; Columnite exposes the subset drivers need, plus its own `sys` schema.
- PL/pgSQL and other procedural languages; extensions are gems instead.
- PostgreSQL extensions (`CREATE EXTENSION`).

## Behavioural differences

None recorded yet.
