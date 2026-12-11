# ADR 0004: Execution engine (K4)

- **Status:** Accepted (derived from the owner decisions)
- **Date:** 2026-12-11
- **Source:** decision K4 in [Architecture and rules](../design/02-architecture-and-rules.md)

## Context

Execution engine is one of the ten decisions that shape the rest of the architecture of Columnite.

## Decision

Its own vectorized engine. DataFusion does not go into the product; DuckDB and PostgreSQL are used only as test comparison oracles.

## Consequences

A single type system and a single expression evaluator; the OLTP and analytical paths give the same result; the binary stays small.

This replaces the "DataFusion in the prototype" recommendation of the research document: once exact compatibility was dropped, the SQL surface narrowed, and two executors giving different results for one query is the most expensive class of bug to remove.
