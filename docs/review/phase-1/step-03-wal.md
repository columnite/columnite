# Review brief: Phase 1 step 3, write-ahead log

Step 3 of the order of work in `docs/design/05-phase-1-decisions.md` builds the write-ahead log:
the segment and record format with chained checksums, atomic groups and the corruption look-ahead;
its reader; `dump-wal`; and the writer with group commit, log space credit, segment creation and
removal, and opening after a crash or a kill. After a crash this code decides which operations
survive. Two mistakes are equally bad: dropping acknowledged groups without saying so, and calling
a healthy log corrupt, because then the database does not open. The governing notes are P1-D1,
P1-D4, P1-D12 and the amendments P1-A15 (the log, reviewed before implementation), P1-A17 (the
writer; where it differs from P1-D4 or P1-A15, P1-A17 is meant) and P1-A25 (the sparse read of a
segment at opening). This brief condenses the three earlier briefs, [format](../wal-s4.md),
[buffer and credit](../wal-buffer-s4.md) and [writer](../wal-writer-s4.md); read them for detail. New
here is the review of the whole step at once and of P1-A25. Reviewers get the
[prompt](../s4-review-prompt.md) with this brief and one lens below.

## Scope

- Specification: `docs/format/wal.md` (all sections); `docs/format/README.md` (conventions).
- Design: `docs/design/05-phase-1-decisions.md`, P1-D1, P1-D4, P1-D12 (log rows), P1-A15, P1-A17
  (all sections), P1-A25.
- Format and reader: `crates/wal/src/segment.rs`, `record.rs`, `scan.rs`; `dump-wal` in
  `tools/columnitectl/src/wal.rs` and its argument handling in `tools/columnitectl/src/lib.rs`.
- Writer: `crates/wal/src/buffer.rs`, `credit.rs`, `files.rs`, `open.rs`, `writer.rs`, `error.rs`,
  `lib.rs`.
- Sparse read (P1-A25): `read_sparse` and the shared loops `read_all`, `write_all` and
  `whole_blocks` in `crates/sys/src/io.rs`; `read_segment` in `crates/wal/src/files.rs`; the memory
  reserved in `fn open` and `Opening::replay` in `crates/wal/src/open.rs`.
- Test models: `crates/wal/src/testlog.rs` (the tests' writer) and `crates/wal/src/crashsim.rs`
  (a writer and disk written from `wal.md` alone). A wrong model hides defects; check both against
  the specification.
- Checker: the scenario `testing/sim/src/wal.rs`. What it accepts is a claim of the author too.
- Fuzz target: `testing/fuzz/fuzz_targets/wal_scan.rs`.
- Used: `crates/sys/src/sim/disk.rs` and `crates/sys/src/sim/mod.rs` (`kill`) for what the
  simulated disk and a killed process may do.

Out of scope: the manifest that holds the anchor and *K*, and the directory lock that ends a killed
process's I/O before the next opening (step 4; here they are duties the log places on its
callers); page records' meaning and redo (step 6); the callers of the writer (steps 5 and 6).

## Questions

1. Does the code write and read every field of the segment header and of a record at exactly the
   offset, size and byte order of `wal.md`, and is every byte, including fillers, padding and the
   unused bytes at a segment's end, specified? Is the specification enough to write an independent
   reader and writer, and does its test vector follow from it?
2. A writer follows `wal.md` and crashes or is killed at any moment, losing any part of what it
   wrote after its last successful fsync; this repeats, also while an opening writes its open
   record. Does the scanner always succeed, with an end never below the last acknowledged group?
3. Bytes of a batch that a later batch followed are damaged, lost or misdirected. Is that always
   reported as corruption when one record of a later batch is intact? Is there an undetected case
   that "What is detected" does not name?
4. Are positions 0, 8, 16, 24 and 32 bytes before a segment's or a block's end treated the same
   everywhere: record starts, group ends, end of log, redo position, durable claims, credit?
5. Is a position published as durable only after every byte below it is written and fsynced, in
   segments whose names are durable too? Can an error of a write, an fsync or a directory sync be
   followed by an acknowledgement of what it covered, or by more I/O of the flusher?
6. Does opening make everything it reports durable before it returns, also when what it read was
   only in the page cache of a killed process? Can it change or remove anything while the log may
   still prove corrupt, or remove a segment or byte a later opening needs? Does `replay` give
   exactly the groups of the first read, or fail?
7. Is the argument "Why it holds" (P1-A17, Space) right and implemented by `credit.rs`? Find an
   order of requests, groups, cuts, openings, creations and removals after which granted records do
   not fit, space is lost or returned twice, or two checkpoints and the openings can no longer be
   written. On a full disk, does appending always become possible again once segments can be
   removed, without attempts that repeat for ever?
