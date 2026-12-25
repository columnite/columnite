# Phase 1 implementation decisions

Status: **accepted after EGM review** (Dec 11, 2026). Scope: Phase 1 of the
[Phase plan](03-phase-plan.md), the storage core. Requirements come from
[Architecture and rules](02-architecture-and-rules.md) (sections "Disk layout and persistent
formats", "Storage engine", "Transactions, isolation and recovery", "Memory management").

Constraints behind every decision:

- Formats written to disk in this phase: the page file (with mapping pages as one page type),
  the WAL and the manifest. The architecture's fourth format, the cold block, is Phase 3. Each
  format is documented under `docs/format/` in the pull request that first writes it.
- Until the Phase 3 technical preview there is no user data, so a format version may still be
  bumped without a migration (rule S6). Fields later phases need are reserved now anyway
  (P1-D14), because a reserved field is cheaper than a migration.
- Rule C1: `unsafe` only in `columnite-sys`, `columnite-buffer` (from step 5) and
  `columnite-crc32c` ([ADR 0019](../adr/0019-hardware-crc32c.md)). `columnite-btree`,
  `columnite-hot`, `columnite-wal`, `columnite-types` and `columnite-storage` forbid it.
- Rule S4: pull requests that touch a persistent format or `unsafe` code get two independent
  reviews (ADR 0015) before the maintainer merges them.
- Rules S5 and T4: the oracle comes first. The simulation checker and its fault model are the
  first step of the work (see "Order of work").
- One maintainer. Everything a later phase can add without a format change is deferred, with
  the deferral listed as an amendment (gate rule 2).

## Review record

Four EGM reviewers read the first draft: `egm-design` (durability and concurrency),
`egm-inventive-catalyst` (contradictions), `egm-zoom-out` (scope), `egm-codebase-details`
(claims against the code). They agreed on the defects below; the draft is rewritten around
them. Where a finding changed a decision, the decision names it (D = design, I = inventive,
Z = zoom-out, C = codebase).

- `page_lsn` was an end LSN compared against a start LSN, which skips the second of two
  consecutive records for a page (D B6, I 2, C 4) → P1-D2, P1-D6.
- The full-page-image test and the redo LSN used different points, so some torn pages could
  not be repaired (D B1, I 1) → P1-D6.
- The checkpoint never fsynced the page file (D B5, I 5) → P1-D6.
- One WAL record per structure left partly applied operations after a crash, against gate item
  1 (D B4, I 6, Z 1) → atomic groups, P1-D4.
- A corrupt record in the middle of the log was taken for the end of the log, and after two
  crashes a stale record at a reused LSN could be accepted (D B2, B3, I 19, Z 2) → chained
  records and the durable-LSN claim, P1-D4.
- Upward exclusive latching during splits deadlocks against top-down readers (D M6, I 8) →
  P1-D8.
- Guards that are "not `Send`" do not stop them crossing an `.await`, because no future in
  this runtime is `Send`; frames cannot be lent to `write_at`, which takes buffers by value;
  the I/O types are not `Sync` (D M7, I 7, C 2, 9, 10) → P1-D7.
- Lost-write detection as drafted made every flush a mapping update and produced false errors
  after ordinary crashes (D M1, I 3) → deferred, field reserved, P1-D3.
- The simulator lacks most of the faults the checker was to test (C 5) → step 1 of the work.
- Key and value limits did not guarantee a splittable node (D M5, I 10) → P1-D8.
- A unique index mapping key → RowId cannot hold MVCC's stale entries (D M8) → P1-D11.
- Scope too large for one maintainer (Z 4) → amendments P1-A1 to P1-A12.

Rejected or changed: the inventive reviewer's copy-on-write mapping at checkpoint (I 3) is
recorded as the Phase 6 direction rather than built now; the zoom-out reviewer's advice to
defer the hardware CRC (Z 4) came after it was written and measured (ADR 0019), so it stays.
A second pass by `egm-design` on the revision found three blockers in the new mechanisms
(appending by pre-reserved position broke LSN order; the durable claim stamped at append
could miss corruption across two batches; multi-page atomic changes needed awaits under
latches) and eight majors; all are folded in and marked "second review" where they changed a
decision. A third, targeted pass by the same reviewer confirmed the three blockers
and six of the majors resolved and named three remaining majors (recovery's first block and
durable LSN, a group bound that was asserted rather than derived, a segment end with fewer than
24 bytes left); they are folded in as the end-of-recovery rule, credit computed from tree
heights with a 32 KiB record bound, and the segment-end rule in P1-D4.

## P1-D1. Conventions shared by all formats

- **Byte order:** little-endian for every integer on disk. B+tree keys are stored in their
  order-preserving encoding (P1-D9) and compared as bytes.
- **Checksums:** CRC32C (`columnite-base::crc32c`, with the streaming `Crc32c` for checksums
  over several pieces).
- **Versions:** every file starts with a magic number and a format version; every page carries
  its page-type format version. Unknown versions are rejected with a clear error.
- **Sizes are constants in Phase 1** (the segment size only for real databases, P1-A15): page
  16 KiB, WAL segment 64 MiB, I/O alignment 4 KiB
  (`AlignedBuf`'s alignment). The manifest records page and segment size only so that a
  mismatch is rejected. The `wal.segment_size` configuration key is removed (C 6). Two-byte
  in-page offsets cap a future page size at 64 KiB.
- **Corruption errors** use SQLSTATE `XX001` (`SqlState::DATA_CORRUPTED`) with a message that
  names the file, offset or page and the check that failed.

## P1-D2. Page file and page header

- **`pages/main.db`, 16 KiB slots.** Slot *n* is at byte *n* × 16384. Slot 0 is the file
  header: magic, format version, cluster ID, page size, CRC32C. Page slots are 1 to 2^32 − 1
  (64 TiB, P1-A14).
- **Pages are updated in place**, protected against torn writes by full page images (P1-D6).
- **Page header, 32 bytes:**

  | Offset | Field | Size | Meaning |
  | --- | --- | --- | --- |
  | 0 | `checksum` | 4 | CRC32C of cluster ID, slot number and bytes 4..page_size (P1-A13) |
  | 4 | `type` | 1 | 1 mapping, 3 B+tree inner, 4 B+tree leaf, 5 hot row, 7 system root, 2 space (P1-A20); 0 invalid; 6 reserved (overflow) |
  | 5 | `flags` | 1 | type-specific |
  | 6 | `format` | 2 | format version of this page type |
  | 8 | `page_lsn` | 8 | **end** LSN of the last WAL record applied to the page |
  | 16 | `page_id` | 8 | logical page ID |
  | 24 | `owner` | 4 | bit 31 clear: table ID; set: index ID; 0: system |
  | 28 | `count` | 2 | type-specific |
  | 30 | `free` | 2 | type-specific |

- **Reserved:** bytes 16320..16384 of every page are zero and checked; page types have bytes
  32..16320 (P1-A16).
- **LSN convention, used everywhere** (page header, redo, full page images, WAL-before-data):
  an LSN is a byte position in the log; a record occupies [start, end); `page_lsn` is the end
  of the last record applied. A record applies to a page if `record.start >= page.page_lsn`.
  A page may be written only when `durable_lsn >= page.page_lsn`.
- **Read verification:** checksum for this database and slot (catches pages of another
  database and misdirected writes, P1-A13), a valid `type`, `page_id` equal to the ID requested
  (catches a mapping that points at the wrong page). The full list and order are in
  `docs/format/page.md`, Verification. Failure is `XX001`, or `0A000` for an intact page or file
  of a newer format. During redo, pages that analysis found to
  be re-initialised or imaged in the redo range are not read or verified (D M11).

## P1-D3. Page mapping layer

- **Logical page IDs** are 64-bit and allocated from a counter; never reused (the counter
  cannot run out, but the mapping addresses only 1,018³ IDs, P1-A16). ID 1 is the **system root page** (P1-D11). Physical slots are allocated
  from the file's high-water mark; the file grows in 64 MiB steps with `allocate`. The mark is
  an exclusive end (at most 2^32, so a plain integer, not a `Slot`); running out of slots is
  handled like a full disk (P1-D4), and a slot in an unallocated entry is 0.
- **Mapping: a three-level radix tree of mapping pages**, 1,018 entries of 16 bytes per page (P1-A16):
  physical slot (32 bits, P1-A14), 16 reserved bits (zero; a non-zero value is corruption),
  flags (16 bits: allocated; bit 15 reserved as "shared, copy before write" for Phase 6
  branches), and 8 bytes reserved for the expected `page_lsn`
  (zero in Phase 1). Three levels address about 10⁹ pages (16 TiB). Mapping pages are ordinary
  pages: their `page_id`s come from a reserved range (top bit set), and their changes are
  WAL-logged and imaged like any page.
- **Freeing pages is deferred** (P1-A6): Phase 1 frees no pages (no merges, no freezer).
  `columnitectl check` counts unreachable pages. The free-space design comes with its first
  user, together with Phase 6's sharing (I 11, D M9).
- **Lost-write detection is deferred** (P1-A7). The expected-LSN field is reserved. The
  direction for the later design (I 3): record the LSNs of pages flushed since the last
  checkpoint into the mapping at checkpoint time, after the data fsync, writing mapping pages
  copy-on-write so the checkpoint record switches the root; Phase 6 branching reuses the same
  mechanism.

## P1-D4. Write-ahead log

Amended by P1-A15 after an EGM review before implementation; where the two differ, P1-A15 and
[the format specification](../format/wal.md) are right.

- **Segments:** `wal/<16 hex digits>.wal`, 64 MiB, created ahead of use with `allocate`,
  zeroed, fsynced, with `sync_dir("wal")`, so appending never changes file metadata. A 4 KiB
  segment header holds magic, format version, segment number, first LSN, cluster ID, a
  reserved 8-byte timeline (Phase 7 promotion), CRC32C. Records start at offset 4096.
- **LSN ↔ position:** LSN = segment number × (64 MiB − 4 KiB) + (offset − 4096).
- **Record header, 24 bytes**, plus 16 bytes when flag bit 1 is set (transaction fields,
  Phase 2):

  | Offset | Field | Size | Meaning |
  | --- | --- | --- | --- |
  | 0 | `len` | 4 | total length, multiple of 8, ≥ 24 |
  | 4 | `crc` | 4 | CRC32C over the record's start LSN (8 bytes, not stored), then bytes 0..4 and 8..len |
  | 8 | `prev_crc` | 4 | `crc` of the previous record in the log |
  | 12 | `durable_back` | 4 | (start LSN − the durable LSN when the flusher wrote the record) / 8, saturating |
  | 16 | `rm` | 1 | resource manager |
  | 17 | `kind` | 1 | operation |
  | 18 | `flags` | 2 | bit 0: ends an atomic group; bit 1: transaction fields follow; bit 2: contains full page images |
  | 20 | `space` | 4 | page space (0 = main); reserved for Phase 6 branches (D M9) |
  | 24 | `txn`, `prev` | 16 | only with flag bit 1 (Phase 2) |

- **Atomic groups** (D B4, I 6, Z 1): every logical operation (a B+tree split cascade, a row
  insert with its index entries, an allocation) is a contiguous group of records whose last
  record has flag bit 0. Redo applies a group only when it is complete. An operation is
  **acknowledged** when the end LSN of its group is durable.
- **Appending** (second review B1): before latching, an operation takes WAL buffer *credit*
  for its group's maximum size (`wal.credit(n).await`); credit is space, not a position.
  Inside the synchronous latched section (P1-D7) each record is appended: the LSN is assigned
  then, so LSN order equals the order pages change, and the append returns the LSN that the
  page's `page_lsn` takes. Unused credit is returned when the section ends.
- **Record and group sizes** (second review M7): each record changes one page, so a record is
  at most 32 KiB (a full image plus the change). A group's credit is computed in the prepare
  phase from the current height of every tree the operation touches (a split cascade changes
  at most two pages per level plus a new root and its mapping pages, each possibly imaged) and
  re-checked in the apply phase; if a tree grew in between, the operation restarts. The WAL
  buffer has a fixed limit (P1-A17).
- **The flusher stamps records** (second review B2a): `durable_back`, `prev_crc` and `crc` are
  filled in when the flusher writes a batch, not at append. It writes batch N+1 only after
  batch N is durable, so every record in N+1 claims at least the end of N.
- **The durable LSN advances only to group ends** (second review M1), so a page is never
  written while the group that changed it is incomplete on disk.
- **No rewrite of durable bytes** (D M10, second review M8): each flush is padded with a
  filler record to the next 4 KiB boundary (to the boundary after it when fewer than 24 bytes
  remain, since a filler needs a header). `O_DIRECT` writes whole blocks anyway, so this
  costs log space only, and no device sector-atomicity assumption is needed.
- **Segment end:** a record never crosses a segment end; the rest of the segment is closed with
  a filler record, and the reader continues in the next segment (second review M2). When fewer
  than 32 bytes remain in a segment (P1-A15), no filler is written and the reader moves on to the next
  segment; a flush padding to that point needs no filler either.
- **First record after recovery** (second review M4, M8): an end-of-recovery record carrying
  a random 64-bit nonce, so no later record can be byte-identical to a stale one at the same
  LSN. It is written at open, before any page is written or any durable LSN is published: the
  4 KiB block holding the stopping point is rewritten from the bytes read off disk with the
  record appended and padded, then fsynced. This is the only rewrite of a written block, and
  it is safe: the bytes after the last fsync of the previous run were never acknowledged, and
  the fsync makes the records redo relied on durable before redone pages can be flushed.
- **End of log and corruption** (D B2, B3, I 19, I 20):
  - Reading stops at the first record that fails: `len` out of bounds (below 24, not a
    multiple of 8, above 32 KiB, past the segment end), CRC mismatch, or
    `prev_crc` not equal to the previous record's `crc`. The chain makes a stale record from
    before an earlier crash unacceptable even at the same LSN.
  - Then recovery looks ahead, through the rest of that segment and **the records of every
    later segment** (second review B2b), for any record with a valid own CRC whose durable
    claim (start LSN − 8 × `durable_back`) is above the stopping point. Such a record proves
    the bytes at the stopping point were once durable: the database refuses to open with
    `XX001`. Otherwise the stopping point is a torn tail of unacknowledged records. The scan
    tries 8-byte offsets until it finds a valid record and then follows `len` (second review
    M2b).
  - An incomplete group followed by further valid records is corruption: groups are written
    whole into the buffer, so only the tail can hold an incomplete one.
  - Also refused: an end of log below the checkpoint record, or a page met during redo whose
    `page_lsn` is above the end of log.
  - Out of scope (an invariant, I 20): a lost write of the last durable batch with nothing
    after it is indistinguishable from a clean tail.
- **Group commit:** one flusher task writes the buffer in 4 KiB-aligned blocks with `O_DIRECT`
  and calls `fsync`, then publishes the durable LSN and wakes waiters. Short writes are
  retried.
- **Failures are fatal** (D M4, C 11): an error from `write_at` or `fsync` on the WAL or the
  page file stops the engine (no durable LSN is published past it) and the next start runs
  recovery. `fsync` is never retried. Disk full (`SysError::NoSpace`) while creating a
  segment or growing the page file makes the engine refuse writes (`53100`) and stay readable.
- **Old segments are deleted, not recycled** (P1-A8): a segment wholly below the older
  manifest copy's redo LSN is removed (I 4), and new segments are preallocated in the
  background. `fsync` is used everywhere; the `Disk` trait has no `fdatasync` (C 1).

## P1-D5. Manifest

*Replaced by P1-A18.*

- **`MANIFEST.a` and `MANIFEST.b`, 4 KiB each:** magic, format version, cluster ID (128-bit,
  random at creation), sequence number, page and segment size, WAL timeline, checkpoint record LSN,
  its end and its CRC (P1-A15), redo LSN,
  mapping root slot, next logical page ID, file high-water mark, CRC32C.
- **Update:** overwrite the copy with the lower sequence number with the next sequence number,
  `fsync`. **Open:** use the valid copy with the higher sequence; if its WAL from the redo LSN
  is not contiguous (segment numbers, first LSNs, cluster ID), refuse (D M3). Because WAL and
  slots are kept until the *older* copy's redo LSN passes, a lost or torn write of the newer
  copy is tolerated: the older copy still finds all its WAL (I 4).
- **Creation:** write the page file header and the first WAL segment, fsync them,
  `sync_dir("pages")` and `sync_dir("wal")`; write both manifests under temporary names,
  fsync, rename, `sync_dir("")`. On open, a directory with neither manifest but leftover
  temporary files is an interrupted creation: the files are removed and creation restarts. A
  directory with one manifest is opened from that copy (C 12).

## P1-D6. Recovery v1 and checkpoints

- **No undo pass in Phase 1:** atomic groups make every logged operation all-or-nothing.
- **Redo is physiological and idempotent** under the LSN convention of P1-D2.
- **Checkpoint** (D B1, B5, I 1, I 5):
  1. R = the WAL insert position now (taken under the append lock, so every record after it
     has a start LSN of at least R). From this moment, the first modification of a page whose
     `page_lsn <= R` logs the page's full image first.
  2. Flush every page that was dirty at R (not stopping writers), then `fsync` `main.db`.
  3. Append the checkpoint record (R, next page ID, high-water mark, mapping root; a versioned
     list of per-resource-manager sections, so Phase 2 adds active transactions and Phase 3
     delete bitmaps) and make the WAL durable.
  4. Write and fsync the manifest, with the checkpoint record's end and CRC (P1-A15).
  5. Delete segments below the older manifest copy's redo LSN.
- **Analysis** reads from R (second review M3), not from the checkpoint record, to the end of
  the log; the checkpoint record's fields are those at the moment it is appended. It collects complete
  groups, the pages re-initialised or imaged in the range, and the next page ID and
  high-water mark. **Redo** replays complete groups from R, first growing the page file to the
  high-water mark if a crash lost an `allocate`.
- **Interval:** a checkpoint every 1 GiB of WAL or 5 minutes, configurable
  (`checkpoint.wal_bytes`, `checkpoint.interval`, which needs a duration parser in the config,
  C 7). No rate limit in Phase 1.

## P1-D7. Buffer manager (unsafe, S4)

Changed by P1-A19: one thread, no `unsafe`, no latches in Phase 1.

- **Split by thread-safety** (C 2): a `Sync` core (frames, latch words, page table, clock
  hand) with no `Env` inside it, tested by shuttle, loom and Miri; and an I/O part generic over
  `E: Env`, owned by the worker, which does the reads and writes. Phase 1 has one worker; in
  Phase 3 each worker gets its own I/O part and opens its own `FileId`s.
- **Frames** come in 2 MiB chunks (128 frames), each covered by one `MemoryReservation`, so a
  page miss does not touch the budget (I 16). Phase 1 grows the pool up to its share of
  `memory_limit` and does not shrink it (P1-A9).
- **Latch per frame:** one 64-bit word: exclusive bit, 15-bit shared count, 48-bit version.
- **Readers take shared latches** (P1-A2). Optimistic reads with plain loads under a version
  check are a data race in Rust's memory model; atomic-load readers would need atomic-store
  writers and epoch reclamation of frames (D M7). Both are measured in Phase 3 (P1-A2).
- **Access is closure-scoped** (D M7, C 9): `pool.with_read(&pin, |page: &Page| ..)` and
  `pool.with_write(&pins, |pages: &mut [PageMut], log: &mut GroupWriter| ..)` take synchronous
  closures, so a latch can never be held across an `.await`. A panic inside a closure aborts
  the process (rule C4, `panic = abort`). `Page` exposes typed accessors (`u16_at`, `u64_at`,
  `bytes_at` compare and copy-out), not `&[u8]`, so Phase 3 can change how page memory is read
  without changing callers (I 15).
- **Two-phase operations** (Z 5, second review B3). Every change is:
  1. *Prepare (async):* pin every page the operation may touch (`pool.pin(id).await`; all
     I/O happens here, never under a latch), reserve frames for new pages, take WAL credit,
     grow the page file if needed.
  2. *Apply (synchronous, one `with_write`):* latch all pinned pages in a fixed order
     (tree top-down, then left to right, then mapping pages), re-check everything the
     prepare phase assumed (versions, free space, uniqueness), then either append the whole
     group and change the pages, or change nothing, release, and restart from step 1.
  Reads use the same shape with shared latches. A descent learns child IDs by latching a
  parent, reading, releasing and pinning the child; versions detect changes in between.
- **I/O ownership** (C 10, C 11): a read moves the frame's `AlignedBuf` into `read_at` while
  the frame is `Loading` (other pinners wait). Write-back copies the page under a shared latch
  into a write buffer from a small pool, checksums the copy and writes it; one write per frame
  is in flight, and a frame being written is not read from disk. When the write completes, the
  frame is marked clean only if its version is unchanged since the copy (second review M6).
- **WAL-before-data:** `columnite-buffer` depends on `columnite-wal` (an allowed L1 → L1 edge,
  no cycle) and waits for the durable LSN before writing a page (C 13).

## P1-D8. B+tree

- **Node layout:** page header; node header (level, right sibling, low and high fence key
  offsets); slot array of 2-byte offsets; entries growing from the end of the body. No prefix truncation in
  Phase 1 (P1-A10).
- **Size limits** (D M5, I 10): an entry (key and value) is at most 2 KiB, fence keys are
  separators no longer than a key, so a node always holds at least four entries. Longer keys
  are an error in Phase 1 (P1-A3).
- **Latching** (D M6, I 8): top-down only. A descent takes shared latches; at the leaf it
  takes the leaf exclusively. A split needs the parent: the operation releases everything and
  restarts from the root, taking exclusive latches from the highest node that may split
  (restart with exclusive coupling). Sibling latches are taken left to right.
- **Splits** are one atomic group including the parents, a new root and the mapping changes.
  **Merges are deferred** (P1-A10); underfull nodes are allowed and accepted by `check`.
- **Range scans** follow right-sibling links. **Bulk loading is deferred** (P1-A10): the
  billion-key gate loads through ordinary inserts in key order.

## P1-D9. `columnite-types` v1 and key encoding

- **Types:** boolean, int2, int4, int8, float4, float8, text, bytea, date, timestamp,
  timestamptz, uuid; numeric in Phase 2. `Datum` is an enum over them plus null.
- **Order-preserving encoding** (compared with `memcmp`): a leading null-marker byte (nulls
  last); integers big-endian with the sign bit flipped; floats with the IEEE total-order
  transform after canonicalising -0.0 to +0.0 and every NaN to one NaN, which sorts last;
  text and bytea with 0x00 escaped as 0x00 0xFF and terminated by 0x00 0x00; descending
  columns invert every byte. Text compares bytewise (`C` collation) in Phase 1.
- Property tests: encoding preserves each type's order; decoding returns the canonical value.
- **Keys and prefixes (review 9A):** `encode` takes exactly one value per column, since its
  result is stored with a RowId behind it; a key with fewer values would sort and match as a
  different key. Searches use `encode_prefix`, which takes the first columns. `KeyError` has
  no SQLSTATE: only the caller knows the index and page of a damaged key, and it reports the
  error with them (P1-D1).
- **Review 9B:** the fuzz target `key` decodes any bytes for one to five columns of any type and
  direction, and checks that what is accepted encodes to the same bytes and leaves a row ID of
  exactly eight bytes. It catches a decoder that accepts a descending minus zero within seconds.

## P1-D10. Hot row page (PAX)

- **Layout:** page header; schema version; column directory; per row a slot byte (live,
  deleted; bit 7 reserved for "has versions", Phase 2); per column a null bitmap and an array
  of fixed-width values, each array 8-byte aligned (I 14); variable-length values in an area
  growing from the end of the body, referenced by (offset, length).
- **Capacity** is computed from the schema when the page is created; rows never move within a
  page.
- **Growth** (Z 6.5): an update that does not fit compacts the variable area; if it still does
  not fit, the update becomes delete plus insert with a new RowId and the indexes are updated,
  in one atomic group, the same rule the architecture uses for cold rows.
- **Values over 2 KiB are an error in Phase 1** (P1-A11); overflow pages come later.

## P1-D11. System root, row ID tree and table skeleton

- **System root page** (logical page 1, Z 6.1): the list of tables with their row ID tree
  root, index roots and next RowId. Phase 2's catalog starts from it.
- **Row ID tree:** a B+tree keyed by the first RowId of a range; value: a target tag (1 = hot
  page; 2 = cold block, Phase 3), the target, and the row count (Z 6.2).
- **Indexes, the primary key included, are keyed by `encode(key) || RowId`** (D M8); the
  value is 8 bytes reserved for the last-seen page hint. Uniqueness is checked by a probe on
  the key prefix inside the apply phase, under the exclusive latches of the target leaf and,
  at a leaf boundary, its neighbour, so two inserts cannot both pass (second review M5). Keys
  containing a null never conflict. At most 16 indexes per table in Phase 1.
- **Table API without transactions:** `insert`, `get`, `update`, `delete`, `scan`; every
  operation is one atomic group and is acknowledged when its group is durable. Index access
  uses static dispatch (C10).

## P1-D12. Verification

- **Fault oracle** (Z 2, Phase 0 design #14):

  | File | Fault | Required behaviour |
  | --- | --- | --- |
  | page file | torn write at crash | tolerated: repaired from a full page image |
  | page file | bit rot, misdirected write | detected (`XX001`) or repaired by redo; never returned as data |
  | page file | lost write after fsync | out of scope in Phase 1 (P1-A7) |
  | WAL | torn tail | tolerated: unacknowledged records dropped |
  | WAL | bit rot or lost write before a later durable record | detected (`XX001`) |
  | WAL | lost write of the last durable batch | out of scope (an invariant, P1-D4) |
  | manifest | torn, lost or misdirected write, read error or bit rot of one copy | tolerated: the other copy, or the misdirected one itself (P1-A18). A copy of another database, misdirected from there: detected (`XX001`), the error names both cluster IDs. If a file stays unreadable or cannot be written, the operator has to move it away. Out of scope: a lost write that reads hide until the power fails, followed by a torn one or during a creation; damage to one copy after a write of the other was cut off, until the next opening has succeeded |
  | any | fsync or write error | engine stops; recovery on restart |
  | any | disk full | writes refused; reads continue |

- **Checker:** after each crash and recovery, the state equals the reference model (an
  ordered map) after some prefix of operations that includes every acknowledged one; each
  operation is wholly present or absent; and the fault oracle above holds.
- **Workload per seed** (Z 7): at least 200 operations over 10,000 keys, at least one crash,
  faults drawn from the plan. The ten-million-seed gate runs as
  `cargo run --profile sim -p columnite-sim -- storage --seeds 10000000 --record testing/sim/regressions.txt`
  on the ADR 0018 large VM (the `sim` profile unwinds, so a panicking seed is recorded, D4).
- **Shrinking** of failing seeds (amendment A4), to the fewest rounds that still fail (P1-A27).
- **Shuttle** (added to ADR 0013, dev-only) and **loom** for the latch word, the page table
  and descent with splits, 10,000 iterations per scenario in CI; **Miri** for
  `columnite-buffer`. The CRC instructions' substitute is ADR 0019's differential test.
- **Tools:** decoders are pure functions over `&[u8]` exported by `columnite-wal` and
  `columnite-buffer`; `columnitectl dump-page`, `dump-wal` and `check` (checksums, tree
  invariants, unreachable pages) read a stopped database's files directly.

## P1-D13. Measurements and the gate

- Micro-benchmarks (criterion): B+tree search and insert, commit latency through group commit,
  page miss cost, and shared-latch contention with plain threads on the `Sync` core (I 15).
- **One billion keys** (Z 7): 16-byte keys, 8-byte values, inserted in ascending order with a
  1 GiB pool; verified by `columnitectl check`, a full scan against the expected count and
  checksum, and one million random lookups; on the ADR 0018 large VM.
- **Empty engine memory** against the 50 MB target with the rig's process-memory metric. The
  WAL buffer and the pool grow lazily. The target is resident memory, not the budget: since broad
  review B2 the log reserves its buffers and what its credit can grant when it opens, which
  counts against `memory.limit` but touches no page.

## P1-D14. Fields reserved for later phases

| Field | Where | For |
| --- | --- | --- |
| "shared" mapping flag | mapping entry | Phase 6 copy-on-write branches |
| expected `page_lsn` | mapping entry | lost-write detection |
| `space` | WAL record header | Phase 6 branches |
| timeline | WAL segment header | Phase 7 promotion |
| transaction fields | WAL record header (flag bit 1) | Phase 2 undo chain |
| "has versions" slot bit | hot row page | Phase 2 MVCC |
| cold block target tag | row ID tree value | Phase 3 freezer |
| page hint | index entry value | primary key lookups |
| per-resource-manager sections | checkpoint record | Phases 2 and 3 |
| bytes 16320..16384 | every page | Phase 7 encryption at rest |

## Phase 1 amendments (gate rule 2)

| # | Phase 1 item | Change | Where it goes |
| --- | --- | --- | --- |
| P1-A1 | runtime; 11 and gate: shuttle | One worker as in Phase 0; the pool is single-threaded, so shuttle has nothing to test yet (P1-A19) | Workers, shuttle and loom: Phase 3 |
| P1-A2 | 1, 5 optimistic latch and lock coupling | Shared latches and top-down coupling with restarts; optimistic reads measured in Phase 3 | Phase 3 |
| P1-A3 | 5 keys | Entries at most 2 KiB; longer keys are an error | With their first user |
| P1-A4 | 13 stream B | Not started: one maintainer | Phase 2 |
| P1-A5 | gate: one billion keys | Run on the ADR 0018 large VM | Phase 1 gate |
| P1-A6 | 2 free space | No page is freed in Phase 1; allocation from the high-water mark | With merges or the freezer |
| P1-A7 | (new) lost writes in the page file | Field reserved; detection deferred | Phase 3 hardening |
| P1-A8 | 3 segment recycling | Old segments deleted; new ones preallocated | When measured |
| P1-A9 | 1 elastic pool, D2 hard and reclaimable bytes, leases | Pool grows in chunks, does not shrink | Phase 3 (query memory) |
| P1-A10 | 5 prefix truncation, merge, bulk load | Deferred | Phase 3 |
| P1-A11 | 7 overflow pages | Values over 2 KiB are an error | Phase 2 |
| P1-A12 | 1 read-ahead; Phase 0 `uring` hand-offs (wake queue, `statx` alignment, restriction policy, `MSG_RING`, `TCP_NODELAY`; `openat2`: P1-A24) | Deferred | Phase 3 (workers, scans) |
| P1-A13 | (new, S4 review of the page format) a sealed page of another database, or of another slot holding the same logical page (copy-on-write branches), passed verification | The page checksum is seeded with the cluster ID and the slot (`docs/format/page.md`, Checksum). EGM review (`egm-design`, `egm-inventive-catalyst`, `egm-zoom-out`) chose this over a header tag (no bytes free) and over an opener check alone (misses a single foreign page). Recorded for later steps: the opener requires the cluster IDs of the manifest, the WAL segments and slot 0 to agree, and refuses a never-written slot 0 when a manifest exists (step 4); full page images are resealed at write-back, never copied verbatim (steps 3, 6); WAL record CRCs seeded with cluster ID and timeline is an open question (step 3); "restore as an independent database" mints a new ID and verifies, then reseals, every page (Phase 4); `check` diagnoses a failed checksum by its seed fingerprint (step 11) | Step 2 (done); the rest as listed |
| P1-A14 | (new, S4 lens B review of the page format) the wrong-slot guarantee of P1-A13 was false above 2^32: slots *s* and *s* XOR `0x105EC76F1` give every page the same checksum, and slots were 48 to 64 bits wide | Page slots are 1 to 2^32 − 1, as the type `columnite_base::id::Slot` (64 TiB per file, four times what the mapping addresses). EGM review (`egm-design`, `egm-inventive-catalyst`, `egm-zoom-out`, `egm-codebase-details`) chose this over a guarantee with an exception that every caller must know: no 32-bit checksum can tell more than 2^32 slots apart. Also from that review: only the magic, the format and the header CRC of slot 0 are frozen across formats; a new page type raises the file format; `PageError` is not an `SqlError`, so the reader must add file, slot and page ID. For later steps: the mapping root slot in the checkpoint record decodes through `Slot` (step 6; no longer in the manifest, P1-A18); the reader's error type, with a test of its message (step 5); slot exhaustion as `53100` (step 7) | Step 2 (done); the rest as listed |
| P1-A29 | gate item 1: ten million seeds | One million seeds of `storage`, the gate scenario, at the gate. Ten million is a rarer-failure bound (no failure in 10<sup>7</sup> clean seeds bounds its rate below about 3 in 10<sup>7</sup>, in 10<sup>6</sup> below about 3 in 10<sup>6</sup>, at 95 %), not a different test, and costs about 5.5 hours on the development machine; every failure found in Phase 1 showed within 10,000 seeds. The maintainer's decision (2026-12-14): the gates of Phases 2 and 3 that ask for ten million seeds take one million as well | Ten million seeds of every gate scenario once all phases are done, before the first release |

### P1-A15. The write-ahead log, reviewed before implementation

Four EGM reviewers (`egm-design`, `egm-inventive-catalyst`, `egm-zoom-out`,
`egm-implementation-readiness`) read a draft of [`docs/format/wal.md`](../format/wal.md) against
P1-D4 and the code. All four rejected the same credit rule; three independently found the two
names of a position near a segment's end. Decided:

**Format and reading (step 3a):**

- The segment size is a parameter, stored in every segment header: 64 MiB in real databases, from
  128 KiB in the simulator, which cannot zero 64 MiB per crash in ten million runs. There is no
  configuration key.
- **The manifest holds the checkpoint record's end and CRC** (S4 lens A, confirmed by
  `egm-design`). The link of the first record at the redo LSN cannot be checked. If the device lost
  the write there, an intact block of an earlier run in its place was accepted, and an acknowledged
  batch after it was dropped silently. Each CRC covers the link before it, so the one at the end
  verifies everything from the redo LSN on. Storing the link expected at the redo LSN would also
  have worked, but would not prove that the record at the end is the checkpoint. The writer (3b)
  must return that record's own CRC; the manifest decoder (step 4) must refuse an end at or below
  the redo LSN, except in a new database, positions that are not normal, and timeline 0. Recovery
  (step 6) must refuse resource managers and kinds it does not know.
- `durable_back` is exact or the writer stops. P1-D4 said "saturating", which would claim too much
  and make a healthy log look corrupt.
- Record checksums are seeded with the cluster ID and the timeline (the open question of P1-A13).
- **Normal positions:** where fewer than 32 bytes are left in a segment, the position *is* the
  start of the next segment. Otherwise an ordinary crash there is reported as corruption. The
  limit was 24 bytes at first. The 32-byte open record then needed a filler before it, which was
  the same in every opening, and if the device lost a write, the open record of an interrupted
  opening was accepted after it and an acknowledged batch was dropped (S4 lens A, follow-up).
- Segments are numbered from 1, so LSN 0 is never a position. They are created under a temporary
  name, so a `.wal` file with a bad header is always corruption.
- The log ends at the end of the last complete group, not at the last valid record.
- An intact record that breaks a rule of the format is corruption, not the end of the log.
- The look-ahead tries every 8-byte position; it does not follow `len`.

**Writing and opening (step 3b;** the rules for credit, the buffer limit and the reserve are
replaced by P1-A17, which keeps their reasons**):**

- **Credit counts log space as well as buffer space:** a request of *n* bytes is charged *n* +
  4,112 (the worst padding of one flush), and a segment counts as its size − 4 KiB − 32 KiB (the
  worst filler at its end). Segments are created until the first waiting request fits. The draft's
  fixed margin would never have granted credit in the simulator and was no bound in production.
- The buffer limit is fixed (16 MiB, a parameter). A larger request is granted alone, when no
  other credit is outstanding, until step 8 derives the largest group from the tree heights.
- **A reserve** of log space (64 KiB) is kept for checkpoint and open records. Otherwise a disk
  filled by the log could never be freed, because freeing segments takes a checkpoint.
- "Disk full" while creating a `.tmp` segment is reported as `53100` and can be retried: the space
  is allocated first, and the file is closed and removed on failure. Every error on a `.wal` file
  stops the log.
- **Opening** syncs `wal/` (a rename without its sync can still be undone by a power failure),
  writes the last batch again before it fsyncs (an fsync after a failed one proves nothing), and
  keeps segments down to the older manifest copy's redo LSN.
- The simulator gets a process kill without power loss. Without it neither of the two previous
  defects can be found.
- The fault oracle accepts the loss of the last durable batch for bit rot and misdirected writes in
  the WAL as well, which P1-D12 listed only for lost writes.
- A checkpoint is taken at clean shutdown and when the database becomes idle (step 6), so that the
  undetectable loss of the last batch is limited to a database that is being written to. An extra
  log record for this was considered and rejected: it would only move the gap to itself.

Step 3 becomes several pull requests: 3a, and the three of 3b listed in P1-A17.

### P1-A16. 64 reserved bytes at the end of every page

ADR 0020 decided the place, the size and the cost. The rules are in `docs/format/page.md`, Reserved
bytes. Decided here, reviewed by `egm-design`, `egm-inventive-catalyst`, `egm-zoom-out` and
`egm-codebase-details` (no blocker; their findings are folded in):

- **A set byte is corruption (`XX001`), even if the checksum holds.** Nothing that writes format 1
  sets one, so it is a writer's defect, not a newer format. What the file format fixes (reserved
  bytes, type, owner) is checked before the type's own format, so such a defect is never reported
  as a newer release; nor is format 0, which was never issued (S4 review, lens B). The check of the
  reserved bytes is a function of its own, so that `dump-page` still shows the header of a page
  that fails it.
- **Page types use the constant `page::BODY`** (32..16320), not `PAGE_SIZE`; "the end" in P1-D8
  and P1-D10 is the end of the body. A mapping page has (16320 − 32) / 16 = 1,018 entries and no
  byte left over, so whatever else a node needs goes into the common header or the page ID. Four
  B+tree entries of 2 KiB, two fence keys and the node header still take less than 13 KiB.
- **`PageCodec::seal` panics if one is set, as the last line of defence.** It keeps the page in the
  file intact, but by then the change may be durable in the log: a defect in a page layout would
  set the byte again in redo, and the database would stop at every start until a release with the
  fix replays the log. Sealing the page or clearing the bytes would lose data instead.

So the defect has to be stopped before it is logged. Duties of later steps:

- **Step 3b:** the WAL reader treats format 0 as corruption too, for the same reason.
- **Step 3b and 5:** the flusher sees a group only after the `with_write` closure has returned. A
  panic in the closure (P1-D7) then comes before the change is durable, and a restart is clean.
  Today one worker and synchronous closures give this; with more workers (Phase 3) it must be kept.
- **Step 5:** `PageMut` writes only inside `BODY`, with typed setters for the header, and gives out
  no `&mut [u8]` of the page. Page code then cannot write the reserve.
- **Step 6:** a full page image is checked before it is logged; a set byte there is a broken
  invariant, and the process stops (rule C4) before the group can reach the flusher. Redo refuses
  an image with a set byte, which could otherwise bring the defect back over a page that a fixed
  release had replayed correctly, and checks the offsets in a record before it uses them. In redo
  both are `XX001` with the LSN and the page, without a panic.
- **Step 7:** three levels of the mapping address 1,018³ ≈ 1.05 × 10⁹ pages, fewer than there are
  slots. A page ID beyond that is handled like a full disk (`53100`).
- **Phase 7:** encrypting a page, or changing its key, rewrites it without a logical change, and
  still needs protection against a torn write. Whether a decrypted frame has zeros in the reserve
  is decided there.

### P1-A17. The WAL writer (step 3b)

P1-D4, P1-A15 and `docs/format/wal.md` fix what the writer must guarantee. This note fixes how.
Reviewed before any code by `egm-design`, `egm-inventive-catalyst`, `egm-zoom-out` and
`egm-implementation-readiness`; the first draft lacked a checkpoint record kind, the creation of a
log and a sound rule for a full disk, and all their major findings are folded in.

The log runs on one worker in Phase 1 (P1-A1): its state is an `Rc<RefCell<…>>`, and no borrow is
held across an `.await`.

```mermaid
flowchart LR
    OP["operation"] -- "1 credit(n).await" --> C["credit"]
    OP -- "2 build a group, finish (synchronous)" --> B["log buffer"]
    B -- "3 cut" --> F["flusher task"]
    F -- "4 stamp, write, fsync" --> S["segment files"]
    F -- "5 publish the durable LSN" --> W["wait_durable(lsn)"]
    M["segment task"] -- "creates and removes segments" --> S
    M -- "headroom" --> C
```

| Module | I/O | Contents |
| --- | --- | --- |
| `buffer` | no | positions, placing a group, segment-end fillers, cutting a batch, stamping |
| `credit` | no | the space rules and the queue of requests |
| `files` | yes | create a segment, write all of a buffer, list, remove |
| `open` | yes | create a log, opening steps 1 to 7, the second read |
| `writer` | yes | `Wal<E>`: the flusher task, the segment task, waiting, stopping |

#### Interface

```rust
create(&env, log_id, &budget).await?;            // segment 1; `wal/` exists (step 4 makes it)
let opening = Opening::start(env, config, anchor, k, &mut analysis).await?; // steps 1 to 7
opening.end();                                   // E, for "page_lsn above the end of the log"
opening.durable();                               // for page writes during redo
let mut replay = opening.replay()?;              // the second read
while let Some(groups) = replay.next().await? {} // one segment's groups; redo awaits in between
let wal = opening.into_wal();                    // only now can anything be appended

let credit = wal.credit(max_bytes).await?;
let mut group = wal.begin(credit)?;              // an error here has changed nothing
let first = group.append(header, &body)?;        // index of the record in the group
let ends = group.finish();                       // ends.of(first): normal end, the `page_lsn`
wal.wait_durable(ends.last()).await?;            // acknowledged

let r = wal.insert_position();                   // R
let m = wal.checkpoint(|| body).await?;          // durable: its end M and its own checksum C
wal.remove_below(k).await?;                      // after the manifest is durable
wal.durable(); wal.space_short().await?; wal.stop(operation, file, cause); wal.close().await?;
```

`config` holds the log's identity, *L* and the memory budget. `max_bytes` counts the records with
their headers. `create` is called only while no manifest exists; it first removes a `.tmp` file or
a segment 1 left over from an interrupted creation.

`WalError` is cloneable: stopped (operation, file, cause), closed, disk full (`53100`), out of
memory (`53200`), request too large, corrupt log (`LogError`).

#### Groups

- **A group is built apart from the log and placed by `finish`**, in one synchronous step that
  assigns the positions, adds segment-end fillers and sets the group-end flag on the last record.
  An unfinished group is never in the log buffer, so the flusher cannot see one (the duty from
  P1-A16), and a group dropped before `finish` leaves no trace there. With several workers (Phase
  3) the log is locked only while a group is placed, not while page images are copied.
- Page code does not see LSNs. The buffer manager calls `finish` after its `with_write` closure has
  returned and sets each `page_lsn` before it releases the latches (amends P1-D4, "Appending").
  With several workers the decision to log a full image must hold until the group is placed: if a
  checkpoint took *R* in between, the group is built again. One worker rules this out.
- There is no `.await` between `begin` and `finish`; otherwise `close` could end the flusher in
  between, and the group would never become durable.
- A group without records, or with more bytes than its credit, stops the process (rule C4). A
  record above 32 KiB is an error of `append`.

#### Flusher

It writes as soon as the buffer holds a group and no batch is in flight. What arrives during a
write forms the next batch; there is no commit delay and no size threshold.

1. *Cut* (synchronous): add the padding and take the bytes. The batch starts at a block boundary.
2. For each piece of at most 1 MiB: stamp the records that start in it, each as a whole, copy the
   piece into an aligned buffer, write. The durable LSN cannot change while the batch is in flight,
   so every record gets the same one. Stamping by the piece keeps the worker free: 16 MiB at once
   would hold it for about 1.5 ms.
3. Fsync every segment touched, publish the durable LSN, wake the waiters up to it.

A short write continues from the last whole 4 KiB block; a write of 0 bytes is an I/O error.

#### Space

*L* is the buffer limit (16 MiB; a parameter, 64 KiB to 1 GiB). *V* is the reserve, 144 KiB. A
request for *n* bytes is charged *n* + 4,112 until its group is placed.

*cut_end* is the position at which the log would continue if a batch were cut now. The **headroom**
*H* is the log space that surely can be used from there: *S* − 4 KiB − 32 KiB for each segment
ready after the current one, plus what is left of the current one less 32 KiB (not below 0). If the
segment at *cut_end* does not exist, *H* is 0.

- **Ordinary request:** granted if *H* ≥ *L* + *V*, and its charge, the other outstanding charges
  and the bytes not yet durable up to *cut_end* are together at most *L*. A charge above *L* is
  refused as too large (amends P1-A15, "granted alone"); step 8 derives the largest group and sets
  *L*.
- **Checkpoint record:** one at a time, outside the queue, granted if *H* less all outstanding
  charges covers its charge. If only the outstanding charges are in the way, it waits until they
  are placed. If *H* alone does not cover it, it causes one attempt to create a segment; if that
  fails for lack of space, it fails with `53100`, and a shutdown goes on without a checkpoint. Its body is at
  most 8 KiB, and the closure builds it at the moment it is placed, so that its fields are current
  (P1-D6).
- **Why it holds:** placing a group moves *cut_end* by at most its charge, besides the fillers that
  *H* already leaves out; cutting does not move it. Ordinary charges are at most *L*, so *H* less
  all charges never falls below what the reserve still owes to checkpoints. A property test
  compares this with a model that really places and cuts.
- *L* bounds the buffer softly: segment-end fillers are not charged. A checkpoint may go past *L*,
  but only by itself: one still being placed counts (review 3B).
- The queue is first in, first out, so a large request is not overtaken. It is looked at again
  after every publication, return, new segment, removal and failure. Dropping a waiting future,
  also one already granted but not polled, returns everything.
- **Rule for callers:** credit is the last thing taken before the synchronous part (P1-D7). Nobody
  awaits `credit` or `checkpoint` while holding credit; that could deadlock.
- An open log keeps 2 MiB reserved for its I/O: a piece of a batch, and the zeros of a new segment.
  `close` gives all memory back.
- **Its two record buffers** (the one being filled, and the batch in flight or the spare that the
  next batch reuses) are allocated and reserved once, from the opening on, at the most one batch
  can hold: *L*, one checkpoint, a block of prefix, and for each segment end a batch can cross a
  filler and the 24 bytes skipped there (`batch_capacity`). Placing never grows them, which the
  writer checks in debug builds. 2 × that capacity is charged for the life of the log; untouched
  pages are not resident (review 3B, EGM below).
- The memory for a group is reserved from the budget at the grant, and the group is allocated at
  that size, so it never grows. If that fails, the request fails with `53200`.
- **EGM review of the record buffers** (review 3B). `egm-design`, `egm-inventive-catalyst`,
  `egm-zoom-out` and `egm-codebase-details` read a note with four options: fixed buffers, counting
  capacities, no spare with exact growth, and a bounded spare. Three chose fixed buffers; the
  inventive catalyst preferred growing inside the grant, which keeps the cost lower when idle but
  ties the credit to the buffer's internals. Adopted from all: two buffers live, not three; the
  bound includes fillers and a checkpoint past *L*, which the credit now limits to one; groups are
  allocated at their size. Rejected: counting capacities after placing (allocates before reserving,
  M6) and exact growth (a copy for every grant on the commit path).

#### Segments

One task does all creations and removals, one at a time, so that a dropped `remove_below` or
`credit` future never drops an operation that must complete.

- It keeps *H* ≥ *L* + *V* after the current segment is full: ⌈(*L* + *V*) / usable size⌉ spare
  segments, one in real databases. The segment at *cut_end* comes first if it is missing.
- **Disk full** (`NoSpace` before the rename): the `.tmp` file is closed and removed, the log is
  marked full, and every ordinary request that waits for log space and was made before the attempt
  ended fails with `53100`. A later request that finds too little log space, now or when its turn
  comes, clears the mark and causes one new attempt first. A removal clears the mark too. Every
  other error stops the log. If no segment number is left (positions are 64 bits), that counts as a
  full disk as well.
- Removal never touches the last existing segment, whatever position it is given. It goes from the
  lowest number up, closes the file first (an open file keeps its space), and ends with one
  `sync_dir`.
- **The reserve** pays for what frees space. Segments go only below the *older* manifest copy's
  redo LSN, so that can take two checkpoints (2 × 12,328 bytes). Opening writes its block without
  credit. The reserve exists once an ordinary request was granted. Before that, if the disk fills
  while the log has only its first segment, what is left of that segment serves as the reserve;
  with segments below 168 KiB (tests only) the two checkpoints fit only after fewer than 25 openings
  (15 with 128 KiB, one more for every 4 KiB). It does no harm, because such a log has nothing to free. A periodic checkpoint
  that is granted together with the last ordinary request, with its *R* still in the old segment,
  frees nothing and uses the reserve too; the size allows for one.
- `space_short()` resolves, also right after opening, when the log is marked full *and* a whole
  segment lies below the one at *cut_end*. Step 6 then takes checkpoints until none is left. If the
  log has nothing to free, because something else filled the disk, no checkpoint is taken for space
  and the reserve is kept.
- A process that crashes in every round between its checkpoint record and the manifest uses up to
  16 KiB a round, so the reserve covers at least 7 such rounds, or 29 openings, before the two
  checkpoints that free space (6 or 26 if a checkpoint beside the last ordinary request used it
  too). Once the log space is used up, opening fails with `53100` until space is freed on the disk.

#### Stopping and closing

- The first error is kept, from the log itself or from `stop` (a page-file error, P1-D4). After it
  no I/O of the flusher is started, operations in flight are awaited, and nothing more is
  published. A creation or removal of segments that has begun is finished. All calls
  return it, except `wait_durable` for a position that is already durable.
- `close` refuses new credit and `begin`, fails waiting requests, writes what is in the buffer
  (unless stopped), waits for both tasks and closes the files. **A log may be opened again only
  after `close` has returned**, also after an error: an old write that lands later would destroy
  new data.
- Across processes the same holds for I/O that the kernel finishes after a process was killed. The
  opener requires that it is over. Step 4 has to ensure it, for the page file too. Candidate: an
  `flock`ed file registered in every ring, so that the lock lives as long as the ring's requests.
  It must be proven with `kill -9` over a delayed block device.

#### Opening

1. Remove `.tmp` files, sync `wal/`, read from *R* on and call `analysis` for each complete group.
   It may only collect: a later segment can still prove corruption.
2. After the reader's `finish`: rewrite and fsync (step 6 of `wal.md`).
3. Remove the segments below *K*. Not earlier, to keep the files if the log is corrupt; not later,
   because the next step may need their space.
4. Create the segment that *E* starts, if it does not exist.
5. Write and fsync the open record.

- Steps 2 and 5 write the bytes that were verified, not bytes read a second time, which could
  differ. (Bytes before *R* in the first block kept are not verified; only the older manifest copy
  needs them, and it would find a wrong read by the checksums.) So the reader gets `progress() -> LogEnd`: the end and the claim that `finish` would use
  if the log ended here, so without claims of an incomplete group. The opener keeps everything
  from the block of the larger of claim and *M* up to `keep_until()`: the end of the segment just
  read while the chain of records goes on, otherwise the end of the log. So a group that crosses
  segments stays whole, and spare segments after the end cost no memory.
- The memory is reserved from the budget: one segment, plus the bytes kept, plus the reader's copy
  of an open group. The reader copies what a group has in a segment only when the group goes on in
  the next one, in one step whose size is known, so it is reserved first. In a healthy log the bytes kept are up to 2 *L* plus the segment-end fillers,
  because the claim of the last batch counts only once its first group is complete, and the
  reader's copy is up to *L*. The opener reserves for the bytes that it really keeps, not by this
  estimate: with the small segments of the tests the fillers add much.
- `replay` reads from *R* again, with the open record as the anchor, so it fails if the second read
  differs from the first. It reports the groups up to *E*, the same as the first read: not the open
  record just written, nor anything that might follow it.
  Every error ends it for good. Nothing can be appended before `into_wal`.
- Existing segments after *E* are reused as they are (`wal.md`, Opening).
- `start` closes its files if it fails; `Opening::close` does so after a failed `replay`.
- These futures must be awaited to the end, like the disk operations they contain.

#### Format additions

There is no data yet, so the version stays 1. `rm` 0 gets `kind` 2, *checkpoint*: a group of its
own (`flags` exactly 1), with a body of at most 8 KiB that step 6 specifies. Anything else, or a
checkpoint inside a group, is corruption; `append` refuses `rm` 0. Format 0 becomes corruption
(P1-A16).

#### Verification

- **`SimEnv::kill`:** like `crash`, but names, completed writes and whatever is pending stay. Each
  sector of a write in flight, and each name change in flight, is applied or not. It clears a crash
  point that was reached, so a process can die in the middle of an I/O. A later `crash` can still
  lose what was pending. Name changes are therefore registered while in flight. The operation that
  reaches a crash point is itself never in flight, so scenarios also kill and crash at a random
  virtual time.
- **Scenario `wal`:** several tasks append groups of random sizes to 128 KiB segments with a small
  *L*, wait, take checkpoints and remove segments; the manifest is a value of the model. Rounds end
  in a crash, a kill, an error or `close`, some with several openings in a row or with a capacity
  limit. The groups found must be a prefix of those appended, byte for byte, with every
  acknowledged one; after a successful opening all groups found count as acknowledged. On a disk
  that was full, writes must work again after the model frees space through checkpoints.
  Some openings use the older manifest copy, as if the newer one were unreadable.
- **Fault oracle:** accepting *any* prefix after a fault in the WAL, as P1-D12's table does now,
  could hide a broken look-ahead. The scenario keeps the bytes of every batch, open records
  included, and judges by what the disk holds before each opening. Let *d* be the first sector from
  *M* on whose acknowledged bytes differ.
  - Every group wholly below *d* must be found.
  - Groups from *d* on may be missing silently only if no intact record on disk, of whatever age,
    claims more than the end found. Otherwise opening must fail with `XX001`. Without damage below
    the durable position it may do so only if an earlier loss was silent.
  - Every difference must be explained by an injected fault (lost write, bit rot, misdirected
    write). So `InjectedFault` gets the number of sectors and the place where a misdirected write
    landed; a fault on a `.tmp` file counts for the `.wal` file.
  - An opening that fails after it has cut the log at *d* may have overwritten what was behind. A
    silent loss that the rules above allow therefore counts from that opening on.
- **Deliberate bugs** prove the checker. They are made outside the writer, by an `Env` that
  swallows chosen fsyncs or rewrites; a false claim is a unit test of `buffer`.
- **Unit and property tests:** batches that end 0 to 32 bytes before a segment's end, with the next
  segment missing; groups over three segments; futures dropped before and after the grant; `close`
  during a write and during a creation; an error while every kind of waiter waits; `buffer` output
  equal to `testlog`'s.

#### Pull requests

P1-A15's step 3b becomes three: **3b-1** the simulator (kill, where writes land) and the removal of
the key `wal.segment_size`, without a format or `unsafe`, so without S4; **3b-2** the format
additions, the reader's accessor, `WalError`, `buffer` and `credit` (S4); **3b-3** `files`, `open`,
`writer`, the scenario and the oracle (S4).

#### Left for measurement at the gate

- `fsync` against `fdatasync` and `RWF_DSYNC`: segments are zeroed so that a commit changes no
  metadata, but `fsync` may still write the changed modification time (reopens C 1).
- Commit latency while a segment is zeroed. Reusing old segments instead needs its own analysis of
  stale records first.

### P1-A18. The manifest, creation and the directory lock (step 4)

Reviewed by five EGM reviewers (end of this section). Replaces P1-D5.

The manifest says which database this is and where its log has to be read from. Everything else
about a database is found through it. The symbols are those of `wal.md`: *R* is the redo LSN, *M*
the end of the checkpoint record and *C* its CRC; the three together are an *anchor*. *K* is the
position below which log segments may be removed. Copy *n* is the one with sequence *n*.

#### Format

`MANIFEST.a` and `MANIFEST.b`, 4 KiB each, little-endian:

| Offset | Size | Field | Value |
| --- | --- | --- | --- |
| 0 | 8 | magic | ASCII `CLMNMNFT` |
| 8 | 4 | format | 1 |
| 12 | 4 | page size | 16384 |
| 16 | 16 | cluster ID | random at creation |
| 32 | 4 | header checksum | CRC32C of bytes 0..32 |
| 36 | 4 | checkpoint CRC | *C* |
| 40 | 8 | sequence | 1 at creation, one more with every update |
| 48 | 8 | segment size | 64 MiB in real databases, smaller in the simulator |
| 56 | 8 | timeline | 1 |
| 64 | 8 | redo LSN | *R* |
| 72 | 8 | checkpoint end | *M* |
| 80 | 4012 | — | zero |
| 4092 | 4 | checksum | CRC32C of bytes 0..4092 |

- Bytes 0..12 and 32..36 keep their place and meaning in every later format of the manifest, so any
  release can tell a newer manifest from a damaged one.
- **The name of the file says nothing about the copy in it.** An update always goes to the file that
  does not hold the copy in use. If the device puts it on the other file, it is still an intact copy
  and the newest one.
- **Dropped from P1-D5:** mapping root, next logical page ID, high-water mark and the checkpoint
  record's own LSN. The checkpoint record holds the first three, and recovery always reads it,
  because the log reaches at least *M*. Two homes for a value need a rule for when they differ.
  Step 6 takes them from the record that ends at *M* and applies later changes in log order. *R* =
  *M* means that there is no checkpoint record yet: no mapping root, next page ID 1, high-water
  mark one slot.

#### Choosing a copy

The file is read and checked in this order: magic, header checksum, format, file length,
checksum, the other fields. The format comes before the length, since a newer format may have
another one. The result is one of three:

- **Valid.**
- **Unusable:** the file does not exist, the device cannot read it, or the magic, a checksum or the
  length is wrong. A torn, lost or interrupted update leaves this. "Cannot read" means `EIO`,
  `ENODATA`, `EILSEQ` and `EREMOTEIO`, which the backend reports as `SysError::Io`; every other
  error (`EACCES`, `EMFILE`) ends the opening and says nothing about the copy.
- **Refused:** the header checksum is right but the format is unknown, or all checksums are right but the
  page size, segment size, timeline, sequence, padding or anchor is impossible. No crash
  leaves this, so opening fails whatever the other copy says. An older release must not fall back and overwrite a newer one's
  manifest.

Two valid copies must agree in cluster ID, segment size and timeline, and the newer one must not
have the lower *R* or *M*; otherwise opening is refused. The one with the higher sequence is used, in
whichever file it is. **If the sequences are equal, the bytes must be too;** the one in
`.a` is used, and the first update goes to `.b`. Two
different copies with one number cannot come from a single fault, only from faults that reading back
did not show or from a file put back by hand. Opening is then refused before anything is written, and
the error gives file, sequence, *R* and *M* of both.

**The other copy is a fallback if it is older and the segment that holds its *R* exists.** Segments
are removed lowest first, so all later ones exist too, and it has its whole log whatever its number is.
(The file system must make changes of names durable in their order, as all accepted ones do.) A gap in
the numbers means that the device lost or misplaced an update; that is reported, but no reason to give
up a good copy. An older copy without that segment counts as unusable.

**The segment that holds the *R* of the copy in use must exist too;** otherwise opening is refused,
and there is no fallback to the older copy: its log would end early without a sign. The log's opening
finds the missing segment as well, but only after the other file has been overwritten. The error names
the copy, the segment and why the other copy was not used.

So a *misdirected* update needs no rule of its own. Copy 5, meant for `.a`, lands on `.b` and destroys
copy 4; `.a` still holds copy 3. Copy 5 is used, and copy 3 is the fallback or, if its log is gone,
replaced by a second copy 5.

A read that fails is tried once more. Otherwise one transient error on the newer copy would replace
it with the older anchor for good.

A copy that is not valid is reported to the caller with its reason, who logs it, before it is
overwritten.

#### Both copies are made good at every opening

The rule behind everything else: **a copy may be overwritten, and log segments may be removed, only
when the other copy is durable and has all its log.** After choosing copy *n*, and before the log
is opened:

1. **fsync the file of *n*, before any write.** A process that was killed between the write and the
   fsync of *n* leaves a copy that can be read but may vanish at the next power failure. If the device
   then puts one of the writes below on the wrong file, both copies would be in doubt at once.
2. **If the other copy is no fallback** (unusable, or also *n*): write *the same bytes* to the other
   file and fsync it. A missing file is created under its own name and its name synced,
   a wrong length is corrected; while it is incomplete it is merely still unusable.
3. Write the bytes of *n* again to its own file and fsync it, because the fsync of step 1 proves
   nothing if an earlier one failed.
4. **Read both files.** They must hold what they should; otherwise opening fails. A rewrite that landed
   on the fallback would leave a wrong idea of what the files hold, and of *K*.

**The limit of two copies:** while one is being written, only the other is good. If a crash or a kill
tears the write, and the good copy then rots or becomes unreadable before the next opening has
finished, no copy is left (`NoCopy`) and the database has to come from a backup.

Steps 2 and 3 also overwrite a copy with its own bytes. That is safe because a write that a power
failure tears leaves old or new data in every 512 bytes; the log relies on the same (`wal.md`). With
two copies *n* the order could not help: nobody knows which of them is durable.

So `open` returns with two durable copies, and *K* is the lower *R* of the two. The draft repaired
at the first checkpoint instead and set *K* = *R* at once. One transient read error, a kill and a
power failure then lost everything: the segments of the copy that could not be read were removed,
and the copy came back.

**A repair repeats a copy and never numbers one.** A file that cannot be read may still hold a copy
*n* + 1, so every number that a repair could choose might be taken. The same bytes can be written any
number of times, and if the device puts them on the file that holds *n*, nothing changes: reading back
fails, and the next opening finds what this one found. If the unreadable file held *n* + 1, its anchor
is given up for the older one, which has its whole log: a longer redo, no loss.

If the repair fails, opening fails and names the file. One that can never be written has to be moved
out of the data directory by the operator; the missing file is then created on other blocks. A disk
without 4 KiB for it is `53100`.

#### Update

`update(anchor)` writes *n* + 1 to the other file and fsyncs it. If the number has no successor, it
fails; only a forged file gets there. Segments below the new *K* are
removed after that.

- **First it reads copy *n* back.** If that is not what was written, the device has lost or misplaced
  the write, and *n* is written again, **fsynced** and read again before the other file is touched; if
  that fails or it is still wrong, the update fails. Otherwise one lost write and, a checkpoint later,
  an ordinary torn one would leave only *n* − 2, whose log is gone. Reading back without the fsync
  would prove nothing: the copy could vanish with the same power failure that tears *n* + 1. This
  costs one 4 KiB read per checkpoint. A device that goes on answering from its cache until the power
  fails is not found out; that case is out of scope (P1-D12).
- Neither *R* nor *M* may go down. This is checked before any I/O.
- `update` never creates a file and needs no space, so a checkpoint can free a full disk (P1-A17).
  Btrfs may write the change to new blocks and report a full disk; the update then fails like any
  other (S4 review, not tested).
- After an error, or if the future was dropped, no further update is accepted, and the caller stops
  the log. The next opening decides by what is on disk, after every write in flight has ended: in
  another process the lock sees to that, in the same one the caller has to wait.

#### Creation

P1-D5 recognised an interrupted creation by its temporary files. That is not safe: `wal::create`
removes segment 1, and a small database that lost its manifests looks the same. Creation therefore
starts with a mark and ends by consuming it:

1. Create `MANIFEST.new`, empty, and sync the root.
2. Create `wal/` and `pages/` and sync the root. Create segment 1 (`wal::create`) and
   `pages/main.db`, 16 KiB, with its file header; fsync it and sync `pages/`.
3. Write sequence 1 with the anchor of a new log to `MANIFEST.new`, fsync, read it back (a lost write
   would otherwise give a manifest that neither `open` nor `create` accepts), **rename it to
   `MANIFEST.a`**, sync the root. This is the commit, one atomic step, after which the mark does not
   exist any more.
4. Make both copies good, as at every opening. If this fails, the error says that the database
   exists; the next opening finishes the work. Out of scope: a write in step 3 whose loss reads hide,
   and a power failure before step 4 is done. The creation has not returned, so the operator can
   delete the directory.

| Found in the directory | `open` | `create` |
| --- | --- | --- |
| nothing (`lost+found` is ignored) | no database, `55000` | creates |
| `MANIFEST.new`, no manifest | interrupted creation, `55000` | starts again |
| `MANIFEST.a` or `.b` | opens | refuses, `55000` |
| `MANIFEST.new` and a manifest | refuses, `XX001` | refuses |
| `wal/` or `pages/` only | the manifests are lost, `XX001` | refuses |
| anything else | no database, `55000` | refuses: not empty |

- **`create` can answer "exists" for a database whose rename is not durable yet:** an attempt before was
  killed right after it. The opening that follows syncs the root.
- **Opening never creates,** and creation never opens. An empty directory may be a file system that
  was not mounted. The server's and the embedded API's way to ask for creation come with them.
- **Starting again** syncs the root first, so that the mark it found is durable. Then it lists all
  three directories and refuses, before it changes anything, if there is something that steps 1 to 3
  do not make. It keeps the mark and the directories, replaces the files, and goes on with step 2.
  The mark is never removed, only renamed.
- **It also refuses, with `XX001`, if `wal/` has a segment other than 1, or segment 1, or the `.tmp`
  file it is made in, has a non-zero byte anywhere after its header, or a header that is not zero and
  not that of a first segment of this format; or if `pages/main.db` is longer than its three slots,
  or its first slot is neither a header of this format nor never written (review 4B: a creation cut
  off leaves nothing else, so a file of another program is kept).** A directory in their place is
  refused as not empty, before anything is written. Every
  opening writes a record to segment 1 and every allocation grows the page file, so this is a
  database that was used. If the device lost the rename of step 3, the mark comes back after a
  power failure beside a full database. A file that can hold nothing (empty, or all zero) is
  replaced: nothing is lost. A mark that is a directory or longer than a manifest is not a mark,
  and the creation refuses before it writes anything (review 4A).
- The data directory itself is made by the operator, mode 0700: who may open it can also lock it. The
  server refuses another mode when it starts (the step that adds the server's start).

#### Opening a database

1. Take the lock (the backend, before any I/O).
2. Classify the directory; sync the root and `pages/`. A process killed between the rename and its
   sync leaves a database that would vanish at the next power failure, with everything committed in
   between. (`wal/` is synced by its own opening.)
3. Read both manifest copies and choose.
4. Check slot 0 of `main.db` (duty of P1-A13): a missing, short, never-written or damaged one is
   `XX001`, and so is another cluster ID. Nothing has been written up to here.
5. Make both copies good.
6. `wal::Opening::start` with the anchor and *K*. If it finds the log corrupt, opening is refused.
   There is no second attempt with the older copy: it needs a longer part of the same log.
7. Recovery (step 6 of the order of work), which also combines these calls.

`Manifests::open` does steps 2 to 5. Duty for step 6: the rule about fsync after a failed one
applies to `main.db` too. Redo must not trust a page that only looks current.

#### The directory lock

Two processes in one directory destroy it. The lock also has to outlive the process: the kernel can
finish a write after a process was killed, and it must not land after the next process has started
(P1-A17).

- `UringRuntime::new` takes `flock(LOCK_EX | LOCK_NB)` on the **data directory itself**. There is no
  lock file that could be copied, deleted or left over, and an empty directory stays empty.
- **The lock has a descriptor of its own,** owned by the ring and never used by a request. It is opened
  from the first one (`openat(root, ".")`), so that both are the same directory whatever happens to
  the path; `dup` would share the lock. With a shared descriptor the lock would last until the
  process ends if the ring fails while a request for a name is in flight, because its slot is leaked
  then.
- It is also **registered in the ring** before the restrictions are registered. `flock` belongs to the
  open file description, and the ring keeps its registered files until its last request has completed,
  also when the process is gone. Requests alone do not do this: they hold the file they write to, not
  the directory.
- **Only file systems known to be local are accepted:** ext4, XFS and Btrfs, and for tests and trials
  tmpfs and overlayfs, where data does not survive a reboot or the container. ext2 and ext3 are
  local but have no `fallocate`, which the log needs. tmpfs probably takes `O_DIRECT` only from Linux
  6.6 on; before that the first file cannot be opened. On NFS, SMB and
  9p an `flock` of a directory succeeds but only this machine knows of it, so two machines could use
  one directory. This is checked before the lock, and the error names the path, the type and the way
  out.
  - The type is the *name* in the mount table (`/proc/self/mountinfo`, by the mount ID of the
    descriptor), not the number from `fstatfs`: a 9p client passes on the number of the server's
    file system, which may be that of ext4. So `/proc` must be mounted, and in a `chroot` the
    directory or the new root must be a mount of its own, or the table does not show it.
  - A new entry needs a local file system on which the tests of the backend have passed. There is no
    switch to go around the list.
  - **`wal/` and `pages/` must be real directories on the same mount** as the root. Otherwise a link
    could put the log on NFS, or a copy of the directory could share its log. The sixth pull request
    makes the backend refuse links and other mounts below the root.
  - The server warns at every start on tmpfs and overlayfs (the step that adds the server's start).
- **Measured** on Linux 7.0.12 (aarch64, ext4), with a 4 MiB direct write slowed to 1 MB/s and the
  process killed 0.2 s after submitting it, three runs each:

  | Directory registered | Process gone | Lock free | Last byte on disk | Lock after the last byte |
  | --- | --- | --- | --- | --- |
  | yes | ≤ 1 ms | 3.85 to 3.90 s | 3.82 to 3.87 s | 30, 29 and 22 ms |
  | no | ≤ 1 ms | ≤ 1 ms | 3.81 to 3.82 s | 3.8 s too early |

  This is one kernel, one file system and one direct write. An `fsync` runs in a worker thread of the
  process: there the killed process itself stayed for 3.96 s, until the `fsync` was done, and the
  lock with it. For `fallocate` and requests for names the text rests on the kernel's design. The
  measurement becomes a nightly test that checks the order in every run. Cgroup throttling holds
  requests back before the device sees them, so a lock released between the device's start and end
  of a request would not be noticed.
- **A held lock is tried again** every 50 ms for 10 s before "already in use" is reported: the
  kernel releases a ring some time after the process is gone, and a supervisor restarts at once.
- **A clean shutdown unlocks explicitly** once every ring has drained. If one has not, its descriptor
  is only closed, and the kernel releases the lock when the last request of the ring is done. After
  that no operation may start through an old handle, also not the `ftruncate` that bypasses the ring
  on older kernels.
- Several workers need one shared descriptor; the constructor for that comes with them. A child
  process that is forked without `exec` would keep the lock, so there are none.
- Out of scope: two hosts on one block device; an overlay whose upper directory is shared, since
  overlayfs does not tell what lies under it; an overlay beside direct use of its upper directory.
- The lock is part of the backend, not of `Disk`: the engine cannot forget it. In the simulator every
  environment has its own disk, and `kill` settles every request, which is what the lock guarantees.
- `columnitectl dump-*` only reads and takes no lock. `check` (step 11) will take it.

#### Interface

```rust
// columnite-storage::manifest (the format) and ::manifests (the two files)
pub struct Manifest { pub log: LogId, pub sequence: u64, pub anchor: Anchor }
impl Manifest {
    pub fn encode(&self) -> Vec<u8>;
    pub fn decode(file: &[u8]) -> Result<Self, CopyError>;   // any valid segment size
}

impl<E: Env> Manifests<E> {
    pub async fn open(env: E, geometry: Geometry) -> Result<Self, ManifestError>;
    pub fn log(&self) -> LogId;
    pub fn anchor(&self) -> Anchor;
    pub fn keep(&self) -> Lsn;                               // K
    pub fn repaired(&self) -> Option<(&'static str, &Problem)>; // the other copy: its file, what was wrong
    pub async fn update(&mut self, anchor: Anchor) -> Result<(), ManifestError>;
}
pub async fn create<E: Env>(env: &E, geometry: Geometry, budget: &MemoryBudget)
    -> Result<(), CreateError>;
```

- SQLSTATEs beyond the table above: no valid copy `XX001`, or `58030` if one could not be read; a
  newer format `0A000`; format 0, a page or segment size format 1 cannot hold (P1-A28) and all
  other refusals `XX001`;
  disk full `53100`. I/O errors name the operation, the file and the cause.
- `Anchor::is_possible(geometry)` is taken out of `LogScanner::new` and used by both. The loops for whole
  blocks in `wal::files` move to `columnite-sys`, where the manifest and `main.db` use them too.
- `decode` is pure and shared with the new `columnitectl dump-manifest` and a fuzz target.

#### Verification

- Format: every flipped bit is noticed, every refusal has a test, `decode` never panics.
- **Scenario `manifest`:** creations, openings and updates, ended by a crash, a kill or an error at
  any I/O, with torn and lost writes, read errors and rot in one copy. The model holds the last
  acknowledged anchor and the *floor*: the first byte of the lowest log segment on disk. Opening must
  use the newest copy that it can read and that is valid on the disk; one older than the last
  acknowledged anchor needs an injected fault that explains it, and the model goes on from there. **No
  copy that is chosen may have its *R* below the floor.** A creation that returned must be found; one
  that did not must be found or be repeatable.
- The simulator gets a second kind of lost write, where reads return the old contents at once.
  Today's kind is visible until the power fails, so reading back would find nothing. For that kind
  the oracle excuses exactly one case: update *n* lost, then *n* + 1 torn.
- The simulator misdirects only inside a file, so it gets a fault that puts the next write of one file
  on another, and records where it landed. It is used for updates and for both writes of the repair.
- Directed tests: each row of the directory table; a misdirected update after which segments were
  removed; a misdirected repair, once and repeated, of a file that becomes readable again and holds
  *n* + 1; a repair whose fsync failed, then an opening, an update and a power failure; a kill between
  the write and the fsync of *n*, then a misdirected step 3 and a power failure; an update lost or
  misdirected, segments removed, and a power failure in the next one; a lost write of `MANIFEST.new`; two different
  copies with one number; the files swapped, or one copied over the other; a database without manifests is never created
  over and its log stays as it was; a full disk; a newer format with another length; a lost update
  followed by a torn one; the sequence of events that broke the draft.
- Deliberate bugs, each to be noticed a minimum number of times: no fsync before the first write
  and no rewrite at opening, no fsync after the rewrite in an update, *K* = *R*
  before the repair, no sync of the root, no reading back, the floor raised before the fsync, the
  newest copy overwritten, no mark, the mark removed first.
- The lock: a second runtime; release after a clean end and after `kill -9`, with an immediate
  restart, in a loop; refusal while only the ring is left, which fails if the registration is
  forgotten. Nightly: the measurement above.
- S4: the manifest is a persistent format, the lock is `unsafe` code in `columnite-sys`.

#### Pull requests

1. The lock, the device errors and a generator seeded with its full state (the cluster ID would
   otherwise have only 64 random bits): `columnite-sys`.
2. The format: `encode`, `decode`, `docs/format/manifest.md`, `dump-manifest`, the fuzz target.
3. The simulator: the second kind of lost write, the misdirection between files. The loops for whole
   blocks move from `wal::files` to `columnite-sys`.
4. `Manifests` and the check of slot 0, with the scenario `manifest` for openings and updates.
5. `create`, with creations in the scenario.
6. No links or mounts below the root: independent of the others, `unsafe`, so with S4 reviews. It
   amends P1-A12, which put this off to Phase 3, and first decides what exactly is checked.

The scenario `wal` uses the real manifest from step 6 of the order of work on, which combines the
calls.

The configuration keys for checkpoints move to step 6, their first user.

#### Rejected

- **A third copy, or removing segments one generation later,** against a lost write: about one more
  checkpoint interval of log on disk. Reading back does it with 4 KiB.
- **Every update by a new file and a rename:** it needs space at the moment when a checkpoint has to
  free some.
- **The parity of the sequence names the file,** and a copy under the other name is refused, or not
  used: one misdirected write then discards the newest intact copy. If segments were removed since, the
  database does not open, although everything it needs is there.
- **One manifest replaced by rename:** one damaged block would lose the database.
- **A lock file with the process ID:** it goes stale, and the number can be reused.
- **Locking every file that is written to:** requests for names hold no such file.
- **A list of file systems that are refused:** it lets the next network file system through. A missing
  entry in the list of accepted ones is only a clear error.
- **A lock that NFS honours, or a lease:** the server can give it to another host while the first still
  has writes in flight.
- **Creating in a temporary directory that is renamed:** the data directory is often a mount point.

#### Review record

- `egm-design`: the loss described under "Both copies are made good"; a lost update followed by a
  torn one; the errors of a bad sector; the missing checks of slot 0; restarts refused by the
  process's own ring.
- `egm-inventive-catalyst`: repair at opening instead of at the first update, which removed a state
  and two special cases; non-consecutive sequences.
- `egm-zoom-out`: missing copies without a temporary name; configuration to step 6; the kernel's
  behaviour measured before the design relies on it; three pull requests.
- `egm-codebase-details` and `egm-implementation-readiness`: the length checked after the format;
  directories that cannot be removed when creation starts again; the geometry as a parameter; the
  error table; the floor and the missing tests.
- After the S4 reviews of the lock, three of them (`egm-design`, `egm-inventive-catalyst`,
  `egm-zoom-out`) read the two changes it led to, the lock's own descriptor and the list of file
  systems: the name instead of the number; a shorter list; links and mounts below the root.
- After the S4 review of the format (lens A: a misdirected update was refused), the same three read a
  first answer, which ignored the misplaced copy. All three found that the misplaced copy is the best
  one; two independently proposed to let the contents decide. Also from them: the missing segment is
  looked for before anything is written, the simulator's fault, and the steps of a format upgrade in
  `manifest.md`.
- Before `Manifests` was written, the same three read the case of an unreadable file that still holds
  a newer copy. The draft let the higher *M* win between two copies with one number; `egm-design`
  found a way to lose both copies and one to a lasting refusal, `egm-zoom-out` preferred to refuse.
  `egm-inventive-catalyst` removed the case: the repair repeats the copy. Also from `egm-zoom-out`:
  the existing segment as the only condition for a fallback, and four pull requests instead of one.
- `egm-design`, second look at the repair by the same bytes: two ways to lose both copies by one
  misplaced or lost write and a power failure (the fsync before the first write at opening, the fsync
  after the rewrite in an update), a creation that could neither be opened nor repeated, the rule of
  the oracle, and the number of a copy in a new format.
- `egm-design`, second look at the rewritten text: the loss of the last update, the mark that comes
  back, and a simulator that could not have shown a loss found by reading back.

### P1-A19. The buffer manager, reviewed before implementation

Replaces P1-D7 where they differ, and changes P1-A1, P1-D12, P1-D13 and steps 5 and 8 of the order of work.
Code: `columnite-buffer`, modules `pool`, `access` and `change`.

#### One thread, no `unsafe`

P1-D7 asked for a `Sync` core with latch words now. Phase 1 has one worker, access is only possible inside
synchronous closures, and the log is single-threaded too, so a latch would never be found taken. **The pool of
Phase 1 is single-threaded and `columnite-buffer` forbids `unsafe`.** Closures, pins, two phases with a
re-check, versions and typed accessors stay as P1-D7 has them.

**This changes the gate of Phase 1** ("concurrent search and insert are clean under shuttle"). The
maintainer agreed on 2026-12-13. The evidence in Phase 1 is a simulator scenario with concurrent searches and
inserts as tasks, with page misses and restarts. Shuttle, loom and Miri for latches and the B+tree, and the
benchmark of latch contention, are an exit item of Phase 3 and come before a second worker. For Phase 3: deciding about an
image, `finish`, setting `page_lsn` and taking *R* are one atomic step now without any effort.

#### Interface

```rust
let pool = Pool::start(&env, config, redo, log_end, geometry); // recovery: redo works, with_write does not
pool.redo(&permit, &record).await?;                     // a page record of the log
pool.attach(wal);                                       // from now on the other way round

let permit = pool.permit(max_pins).await?;
let pin = match permit.try_pin(id) { Some(p) => p, None => permit.load(id, slot).await? };
let fresh = permit.create(id, slot).await?;             // a new page; nothing is read
pin.read(|page| ..);                                    // Page: typed accessors, version()
let credit = pool.credit(record_bytes, existing_pages).await?;
pool.with_write(&[&pin, &fresh], credit, |w| {
    if w.page(0).version() != seen { return Err(Restart); } // only before the first change
    w.init(1, rm, kind, &body);                         // logs it, then applies it
    w.change(0, rm, kind, &body);
    Ok(..)
})?;
let redo = pool.begin_checkpoint();                     // R; synchronous
pool.flush_before(redo).await?;
pool.close().await?;                                    // before the log is closed
```

- **One function applies a record, live and in redo:** `apply(rm, kind, body, &mut PageMut)`, given in
  `config`. `change` appends the record and then calls it, so a change that the record does not describe is not
  possible. If it fails on a live change, that is a programming error (rule C4); in redo it is corruption.
- `try_pin` needs no slot: a hit does not walk the mapping. The mapping is built on the pool.
- `page_lsn` is the version. Every change is logged, so it always rises, and it survives eviction. Changes that
  are not logged (hint bits) are therefore not possible.
- An `Err` from the closure after the first change panics. `Ok` without a change logs nothing. Calls into the
  pool from inside a closure panic, and so does a pin or permit of another pool (review 5A).
- Redo sets `page_lsn` to the record's end normalized, as the live change does (review 5A).
- Redo refuses an image whose header the format does not allow (review 6A): it would be sealed into
  the file as it is.
- **Accepted gap (review 6A, EGM).** Redo refuses a page read from the file with `page_lsn <= R`.
  It does not catch a CRC-valid log that breaks the image rule while the file holds the page with
  `R < page_lsn <= start`, nor an image or `init` that names another slot for a page that has been
  evicted. Only a writer bug reaches either. `egm-zoom-out` chose to keep the check and document the
  gap; `egm-design` agreed for now; `egm-inventive-catalyst` and `egm-design` both proposed that
  each record without an image carry the `page_lsn` it was applied to, which closes the first case
  exactly without memory, and catches lost and reordered records too, for 8 bytes per record and a
  change of the log format. The maintainer left the choice to the author, who kept the format: the
  chained checksums already catch lost and reordered records, so the field would only catch writer
  bugs, for an estimated 5-15 % more log (8 bytes on records of about 50-200 bytes; not measured). Writer bugs are caught at the
  source instead: debug builds keep the pages redo wrote and refuse both cases exactly, so every
  test and the simulator with debug assertions check the log the writer made. Rejected: that set
  in release builds (unbudgeted memory or new 53200 failures, M6), a filter (not exact), a mark in
  the page (a page format change that must be cleared).

#### Page records

Every record of a page starts with its ID, its slot and flags (`docs/format/wal.md`, Page records), so recovery
needs no knowledge of resource managers to find the page. A record changes one page.

- **Full page image:** the first record of a page with `page_lsn <= R` carries the page as it was before the
  change. *R* is that of the last checkpoint *begun*; after opening it is **the redo LSN that recovery started from.**
  Without the latter, no page would be imaged until the first checkpoint, and one torn write would lose it.
- **`init`** starts from an empty page and needs no image.
- So the first record of every page after any redo LSN has an image or is an `init`, and **redo never reads a page
  whose write a crash may have torn:** a record with an image or `init` takes a frame without reading,
  and later records find a page that this redo has written.
- `credit` charges an image for every existing page. How many are needed is known only later, because a
  checkpoint may begin while the operation waits.

#### Frames

- Free, loading, fresh (created, no `init` yet), ready or failed. A fresh page is seen by its creator only, is
  never written, and is discarded at the last unpin. A second `create` of one ID fails, and the operation restarts.
  The pool does not know whether a page that is not in memory exists already. **Duty for step 7:** the closure must check
  that the ID is still unused, through the version of the page that holds the counter.
- **The pool reads, pinners wait.** A task of the pool runs each read to its end, because a dropped read would
  take the buffer along. A page that fails verification is not cached, and all who wait get the error. A page
  with a `page_lsn` above the end of the log is refused as well.
- **Eviction:** clock over ready, unpinned, clean frames. If there is none, pinners wait in order and the writers
  work on dirty, unpinned pages. (P2-A12: they begin earlier.)
- **Permits prevent deadlock.** An operation takes one, for all its pins including those of the mapping, and never
  waits for a second. All permits together are at most the number of frames. If that is not enough, the pool
  grows; a permit that can never be granted fails with `53200`. Order: permit, pins, credit; nothing is awaited while
  credit is held. Writers and checkpoints need neither permit nor credit, and write pinned pages too.
- The pool grows by 128 frames, each step one reservation. If the budget refuses, it stays as it is.
- Outside the budget: the writers' 8 buffers (128 KiB, for the pool's life) and 32 KiB for each short read while it
  lasts. `Pool::start` cannot fail, and the gate measures the memory of the empty engine (review 5B).
- **Review 5B.** The pool panics on a credit of another log, a second `attach`, and `redo` after `attach` before
  anything is read; an image for `redo` must be a whole header and body. A task that polls a load often waits once.
  The reviewer's performance points went through an EGM review (`egm-design`, `egm-inventive-catalyst`,
  `egm-zoom-out`): kept is the scan of `State::work`, which skips pinned frames under eviction pressure without
  counting them, since counting them could hide the one writable frame from a task that waits for one; an index of
  unpinned dirty frames, waking one writer at a time and writers only for the queue of frames, and a faster
  `Queue::leave` are deferred to Phase 3, to be decided by a profile of the long runs, not by reading.

#### Writing

- **Only the pool's 8 writer tasks write pages and fsync.** Each has one buffer. For a page: copy, seal, wait
  until its `page_lsn` is durable, write all of it. Pages whose log is durable already go first.
- **A dirty frame knows the start of its first change that is not in the file.** It stays dirty until a write
  ends, and then takes the first change *after the copy*. So `flush_before(R)` is done when no frame has a start
  below *R* and an fsync that began after that has succeeded. A write that was copied before *R* does not count for
  changes made after the copy. The fsync is needed without dirty frames too.
- **After any error of a write or an fsync the pool stops, and the log with it.** Nothing is written, and nothing
  can be read: after a failed fsync the file may hold an older page with a right checksum. It stops as well
  when the log has stopped: a writer that sees it starts no I/O, and `flush_before` fails although its fsync
  may have succeeded. An error during recovery stops the log when it is attached (review 5A).
- **`close`** ends the tasks after their I/O. Otherwise an old write could land after the next opening.
  Order: pool, log, file. The pool counts its writer tasks, so a second `close`, or one after a dropped
  `close`, waits for them too, and every task that waits is woken (review 5A).

#### EGM review

`egm-design`, `egm-inventive-catalyst` and `egm-zoom-out` read a draft. All three agree with the single thread
and with a writer of its own. Adopted: *R* after opening; completion by the first unwritten change instead of by "was
written"; no reads after an error; reads and fsync owned by the pool; `close`; fresh pages; redo through the pool; one
permit per operation; whole-page write loops; one `apply`; `try_pin`; worst-case credit; `page_lsn` instead of a
version counter. Cut: a second read after a failed check, writing ahead of demand, reads of several pages at once.
Each defect found is a deliberate bug in the tests.

### P1-A20. The page mapping, reviewed before implementation

Replaces, where they differ: P1-D3; the body of the checkpoint record in P1-D6; P1-A14 and P1-A18 on where the mapping's root,
the next page ID and the high-water mark are kept. Format: `docs/format/mapping.md`. Code: `columnite-buffer`,
modules `mapping` and `pool::mapping`.

**The counters are in a page.** P1-D6 kept them in the checkpoint record and let recovery apply later records on top,
which needs a record body, an analysis pass and state outside of pages. The space page in slot 1 is logged, imaged
and recovered like any other, so recovery learns nothing new and the checkpoint record is empty. They cannot be in the
root: 1,018 entries fill it.

**Creation writes the space page and the root** with the file header, before the manifest. So they always exist, and
their absence is always damage.

**The ID of a mapping page follows from the IDs it covers.** A page that is in memory is found without the mapping. A miss
starts at the lowest mapping page in memory, mostly the leaf. Entries never change in Phase 1, so a slot stays
right after the mapping page was released, and finding a page needs one pin in all.

**Allocation.** `permit.allocate(n)`, then `pool.credit_new`, then `pool.with_new`:

- One operation at a time allocates, in order, until `with_new` returns or the allocation is dropped. It does not wait for
  durability, so group commit stays. An operation allocates once, for everything: a second time it would wait
  for itself, so a second allocation while the permit's first one lives panics (review 7B). Order: permit before the turn, the turn before credit. Pins may be held while waiting, because a B+tree learns
  only after its descent that it must split; their versions must be checked again.
- The page IDs are consecutive, and so are the slots. At most 64 pages; the permit needs 6 pins more.
- `with_new` adds the records of the mapping itself, and panics if a new page was not initialised. Creating or
  loading a page by slot is private to the crate. So neither an entry without a page nor a page without an entry is possible.
- **The file grows before anything is logged,** in steps of `grow_by`, by `allocate` and fsync. A full disk is an error of this
  operation only (`53100`).
- **The length that the file system reports is not trusted.** After a kill between `allocate` and fsync the file is
  long, but not after a power loss. So the pool counts only what its own fsync has made durable, starts at 0 at each
  opening, and repeats `allocate` from there. Assumption: after a failed fsync and a new opening, `allocate` over the whole range
  followed by fsync makes the length durable. **It is assumed on journaled file systems only** (ext4 with its journal,
  the default; xfs; btrfs): ext4 without a journal (`^has_journal`) is not supported. Review 7A found, by reading kernel
  code, that there a failed writeback may leave the inode clean, so that the second `allocate` changes nothing and its
  fsync writes no length; the same doubt holds for any fsync after a failed one on such a file system, not only for
  growth. A slot past the end of the file is then refused as damage (XX001), not read as zeros.
  **EGM review (review 7A).** `egm-design` and `egm-zoom-out` chose to document the requirement and to change code only
  once the failure is reproduced (ext4 `^has_journal` on dm-flakey, which the review container cannot create);
  `egm-design` doubted the kernel claim (ext4 may mark the inode dirty on every `fallocate` loop). `egm-inventive-catalyst`
  proposed that the first growth after an opening always raise the length past the file's, which needs no extra call;
  not adopted, since every opening would then leave up to one `grow_by` step (64 MiB) unused. Rejected: a truncate after
  the growth (shrinks a longer file), writing a block past the high-water mark (needs the mark), doing nothing (an
  unwritten operator requirement). The reproduction is an item of the Phase 1 gate report.
- **Only an allocation changes the mapping (review 7A).** `mapping::apply` checks a whole record before it changes
  anything and refuses what an allocation cannot produce: counters that do not advance, that advance the slots less than
  the IDs, or of another page; an `init` of the root or of a page that is not empty; entries of a page that is not a
  mapping page, past its end, or for page ID 0. Redo refuses a second start from empty of a page in memory, and any
  error of redo stops the pool, since a frame may hold half a change. `Permit::try_pin` never returns a mapping page,
  and `Writer::init` and `Writer::change` refuse its resource manager. A slot past the end of the file is damage
  (XX001). Running out of IDs or slots is `53100`, as P1-D3 has it. The space page's unused bytes must be zero.
- **Review 7B.** A file system that refuses a longer file (`EFBIG`: ext4 with 4 KiB blocks stops at 16 TiB, a quarter of
  the 2^32 slots) is a limit like the format's: `SysError::TooLarge`, then `PoolError::NoMorePages` (`53100`), and the
  pool goes on; before, it stopped the pool as an I/O error. The space page must carry its own ID and a mapping page an ID
  of a mapping page, as the checksum does not cover a page changed in memory. Not done: a credit type that only
  `credit_new` makes (the order is documented, and a credit too small for the mapping's records panics when they are
  appended), a fuzz target for the
  mapping's records (they have three fixed lengths and are checked whole by unit tests over every kind and length),
  and starting the durable length at the file's length to spare the first `allocate` a walk over the file's extents
  (that length is not durable after a kill; to be measured before it is changed, P4).
- **One fsync of the page file at a time.** The system may report an error to one of two only, and a checkpoint must not
  end while the growth has received the error for its pages.

**For later steps:**

- Step 8: the minimum log buffer (64 KiB) does not hold the images of a split, which changes up to three pages of the
  mapping besides its own. Decide the largest operation and check the limit at opening. Splits as groups of their own
  would bound it (amends P1-D8; needs its own review).
- Step 10: the first allocation is the system root. An opening that finds the next page ID 1 must make it.
- Step 11: `check` walks the mapping with the pure functions of `mapping`.
- When entries can change (freeing, copy-on-write): look at the entry again after loading the page. Phase 6 also needs
  the branch in the key of the pool's table, because IDs of mapping pages are the same in each.
- Growing in the background, if the wait every `grow_by` bytes is measurable.

**EGM review.** `egm-design`, `egm-inventive-catalyst` and `egm-zoom-out` read a draft. Two found independently that the length of the
file was trusted. Adopted as well: creation instead of a first group; one fsync at a time; the relaxed order; enforced
initialisation; credit of an allocation; a limit of *n*; no field for the root's slot; no second way to grow on a nearly full
disk; tests with counters near the edges instead of smaller pages. Not adopted: using fewer pages than allocated (no user yet).

### P1-A21. The B+tree, reviewed before implementation

Replaces P1-D8 where they differ, and the split cascade in P1-D4. Amends P1-D11 (uniqueness, reserved hint) and P1-A20
(allocating once). Format: `docs/format/btree.md`. Code: `columnite-btree`. Keys are compared as bytes.

**Shape.** A B-link tree: every node has its right sibling and the range of keys it may hold. A split only moves keys to the right,
and no page is freed. So a descent holds one pin, and follows the sibling if its key has moved while it waited. **The root
keeps its page ID:** when it is full, its entries move into two new children. Nobody stores a pointer that can get old.

**A split is an atomic group of its own,** made before the insert that needs the room, from the lowest parent with room
downwards. After each group the tree is complete; a crash in between leaves one split more than needed. P1-D8 had one group for the
whole cascade, whose images grow with the height and the number of indexes. Now an operation changes one leaf per entry.

**Changing** (several trees in one group):

```rust
let pin = tree.leaf_with_room(&permit, key, value_len).await?;   // for every tree; may split
let new = permit.allocate(n).await?;                             // if the operation needs pages of its own
let credit = ..;
pool.with_write(&pins, credit, |w| {
    let place = tree.place(w.page(0), key, space)?;              // for every tree: Err(Restart) is still possible
    tree.write(w, 0, place, key, value);                         // from here on nothing can fail
    Ok(())
})
```

- `place` checks that the page is still a leaf, then the fences and the room. The first is not implied by the others: a root that was
  split has no fences and much room, but is an inner node now.
- All places are found before the first change, because an error after a change panics (P1-A19).
- Order: permit, splits, own allocation, credit. A split allocates and takes credit itself, so holding either would wait for
  itself. On a restart both are dropped first.
- A leaf that takes two changes is passed once; the second place is looked up after the first change, and the room is checked for both
  before.
- A split decides everything inside the closure: whether it is still needed, the cut, the separator.

**Where it cuts.** In the middle by size. If the key goes behind the last entry of the last node, only the last entry moves, so that a load
in key order fills its pages. One has to move: a full last node has no room for the high fence that it gets.

**Separators are whole keys,** the first key on the right. Shortening them would move the boundary away from the entry, and
"the greatest key not above x", which the row ID tree needs, could then lie in the left neighbour, to which there is no link.
This holds as long as nobody removes entries of that tree.

**Answers rest on the log.** `get`, `delete` and `scan` return the LSN up to which the log must be durable before the answer is given.
Otherwise a crash could bring back an entry whose absence was reported.

**Limits.** Key at most 2,040 bytes, key and value at most 2,048 (`54000`), so a key with a child ID fits into an inner node too.

**Damage.** Descents check type, owner, level, fences and every offset, and report `XX001` with the page. `apply` also checks the order of
the keys, because a misplaced entry would be durable. `check` walks a tree through a function that reads pages, so
`columnitectl` can use it without a pool.

**Damage that passes the checksum** (review 8A). A software bug or a broken log in redo can leave a page that `Node::open` accepts but
the rules of the format do not. Such a page must give `XX001`, never a panic (`panic = abort` stops the server) and never a loop
that does not yield. `Node::open` stays O(1), because every visit pays for it; `Node::problem` checks all of a page.

- *A record is applied only if the page stays whole,* and the tree asks the same questions before it logs one, because a record
  that does not apply in a live group panics (P1-A19). `Node::fits` is the room for an insert: O(1) if the free bytes in one piece
  suffice, else it adds up the lengths, as the compaction that follows does anyway, and a sum that does not match the header is
  damage. `Node::removable` is the condition of a removal. `place`, both split decisions and `apply` use these two.
- *Each record checks what keeps a page openable:* the gap after compaction, the garbage after a removal, a cut's fence (a key
  of the node, above the low fence, not longer than a key may be, sibling neither 0 nor the page itself), key and entry lengths.
  `REBUILD` of a page that exists is allowed only as a root split makes it: no fences before or after, one level more, two
  different children, neither the page itself.
