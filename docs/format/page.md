# Page file format, version 1

Status: implemented in `columnite_buffer::page`. Decided in
[Phase 1 decisions](../design/05-phase-1-decisions.md), P1-D1 and P1-D2. Every integer is
little-endian; checksums are CRC32C (Castagnoli, see the [README](README.md)).

## File

`pages/main.db` is an array of 16,384-byte slots. Slot *n* starts at byte *n* × 16384. The file
grows in 64 MiB steps; slots past the last written one read as zero.

```mermaid
flowchart LR
    S0["slot 0<br/>file header"] --> S1["slot 1<br/>page"] --> S2["slot 2<br/>page"] --> SN["…"]
```

Logical page IDs are mapped to slots by the mapping tree (P1-D3; its pages are pages of type 1
in this file). Nothing outside the mapping refers to slots.

## File header (slot 0)

| Offset | Size | Field | Value |
| --- | --- | --- | --- |
| 0 | 8 | magic | ASCII `CLMNPAGE` |
| 8 | 4 | format | 1 |
| 12 | 4 | page size | 16384 |
| 16 | 16 | cluster ID | random at creation; equal in the manifest and every WAL segment |
| 32 | 4 | checksum | CRC32C of bytes 0..32 |
| 36 | 16348 | — | zero |

A reader rejects, in this order: all-zero bytes 0..36 (never written), a wrong magic, a
checksum mismatch, an unknown format, a page size other than 16384.

## Page header (every other slot)

| Offset | Size | Field | Meaning |
| --- | --- | --- | --- |
| 0 | 4 | checksum | CRC32C of bytes 4..16384 |
| 4 | 1 | type | see below |
| 5 | 1 | flags | type-specific |
| 6 | 2 | format | format version of this page type; 1 for every type in this version |
| 8 | 8 | `page_lsn` | **end** LSN of the last WAL record applied to the page |
| 16 | 8 | `page_id` | logical page ID |
| 24 | 4 | owner | 0: system; bit 31 clear: table ID; bit 31 set: index ID in bits 0..31 |
| 28 | 2 | count | type-specific (keys, rows) |
| 30 | 2 | free | type-specific (start of free space) |

Bytes 32..16384 belong to the page type.

| Type | Page |
| --- | --- |
| 0 | invalid |
| 1 | mapping tree node |
| 2 | reserved (free space) |
| 3 | B+tree inner node |
| 4 | B+tree leaf |
| 5 | hot row page |
| 6 | reserved (overflow) |
| 7 | system root (logical page 1) |
| 8–255 | invalid |

The layouts of types 1, 3, 4, 5 and 7 are specified with the steps that implement them.

## Verification

A page read for logical page *p* is accepted only if, in this order:

1. its checksum matches (an all-zero slot is reported as "never written");
2. its type is one of 1, 3, 4, 5, 7;
3. its format is one this release reads (1);
4. its `page_id` is *p* (a different ID means the write for *p* went elsewhere or another page's
   write landed here).

Any failure is a corruption error, SQLSTATE `XX001`, naming the page and the check. During
recovery, pages that redo re-initialises or restores from a full image are not read first.

## LSN convention

An LSN is a byte position in the WAL; a record occupies [start, end). `page_lsn` is the end
of the last record applied, so a record applies to a page if `record.start >= page_lsn`, and
the page may be written to this file only when the WAL is durable up to `page_lsn`
(WAL-before-data).

## Inspecting a file

`columnitectl dump-page pages/main.db <slot>` prints a slot's header fields and verification
status without modifying the file.

## Changes

| Version | Change |
| --- | --- |
| 1 | Initial version (Phase 1). |
