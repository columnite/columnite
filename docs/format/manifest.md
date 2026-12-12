# Manifest format, version 1

Status: the format is implemented in `columnite_storage::manifest`; reading and updating the two
files follow with the next pull request of step 4. Decided in
[Phase 1 decisions](../design/05-phase-1-decisions.md), P1-A18. Every integer is little-endian;
checksums are CRC32C (see the [README](README.md)).

The manifest says which database a data directory holds and where its log has to be read from. The
symbols are those of [`wal.md`](wal.md): *R* is the redo LSN, *M* the end of the checkpoint record
and *C* its checksum. The three together are an *anchor*.

## Files

`MANIFEST.a` and `MANIFEST.b` in the data directory, each exactly 4096 bytes, each a whole copy.
Every update has the next sequence number and goes to the file that the last one did not go to, so
**the parity of the sequence number names the file**: odd in `.a`, even in `.b`.

`MANIFEST.new` is the mark of a creation that has not finished. It is not a copy, whatever it
contains: the creation ends by renaming it to `MANIFEST.a`.

## Copy

| Offset | Size | Field | Value |
| --- | --- | --- | --- |
| 0 | 8 | magic | ASCII `CLMNMNFT` |
| 8 | 4 | format | 1 |
| 12 | 4 | page size | 16384 |
| 16 | 16 | cluster ID | random at creation; equal in the page file and every WAL segment |
| 32 | 4 | header checksum | CRC32C of bytes 0..32 |
| 36 | 4 | checkpoint checksum | *C*; 0 in a new database |
| 40 | 8 | sequence | 1 at creation, one more with every update; never 0 |
| 48 | 8 | segment size | *S*: a multiple of 4 KiB, 128 KiB to 1 GiB; 64 MiB in every real database |
| 56 | 8 | timeline | 1 until Phase 7 defines promotion |
| 64 | 8 | redo LSN | *R* |
| 72 | 8 | checkpoint end | *M* |
| 80 | 4012 | — | zero |
| 4092 | 4 | checksum | CRC32C of bytes 0..4092 |

*R* and *M* are normal positions (see `wal.md`), multiples of 8, and lie in segments that can exist:
from segment 1 up to the last one that ends at or below the largest LSN. Either *R* < *M*, or the
database is new and has no checkpoint: *R* = *M* = the start of segment 1 and *C* = 0.

Mapping root, next page ID and high-water mark are not here. The checkpoint record that ends at *M*
holds them, and recovery always reads it.

**Frozen across formats:** bytes 0..12, and at 32..36 the CRC32C of bytes 0..32. So every release can
tell a newer manifest from a damaged one. Everything else may change with the format, also the
length of the file and the meaning of bytes 12..32.

**When the format number is raised.** A release that begins to write anything an older one could
misread raises it: another timeline, for example, or a field in the zero bytes.

## Reading a copy

In this order:

1. the file holds at least 36 bytes;
2. the magic;
3. the header checksum;
4. the format;
5. the length of the file;
6. the checksum;
7. the page size, the segment size, the timeline, the sequence, the zero bytes, the anchor;
8. the parity of the sequence against the name of the file.

The result is one of three:

| Result | Failed check | Meaning |
| --- | --- | --- |
| valid | none | |
| unusable | 1, 2, 3, 5 or 6 | What a torn, lost or interrupted update leaves, or damage. The other copy decides |
| refused | 4, 7 or 8 | No crash leaves this. The database is not opened, whatever the other copy says |

A refused copy must not be passed over, because the next update would overwrite it: an older release
would destroy a newer one's manifest.

A format above 1 and another page or segment size are reported as not supported, SQLSTATE `0A000`.
Every other failure is corruption, `XX001`, also format 0, which no version writes.

How the two copies are compared, when each may be overwritten and how a database is created is
described in P1-A18 and will move here with its implementation.

## Test vector

Cluster ID 16 bytes `0x5A`, sequence 2, *S* = 131072, timeline 1, *R* = 126984, *M* = 127776,
*C* = `0x12345678`: header checksum `0x8B7BF95C` (bytes `5C F9 7B 8B` at offset 32), checksum
`0xCFAFD239` (bytes `39 D2 AF CF` at offset 4092). The copy belongs in `MANIFEST.b`.

## Inspecting a file

`columnitectl dump-manifest <file>` prints the fields of a valid copy and compares the name of the
file with the one that the sequence asks for. Of any other copy it prints the first check that
failed and whether it is unusable or refused. It looks at one copy only, so it does not say which of
the two an opening would use. It never modifies the file.

## Changes

| Version | Change |
| --- | --- |
| 1 | Initial version (Phase 1), EGM-reviewed. No data in an earlier form exists |
