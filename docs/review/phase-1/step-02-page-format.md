# Review brief: Phase 1 step 2, page format

Step 2 of the order of work in `docs/design/05-phase-1-decisions.md` defines `pages/main.db`: the
file header in slot 0, the common 32-byte page header, the checksum bound to the database and the
slot, the reserved bytes, verification on read, and `columnitectl dump-page`. The format is hard to
change once data exists, and its decoder is the last defence against corruption: a defect here
either loses data or returns damaged data as valid. The governing notes are P1-D1, P1-D2, P1-D12
(fault oracle, page-file rows), P1-D14 (reserved fields) and the amendments P1-A13 (checksum seeded
with cluster ID and slot), P1-A14 (slots below 2^32) and P1-A16 (64 reserved bytes). This brief
replaces [formats-s4.md](../formats-s4.md) for the page file and keeps its questions. Reviewers get
the [prompt](../s4-review-prompt.md) with this brief and one lens below.

## Scope

- Specification: `docs/format/page.md`; `docs/format/README.md` (conventions).
- Design: `docs/design/05-phase-1-decisions.md`, P1-D1, P1-D2, P1-D12 (page-file rows), P1-D14,
  P1-A13, P1-A14, P1-A16; `docs/adr/0020-cryptography-policy.md`, the section on the 64 reserved
  bytes.
- Code: `crates/buffer/src/page.rs` (`PageHeader`, `PageCodec`, `FileHeader`, `PageError`,
  `check_reserved`) and its `tests` module; `Slot` in `crates/base/src/id.rs`; `dump-page` in
  `tools/columnitectl/src/lib.rs` (`parse_args`, `dump_page`, `run_with`, `read_file`) and its
  `dump_tests` module.
- Where the codec is called (read only for the contract): `PoolError::Page` in
  `crates/buffer/src/pool/error.rs`, the read and write paths in `crates/buffer/src/pool.rs`
  (`verify`, `seal`), `crates/buffer/src/mapping.rs` (`initial`).
- End to end: the scenario `testing/sim/src/pages.rs`, where every page the pool reads or writes
  passes through the codec under crashes, kills, torn writes and I/O errors. The fuzz target
  `testing/fuzz/fuzz_targets/pages.rs` runs log changes on the page types. Neither is a claim
  about the codec. Question 11 asks what they cover.

Out of scope: the layouts of the page types (mapping: step 7; B+tree: step 8; hot row and system
root: step 10); the pool, redo and full page images (steps 5 and 6); the checks of slot 0 at
opening (cluster ID agreement, a never-written slot 0 with a manifest: step 4); `columnitectl check`
(step 11).

## Questions

1. Does the code write and read every field at the offset, size and byte order that `page.md`
   gives, in the page header and in slot 0? Is every byte of a page and of slot 0 specified?
2. Does verification reject what `page.md`, Verification, says it rejects, in that order, and
   accept every valid page? Compare its list of valid types with `PageType::from_u8` and with the
   type table above it. Can any input of any length make `verify`, `verify_checksum`,
   `read_from`, `check_reserved` or `FileHeader::decode` panic?
3. Is a single-bit flip anywhere in a sealed page always rejected? Is damage confined to four
   consecutive bytes, including the bytes across the checksum field, always rejected, as `page.md`
   claims? Is a page written to the wrong slot always rejected, for every pair of slots from 1 to
   2^32 − 1? Can a slot outside that range reach the codec?
4. Can an all-zero slot, a page of another database, slot 0 overwritten by a page, or a page
   written over slot 0 be taken for valid data? Is the `NeverWritten` test before the checksum
   sound? Does it hide any damage, for example a zero checksum over a page that is zero except for
   one byte?
5. Can damage ever be reported as a newer format (`0A000`) instead of `XX001`? Is format 0 always
   damage? Does `FileHeader::decode` interpret any field before its checksum has held? Can a later
   format be introduced without this release misreading it, given what `page.md` freezes?
