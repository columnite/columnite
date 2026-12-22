# Manifest format, version 2

Status: the format is implemented in `columnite_storage::manifest`, reading, repairing and updating
the two files in `columnite_storage::manifests`, creation in `columnite_storage::create`. Decided in
[Phase 1 decisions](../design/05-phase-1-decisions.md), P1-A18, and in
[Phase 2 decisions](../design/06-phase-2-decisions.md), P2-A1. Every integer is unsigned and
little-endian; checksums are CRC32C (see the [README](README.md)).

The manifest says which database a data directory holds and where its log has to be read from. The
symbols are those of [`wal.md`](wal.md): *U* is the position from which the log is read, *R* the redo LSN, *M* the end of the checkpoint record
and *C* its checksum. The four together are an *anchor*.

## Files

`MANIFEST.a` and `MANIFEST.b` in the data directory, each exactly 4096 bytes, each a whole copy.
Every update has the next sequence number and goes to the file that does not hold the copy in use, so
the two take turns. A repair repeats the copy in use byte for byte in the other file. **A reader must
not conclude anything from the name:** a copy that is found in the other file, because the device
misdirected a write or somebody copied a file, is as good as any.

`MANIFEST.new` is the mark of a creation that has not finished. It is not a copy, whatever it
contains: the creation ends by renaming it to `MANIFEST.a`.

## Copy

| Offset | Size | Field | Value |
| --- | --- | --- | --- |
| 0 | 8 | magic | ASCII `CLMNMNFT` |
| 8 | 4 | format | 2 |
| 12 | 4 | page size | 16384 |
| 16 | 16 | cluster ID | 16 bytes, no integer: random at creation; equal in the page file and every WAL segment |
| 32 | 4 | header checksum | CRC32C of bytes 0..32 |
| 36 | 4 | checkpoint checksum | *C*; 0 in a new database |
| 40 | 8 | sequence | 1 at creation, one more with every update; never 0 |
| 48 | 8 | segment size | *S*: a multiple of 4 KiB, 128 KiB to 1 GiB; 64 MiB in every real database |
| 56 | 8 | timeline | 1 until Phase 7 defines promotion |
| 64 | 8 | redo LSN | *R* |
| 72 | 8 | checkpoint end | *M* |
| 80 | 8 | undo from | *U* |
| 88 | 4004 | — | zero |
| 4092 | 4 | checksum | CRC32C of bytes 0..4092 |

*U*, *R* and *M* are normal positions (see `wal.md`), multiples of 8, and lie in segments that can exist:
from segment 1 up to the last one that ends at or below the largest LSN, 2^64 − 1. Either *U* ≤ *R* < *M*,
or the database is new and has no checkpoint: *U* = *R* = *M* = the start of segment 1 and *C* = 0.

**The two checksums divide the copy between them.** The CRC of any bytes followed by their own CRC is
a constant, so the checksum at 4092 is the same whatever bytes 0..32 hold: damage there is found by
the header checksum alone, and damage in 36..4092 by the other. Every byte is covered by one of them.

The mapping's root, the next page ID and the next slot are not here: they are in or at fixed pages
(`mapping.md`).

**Frozen across formats:** bytes 0..12, and at 32..36 the CRC32C of bytes 0..32. So every release can
tell a newer manifest from a damaged one. Everything else may change with the format, also the
length of the file and the meaning of bytes 12..32.

**When the format number is raised.** A release that begins to write anything an older one could
misread raises it: another timeline, for example, or a field in the zero bytes. The same holds for a
change in any other file that an older release would not itself refuse.

**Upgrading.** Format 1 was written only during development and is not upgraded. From the first release on, a release that raises the format first makes both copies good in the old format, as
at every opening (P1-A18): otherwise the copy in use may be one that a power failure still takes
away. Then it writes copy *n* + 1 in the new format to the file that does not
hold the copy in use, *n*, fsyncs it and reads it back, and after that the same bytes to the other
file in the same way. Nothing outside the two files is
written before both are done. Until then it accepts one copy of each format. One new copy alone
would not do: if it is damaged later, an older release falls back to the other one and overwrites
what it does not understand. Every later format keeps the names of the two files.

## Reading a copy

In this order:

1. the file holds at least 36 bytes;
2. the magic;
3. the header checksum;
4. the format;
5. the length of the file;
6. the checksum;
7. the page size, the segment size, the timeline, the sequence, the zero bytes, the anchor.

The result is one of three:

| Result | Failed check | Meaning |
| --- | --- | --- |
| valid | none | |
| unusable | 1, 2, 3, 5 or 6 | What a torn, lost or interrupted update leaves, or damage. The other copy decides |
| refused | 4 or 7 | No crash leaves this. The database is not opened, whatever the other copy says |

A refused copy must not be passed over, because the next update would overwrite it: an older release
would destroy a newer one's manifest.

A reader of the format accepts every segment size of the table. The database itself refuses any
other than its own, 64 MiB.

Format 1 and any above 2 are reported as not supported, SQLSTATE `0A000`. Every other failure is
corruption, `XX001`: format 0, which no version writes, and a page or segment size that format 2
cannot hold. As in the page file, sizes are versioned only through the format: a release that
changes them raises it.

Of two valid copies that agree in cluster ID, segment size and timeline, the one with the higher
sequence is used; if it is equal, so must be all bytes. Copies that contradict each other are refused. The exact rules, when each copy may
be overwritten and how a database is created are described in P1-A18 and will move here with their
implementation.

## Test vector

Cluster ID bytes `00 01 02` to `0F`, sequence 2, *S* = 131072, timeline 1, *R* = 126984, *M* = 127776,
*U* = 126984, *C* = `0x12345678`: header checksum `0x6B76D75F` (bytes `5F D7 76 6B` at offset 32), checksum
`0x3939474D` (bytes `4D 47 39 39` at offset 4092).

## Inspecting a file

`columnitectl dump-manifest <file>` prints the fields of a valid copy. Of any other copy it prints
the first check that failed and whether it is unusable or refused. It looks at one copy only, so it
does not say which of the two an opening would use. It never modifies the file. Nor does it look at
the name: an intact `MANIFEST.new` is reported as `ok`, although it is no copy.

## Changes

| Version | Change |
| --- | --- |
| 1 | Initial version (Phase 1), EGM-reviewed. No data in an earlier form exists. Another page or segment size in format 1 is damage, not a newer file (P1-A28) |
| 2 | *U* at offset 80 (Phase 2, P2-A1), EGM-reviewed. Provisional until milestone 2A closes |