- *Debug builds prove it:* `apply` panics if a record that it accepted breaks a page that `problem` found whole. Release builds do
  not run `problem` per record: it costs O(n log n) with copies, against O(log n) plus a move of the slots for an insert.
- *A split checks the node and the parent with `problem` first,* since splits are rare and copy the node anyway, and new nodes
  must be whole.
- *No circles.* A descent steps right only from a node whose fences rise, and the low fence of the next one must equal the high
  fence of this one; levels only fall. So no page comes twice. `ceiling` moves on to the high fence of a leaf that held its key,
  which is greater.
- *No endless splitting.* The parent found while a split holds the pool's turn to allocate covers the node, because only splits
  change ranges and every split holds that turn until its group is written. If it does not, the tree is damaged: `XX001`, not
  a restart. Merging or freeing nodes later must take the turn as well. As a backstop, `leaf_with_room` gives up after 1,024
  rounds, each of which splits or finds that another task did.
- `problem` also checks flags, fence and entry lengths, rising fences, that heap ranges do not overlap, that the bytes between the
  offsets and the heap are zero, and that no child is page 0.
- *No record writes into the heap in place* (review 8B). A removal leaves the bytes of its entry as garbage; an insert writes below
  the heap; a cut, a compaction and a rebuild lay the node out from a copy, zeroing the body first. So parts that share bytes on a
  damaged page cannot hurt each other: a write over such a page neither panics nor damages another entry, and the next layout
  separates them. Records promise no panic and no added damage, not detection; `problem` (split, `columnitectl check`) finds the
  overlap. Replay leaves the same bytes, so redo stays deterministic.
