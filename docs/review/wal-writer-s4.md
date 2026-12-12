# Review brief: log files, opening and the writer

The brief for the S4 reviews of step 3b-3 of Phase 1 (ADR 0015 item 2; design note P1-A17).
Reviewers get the [prompt](s4-review-prompt.md) with this brief and one lens below. The format, its
reader, the log buffer and the credit were reviewed before ([format](wal-s4.md),
[buffer](wal-buffer-s4.md)); they are in scope where the new code uses them.

## Scope

- Specification: `docs/format/wal.md`, sections Files, Writing, Opening and What is detected.
- Design: `docs/design/05-phase-1-decisions.md`, P1-A17, all sections.
- New code: `crates/wal/src/files.rs`, `crates/wal/src/open.rs`, `crates/wal/src/writer.rs`.
- Checker: `testing/sim/src/wal.rs`. What it accepts is a claim of the author too.
- Used, and reviewed before: `buffer.rs`, `credit.rs`, `scan.rs`, `record.rs` and `segment.rs` in
  `crates/wal/src`; `crates/sys/src/sim/disk.rs` for what the simulated disk may do.

Nothing calls the writer yet. The buffer manager (step 5) and recovery (step 6) will, and the manifest
(step 4) will hold the anchor and *K*. The duties that the code places on them are part of the review.
That I/O of a killed process is over before the log is opened again is a duty of step 4.

## Questions

1. Is a position published as durable only after every byte below it was written and fsynced, in
   files whose names are durable too? Follow each path: groups over several segments, short writes,
   reused segments, new segments.
2. Can an error of a write, an fsync or a directory sync ever be followed by an acknowledgement of
   what it concerned, or by more I/O of the flusher?
3. Does opening make everything durable that it reports, before it returns? Does it do so after a kill, when
   what it reads may be only in the cache of the operating system, and after an earlier opening that was cut off
   at any of its I/Os?
4. Can opening change or remove anything while the log may still prove to be corrupt, or remove a
   segment or a byte that a later opening needs?
5. Does opening refuse every log that the specification calls corrupt, and no log that a crash, a
   kill or an I/O error can leave behind?
6. Does the second read (`replay`) give exactly the groups of the first one, or fail?
7. Can a crash during the creation or removal of a segment leave a state that does not open, a
   gap in the numbers, or a file that is never removed?
8. Is every future that the design allows to be dropped safe to drop at every `.await`, and does every
   disk operation still run to its end? Are file handles closed on every path?
9. Does every waiter wake up: after a publication, an error, `stop`, `close`, a full disk, a new
   segment? Can `close` wait for ever, or return while I/O is in flight?
10. On a full disk: does it always become possible to append again once checkpoints have
    allowed segments to be removed, also after several openings? Can attempts to create a segment
    repeat without end?
11. Is all memory that depends on the size of the log or of requests reserved from the budget and
    given back?
12. Can the checker miss a violation that it claims to detect? Look for states that it accepts
    and should not, above all in `World::judge`, in `World::check` and where the model gives up the demand
    for durable groups after a failed opening.
13. Which panics are there, and is each one justified by rule C4? Is each error's SQLSTATE right?

**Blocking:** a "no" to 1, 3, 5, 6, 8, 9 (first question) or 11; a "yes" to 2, 4, 7 or 9 (second
question); for 10, a disk that stays blocked or attempts without end; for 12, a violation of
questions 1 to 7 that the checker is meant to find and accepts; an unjustified panic in 13.

## How to try to break it

- Tests go in the `tests` module of the file they concern.
- Commands: `cargo test -p columnite-wal -p columnite-sim`; many random runs:
  `cargo run -q -p columnite-sim --profile sim -- wal --from 0 --seeds 100000` (about a minute);
  Linux: `sh docker/test.sh cargo nextest run -p columnite-wal -p columnite-sim`.
- Ideas: a crash or kill after every single I/O of one fixed sequence, not at random; an `Env` that
  delays, reorders or fails chosen operations; your own reader, written from the specification, over the
  files that a crash leaves; futures dropped after every poll; one segment of 128 KiB and many small
  ones; a deliberate bug in the log that the scenario does not notice.

## Lenses

**Lens A, durability and correctness.** Questions 1 to 7 and 12: whether what was acknowledged is
always found again, and whether nothing else is ever taken for the log.

**Lens B, liveness, resources and interface.** Questions 6 to 13: cancellation, waiters, full disks,
memory, handles, errors, what the checker misses, agreement between the specification, the design note
and the code, and whether steps 4 to 6 can use this interface wrongly without noticing.
