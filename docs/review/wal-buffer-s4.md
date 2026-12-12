# Review brief: log buffer, credit and format additions

The brief for the S4 reviews of step 3b-2 of Phase 1 (ADR 0015 item 2; design note P1-A17).
Reviewers get the [prompt](s4-review-prompt.md) with this brief and one lens below. The format and
its reader were reviewed before ([brief](wal-s4.md)). Segment files, opening a log, the flusher and
segment tasks and their crash tests are step 3b-3 and get their own brief: here nothing does I/O.

## Scope

- Specification: `docs/format/wal.md`, sections Record and Writing.
- Design: `docs/design/05-phase-1-decisions.md`, P1-A17, sections Groups, Flusher, Space, Segments
  and Format additions. P1-A15 and P1-A16 give the reasons; where they differ, P1-A17 is meant.
- New code: `crates/wal/src/buffer.rs`, `crates/wal/src/credit.rs`, `crates/wal/src/error.rs`.
- Changed code: the checkpoint kind in `crates/wal/src/record.rs`, `LogScanner::progress` and the
  group rule in `crates/wal/src/scan.rs`, format 0 in `crates/wal/src/segment.rs`, the name in
  `tools/columnitectl/src/wal.rs`.

The buffer decides which bytes reach the log; the credit promises that an operation that has begun
never runs out of log space. Both are used by step 3b-3 only, so their callers do not exist yet;
the duties the code places on them are part of the review.

## Questions

1. Are the bytes of every batch exactly what the specification asks for: positions, fillers,
   padding, group ends, links, claims, checksums, unused bytes at a segment's end?
2. Does every record claim exactly what is durable when its batch is cut? Can any order of `place`,
   `cut`, `next_piece` and `complete` give a claim that is too high, a wrong link, or a block
   that is written twice?
3. Can `Group` accept a record that the reader would call corrupt, or `place` one that does not fit?
4. Is the checkpoint's end and checksum always that of the record itself, in normal form?
5. Is the argument "Why it holds" in P1-A17 right, and does `credit.rs` implement it? Look for an
   order of requests, grants, groups, cuts, completions, openings, creations and removals after which
   granted records do not fit in existing segments.
6. Can a request wait for ever, although the flusher and the segment task do their work? Can a
   request on a full disk cause attempts without end, or none at all?
7. Is space ever lost (a charge never returned) or returned twice: cancelled, refused, granted but
   not fetched?
8. Are two checkpoints and 25 openings of one block always possible after ordinary requests are
   refused, for every segment size from 128 KiB to 1 GiB and every buffer limit from 64 KiB to
   1 GiB? (P1-A17 names one exception: a log that has only its first segment.)
9. Is what `progress` returns enough for the opening described in P1-A17, and never too high?
10. Can any input make this code overflow or loop without end? Which panics are there, and is each one
    justified by rule C4 (continuing would write a wrong log)?
11. Is each error's SQLSTATE right, and does a `DiskFull` always mean that nothing was changed?

**Blocking:** a "no" to 1, 2, 4, 5, 8 or 9; a "yes" to 3, 6 or 7; an unjustified panic or an endless
loop in 10.

## How to try to break it

- Tests go in the `tests` module of `buffer.rs`, `credit.rs`, `record.rs` or `scan.rs`.
- Commands: `cargo test -p columnite-wal -p columnitectl`; Linux:
  `sh docker/test.sh cargo nextest run -p columnite-wal -p columnitectl`.
- Ideas: your own small writer from the specification, compared byte for byte; your own model of the
  disk for the credit; groups over several segments; batches that end 0 to 40 bytes before a block's
  or a segment's end; large segments with a small buffer and the reverse.

## Lenses

**Lens A, durability and correctness.** Questions 1 to 5 and 9: whether what is written is always a
log that the reader accepts and reads to the right end, and whether granted space is always there.

**Lens B, liveness, limits and interface.** Questions 5 to 11: full disks, cancellation, arithmetic
at the extremes of every parameter, panics, errors, agreement between the specification, the design
note and the code, and whether step 3b-3 can use this interface wrongly without noticing.