- *Deleted bytes stay* until the leaf is laid out again, also after the log segments that held them are recycled; a leaf that gets
  no insert and no split keeps them. Phase 1 makes no promise to erase deleted data. A later one can scrub garbage when a page is
  written out, since no record reads it. Hot pages (`docs/format/hot.md`) keep zeroing unused bytes; the two formats differ on
  purpose.

**EGM review of the damage rules** (`egm-design`, `egm-inventive-catalyst`, `egm-zoom-out`). All three accepted the split argument and
the strictly rising fences. Adopted: one function per condition, shared by `place` and `apply` (zoom-out, design); checked
subtraction where an insert places its entry; the full check before a split, where it costs nothing extra (inventive); the debug proof
"whole before, whole after" instead of refusing in debug only, which would hide gaps (design); a tighter root rule (design,
inventive); a cap on rounds (design, zoom-out). Not adopted for now: running `problem` on every page read from disk or touched by
redo (design, inventive). The buffer pool would need a check per page type, and safety does not depend on it, since every record
and every split checks what it needs; it would catch damage that leads to wrong answers sooner, and is an item for Phase 2. Not
adopted: denying `clippy::arithmetic_side_effects` in `node.rs` (design, inventive), as most of its arithmetic is bounded by the
16-bit fields and the page size; and progress detection by page LSNs (inventive), which would have to track every page of a
cascade, where the cap is enough.

