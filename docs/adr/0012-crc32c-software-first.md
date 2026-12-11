# ADR 0012: CRC32C in software first, hardware path in Phase 1

- **Status:** Accepted; the Phase 1 step is taken by [ADR 0019](0019-hardware-crc32c.md), which
  puts CRC32C in a crate of its own, `columnite-crc32c`; `columnite-base` keeps
  `forbid(unsafe_code)`
- **Date:** 2026-12-11
- **Source:** decision D1 in [Phase 0 decisions](../design/04-phase-0-decisions.md)

## Context

Rule C1 keeps `unsafe` out of every crate except a short list. A hardware CRC32C (SSE4.2,
ARMv8 CRC) needs `unsafe` on Rust 1.98.1, even with the target feature enabled for the whole
build (verified). Nothing behind the Phase 0 gate needs fast CRC; its first users are the WAL
and the buffer pool in Phase 1.

## Decision

- Phase 0: a safe slicing-by-8 CRC32C in `columnite-base` (tables built by `const fn`), tested
  against the RFC 3720 vectors, a bit-at-a-time oracle and proptest. `columnite-base` keeps
  `#![forbid(unsafe_code)]`.
- Phase 1: the hardware path, chosen by benchmark, in one module of `columnite-base` with an ADR
  amending C1. Miri cannot run the intrinsics, so the C2 substitute is a differential test
  against the software version over every length up to 3×4096+64 and every start alignment.

## Consequences

The checksum function is stable from Phase 0 (persistent formats depend on it); only its
speed changes in Phase 1.

## EGM review

`egm-design`, `egm-inventive-catalyst`, `egm-zoom-out` (Phase 0 decision review). The
inventive reviewer's claim that the intrinsics are callable without `unsafe` was tested and
rejected; the zoom-out recommendation to defer the hardware path was adopted.
