# ADR 0008: GUI and pay-as-you-go service (K8)

- **Status:** Accepted (derived from the owner decisions)
- **Date:** 2026-12-11
- **Source:** decision K8 in [Architecture and rules](../design/02-architecture-and-rules.md)

## Context

GUI and pay-as-you-go service is one of the ten decisions that shape the rest of the architecture of Columnite.

## Decision

Both after 1.0. Already in the core: per-query resource metering, the `sys` schema, the management HTTP API, per-database quotas.

## Consequences

The service and the GUI do not require patching the core later.
