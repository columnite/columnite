# Write-ahead log format, version 2

Status: the format, its reader and the writer are implemented in `columnite_wal`. Decided in [Phase 1 decisions](../design/05-phase-1-decisions.md), P1-D1,
P1-D4, P1-D6, P1-A15 and P1-A17, and in [Phase 2 decisions](../design/06-phase-2-decisions.md), P2-A1. Version 2 is provisional until milestone 2A closes. Every integer is
little-endian; checksums are CRC32C (see the [README](README.md)).

## Files

`wal/<segment number, 16 lower-case hex digits>.wal`, each exactly *S* bytes. *S* is 64 MiB in
every database; it is a parameter of the code (a multiple of 4 KiB, 128 KiB to 1 GiB) so that the
simulator can run millions of crashes, and it is stored in every segment header. Segment numbers
start at 1 and have no gaps.

A segment is created under the name `<number>.tmp`: the whole file is allocated and written
(header, then zeros), fsynced, renamed to `.wal`, and `wal/` is synced. Only then may it be used,
or the next one be created. So:

- a `.wal` file with a missing or damaged header, or of another length, is corruption;
- a `.tmp` file is an interrupted creation and is removed at open;
- a missing segment below an existing one is corruption (segments wholly below `undo_from` of the older
  manifest copy are ignored and removed).

## Positions

An LSN is a position in the log's data: LSN = segment number × (*S* − 4096) + (offset − 4096).
The end of one segment's data is the start of the next one's. LSN 0 is never a position, because
segment 0 does not exist; it means "none". Records start at multiples of 8.

**Normal positions.** When fewer than 32 bytes (8, 16 or 24) are left in a segment,
they stay unused (they may hold bytes of an earlier run; readers ignore them), and that position *is* the start of the next segment. Every position
that is stored or compared (record starts, durable LSN, redo LSN, end of log) is in this normal
form. Without the rule, a batch that ends 16 bytes before a segment's end would have two ends,
and recovery could take a healthy log for a corrupt one. The limit is 32 bytes, not the 24 of a
record header, so that an open record fits at every position (see Opening).

## Segment header (bytes 0..4096)

| Offset | Size | Field | Value |
| --- | --- | --- | --- |
| 0 | 8 | magic | ASCII `CLMNWLOG` |
| 8 | 4 | format | 2 |
| 12 | 4 | segment size | *S* |
| 16 | 16 | cluster ID | equal in the manifest and the page file |
| 32 | 8 | segment number | equal to the file name |
| 40 | 8 | first LSN | segment number × (*S* − 4096) |
| 48 | 8 | timeline | 1; changes on promotion (Phase 7), only at a segment boundary |
| 56 | 4 | checksum | CRC32C of bytes 0..56 |
| 60 | 4036 | — | zero |

A reader checks, in this order: that the file holds a whole header, the magic, the checksum, the
format, that the segment size is a valid one, zero bytes in 60..4096, that the first LSN follows
from the segment number; then, against the log being read, the segment size, the file's length,
the cluster ID, the segment number, the timeline. The format comes before the length, because a
later format may have files of another length.

Frozen across formats: the magic, the format, and at 56..60 the CRC32C of bytes 0..56. A header
that is intact but has format 1 or one above 2 is refused as unsupported (`0A000`), not as corrupt. Every other failure is corruption, also format 0, which no version writes.

## Record

| Offset | Size | Field | Meaning |
| --- | --- | --- | --- |
| 0 | 4 | `len` | total length: multiple of 8, 24 to 32,768 |
| 4 | 4 | `crc` | CRC32C of cluster ID, timeline, the record's start LSN (8 bytes), bytes 0..4 and 8..`len` |
| 8 | 4 | `prev_crc` | `crc` of the previous record (fillers included); 0 in the first record of a new database |
| 12 | 4 | `durable_back` | (start LSN − durable LSN when the batch was written) / 8 |
| 16 | 1 | `rm` | resource manager; 0 is the log itself |
| 17 | 1 | `kind` | operation |
| 18 | 2 | `flags` | bit 0 ends an atomic group; bit 1 transaction fields follow; bit 2 contains page images; bit 3 compensation, only with bit 1; others zero |
| 20 | 4 | `space` | page space, 0 |
| 24 | 8 | `txn` | transaction ID, 1 to 2^63 − 1; only with flag bit 1 |
| 32 | 8 | `prev` | where undo goes on, 0 for nowhere; only with flag bit 1 (see Transaction records) |
| 24 or 40 | — | body | defined by `rm` and `kind`, zero-padded to a multiple of 8 |