**EGM review of the removal** (review 8B; `egm-design`, `egm-inventive-catalyst`, `egm-zoom-out`, `egm-codebase-details`). A put
over a leaf whose entries shared bytes still panicked: the removal zeroed part of the other entry, so the insert of the same group
did not apply. Checking overlaps in `removable` costs O(n), measured at 0.4 µs (100 entries) to 2.7 µs (1,161) against 3 to 6 ns,
and runs up to three times per update. All four adopted the removal that leaves its bytes, which removes the only write into the
heap in place, at O(1). Adopted from them: say that records do not detect (design), that deleted bytes outlive the log
(inventive, design), that the hot format differs on purpose (zoom-out), and that `problem` keeps the zero gap and header bytes
(inventive). Rejected: an exception to the rule until Phase 2 (all); a sorted index of heap offsets or a "laid out" bit for exact
detection, and a removal that lays the node out again, which cost as much as the check (inventive). The hot format writes in
place too (an update that fits); P1-A22 says how it keeps the same promise (review 10B).

**For later steps:**

- Step 10, uniqueness: start at the leaf for the bare prefix and pin to the right until a high fence passes the prefix. Empty
  leaves stay, so two leaves are not always enough. Check in the closure that the fences still meet.
- Step 10, the reserved 8-byte hint of P1-D11: store the real page ID or nothing. Zeros cost a quarter of a small entry.
- Step 10: derive the smallest log buffer from the largest operation, an update that moves a row in 16 indexes, and check it at opening.
- Gate: measure key heads and prefix truncation. Records hold whole keys and no offsets, so another layout needs only a new page format.
- Before the first release: leave the zero bytes between slots and entries out of page images (about 5 KiB of 16 in random inserts).
- Phase 3: latches of several trees in one global order. When pages are freed, a descent needs more than one pin or versions.

