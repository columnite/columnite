# Review brief: persistent formats

The brief for the S4 reviews of Columnite's on-disk formats (ADR 0015 item 2: persistent
formats get their brief before their first review). Reviewers get the
[prompt](s4-review-prompt.md) with this brief and one lens below. The scope grows with each
Phase 1 format; this version covers the page file.

## Scope

- Specification: `docs/format/page.md`.
- Code: `crates/buffer/src/page.rs` (`PageCodec`, the decoder and encoder), `Slot` in
  `crates/base/src/id.rs`, and `dump-page` in
  `tools/columnitectl/src/lib.rs`.
- Documents you may read: `docs/design/05-phase-1-decisions.md`, P1-D1, P1-D2, P1-D12,
  P1-D14 and P1-A16 (the author's claims); `docs/adr/0020-cryptography-policy.md`, the section on
  the 64 reserved bytes; `docs/format/README.md`.

A format is hard to change once data exists, and its decoder is the last line of defence
against corruption: a bug here either loses data or returns damaged data as valid.

## Questions

1. Does the code write and read every field at exactly the offset, size and byte order the
   specification gives?
2. Is every byte of a page and of slot 0 specified (no byte whose meaning or required value is
   undefined)?
3. Does verification reject every damaged page the specification says it rejects, in the stated
   order, and accept every valid one? Can any input make it panic? Can `seal` produce a page that
   verification refuses because of its size or its reserved bytes?
4. Is a single-bit flip anywhere in a sealed page always rejected? Is a page written to the
   wrong slot always rejected, for every pair of slots the types allow, including a copy of the same logical page from another slot
   (the slot is part of the checksum)?
5. Can an all-zero slot, a slot of another database (other cluster ID) or a file with another
   page size be mistaken for valid data?
6. Is the LSN convention (`page_lsn` = end LSN; apply if `record.start >= page_lsn`;
   write only when durable up to `page_lsn`) stated without contradiction, and does the code
   store what the specification says?
7. Are version numbers checked so that a future format is refused rather than misread?
8. Do the fields reserved for later phases (P1-D14) that belong to this format exist, and are
   reserved type values refused today?
9. Does `dump-page` read only the requested slot and slot 0, never write, and report damage
   without misreporting it as valid?
10. Is the checksum (cluster ID, slot, bytes 4..) specified precisely enough to reproduce the
    test vector in `page.md` from the specification alone, and do the detection guarantees it
    states hold?

**Blocking:** a "no" to 1, 3, 4, 5, 7 or 10, or a "no" to 2 for any byte a reader interprets.

## How to try to break it

- Tests go in the `tests` module of `crates/buffer/src/page.rs` or the `dump_tests` module of
  `tools/columnitectl/src/lib.rs`.
- Commands: `cargo test -p columnite-buffer -p columnitectl`; Linux:
  `sh docker/test.sh cargo nextest run -p columnite-buffer -p columnitectl`.
- Ideas: proptest over arbitrary 16 KiB inputs (no panic, never accepted unless sealed),
  multi-bit and burst corruption, a page sealed for one ID read as another, offsets at the
  edges of every field, type and format bytes at every value, the file header with each field
  damaged.

## Lenses

**Lens A, durability and corruption.** What a crash, a torn or misdirected write, bit rot or a
file from another database produces on disk, and whether the decoder detects each case before
any byte is used.

**Lens B, specification and compatibility.** Whether the specification alone is enough to
write an independent reader; agreement between the specification and the code; versioning and
room for the reserved fields; whether a later version can be introduced without misreading
data written by this one.