A record's **durable claim** is its start LSN − 8 × `durable_back`: the writer knew that everything
below was durable. The distance is at most the size of the WAL buffer, far below the 32 GiB the
field can express. A writer that cannot express it must stop, not saturate: a saturated value
claims more than was durable and makes a healthy log look corrupt.

The checksum is seeded with the cluster ID so that records of another database fail, and so that
user data inside a torn record cannot easily be made to look like a record. It is a checksum, not
authentication: someone who knows the cluster ID can compute it. The timeline is constant within
a segment, so there is one seed per segment.

A record with a valid checksum that breaks a rule of this table is corruption, not the end of the
log: an unknown flag, a `space` other than 0, or impossible transaction fields.

**When the format number is raised.** A release that begins to write anything an older one could
not replay raises it: one of the reserved fields, a new flag, a new resource manager or kind, or
a changed body. Older releases then refuse the log (`0A000`) instead of replaying it without
understanding it. So in a format that a release knows, an unknown resource manager or kind is
corruption. Recovery checks that, because the reader of the log does not know them. The
format changes only at the start of a segment. Format 1 was written only during development, so
no release continues such a log. Until milestone 2A closes, records may join format 2 without a
new number, and databases of builds in between cannot be used.

Records of the log itself (`rm` 0):

| `kind` | Name | Body |
| --- | --- | --- |
| 0 | filler | zeros; belongs to no group, has no flags |
| 1 | open | 8-byte random nonce, so `len` is 32; a group of its own: `flags` is 1. Written each time the log is opened for writing, the first time at creation |
| 2 | checkpoint | the next value (8) of the counter that gives transaction IDs and timestamps, 1 to 2^63 − 1, above every one in the log before it; a group of its own: `flags` is 1 |

A record never crosses the end of a segment. If it does not fit, the rest of the segment is one
filler (or nothing, if fewer than 32 bytes are left). A group may continue in the
next segment, so a filler can stand inside a group there.

### Transaction records

A page record with flag bit 1 is a change that undo has to reverse if its transaction does not commit. Page records
without it are only repeated. With flag bit 3 as well it is a *compensation*: it reverses the change of another
record and is never reversed itself.

A transaction has an *undo position*: 0 at first, after a change to be undone the start of its record, after a
compensation the compensation's `prev`. A change to be undone and a commit carry in `prev` the undo position before
them, a compensation the `prev` of the record it reversed. So `prev` never names a compensation. Undo passes over the
transaction's last record if it is a compensation, and reverses every record it reaches through `prev`, each in a
group of its own.

- `prev` is a multiple of 8 below the record's start.
- All records with flag bit 1 in a group belong to one transaction, and each names the one before it in `prev`. A
  compensation is the only one in its group.
- The log's own records never have flag bits 1 and 3.

Resource manager 5 is the transactions:

| `kind` | Name | Body |
| --- | --- | --- |
| 1 | commit | the commit timestamp (8), above `txn`, at most 2^63 − 1, and above those of the commits before it; a group of its own: `flags` is 3 |

Recovery counts the changes of each transaction that are not reversed: one more for each change, one less for each
compensation. The undo position is 0 exactly if that count is 0; else the log is corrupt. That is checked for transactions whose first
record is read. A rollback to a savepoint that skips a change and is followed by a commit is not noticed.

There is no record for an abort: a transaction is finished if its last record is a commit, or a compensation whose
`prev` is 0.

### Page records