**EGM review.** `egm-design`, `egm-inventive-catalyst` and `egm-zoom-out` read a draft. Blockers found, each now a test or a
deliberate bug: the role of the root (all three), an error after a change in a group of several trees (two), no room for the fence of a full
last node, bodies that could not be told from the log's padding, shortened separators. Cut: a record to replace a value, a
scan with a closure. Not adopted: separators that never split a unique prefix, because Phase 2 keeps several versions of one
key.

### P1-A22. Rows, the system root and the table, reviewed before implementation

Replaces P1-D10 and P1-D11 where they differ. Formats: `docs/format/hot.md`, `docs/format/system.md`. Code: `columnite-hot`
(the page), `columnite-storage` (`system`, `table`, `database`, `check`).

**Those who change a table take turns.** P1-D11 checked uniqueness inside the closure. The draft had locks on keys and rows
instead, and the reviews found a deadlock, an endless loop and a page used twice around them. Now there is one turn per table, taken before
the permit and given back when the group is in the log, not when it is durable. So nothing that an operation has read can change
before it writes, and one fsync still serves many operations. Readers need no turn.

- *Cost:* writers of one table wait for each other's page misses. Phase 2 replaces the turn by transactions, where the head of the version
  chain is the lock (architecture, "Row-level conflicts"). A lock table would have been thrown away as well.