6. Reserved bytes: does `verify` refuse a set byte even when the checksum holds? Does `seal`
   refuse it before it changes the page? Can any caller in the engine reach `seal` with bytes that
   came from the log or from disk, so that the P1-A16 panic stops the database at every start?
7. Is the test vector in `page.md` reproducible from the specification alone? Does the code store
   `page_lsn` as the end LSN, as the specification and P1-D2 say?
8. Errors: does every `PageError` map to the right SQLSTATE (`XX001`, `0A000`)? Does the reader's
   error (`PoolError::Page`) name the file, the slot and the page ID? Can the hint lead an operator
   to destroy data that could be recovered?
9. `dump-page`: does it read only the requested slot and slot 0, never write, and never print
   `status: ok` for a slot that the engine would refuse (apart from the page ID)? Check its
   behaviour with a damaged, newer or foreign slot 0, with `--cluster-id`, a truncated file, and
   slot arguments at 0, 2^32 − 1 and 2^32. Is exit code 0 for a damaged page intended and
   documented?
10. Do the design notes, the specification and the code agree? Look at P1-D2's type list, the type
    table and the verification list in `page.md`, and the reserved fields of P1-D14 that belong to
    this format.
11. Coverage: does any scenario put bit rot or a misdirected write into `pages/main.db` and check
    the error that results? Does any fuzz target reach `PageCodec::verify` or
    `FileHeader::decode`? If not, what would find a decoder panic or a false accept?
12. Cost: each read pays one CRC32C pass over 16 KiB and scans for zeros and for the reserve. Is
    any page scanned more than needed on the hot path? Is the all-zero scan bounded on a valid
    page?

**Blocking:** a "no" to the first question of 1, or to 2 (a valid page refused, a damaged one
accepted, or a panic), 3 or 4; a "yes" to the first question of 5 or to the last of 6; a wrong
SQLSTATE or a missing slot in 8; for 9, a write or `status: ok` for a damaged slot; for 10, a
disagreement on a byte or value that a reader interprets.

## How to try to break it

- Tests go in the `tests` module of `crates/buffer/src/page.rs` or the `dump_tests` module of
  `tools/columnitectl/src/lib.rs`.
- Commands: `cargo test -p columnite-buffer --lib page::tests` (about 10 s with the build);
  `cargo test -p columnitectl dump`; `cargo test -p columnite-sim --lib pages::` (about 15 s);
  many random runs: `cargo run -q -p columnite-sim --profile sim -- pages --seeds 100000` (about
  two minutes); fuzzing the page types:
  `cd testing/fuzz && cargo +nightly fuzz run --fuzz-dir . pages -- -max_total_time=600`; Linux:
  `sh docker/test.sh cargo nextest run -p columnite-buffer -p columnitectl -p columnite-sim`.
- Ideas:
  - Write an independent reader from `page.md` alone, in another language or in a test that does
    not use `page.rs`. Check the test vector, then compare its verdicts with `verify` on random
    pages: sealed, sealed and damaged, sealed for another slot or another cluster ID.
  - Proptest or a fuzz target over arbitrary bytes of every length into `verify`,
    `FileHeader::decode` and `dump_page`: no panic, and nothing accepted unless it was sealed.
  - Every type byte, format value and owner value against the verification order; slot 0 with each
    field damaged in turn; a page torn at every 512-byte boundary between two sealed versions.
  - A deliberate bug: leave the slot out of the checksum, or check the format before the reserved
    bytes. Which test fails? Then a bug in `dump_page` that prints `ok` when only the reserved
    bytes are set.

## Lenses

**Lens A, durability and corruption.** Questions 2 to 7 and 11: what a crash, a torn or
misdirected write, bit rot or a file of another database leaves on disk, and whether the decoder
catches each case before any byte is used.

**Lens B, specification, errors, tools and performance.** Questions 1, 5, 8, 9, 10 and 12: whether
the specification alone is enough to write an independent reader, agreement between the design,
the specification and the code, versioning, errors and hints, `dump-page`, and cost.