Resource manager 1 is the [page mapping](mapping.md), 2 the [B+tree](btree.md), 3 [hot rows](hot.md),
4 the [system root](system.md), 5 the transactions (above).

Every other record changes one page of the space. Its body starts with 16 bytes:

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 8 | page ID |
| 8 | 4 | slot, not 0 |
| 12 | 4 | bit 0: the change starts from an empty page; others zero |

If flag bit 2 of the record is set, bytes 0 to 16,319 of the page follow, as they were before the change; the
checksum in them is meaningless, and the remaining 64 bytes of the page are zero. Bit 0 and an image exclude each
other. The rest is the change, defined by `rm` and `kind`; its length is a multiple of 8, or the padding
is part of it.

An empty page is all zero except for its page ID and the page format 1; the record that gives it a type gives it
the type's format. After a record was applied, the
page's `page_lsn` is the record's end.

**The first record of a page at or after any redo LSN has an image or starts from an empty page.** So recovery
never depends on a page that a crash may have torn. Anything else there is corruption.

### Test vector

For the cluster ID `000102…0f`, timeline 1 and *S* = 64 MiB, computed independently of the
implementation: the header of segment 1 has the checksum `0x7ba797d9`, and the first record of the
database, an open record with the nonce `0102030405060708` at LSN 67104768 (file offset 4096), is

```text
20 00 00 00 fd 6c f9 5f 00 00 00 00 00 00 00 00
00 01 01 00 00 00 00 00 01 02 03 04 05 06 07 08
```

## Writing

What a writer must do for the reader's conclusions to hold:

```mermaid
sequenceDiagram
    participant O as operation
    participant B as WAL buffer
    participant F as flusher task
    participant D as segment files
    O->>B: append group (synchronous, LSNs assigned)
    O->>F: wait until the group's end is durable
    F->>B: take everything appended, with a filler to 4 KiB (one synchronous step)
    F->>F: stamp durable_back, prev_crc, crc
    F->>D: write blocks, fsync every segment touched
    F-->>O: durable LSN = end of the batch
```

- A group is appended whole, so a batch always ends at the end of a group.
- Batches are written one at a time: batch N+1 starts only after batch N is durable. So every
  record of batch N+1 claims the end of batch N.
- Each batch is padded to a 4 KiB boundary with a filler, or, when fewer
  than 24 bytes are left before it, to the boundary after it. Near a segment's end the rule of
  normal positions comes first: with fewer than 32 bytes left there is no filler, because the
  batch already ends at the start of the next segment. Durable bytes are therefore never written again,
  except as described under Opening.
- After an error from `write_at` or `fsync` nothing more is written or acknowledged.

## Opening

Input, from one copy of the [manifest](manifest.md), never mixed between copies:

- *U*, `undo_from`: where reading starts, at or below *R*. It is the start of the first group with a change to undo of
  the oldest transaction that was active when the checkpoint began, or *R*;
- *R*, the redo LSN: where applying starts;
- *M*, the end of the checkpoint record, the smallest acceptable end of the log;
- *C*, the `crc` of the checkpoint record: of that record itself, not of the last one in its batch.
  The manifest is written only after the checkpoint record is durable.

Also *K*, *U* of the older manifest copy: segments wholly below *K* are no longer needed
and may be removed, those between *K* and *U* are kept and not read. A new database has *U* = *R* = *M* =
*K* = the start of segment 1 and *C* = 0, and its first opening writes the first open record. In
every other manifest *U* ≤ *R* < *M*, and all are normal positions, multiples of 8 and in segments that
can exist (from segment 1 to the last one that ends at or below 2^64 − 1). *M* may also be the
end of that last segment, where a log that filled it ends. Such a manifest is not corrupt, but the
log cannot continue: its next opening needs a segment that cannot exist and fails as a full disk
(`53100`). Anything else is a corrupt manifest. *U* and *R* lie between two groups: a group starts there, or a filler that stands between
groups. The writer of the manifest guarantees this; a reader can check it only for *R*, if *U* < *R*: a group that
reaches across *R* is corruption.

