# ADR 0009: License (K9)

- **Status:** Accepted (project owner)
- **Date:** 2026-12-11
- **Source:** decision K9 in [Architecture and rules](../design/02-architecture-and-rules.md)

## Context

License is one of the ten decisions that shape the rest of the architecture of Columnite.

## Decision

Server core and official gems AGPL-3.0. Drivers, client SDKs, the gem interface and the gem SDK Apache-2.0. Control plane closed source.

## Consequences

A user who installs it on their own server is not affected. Anyone who modifies Columnite and offers it as a service publishes their changes. Embedding it in a closed-source application requires a commercial license.

Files carry SPDX headers, checked by `cargo xtask check-spdx`: `AGPL-3.0-only` everywhere except `columnite-gem-api` (`Apache-2.0`). See also [GEM-EXCEPTION.md](../../GEM-EXCEPTION.md).