- One object per table, owned by `Database`: it has the turn and the next row ID.

**Row IDs** are given out by the last page: base + number of rows. Nothing else stores the next one, so no page changes with every insert.
IDs have no gaps, and a new page starts where the last one ended, also if that was given up early. After a crash the IDs of lost rows
come again; nobody has seen them, because every answer waits for the log.

**Answers are `Unconfirmed`:** with the log position that has to be durable first. For reads this is the greatest `page_lsn` of the
pages used. That may lie inside a group. It is enough, because the log becomes durable only at ends of groups (`wal.md`).

**Page (PAX).** Changes against P1-D10:

- No "has versions" bit: setting and clearing it would cost log each time. Phase 2 keeps a map in memory. The state byte has room.
- A delete keeps the bytes of the row; a record of its own (`compact`) drops them. Phase 2 can then read deleted rows in place and decide
  when they go. It must still reserve room for undoing an update that shrinks a value.
- Columns that cannot be null have no bitmap.
- Records rely on the page's directory: fixed values have no lengths in the log. `dump-wal` therefore shows rows only as bytes.
- Capacity follows from the average of the last page and the new row, and at least 32 variable bytes per row. From the first row
  alone, one empty text made pages with room for nothing else.

**A row that outgrows its page** is deleted and inserted again with a new ID, in one group with all index entries. It cannot end up in the
same page: there it needs more room than the update did.

