# Review brief: the two files of the manifest

The brief for the S4 reviews of step 4 of Phase 1, fourth pull request (ADR 0015 item 2; design note
P1-A18). Reviewers get the [prompt](s4-review-prompt.md) with this brief and one lens below. The
format of a copy was reviewed before ([brief](manifest-format-s4.md)).

## Scope

- Design: `docs/design/05-phase-1-decisions.md`, P1-A18: Choosing a copy, Both copies are made good at
  every opening, Update, Opening a database, Interface, Verification; the row for the manifest in the
  table of P1-D12.
- Specification: `docs/format/manifest.md`, where it speaks of two files.
- New code: `crates/storage/src/manifests.rs`.
- Checker: `testing/sim/src/manifest.rs`. What it accepts is a claim of the author too.
- Used: `crates/storage/src/manifest.rs`, `crates/sys/src/io.rs`; `crates/sys/src/sim/disk.rs` for what
  the simulated disk may do; `crates/wal/src/files.rs` for how segments are removed.

`create` comes with the next pull request, so the `create` column of the directory table is not in
scope. Nothing calls this code yet. Recovery (step 6 of the order of work) will pass the anchor and `keep()` to the log, and
checkpoints will call `update`.

## Questions

1. Is a copy overwritten, at opening or in an update, only when the other file holds a durable copy
   that has all its log? Follow every path, also after a kill between any two I/Os, after an earlier
   opening that was cut off, and after an fsync that failed.
2. After any number of crashes and kills and at most one fault (a lost write that reads show, a
   misdirected write between the two files, a read error, damage to one copy, a failed fsync): does
   the database always open again? Where not, does the design say so?
3. Is the copy that is used always the newest valid one that could be read? Is an acknowledged update
   ever lost without a fault?
4. Is `keep()` always at or below the redo LSN of each copy that a later opening may use?
5. Can opening write anything before all its checks have passed? Is there a state that it refuses
   although a crash, a kill or one fault can have left it?
6. Is there a state that it accepts and should refuse: another database's copy or page file, a newer
   format, a missing segment, contradicting copies?
7. Does `update` notice a lost or misplaced write of the copy in use before it touches the other file? After an
   error or a dropped future, can a later call do harm?
8. Is every file handle closed on every path, and is every operation awaited to its end?
9. Are the errors right: SQLSTATE, text, and a hint that does not lead the operator to destroy something?
10. Can the checker miss a violation of questions 1 to 5 that it claims to detect? Look above all at
    `World::open`, `World::explain`, at what it accepts once a fault has happened, and at what
    its faults never reach.
11. Can a caller use this interface wrongly without noticing?

**Blocking:** a "no" to 1, 2 (first question, where the design does not say so), 3 (first question), 4,
7 (first question) or 8; a "yes" to the second question of 3, to the first of 5, or to 6; for 10, a
violation that the checker is meant to find and accepts.

## How to try to break it

- Tests go in `crates/storage/src/manifests/tests.rs` or the `tests` module of the scenario.
- Commands: `cargo test -p columnite-storage -p columnite-sim manifest`; many random runs:
  `cargo run -q -p columnite-sim --profile sim -- manifest --from 0 --seeds 1000000` (about a minute);
  Linux: `sh docker/test.sh cargo nextest run -p columnite-storage -p columnite-sim`.
- Ideas: a fixed sequence of openings and updates cut off after every single I/O, by a crash and by a
  kill, with one fault at every single write, not at random; your own model of the rules in another
  language; `SimDisk::misdirect_write`; a deliberate bug in `manifests.rs` that neither the tests nor the
  scenario notice.

## Lenses

**Lens A, durability and correctness.** Questions 1 to 7: whether a usable copy with its log is left
whatever happens, and whether it is the right one.

**Lens B, checker, errors and interface.** Questions 2, 5 and 6 to 11: what the checker misses, what
the operator and the callers see, agreement between design, specification and code.
