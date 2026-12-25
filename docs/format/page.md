# Page file format, version 2

Status: implemented in `columnite_buffer::page`. Decided in
[Phase 1 decisions](../design/05-phase-1-decisions.md), P1-D1 and P1-D2. Every integer is
little-endian; checksums are CRC32C (Castagnoli, see the [README](README.md)).

## File

`pages/main.db` is an array of 16,384-byte slots. Slot *n* starts at byte *n* × 16384. The file
grows in 64 MiB steps; slots past the last written one read as zero.

Page slots are 1 to 2^32 − 1, so a file is at most 64 TiB, shared by everything in it
(including, from Phase 6, the pages of every branch). A slot number outside that range, in any
structure that refers to a slot, is corruption. Running out of slots is not: it is handled like
a full disk (SQLSTATE `53100`, writes refused, reads continue). The file's high-water mark is an
exclusive end, so it ranges up to 2^32 and is not itself a slot number. The bound is what makes
the wrong-slot guarantee [below](#checksum) hold; raising it needs a new file format and a new
argument or a wider checksum.

```mermaid
flowchart LR
    S0["slot 0<br/>file header"] --> S1["slot 1<br/>page"] --> S2["slot 2<br/>page"] --> SN["…"]
```

Logical page IDs are mapped to slots by the [mapping](mapping.md), whose pages are in this file too.
Its space page is always in slot 1 and its root in slot 2. Outside the mapping, only the WAL's page
records hold slot numbers.

## File header (slot 0)

| Offset | Size | Field | Value |
| --- | --- | --- | --- |
| 0 | 8 | magic | ASCII `CLMNPAGE` |
| 8 | 4 | format | 2 |
| 12 | 4 | page size | 16384 |
| 16 | 16 | cluster ID | random at creation; equal in the manifest and every WAL segment |
| 32 | 4 | checksum | CRC32C of bytes 0..32 |
| 36 | 16348 | — | zero |

A reader rejects, in this order: an all-zero slot (bytes 0..16384; never written), a wrong
magic, a checksum mismatch, an unknown format, non-zero bytes 36..16384, a page size other than
16384. A slot 0 shorter or longer than 16384 bytes is an unknown format if its frozen bytes (below)
are intact and name another format, and otherwise damage. A zeroed header followed by other data is therefore damage (wrong magic), not a file
that was never written. The file header's checksum is not seeded: it carries the cluster ID that
seeds every other slot.

**Frozen across all file formats:** the magic at 0..8, the format at 8..12, and at 32..36 the
CRC32C of bytes 0..32. These let any release tell a newer file ("unknown format") from a damaged
one. The meaning of bytes 12..32 and 36..16384 belongs to the format version, so a reader
interprets them only after it has accepted the format, and a later format that uses bytes
36..16384 gives them their own checksum.

A never-written slot 0 means a new file only when no manifest exists; with a manifest it is
corruption, and the opener refuses rather than initialising the file. The opener also refuses a
file header whose cluster ID differs from the manifest's: a file header of another database is
valid by itself.

## Page header (every other slot)

| Offset | Size | Field | Meaning |
| --- | --- | --- | --- |
| 0 | 4 | checksum | see [Checksum](#checksum) |
| 4 | 1 | type | see below |
| 5 | 1 | flags | type-specific |
| 6 | 2 | format | format version of this page type: 3 for the system root, 2 for the space page and hot rows, 1 for every other type |
| 8 | 8 | `page_lsn` | **end** LSN of the last WAL record applied to the page |
| 16 | 8 | `page_id` | logical page ID |
| 24 | 4 | owner | 0: system; bit 31 clear: table ID; bit 31 set: index ID in bits 0..30 (index ID 0, the value `0x8000_0000`, is invalid) |
| 28 | 2 | count | type-specific (keys, rows) |
| 30 | 2 | free | type-specific (start of free space) |

Bytes 32..16320 (16,288 bytes) belong to the page type; the rest is [reserved](#reserved-bytes).

| Type | Page |
| --- | --- |
| 0 | invalid |
| 1 | mapping tree node |
| 2 | space page of the mapping |
| 3 | B+tree inner node |
| 4 | B+tree leaf |
| 5 | hot row page |
| 6 | reserved (overflow) |
| 7 | system root (logical page 1) |
| 8 | page of the list of free pages |
| 9–255 | invalid |

A release that writes a new page type (a reserved or invalid value above) also raises the file
format. An older release then refuses the file when it opens it, instead of reporting intact
pages as corrupt. A new layout of an existing type raises that type's format; the checksum rule
and the common 32-byte header belong to the file format and are the same for every type format.

A release that raises the format of an existing file makes the new slot 0 durable before it
writes the first page that needs it, and must be able to finish or undo a torn rewrite of
slot 0. How it does so is specified with the first such format after a release; format 2 came before one, so files of
format 1 are refused.

The layouts of types 1 to 5, 7 and 8 are specified with the steps that implement them.

## Reserved bytes

Bytes 16320..16384 of every page are zero in this file format. They are kept for encryption at
rest (nonce, tag and key ID, [ADR 0020](../adr/0020-cryptography-policy.md)), so that a full page
can be encrypted in place.

- They belong to the file format, not to the page type: no type, and no new format of a type, may
  use them. A release that gives them a meaning raises the file format, so that older releases
  refuse the file.
- A writer never writes a page in which one of them is set. A reader refuses such a page as
  corrupt: in a file of this format it comes from a defect in the writer, or from damage that escaped
  the checksum. A full page image in the WAL leaves them out (it ends at byte 16320), and restoring
  one zeroes them.

## Checksum

A page's checksum is the CRC32C of the concatenation of:

1. the 16-byte cluster ID (from the file header);
2. the slot number, 8 bytes, little-endian (the upper four bytes are zero);
3. bytes 4..16384 of the page.

An intact page is therefore bound to its database and its slot (a page that is also damaged or
torn escapes with probability 2^-32, as with any 32-bit checksum):

- **Another database.** A page of another database fails the check unless the slots happen to
  cancel the difference between the cluster IDs. CRC32C is affine, so each pair of cluster IDs
  has exactly one 32-bit value *x* such that every page sealed for slot *s* of one database
  passes in slot *s* XOR *x* of the other, and in no other slot. For random IDs *x* is random:
  a page that lands in a given slot passes with probability 2^-32, and *x* is 0 (the same slot
  in both files) for one pair in 2^32.
- **Another slot.** A page written to the wrong slot of this file always fails: two valid slot
  numbers are below 2^32, so they differ only in a burst of at most 32 bits, which CRC32C
  always detects. The bound is tight: slots *s* and *s* XOR `0x105EC76F1` (the CRC polynomial)
  would give every page the same checksum. With
  copy-on-write branches (Phase 6) one logical page ID lives in several slots, so the `page_id`
  check alone could not catch this.
- **Slot 0.** A page written over the file header fails the magic check: byte 4 of the magic is
  `0x50`, which is no page type.
- **One page file per cluster ID.** The guarantee is per file. A second page file would have to
  add a file identifier to the checksum.
- **A page that moves** to another slot (relocation, copy-on-write) is sealed again. Every write
  seals the page anyway, because it changes `page_lsn`. Byte copies of the whole file (backups,
  physical replicas) keep their slots and their cluster ID: the cluster ID names a lineage, not
  a copy.
- **Damage in place.** Every error of one or two bits is detected, and all damage confined to
  four consecutive bytes, anywhere in the page. Other damage escapes with a probability of about
  2^-32.
- **What no checksum catches:** a lost write leaves an older, correctly sealed version of the
  right page in the right slot. (Once slots are reused it can also leave the slot's previous
  page, which the `page_id` check catches.) Only the expected `page_lsn` in the mapping can catch that
  (P1-A7). Nor does it tell apart two copies of a database that share a cluster ID and then
  diverged: a page of one passes in the same slot of the other.

Test vector: a page of zeros with type 4, format 1 and `page_id` 7 (bytes 4, 6..8 and 16..24
set), sealed for slot 3 with the cluster ID of 16 bytes `0x5A`, has checksum `0x2C4CB751`
(bytes `51 B7 4C 2C` at offset 0). A second one, where the byte order of the cluster ID matters:
type 2, format 1 and `page_id` 9, sealed for slot 5 with the cluster ID `00 01 02 … 0F` (bytes
16..32 of slot 0 in that order), has checksum `0xC9B204FE` (bytes `FE 04 B2 C9`).

## Verification

A page read for logical page *p* is accepted only if, in this order:

1. it is not all zero ("never written"; tested first, because for one slot value per cluster ID
   the checksum of an all-zero page is 0), and its checksum matches for this database and the
   slot it was read from (a mismatch means damage, or a page of another database or
   another slot);
2. its [reserved bytes](#reserved-bytes) are zero;
3. its type is one of 1 to 5, 7 and 8;
4. its owner is not the invalid value `0x8000_0000`;
5. its format is the one of its type that this release reads (3 for the system root, 2 for the space page and hot rows, 1 for the others);
6. its `page_id` is *p* (a different ID means the mapping points at the wrong page).

Checks 2 to 4 are rules of the file format, so they hold for pages of every type format and come
first. The page ID is compared last: it tests the mapping, not the page.

A type belongs to IDs: type 2 to the space page's ID, type 1 to the IDs of mapping pages, type 7
to page ID 1, and the other types to the other IDs. A page of another type at an ID is corruption
however it came to be, from the file, from an image in the log or by a record that gave it its
type (broad review A2).

A failure of check 5 with a format other than 0 means the page is intact but written by another
release, newer or older: SQLSTATE `0A000`, with the advice to use a release that supports the
format. The same holds for a file format in slot 0 that is neither 0 nor 2. The page size is versioned only through the file
format: formats 1 and 2 have 16384-byte pages, and a release that changes the size raises the format, so
that the frozen bytes tell older releases (a slot 0 of another length included). Any other
failure is corruption, SQLSTATE `XX001`; that includes format 0, of a page type or of the file,
which was never issued, and a header of this format with another page size.

The decoder names the check; the reader that called it adds the file, the slot and the page ID.
During recovery, pages that redo re-initialises or restores from a full image are not read first.

## LSN convention

An LSN is a byte position in the WAL; a record occupies [start, end). `page_lsn` is the end
of the last record applied, so a record applies to a page if `record.start >= page_lsn`, and
the page may be written to this file only when the WAL is durable up to `page_lsn`
(WAL-before-data).

## Inspecting a file

`columnitectl dump-page pages/main.db <slot> [--cluster-id HEX]` (slot 0 to 2^32 − 1) prints
a slot's header fields and verification status without modifying the file. `HEX` is 32 hex
digits, the 16 bytes of the cluster ID in file order (bytes 16..32 of slot 0), without `0x` or
hyphens. It checks the checksum with the cluster ID from the file's own header, or the one given. It reports the
checksum as not checked when slot 0 is unusable and no ID is given, and always when slot 0 is
intact but has another format: the fields are then read as if the file
had this format, which may be wrong. With a damaged slot 0 (format 0 included) a given ID is used, and
the status is that of the requested slot only. An all-zero slot is reported as never written in
every case, and so is a slot that ends short of 16384 bytes, with a note if slot 0 is unusable.
For slot 0 itself, a given ID is compared with the header's. The command exits 0 whatever the
status, 1 if the file cannot be read and 2 for a usage error; `columnitectl check` is the one
that exits 3 for a damaged database.

## Changes

| Version | Change |
| --- | --- |
| 1 | Initial version (Phase 1). The checksum is seeded with the cluster ID and the slot, and slots are bounded below 2^32 (S4 reviews, EGM-reviewed); no data in an earlier form exists. Bytes 16320..16384 of every page are reserved (ADR 0020), also before any data existed. Another page size in format 1 is damage, not a newer file (P1-A28). |
| 2 | Pages of type 8, the list of free pages, and format 2 of the space page (P2-A10). Format 1 was never released and is refused. |