**System root:** only the roots of the trees. Columns and names belong to the catalog, whose own tables have their schemas in code.
A missing page 1 means a new database only if the first page that is allocated gets ID 1; otherwise it is damage.

**Limits.** 16 indexes, 256 columns, 2 KiB per value; `log_buffer` at least 1 MiB (the largest operation changes 34 pages), 43 pages
in the pool. Checked when the database is opened.

**For later steps:**

- Step 11: unreachable pages. `storage::check` reports every page that is in use.
- Looking up rows through an index comes with snapshots in Phase 2. Without them, a row that moves in between is missed. For the same reason a scan may
  see a moved row twice.
- When measured: page IDs in index values, so that a lookup need not go through the row ID tree; finding duplicates in the leaf that
  gets the new entry; a record for several rows (COPY).
- Phase 3: the freezer must not remove entries of the row ID tree, or `Tree::floor` needs a way to the left.

**EGM review.** `egm-design`, `egm-inventive-catalyst` and `egm-zoom-out` read a draft. Blockers: an insert that repeats with an ID
whose page is full, an update that moves a row into its own page, the capacity from one row, and an index lookup that misses a moved
row. Cut: locks, lookup, schemas in the system root. Not adopted: alignment to 64 bytes, which would waste 4 to 39 % of a page.

**Damaged pages of rows (review 10A).** The 8A rule holds for pages of rows, and the system root, too: a page that passes its
checksum but breaks the format gives `XX001` and never a panic. Each record of `columnite-hot` is now a plan, made from the page and
the body with every check, and the change that executes it; `apply` is the two, so a refused record changes nothing. The table calls
the same plan, `hot::accepts`, inside its write group on the pages as they are then, before the first record is logged; several
records on one page (COMPACT before INSERT or UPDATE) are tried in turn on a copy, which only compaction pays for. Every read of a page
of rows checks that its directory and schema version are the table's: O(columns), and the schema does not change in Phase 1. A page
opens only if *base* is at least 1 and the last slot's ID exists. INIT applies only to a new page or an empty one of the same owner;
the system root's INIT only to page 1, and it clears what the image held. COMPACT refuses sizes that do not add up; `problem` finds
overlapping values, nulls that refer to bytes and pages without slots. Debug builds prove, as for nodes, that an accepted record
keeps a whole page whole. `Database::tables` waits until the log of the system root is durable, and `create_table` lists a table for
others only when it is.

**EGM review of the rules for pages of rows** (`egm-design`, `egm-inventive-catalyst`, `egm-zoom-out`). The draft proposed checks in
the table parallel to those of `apply`. Design and inventive found what that missed: a reference under a null that DELETE refuses,
garbage counted twice through overlapping values, an UPDATE that re-opened the page after each column and failed half way, the
re-layout of an empty last page, and that the table read the page before awaits, so the page could change before the group.
Adopted from all three: one plan for both sides, checked in the group (inventive, design); checks before any change (all);
`Database::tables` waits rather than returning an unconfirmed list (all); the directory and version on every read, with the version
as the hook for Phase 2 (zoom-out, design). Not adopted for now: rolling a write group back in the pool when a record is refused,
which zoom-out and inventive proposed to remove the class of bug for every resource manager. It would change P1-A19 ("an error after
a change panics") and copy every page of every group; with the plans, every record that the table logs has been checked. It is an
item for Phase 2, with the check of pages on load from 8A. Phase 2 also needs stable column IDs in the directory and a map from
schema versions to schemas before pages of older versions may exist (design).

**Review 10B.** An UPDATE writes a variable value that is not longer than the old one in its place, so on a damaged page whose
values share bytes it would change another row. That row could then fail to decode or stop matching its index entry, and the
next compaction separates the values, so nothing finds it afterwards. The table now runs `problem` on a page of rows before its first
update since the table was opened and keeps the pages that passed in a bitset: O(n log n) once per page, then O(1). A page that
passed stays whole: every accepted record keeps a page whole (proven in debug builds), and what the process reads back is what it
wrote, under the checksum, the slot check and the directory lock. Redo needs no check, since every logged update was planned on a
checked page. Also from 10B: the system root refuses two trees with one root and roots that cannot be mapped; a schema is refused
if the shortest key of an index does not fit into a tree; `hot::capacity` saturates; the hints name the limits. The simulation now
requires that a unique key is refused only on a row that was durable after the refusal, and that an index scan waits for the change
that made each entry it returns: without the waits, 416 and 802 of 1,000 seeds fail.

**EGM review of the update in place** (review 10B; `egm-design`, `egm-inventive-catalyst`, `egm-zoom-out`,
`egm-codebase-details`). Measured on full pages: scanning for an overlap costs 0.85 to 2.5 µs per value, against about 30 ns for
the plan and 0.6 µs for `apply`. Zoom-out proposed accepting and documenting it, since compaction alone also hides the overlap;
design rejected that, as the update changes a row that nobody touched. Writing every update below the heap was rejected by all
but design: on a full page even an update of the same length would compact or move the row with all its index entries. Design's
variant, a record that lays the page out again without the old value, would copy up to 16 KiB per update on packed pages.
Adopted: the inventive catalyst's check once per page, with the mark in the table rather than the buffer pool (the pool knows no
page types and would need resets on eviction and redo, codebase). Not adopted: a scan per update, refusing or writing below the
heap when it finds an overlap (codebase: the table sized the update for writing in place). Checking pages when they are loaded,
in the pool, stays the Phase 2 item of 8A; it would replace this mark.

**Broad review A1.** A refusal (`23505`) rests on everything it read: an update refused for a unique key waits
until the log is durable up to both the entry it conflicts with and the row it read, which may come from a group
that is not durable yet. A table refused for want of room in the system root waits until the page is durable as
it was read, since a caller may have given up waiting for the table that filled it. The scenario `table` checks
the first rule: an update's refusal must conflict in a durable state of the row it read; without the wait, 12 of
2,000 seeds fail. Not in the simulation yet: several tables at once, 16 indexes and `close` while writers wait,
which a unit test covers; and a disk that refuses to overwrite allocated blocks when full (copy on write).

**Broad review B2.** Memory within its budget, and measurements that measure. The review approved with findings;
decided after a review by `egm-design`, `egm-inventive-catalyst`, `egm-zoom-out` and `egm-codebase-details`.

- *The log cannot be starved.* The log and the pool share one budget. The pool grows until the budget refuses and
  then evicts; the log could not wait, so after a scan every write and checkpoint failed with `53200`. The log now
  reserves, when it opens, its buffers plus the most its credit can grant (the log buffer limit and one checkpoint
  record) and never asks again; the replay of the opening reserves a segment, its read buffer and the largest group
  the log can write when it starts, before redo lets the pool grow. Only a group larger, from a log that had a larger
  buffer, makes the replay ask for more. Cost: the log buffer limit is counted at rest (accounting, not resident
  memory), and opening needs about the segment size more than running: with 64 MiB segments and a 16 MiB buffer about
  130 MiB, within the smallest `memory.limit` (256 MiB). A log buffer near its largest (1 GiB) does not fit that
  limit; Phase 2 ties it to the limit. Lending the reserved credit to the pool as clean frames is a Phase 3 item.
- *Close gives memory back.* Once no permit and so no pin is left, after `close`, the pool drops its pages and its
  reservations; the frames stay empty, so that nothing indexes past them, and no page can be pinned any more.
- *Measurements.* `commit` makes at least one commit per client and fails on none; `empty` fails where the process
  memory cannot be read (the rig measures cgroup memory beside it); keys cannot overflow. `verify` runs its lookups
  on a cold pool, after reopening, confirms each read and reports the pool's misses (a new counter of pages read
  from the file); the bench passes a bounded budget.
- *Documented, not changed.* Criterion benches for B+tree search and insert: the gate measures through
  `columnite-bench` (Closing Phase 1), Criterion stays for pure functions; Phase 2. `sealed_for` after a checksum
  failure in `verify` costs one CRC per slot below the next slot (offline, on damage only); CRC32C is linear, so the
  slot can be solved for directly, a Phase 3 item. The system root's check of shared roots is O(r²), r ≤ about
  2,000. The look-ahead of the opening decodes at every 8-byte position whose claim is above the end; a crafted
  segment costs time, at most a CRC of 32 KiB per position. `Kept` copies at most the undurable bytes. Groups are
  sized for the worst case when they begin (review 3B: appending never reallocates); the CPU costs per operation in
  the report's table are Phase 3 work. `verify` keeps 4 bytes per page ID the space page claims; `check-config`
  reads at most 64 KiB; the overlay of `check` does not count zero blocks. Timers that are dropped stay in the
  simulator's list and in the `uring` heap until their deadline; a `Database` dropped without `close` keeps its
  tasks: `close` is part of the contract.

**Broad review A2.** Records outside their pages' domain, `columnitectl check` more lenient than the server,
and an oracle that excused the target of a misdirected write. Decided after a review by `egm-design`,
`egm-inventive-catalyst`, `egm-zoom-out` and `egm-codebase-details`.

