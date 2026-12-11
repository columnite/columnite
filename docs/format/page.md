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
checksum mismatch, an unknown format, a page size other than 16384, non-zero bytes 36..16384.
The file header's checksum is not seeded: it carries the cluster ID that seeds every other slot.
A never-written slot 0 means a new file only when no manifest exists; with a manifest it is
corruption, and the opener refuses rather than initialising the file.

## Page header (every other slot)

| Offset | Size | Field | Meaning |
| --- | --- | --- | --- |
| 0 | 4 | checksum | see [Checksum](#checksum) |
| 4 | 1 | type | see below |
| 5 | 1 | flags | type-specific |
| 6 | 2 | format | format version of this page type; 1 for every type in this version |
| 8 | 8 | `page_lsn` | **end** LSN of the last WAL record applied to the page |
| 16 | 8 | `page_id` | logical page ID |
| 24 | 4 | owner | 0: system; bit 31 clear: table ID; bit 31 set: index ID in bits 0..30 (index ID 0, the value `0x8000_0000`, is invalid) |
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

## Checksum

A page's checksum is the CRC32C of the concatenation of:

1. the 16-byte cluster ID (from the file header);
2. the slot number, 8 bytes, little-endian;
3. bytes 4..16384 of the page.

A page is therefore bound to its database and its slot:

- **Another database.** A correctly sealed page of another database fails the check. CRC32C is
  affine, so for two given cluster IDs the check fails for every page or for none; the
  probability that a pair of random IDs is such a pair is 2^-32.
- **Another slot.** A page written to the wrong slot of this file always fails: two slot numbers
  below 2^32 differ only in a burst of at most 32 bits, which CRC32C always detects. With
  copy-on-write branches (Phase 6) one logical page ID lives in several slots, so the `page_id`
  check alone could not catch this.
- **A page that moves** to another slot (relocation, copy-on-write) is sealed again. Every write
  seals the page anyway, because it changes `page_lsn`. Byte copies of the whole file (backups,
  physical replicas) keep their slots and their cluster ID: the cluster ID names a lineage, not
  a copy.
- **What no checksum catches:** a lost write leaves an older, correctly sealed version of the
  right page in the right slot. Only the expected `page_lsn` in the mapping can catch that
  (P1-A7).

Test vector: a page of zeros with type 4, format 1 and `page_id` 7 (bytes 4, 6..8 and 16..24
set), sealed for slot 3 with the cluster ID of 16 bytes `0x5A`, has checksum `0x2C4CB751`
(bytes `51 B7 4C 2C` at offset 0).

## Verification

A page read for logical page *p* is accepted only if, in this order:

1. its checksum matches for this database and the slot it was read from (an all-zero slot is
   reported as "never written"; a mismatch means damage, or a page of another database or
   another slot);
2. its type is one of 1, 3, 4, 5, 7;
3. its format is one this release reads (1);
4. its owner is not the invalid value `0x8000_0000`;
5. its `page_id` is *p* (a different ID means the mapping points at the wrong page).

Any failure is a corruption error, SQLSTATE `XX001`, naming the page and the check. During
recovery, pages that redo re-initialises or restores from a full image are not read first.

## LSN convention

An LSN is a byte position in the WAL; a record occupies [start, end). `page_lsn` is the end
of the last record applied, so a record applies to a page if `record.start >= page_lsn`, and
the page may be written to this file only when the WAL is durable up to `page_lsn`
(WAL-before-data).

## Inspecting a file

`columnitectl dump-page pages/main.db <slot> [--cluster-id HEX]` prints a slot's header fields
and verification status without modifying the file. It checks the checksum with the cluster ID
from the file's own header, or the one given; when slot 0 is unusable and none is given, it
prints the fields and reports the checksum as not checked.

## Changes

| Version | Change |
| --- | --- |
| 1 | Initial version (Phase 1). The checksum is seeded with the cluster ID and the slot (S4 review, EGM-reviewed); no data in the earlier unseeded form exists. |
