# Review brief: write-ahead log format and reader

The brief for the S4 reviews of step 3a of Phase 1 (ADR 0015 item 2). Reviewers get the
[prompt](s4-review-prompt.md) with this brief and one lens below. The writer, the opening of a
log and its crash tests are step 3b and get their own brief.

## Scope

- Specification: `docs/format/wal.md`.
- Code: `crates/wal/src/segment.rs`, `crates/wal/src/record.rs`, `crates/wal/src/scan.rs`, and
  `dump-wal` in `tools/columnitectl/src/wal.rs`. `crates/wal/src/testlog.rs` is the tests' model
  of the writer; a wrong model would hide defects, so check it against the specification.
- Documents you may read: `docs/design/05-phase-1-decisions.md`, P1-D1, P1-D2, P1-D4, P1-D6,
  P1-D12, P1-A13 and P1-A15 (the author's claims; where P1-D4 and P1-A15 differ, P1-A15 is meant);
  `docs/format/README.md`.

After a crash this code decides which operations survive. Two kinds of mistake are equally bad:
dropping acknowledged operations without saying so, and calling a healthy log corrupt, because
then the database does not open.

## Questions

1. Does the code write and read every field of the segment header and of a record at exactly the
   offset, size and byte order the specification gives, and is every byte specified?
2. Can any input make `SegmentHeader::decode`, `SegmentHeader::verify`, `Record::decode`,
   `LogScanner` or `dump_wal` panic, overflow, or loop without end? Can a hostile file make them
   unreasonably slow, beyond what the code documents?
3. Suppose a writer follows the specification and crashes at any moment, losing any part of what
   it wrote after its last successful fsync. Does the scanner always succeed, and is its end
   never below the last acknowledged group? (A "no" is a healthy log called corrupt, or lost
   data.)
4. The same after a second crash, including a crash while the previous opening was writing its
   open record.
5. Suppose bytes of a batch that was followed by a later batch are damaged. Is that always
   reported as corruption, if at least one record of a later batch is intact? Are there cases
   that are not detected and that the specification does not name?
6. Are positions near the end of a segment (0, 8, 16 and 24 bytes left) treated the same
   everywhere: record starts, end of log, redo position, minimum, durable claims?
7. Are atomic groups reported only when complete, whole, in order and once, also when they cross
   segments? Are incomplete ones never reported?
8. Is `LogEnd` (`end`, `prev_crc`, `durable`) always right for a writer that continues the log?
   In particular, is `durable` never too high?
9. Is a log of another database, of another timeline, of an unknown format or with a missing or
   misnamed segment refused, and with the right error class?
10. Is the specification enough to write an independent reader and writer, and does its test
    vector follow from it? Is anything in it contradictory?
11. Are the rules the specification sets for the writer (Writing, Opening) sufficient for the
    reader's conclusions? Look for a sequence that follows every rule and still loses an
    acknowledged group or makes a healthy log look corrupt.

**Blocking:** a "no" to 1, 3, 4, 6, 7, 8, 9 or 11; a panic or an endless loop in 2; an undetected
case in 5 that the specification does not name.

## How to try to break it

- Tests go in the `tests` module of `crates/wal/src/scan.rs`, `record.rs` or `segment.rs`, or of
  `tools/columnitectl/src/wal.rs`.
- Commands: `cargo test -p columnite-wal -p columnitectl`; Linux:
  `sh docker/test.sh cargo nextest run -p columnite-wal -p columnitectl`.
- Ideas: your own small writer, written from the specification alone; every subset of lost 512-byte
  or 4 KiB pieces of the last batch; crashes in sequence; groups and batches that end 0 to 32 bytes
  before a segment's end; logs without the last segments; user data that imitates records.

## Lenses

**Lens A, durability and corruption.** Crash sequences: what a crash, a torn, lost or misdirected
write, bit rot or a foreign file leaves on disk, and whether the scanner draws the right
conclusion from it each time.

**Lens B, specification and compatibility.** Whether the specification alone is enough to write an
independent reader and writer; agreement between the specification and the code; versioning and
the reserved fields (timeline, page space, transaction fields); robustness against hostile files.