- *Domains in redo.* The space page and the mapping's pages take only the mapping's records, every other page
  only the others'; slot 1 holds only the space page, slot 2 only the mapping's root, ID 0 and IDs beyond the
  mapping are never named. A type belongs to its IDs ([page.md](../format/page.md#verification)), checked with
  the format on every read, every image and every record that gives a page its type. A checkpoint record
  with a body is refused.
- *Slots against the mapping at the end of redo.* Each slot that redo used or gave out is then compared with
  the slot the mapping gives the page: every page of the mapping is by now restored by the log or intact in the
  file. This only detects: an image can land only at a slot that holds no intact page of another ID, so it
  overwrites nothing that matters, and a page put at the wrong slot would otherwise be read stale from its own
  slot later. Cost: one lookup per page changed since the redo LSN. The rule that the first record of a page
  after the redo LSN is an image or an `init` stays checked in debug builds only; release relies on the
  comparison of `page_lsn` with the redo LSN, on the map of slots and on this check.
- *`check` as the server.* It requires the server's segment size (64 MiB), pages of rows have 1 to 256
  columns, and the pages of a table must agree on schema version and columns.
- *The oracle.* A misdirected write is two faults; its source is a lost write, out of scope (P1-A7), so wrong
  answers after one stay excused, and that excuse also covered its target. The simulator gets the *stray
  write*: a write lands where it was meant to and a copy lands at a random place in `pages/main.db`, from any
  file. With no lost write the check stays exact, and a refusal is excused only if it names a slot that the copy
  hit; one round in nine of `storage` draws it. Without that excuse 74 of 2,000 seeds fail, so the copies are
  read and detected. A refusal of a page that redo could have repaired is accepted: the check is of
  correctness, not availability. Only targets in the page file are drawn: in the WAL a hit is judged as any
  prefix, which would excuse a lost committed record.
- *Not done.* A second table in the workload: a static one is not exact, since lost writes of the space page,
  the mapping and the system root, which both share, can hurt it; it is coverage, not an oracle, and stays a
  Phase 2 item with several tables at once (broad review A1). The overlay of `check` keeps opening every file
  at its start: an unrelated FIFO or link makes it exit 1, which is honest, while opening lazily would need the
  names and types kept as the server lists them. The lazy comparison of `page_lsn` stays in Phase 3.
- *The manifest copies in the server's order.* The first refused copy decides: damage in copy a and a newer
  format in copy b is damage (exit 3), as the server refuses it; the reverse cannot be checked (exit 1).

**Broad review B1.** Pages that pass their checksum but break their format, and records that pass theirs but
lie, must not panic or overwrite another page. Decided after two rounds of EGM review (design, inventive
catalyst, zoom-out, codebase details); the second round followed a flaw that the scenario `pages` found in the
first outcome.

- *Every page is checked once as it comes into memory.* The pool calls a `check` hook, set by the database like
  `apply`, on every page it reads from the file and on every image that redo restores: B+tree nodes get
  `Node::problem`, pages of rows `HotPage::problem`, the system root `System::read`. A broken page fails the
  read as damage (XX001). Records keep a page whole once it is (P1-A21, P1-A22), so no owner meets a broken
  page; the check of 10B before an update in place, and its bitmap per table, are gone. Cost: 0.4–2.7 µs per
  page read from the device, nothing on a hit. Redo also refuses an `INSERT` into an inner node whose child is 0.
- *A new slot is not in use.* Slots are given out in order and new mapping pages get the slots after the new
  pages, so the highest slot in use is that of the last page, of its leaf or of the page above that.
  `allocate` refuses counters whose next slot is not above all three (XX001), through pages it reads anyway. A
  part of that path that is not mapped counts nothing, for databases of tests that begin at a high ID; so a
  space page whose two counters are both damaged in agreement can still give out a slot in use.
- *Redo creates a page only at its own slot.* The mapping's records of a group come first
  ([mapping.md](../format/mapping.md#records)); a group that changes nothing is dropped, and the mapping's
  pages get their bytes back. Redo then allows a page that starts from empty only at the slot that an entry of
  its group gave it, inside the window of the group's counters, each slot once; and records for the whole redo
  which page each slot belongs to, so that no slot goes to two pages. A page restored from an image at a slot
  that redo has not seen must lie inside the file, and the slot must not hold an intact page sealed for another
  ID: slots are never given out twice, so an intact page there is this one, and a torn one guards nothing.
  Redo does not ask the mapping: its pages in the file may be torn until their own records have restored them,
  which the first outcome missed (seed 78 of `pages`). Cost: one read per image during recovery, that is per
  page changed since the redo LSN; the map of slots holds one entry per such page and is dropped when the log
  is attached. Checking images against the mapping after the last record instead, with fewer reads, needs the
  pages from images kept from being written until then; a Phase 2 item. The threat is the same as damage to the
  page file itself: these checks contain bugs and misplaced writes, they are no defence against someone who
  can write the files.
- *Errors.* A page of a newer format is `0A000` in `columnitectl check` too (exit 1, not 3); a last page of rows
  that disagrees with the schema while the first agrees is damage, not a wrong schema; `ENOSPC` on a write of the
  page file is `53100`; hints name `memory.limit`. `verify` looks for a misplaced page only below the next
  slot, a WAL file larger than a segment is not one that a creation left, and `columnitectl check` opens the
  directory with `O_NOFOLLOW | O_DIRECTORY`. `verify`'s bitmap of slots can still reach `next slot / 8` bytes
  when a space page and a sparse file claim that much; it is an offline tool, and the memory is one bit per
  16 KiB that the file claims.

### P1-A23. `columnitectl check`, reviewed before implementation

Three EGM reviewers (design, inventive catalyst, zoom-out) read the draft.

**Decision.** `check <DIR>` opens the database with the engine itself, on an overlay that
reads the real files and keeps every write in memory. Then it takes a checkpoint in the
overlay, closes the database and reads every page from its slot, without the pool.

| Alternative | Why not |
| --- | --- |
| Refuse a database that needs recovery | Useless after a crash, when it is needed most |
| Recover in place | A check must not change what it checks |
| Copy the directory first | Needs the space and the time of a second database |
| A recovery of its own in the tool | Would check the tool, not the engine |

**Rules.**

- The overlay is a `Disk`; tasks, time and file handles come from `SimEnv`. Written blocks of
  4 KiB are kept per file, not per name, so that they follow a rename. Blocks of zeros take
  no memory. At 4 GiB of changes the check gives up with a message. A test compares the
  overlay with `SimDisk` under random operations.
- `storage::verify` checks the page file: header, space page, the mapping, every checksum,
  `page_lsn` against the end of the log, and all that `storage::check` finds. Every page ID
  and every slot that was given out must be used exactly once. An unreachable page is a
  fault, because nothing of Phase 1 may leave one. The scenario `table` ends with it, so the
  seeds of the gate test the code of the tool too.
- Every index entry must belong to a live row, once. Whether its key agrees with the row
  needs the schema, which the page file does not have in Phase 1; `check` does not claim it.
- It takes the lock of the server on the directory and refuses links.
- One unusable copy of the manifest is a note, not a fault: a crash can leave it.
- The first fault ends the check. Exit codes: 0 good, 1 cannot be checked (I/O, lock, memory,
  another version, no database), 2 usage, 3 damaged.
- `check` judges the state after recovery. It does not prove that the server can open the
  database: there may be no space, or no right to write.

**The gate scenario** is `storage`: the scenario `table` on a disk that also flips bits, loses
writes and puts them elsewhere. P1-D12 is made more precise:

- A misdirected write in the page file is two faults. What it overwrites is detected. The
  page it was meant for keeps its old contents, which is a lost write and out of scope
  (P1-A7).
- Bit rot in the last durable batch of the log looks like a torn tail, as a lost write does.
  The scenario `wal` judges each case exactly; `storage` then accepts any prefix.
- After bit rot in the page file alone, every answer must still be right, and the error must
  name a slot in which a bit was flipped.

**Closing Phase 1.** In this order: the tool, storage faults in the simulation, fuzzing,
loader and benchmarks; rehearsals; the reviews of ADR 0021 and their fixes; then the commit
is frozen for the long runs and the gate report. A later change of the engine or of a format
repeats the runs, a change of documents or tools does not.

- The loader fills an ordinary table with one index through `Table::insert` and takes its own
  checkpoints, because nothing else does. This replaces the bare tree of P1-D13.
- `columnite-bench` measures inserts, commits, lookups with page misses and the memory of an empty
  database on `uring`. Criterion stays for pure functions.
- Links and mounts below the data directory (the rest of P1-A18) remain in Phase 1 (P1-A24).

**Review 11A.** The review found that `check` was more lenient than the server, and the
oracle of `storage` more lenient than P1-D12:

- `check` compared `page_lsn` with the end of the log after its own checkpoint, whose record
  lies a block or more beyond. It now uses the position right after the opening, which is what
  the server compares a page with when it reads it. That is also what it prints as `log_end`.
- It read the manifest before the opening and gave up (exit 1) when no copy could be used, or
  one could not be read. Now such a copy is a note, the opening judges as the server does
  (both damaged: exit 3), and a copy is read up to its size and one byte.
- Index entries must have an empty value and a key longer than the row ID. Pages of the
  mapping need owner, flags, count and free 0; pages of rows flags 0, and zeros in the states,
  values and null bits of slots not used yet and in all padding. Faults found by
  `storage::check` and `page_lsn` beyond the log name the slot.
- The overlay forgets the blocks of a file that is gone, refuses a rename onto a directory, and
  refuses a file that was replaced between looking at it and opening it.
- The oracle: a flipped bit explains only an error that names its own slot (`in slot 1 of`,
  not `slot 10`), and slot 0 only an error of the file header. One hit copy of the manifest
  excuses a refusal only if the other copy is unusable on the disk: torn writes are not
  injected faults, so the checker reads it. A manifest fault before the last opening, which
  repaired it, no longer excuses anything, and a lost write counts from the crash that loses
  it, since until then it reads back.
- `check` says in its help and output that index keys are not compared with the rows' values,
  nor unique indexes for doubles.

**EGM review of the fixes.** `egm-design`, `egm-inventive-catalyst` and `egm-zoom-out` reviewed
the note. Adopted: the position after the opening rather than the end that recovery found
(the design review showed pages may legitimately lie above that end after a fault in the last
batch of the log, which the server serves); decoding the other copy of the manifest instead of
new bookkeeping of unsynced writes at a crash (zoom-out); counting lost writes in the oracle
rather than moving their record in `SimDisk`, which the scenarios `wal` and `manifest` rely on.
Deferred: refusing, in the pool, a page whose `page_lsn` lies between the recovered end and the
position after the opening, and a bit per slot for pages written since the opening, which
would catch stale pages that look plausible (Phase 3, with the expected `page_lsn` of P1-D14);
an error that carries the slot as data instead of text (Phase 2, with the error codes).

### P1-A24. No links or mounts below the data directory

The last part of P1-A18. It ends the trust in links of Phase 0 and takes `openat2` out of P1-A12.

**Why.** If `wal/` is a link or a mount, the log can be on a file system whose locks other
machines do not see, or a copy of the data directory can share its log with the original. The
check of the file system at the start looks only at the data directory itself.

**Decision.** The kernel refuses them while it resolves a path: every file and directory is
opened by `openat2` with `RESOLVE_BENEATH`, `RESOLVE_NO_SYMLINKS`, `RESOLVE_NO_MAGICLINKS` and
`RESOLVE_NO_XDEV`. `mkdirat`, `unlinkat`, `renameat` and `statx` have no such flags. They get the
directory of the file, opened that way for this one operation, and a name without `/`.
`openat` is no longer among the ring's operations.

| Alternative | Why not |
| --- | --- |
| Check `wal/` and `pages/` once at the start | A later change goes unnoticed, and the next path is resolved through it |
| Keep both directories open | Saves one request on operations that happen once per segment or checkpoint, and needs a rule for when they are opened and created |
| `lstat` before each operation | Another process can change the path in between |

**Consequences.**

- `wal/` cannot be on a device of its own. Who wants another device puts the whole data
  directory on it. A setting for the log's place could come later; it would need its own check
  of the file system, its own lock and a rule for copies. No phase plans one yet.
- The error is `SysError::Foreign`, and the errors of storage and the log pass on its hint.
  Creating a database beside a prepared link or mount says the same, not that a manifest is lost.
- The data directory itself may still be reached through a link. Hard links are not noticed.
- Below a subdirectory, `create_dir` and `remove` take two requests and `rename` four. If the
  future is dropped before the last one is submitted, nothing changes.
- `columnitectl check` refuses links by itself, also on macOS, but does not look for mounts:
  it judges the files, not whether the server would accept their place. On Btrfs a subvolume
  inside the data directory is no mount. The server accepts it, but this is not tested.

**EGM review.** `egm-design`, `egm-inventive-catalyst`, `egm-zoom-out` and `egm-codebase-details`
read the change. No blocker. Adopted: the error of its own with a hint that helps, the prepared
link at creation, `EXDEV` read as a mount only when a path is opened, the payload in the Miri
test. Rejected: directories that stay open, and a second place for the log now.

### P1-A25. Memory while a database opens

**Why.** The gate item asks that the empty engine's memory be measured and compared with the
50 MB target (02-architecture-and-rules.md; "under 50 MB when idle" in 01-research.md). Opening
read every segment of the log whole, 64 MiB, into memory it wrote byte by byte. Creating or
opening an empty database therefore peaked at about 71 MiB, although the open database holds
about 6 MiB. 02 also asks that buffers be allocated as needed, not at startup.

**Decision.** `read_segment` reads a whole segment with `columnite_sys::io::read_sparse`: a new
buffer that starts as zeros, into which only the blocks that are not all zeros are copied. The
allocator takes such a buffer from the operating system as zeros, so the part of a segment the
log has not reached stays memory the process never touches. The scanner gets the same bytes as
before and is unchanged. The budget still reserves the worst case: one segment, what is kept,
and the copies of a group that goes on (`fn open` in `columnite_wal`).

| Alternative | Why not |
| --- | --- |
| Run the scanner's look-ahead over pieces of the file | Lowers the peak too, but changes the reviewed log reader; the sparse read gets the same without that |
| A default segment of 16 MiB | Sizes are constants in Phase 1 (P1-D1, P1-A15), so a later change helps only new databases; four times the creations, each filled with zeros and fsynced |
| `mmap` | The look-ahead touches every page, so they become resident; it bypasses the `Disk` trait and the simulator, and a short file raises `SIGBUS` |
| Keep it and report the peak | The cheap fix above exists |

**Consequences.** The opening peak follows how far the log reaches, not the size of a segment. A
log full of records still needs one segment of resident memory while it opens. That fits in the
256 MB a machine must have at least. The saving depends on the allocator, so the gate report
gives the peak measured on the rig next to the memory of the idle database. Review 3B measured it
with glibc: a 64 MiB segment is above glibc's largest `mmap` threshold (32 MiB), so its untouched
pages stay unmapped; a 1 MiB segment may come from the heap, zeroed and resident. Its Linux test
checks the 64 MiB case.

**EGM review.** `egm-design`, `egm-inventive-catalyst` and `egm-zoom-out` read a first draft that
only documented the peak. No blocker. Adopted: the sparse read (inventive catalyst); the correct
reasons against a smaller segment, since its size is fixed in Phase 1; the full bound of the
budget; the target's own wording. Rejected for now: the streamed look-ahead.

### P1-A26. Checkpoints that nobody has to ask for

**Why.** P1-D6 promises a checkpoint every 1 GiB of log or 5 minutes, and P1-A15 one at a clean
shutdown and when the database becomes idle. None of it existed: `Store::checkpoint` ran only when
called. So the log grew without limit, a full disk left writers waiting in `Wal::space_short` for a
checkpoint that never came, and a closed database still depended on its last WAL block.

**Decision.**

1. **One task takes every checkpoint.** `Store::open` spawns the *checkpointer*. `Store::checkpoint`
   only asks it for one and waits until a checkpoint that began after the request has ended, with
   its result. Dropping the call drops only the wait, never a manifest update half done. So two
   checkpoints never run at once, and nothing panics.
2. **Triggers.** "The log has grown" means that a group ends past the end of the last checkpoint
   record (after opening: the end of the opening's records), `Wal::last_group_end`. The padding of
   a batch does not count, and a group in the same block as the checkpoint record does (review 6A:
   comparing the insert position with the end of that block missed such a group at closing, and
   counted a padding into the next block as growth). A checkpoint starts
   when it is asked for, when the log is short of space (`Wal::space_short`), or, only while the
   log has grown:
   - the log has grown by `wal_bytes` (1 GiB) since the last redo LSN;
   - `interval` (5 min) has passed since the last checkpoint;
   - the log has not grown for `idle` (5 s).
   While the log is marked full, only a request and a lack of space start one: the reserve of P1-A17
   pays for checkpoints that free space, not for the others. The mark stays while the headroom
   lasts: only a request that does not fit, a hopeless checkpoint or a removal clears it. Then the
   log wakes the task, which takes what has come due meanwhile (review 6B; 6A had it look again
   every second, which kept an idle database awake for ever).
3. **No polling.** The task sleeps on three things at once (a hand-written select): its own waker
   for requests and stopping; `Wal::watch(at)`, which `State::update` wakes when the log is short of
   space, reaches `at`, or is no longer full when it was at the start of the watch; and a timer for
   the earlier of the interval and idle deadlines. The timer is set only while the log has grown
   and is not full, so an idle database has no timer and the simulator still reports a deadlock
   instead of running into its step limit. EGM review of 6B (`egm-design`,
   `egm-inventive-catalyst`, `egm-zoom-out`): waking on the end of the mark, rather than waiting
   for the next group, because a cleared mark is not always followed by a group (a request that is
   cancelled, refused for memory, or never written).
4. **Errors.** After `DiskFull` or `OutOfMemory`, an automatic checkpoint is tried again after a
   second; a requested one reports the error. `Closed` ends the task quietly. Any other error has
   already stopped the log (a failed manifest update, an I/O error of the pool); the task keeps it,
   ends, and every later request and `close` return it.
5. **Closing.** `close` tells the task to stop and waits for it: a checkpoint under way is finished,
   not cancelled. Then, if the log has grown and nothing has stopped, it takes the last checkpoint
   itself. Its error is returned, but the pool, the log and the page file are closed in any case.
   After `DiskFull` here the database is still consistent; the next opening redoes the log.
6. **Settings.** `store::Config::checkpoints` holds the three values; zero turns one off, and
   `Checkpoints::OFF` turns off the checkpointer and the one at closing (`columnitectl check`).
   The TOML keys `checkpoint.wal_bytes` and `checkpoint.interval` come with the server and its
   duration parser (P1-D6, C 7); `idle` gets no key.
7. **Simulator.** The `pages`, `tree` and `table` scenarios use small values, so that automatic
   checkpoints run between and during their own, and count them in their coverage. The oracle needs
   no change: a checkpoint changes no logical state.

A `Store` dropped without `close` leaves its task running, as the tasks of the log do.

| Alternative | Why not |
| --- | --- |
| Poll once a second | Wakes an idle database for nothing, delays the answer to a full disk, and hides deadlocks in the simulator |
| Check the triggers after every commit | The idle and interval triggers need a timer anyway |
| Explicit calls take their own checkpoint and wait for one under way | A dropped call would leave the manifests taken and every later checkpoint waiting |
| Leave it to the server | The disk-full wait and the unbounded log are defects of the storage engine |

**EGM review.** `egm-design`, `egm-inventive-catalyst`, `egm-zoom-out` and
`egm-implementation-readiness` read a first draft that polled once a second and let explicit calls
take their own checkpoints. Design and readiness found it not ready. Adopted: all checkpoints in the
task (a dropped call broke every later one); "grown" measured from the end of the last checkpoint
record (otherwise the idle trigger fires for ever); only space-freeing checkpoints on a full disk
(the reserve); a select instead of polling, with `Wal::watch` and a timer only while the log has
grown; retry of `OutOfMemory` as well; no new stop of the log, since every other error has stopped it
already; small values and coverage in the simulator. Rejected: a growing back-off after `DiskFull`.

### P1-A27. What a failing seed records, and what is shrunk

**Why.** Review 1B found that a failure recorded `ops=`, which meant a task's workload size for one
failure and the shrunk number of rounds for another, that the replay ignored it, that the command
line could not run a shrunk case, and that the commit was not recorded. Phase 0 D4 asks for the
seed, the workload size, the fault settings, `RNG_VERSION` and the commit; A4 moved shrinking here.

**Decision.**

1. A line of `regressions.txt` is `<scenario> seed=<u64> rounds=<n> rng=<version> commit=<hash>`.
   `rounds` is what the replay runs, 0 for all. The workload size and the fault settings follow from
   the seed, `RNG_VERSION` and the commit, so they are not repeated. Older lines with `ops=` replay
   all rounds.
2. Shrinking cuts a failing seed to the fewest rounds that still fail. `--rounds R` runs that case,
   and the reproduction command names it.
3. Shrinking the operations inside a round and switching faults off one by one is left for the
   transaction scenarios of Phase 2: it needs a workload that can drop an operation without changing
   the random draws of the next, which the scenarios of Phase 1 do not have. `shrink::Case` already
   has the switches. Switching faults off also needs the Phase 0 faults to draw nothing while
   they are off, as the Phase 1 faults already do; today they draw, which changes no outcome but
   would make a switched-off fault shift the draws after it. That change comes with the switches,
   since it changes every trace.

Not an EGM decision: it changes the tooling, not the engine, and gives up nothing D4 records.

### P1-A28. A page or segment size is versioned only through the format

**Why.** `page.md` promised that a format 1 page file with another power-of-two page size from
4096 to 65536 is intact and newer (`0A000`), so that a later release could change the size without
a new format. Review 2B found the promise unkeepable: slot 0 is one page long, so in a 4 or 8 KiB
file the first 16384 bytes hold slot 1 after the header, and decoding reported damaged padding
(`XX001`, "restore from a backup") before it read the size; a 4 KiB file of three slots is shorter
than one of our slots. Only 32 and 64 KiB worked, because readers take at most 16384 bytes. The
manifest made the same promise for any page or segment size, even 0.

**Decision.**

1. Format 1 of the page file has 16384-byte pages; format 1 of the manifest has that page size and
   the segment sizes of its table. Any other value is damage, `XX001`.
2. A release that changes a size raises the format. The frozen bytes (magic, format, checksum)
   then tell any older release "newer" (`0A000`), for a slot 0 of any length, which decoding
   already handled.
3. `PageError::is_unsupported` and `CopyError::is_unsupported` accept only a format above 1.
   `dump-page` treats such a header as damaged slot 0, so a given cluster ID is used.

| Alternative | Why not |
| --- | --- |
| Keep the promise: read the size first and check the padding only up to it | A second way to "newer" through a field that is not frozen, with its own read lengths in every reader, so that a release could change the size without a new format; nobody needs that |
| Freeze the size field and always read the first 4096 bytes | One more frozen field for ever, for the same unneeded freedom |

**EGM review.** `egm-design`, `egm-inventive-catalyst`, `egm-zoom-out` and
`egm-codebase-details` read a note proposing this for the page file only. All four approved it and
all four found that the manifest made the same promise and had to follow, or the same field would
mean "newer" in one file and "damage" in the other; adopted. They also corrected the note: 32 and
64 KiB pages worked as promised, since readers take at most 16384 bytes (the decision turns them
into damage on purpose), and the rule that new page types and reserved bytes raise the format is
in `page.md`, not in P1-D1. The full list of places to change came from `egm-codebase-details`.

## Order of work

Each step is a pull request with its tests and, where it touches a format or `unsafe`, its
format document and S4 reviews. Steps 1 to 6 are a vertical slice that exercises gate items
1 to 3 before the B+tree exists (Z 3).

1. **Simulator faults and the checker skeleton:** in `columnite-sys`, lost writes after fsync,
   misdirected writes, seeded bit rot, disk full, a latency distribution; in `testing/sim`, the
   reference-model checker, the fault oracle and shrinking.
2. **Page format:** header, verification, file header; `dump-page`; `docs/format/page.md`.
3. **WAL** (P1-A15): a. the format and its reader: segments, records, atomic groups, chained CRCs,
   the corruption look-ahead; `dump-wal`; `docs/format/wal.md`. b. the writer, in three pull
   requests (P1-A17): group commit, credit, segment creation, opening; the simulator's process kill.
4. **Manifest, creation and the directory lock** (P1-A18), in six pull requests;
   `docs/format/manifest.md`.
5. **Buffer manager** (P1-A19, S4): pool on one thread, closure API, page records, writers.
6. **Recovery and checkpoints** over a test resource manager (fixed-slot key-value pages),
   checked against the model with crashes at every I/O and the faults of step 1.
7. **Page mapping** with high-water allocation.
8. **B+tree** with splits, checked against a `BTreeMap` model, with concurrent tasks in the simulator (P1-A19).
9. **`columnite-types` and key encoding** (independent; may run in parallel at any point).
10. **Hot row page, system root, row ID tree, indexes and the table.**
11. **`columnitectl check`, micro-benchmarks, the gate report**, then the billion-key run with the
    first measurement round on Google Cloud; one million seeds at the gate, ten million once all phases are
    done (P1-A29). Also: `dump-page`
    shows the common header of a page whose type format is newer (S4 review of P1-A16).

The hardware CRC (ADR 0019) was written before this revision.
