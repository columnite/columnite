# ADR 0010: Object storage (K10)

- **Status:** Accepted (project owner)
- **Date:** 2026-12-11
- **Source:** decision K10 in [Architecture and rules](../design/02-architecture-and-rules.md)

## Context

Object storage is one of the ten decisions that shape the rest of the architecture of Columnite.

## Decision

AWS S3, Cloudflare R2 and Google Cloud Storage are supported through the S3-compatible API. Three uses: external files, backup and WAL archive, cold tier. Azure Blob Storage after 1.0.

## Consequences

Hot data and the WAL stay local. The S3 client is written by hand, because the off-the-shelf libraries depend on tokio.

The S3 client is written by hand because the available libraries depend on tokio (K5). The `ObjectStore` interface itself arrives in Phase 5 (amendment A3).