8. Can a crash during the creation or removal of a segment leave a log that does not open, a gap in
   the numbers, or a file that is never removed? Is every future that the design allows to be
   dropped safe at every `.await`, with every disk operation run to its end and every file handle
   closed? Does every waiter wake, and can `close` wait for ever or return with I/O in flight?
9. `read_sparse` (P1-A25): are the bytes it returns always those of `read_all`, also with short
   reads, a read that ends inside a block, a file that shrinks between `len` and the read, and an
   `offset` that is not 0? On an error, can a caller use the half-filled buffer as if it were whole?
10. P1-A25 claims the opening peak follows how far the log reaches. Does the scanner's look-ahead,
    or anything else (`Vec::with_capacity` beside the fresh buffer, `kept`, `carry`, the copies of
    a long group), touch the untouched zero pages and make them resident? Does the claim depend on
    the allocator's threshold for taking memory from the operating system (glibc: at most 32 MiB),
    so that it holds for 64 MiB segments but not for the small segments of the tests? Is all memory
    that depends on the size of the log reserved from the budget and given back, and is any test
    able to notice if the saving is lost?
11. Can any input make `SegmentHeader::decode`, `Record::decode`, `LogScanner`, `dump_wal` or the
    command around it panic, overflow, loop without end, or use unbounded memory? `dump-wal` reads
    the whole file it is given. Which panics are left in the writer, and is each justified by rule
    C4?
12. Can the scenario `wal` miss a violation of questions 2, 5, 6 or 8 that it claims to detect?
    Look at `World::judge`, `World::check`, and where the model gives up the demand for durable
    groups after a failed opening. Is each error's SQLSTATE right, and does `DiskFull` always mean
    nothing changed?

**Blocking:** a "no" to 1, 2, 4, 5 (first question), 6 (first and third questions) or 7 (first
question); a "yes" to 5 (second question), 6 (second question), 8 (first question) or 9 (second
question); an undetected case in 3 that `wal.md` does not name; bytes in 9 that differ from
`read_all`; in 7, space lost, a disk that stays blocked or attempts without end; in 8, a dropped
future that leaves I/O running unowned or a `close` that hangs; a panic, overflow or endless loop
on hostile input in 11; for 12, a violation the scenario is meant to find and accepts. A "yes" to
10 that only costs memory is not blocking but must be reported with a measurement.

## How to try to break it

- Tests go in the `tests` module of the file they concern; for the sparse read, in
  `crates/sys/src/io.rs`.
- Commands: `cargo test -p columnite-wal -p columnitectl` (about a minute);
  `cargo test -p columnite-sys io::`; `cargo test -p columnite-sim wal` (about a minute);
  many random runs: `cargo run -q -p columnite-sim --profile sim -- wal --from 0 --seeds 100000`
  (about two minutes once built); Linux:
  `sh docker/test.sh cargo nextest run -p columnite-wal -p columnite-sys -p columnite-sim`. The fuzz
  target needs nightly: `cd testing/fuzz && cargo +nightly fuzz run --fuzz-dir . wal_scan`.
- Ideas:
  - Your own small writer and reader from `wal.md` alone, compared byte for byte with the code;
    every subset of lost 512-byte sectors of the last batch; groups and batches that end 0 to 40
    bytes before a block's or a segment's end; logs without their last segments.
  - A crash or kill after every single I/O of one fixed sequence, not at random, including the
    open record of the next opening; futures dropped after every poll; an `Env` that delays or
    fails chosen operations.
  - For P1-A25: open a log with one short segment of 64 MiB under a real allocator on Linux and
    read `VmRSS` or `VmHWM` from `/proc/self/status` before and after; repeat with 1 MiB segments;
    call `read_sparse` on a file that is truncated during the read.
  - A deliberate bug the tests should catch: in `read_sparse`, copy only blocks whose first byte is
    non-zero, or compute `at` from `i * ALIGN` without `done`; in `credit.rs`, return a charge
    twice on cancellation. Each must fail a test or the scenario; say which, or that none does.

## Lenses

**Lens A, durability and correctness.** Questions 1 to 6, 9 and 12: whether what was acknowledged
is always found again, whether nothing else is ever taken for the log, and whether the sparse read
gives the scanner exactly the bytes of the file.

**Lens B, checker, liveness, resources and interface.** Questions 7, 8, 10, 11 and 12: credit and
full disks, cancellation, waiters and handles, memory and P1-A25's claim, hostile files and
`dump-wal`, panics and errors, what the checker misses, agreement between `wal.md`, the design notes
and the code, and whether steps 4 to 6 can use the interface wrongly without noticing.