The manifest also says which log this is: the cluster ID, the segment size and the timeline (at
least 1), which every segment header must match until Phase 7 defines promotion.

1. Remove `.tmp` files and sync `wal/`. The sync is needed even if there were none: a process that
   died between a rename and its sync leaves a name that could still disappear.
2. Read records from *U*; those below *R* are only looked at. Every `prev_crc` must match the record before. That of the first one is
   not known (it is *C* if *R* = *M*); *C* makes up for it: a record must end exactly at *M* and
   have the checksum *C*, otherwise the log is corrupt. Each `crc` covers the `prev_crc` before it,
   so *C* verifies every record from *U* to *M*. Without it, if the device lost a write at *U*, an
   intact block of an earlier run in its place would be taken for the log.
3. Stop at the first record that is not valid, or at a segment that does not exist (but the
   segment that holds *U* must exist, even in a new database). *E* is the
   end of the last complete group, or of the last of the fillers directly after it (there can be
   two: a batch's padding, then a segment's end). A filler inside an incomplete
   group does not move *E*. A record with a valid checksum and chain that breaks a rule of this
   format (an unknown flag or log kind, a filler inside a group anywhere but at a segment's end, an
   open or checkpoint record inside a group) is corruption, not the end of the log.
4. If *E* < *M*: corruption.
5. **Look ahead.** Records read after *E* (an incomplete group) and records found after the
   stopping point, in the rest of its segment and in every later segment, are checked for their
   durable claim. The search tries every 8-byte position. A record with a valid checksum whose
   claim is above *E* proves that bytes after *E* were durable: corruption (`XX001`).
6. Otherwise what follows *E* was never acknowledged. Before redo relies on what precedes *E*,
   make it durable: write the blocks from the highest durable claim read (or *M*, if higher) to
   *E* again, with the bytes just read, and fsync every segment that was read. An fsync alone is
   not enough: if the previous process stopped because its fsync failed, the kernel may report
   the next one as successful although the data never reached the disk.
7. Append an open record at *E*, starting from the 4 KiB block that holds *E*, whose bytes before
   *E* are written back as they were read. It always fits: at least 32 bytes are
   left at a normal position. It claims *E*, so its `durable_back` is 0. The batch is
   padded like every other one, so that the next batch does not touch its blocks. Fsync, separately from step 6: an open
   record that survives while the bytes before it do not would be a false claim. Only now may
   pages be written or a durable LSN be published.

Writing back identical bytes is safe at any point of a crash. An incomplete group at the end is
overwritten, not kept, so an incomplete group anywhere else is corruption. Records of an earlier
run that remain after the open record cannot be taken for new ones: their `prev_crc` does not
match, and their durable claims are at most *E*. Nothing
else may ever be written at *E*, such as a filler: its bytes would be the same in every opening,
and the open record of an earlier, interrupted opening could follow it.

## What is detected

| Damage | Result |
| --- | --- |
| torn or missing tail after the last fsync | dropped; it was never acknowledged |
| any damage in a batch, if a later batch left at least one intact record | corruption, `XX001` |
| any damage from *U* to *M*, or other records in place of a lost write | corruption, `XX001` |
| a segment of another database, or in the wrong place | corruption |
| damage after *M* in the last durable batch, or loss of the newest segment files after *M* | **not told apart from a torn tail**: acknowledged operations are lost silently |

The last row is the known limit of the design. The result need not be an earlier state of the database:
a page that was written after the lost batch can hold changes from it, of a transaction that the log no longer
knows. Redo refuses such a page if it reads it. Otherwise the page is accepted once the log has grown past its
`page_lsn`; its next change then has no image, although one is needed (P2-A8 in
`docs/design/06-phase-2-decisions.md`). Such a loss may still show later: a crash can bring
back older sectors with records that claim more, and from then on the log is refused as corrupt.
A checkpoint at clean shutdown, and one when the
database becomes idle, keep *M* at the end of the log, so that the gap exists only while the
database is being written to (P1-D6).
