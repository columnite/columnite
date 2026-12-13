# Review brief: Phase 1 step 6, recovery and checkpoints

Step 6 of the order of work in `docs/design/05-phase-1-decisions.md` puts the manifest, the log
and the page pool together into `Store`. Opening runs redo from the manifest's redo LSN to the end
of the log. A checkpoint takes R, flushes, appends an empty checkpoint record, updates the
manifest and removes old segments. This is checked against a model with crashes, kills and faults,
using a test resource manager of fixed-slot cells (resource manager 9 in the `pages` scenario).
P1-D6 governs, as changed by P1-A19 (page records, images from the redo LSN, redo through the
pool) and P1-A20 (the counters live in a page, so the checkpoint record is empty and there is no
analysis pass). P1-A18 (Opening a database, step 7, and its duty for step 6), P1-A17 (checkpoint
record, reserve, `space_short`, checkpoint at shutdown and when idle) and P1-D12 (checker, fault
oracle) apply too. Reviewers get the [prompt](../s4-review-prompt.md) with this brief and one lens
below.

## Scope

- Design: `docs/design/05-phase-1-decisions.md`, P1-D6; P1-A19, Page records and Writing; P1-A20,
  the first paragraph ("The counters are in a page"); P1-A18, Opening a database and Verification;
  P1-A17, Space (reserve, `space_short()`), Format additions (checkpoint record) and the line on
  checkpoints at clean shutdown and when idle; the step 6 item of P1-A16; P1-D12.
- Specification: `docs/format/wal.md`, Page records and Opening; `docs/format/manifest.md`.
- Design, added after the first draft of this brief: P1-A26 (the checkpointer).
- Code: `crates/storage/src/store.rs` (`Store::open`, `checkpoint`, `close`, `redo`);
  `crates/storage/src/store/checkpointer.rs` (the task that takes every checkpoint, its triggers,
  its select, `advance`); `Wal::watch`, `is_space_short`, `is_full` in `crates/wal/src/writer.rs`;
  in `crates/storage/src/database.rs` only `Database::open`, `prepare`, `checkpoint` and `close`
  (the first allocation of the system root); `crates/storage/src/turn.rs`; in
  `crates/buffer/src/pool.rs` `Pool::start`, `Pool::redo`, `begin_checkpoint`, `flush_before`.
- Tests: `crates/storage/src/store/tests.rs`; `crates/storage/src/database/tests.rs` only where it
  opens, closes or checkpoints.
- Checker: `testing/sim/src/pages.rs`, scenario `pages`, with its resource manager (`apply`,
  `RM` 9). What it accepts is a claim of the author too.
- Used: `crates/wal/src/open.rs` (`Opening::start`, `replay`, `into_wal`, `close`),
  `crates/wal/src/writer.rs` (`checkpoint`, `remove_below`, `space_short`, `stop`),
  `crates/storage/src/manifests.rs` (`open`, `update`, `keep`, `anchor`).

Out of scope: the pool's own write-back and image rule (step 5); the mapping and allocation
(step 7); the B+tree, hot row, system root and table records and their `apply` functions (steps 8
and 10), and the table methods of `database.rs` (step 10); the manifest's files (step 4); the
log's reader and writer (step 3).

## Questions

1. After any number of crashes and kills at any I/O, does an opening bring every page to the state
   after some prefix of the log that holds every acknowledged operation, with each group wholly
   applied or not at all? Follow `redo` in `store.rs` and `Pool::redo` for records with an image,
   with `init`, and without either.
2. Does redo ever read a page that a crash may have torn? Is it true that the first record of every
   page at or after the manifest's redo LSN has an image or `init`, given that R of the opening is
   the redo LSN of the copy in use (not of a later checkpoint that was cut off)? Where a record
   without an image finds a page that this redo has not yet written, `Pool::redo` loads it from the
   file. Is that refused, as `wal.md` says ("Anything else there is corruption")? Could a check
   that the loaded page has `page_lsn > R` tell this case apart from a page that this redo wrote
   and then evicted?
3. Is the checkpoint order of P1-D6 kept: R under the append order, all pages dirty at R written,
   `main.db` fsynced, the record appended and made durable, the manifest written, and only then
   segments removed below the older copy's redo LSN (`Manifests::keep`)? What happens after a
   kill between each pair of these steps, and after `checkpoint` fails at each step and is called
   again?
4. P1-A18 says that the rule about fsync after a failed one applies to `main.db` too, and that
   "redo must not trust a page that only looks current". Where does the code honour this? After a
   failed fsync of `main.db` in the last run, can a page that redo does not touch be stale in the
   file and still be used?
5. Does redo refuse what it must: a record of an unknown resource manager or kind, a body that
   does not decode, a slot that differs from the cached frame, an image whose `page_id` or
   `page_lsn` does not fit, a page whose `page_lsn` is above the end of the log? Is each refusal
   `XX001` with the LSN and the page (P1-A16 asks for both; `PoolError::Redo` carries the LSN
   only)? Does any input reach a panic (for example the "is in two slots" assert in
   `Permit::occupy`) instead of an error?
6. If opening fails at any point (manifest, `Opening::start`, opening `main.db`, a redo error,
   `prepare`), is every file, task and memory reservation released, and does the next opening
   work after an I/O error? Is the page file ever written before redo has finished?
7. Does the checkpointer (P1-A26) take a checkpoint at clean shutdown, when the database becomes
   idle, after `wal_bytes`, after `interval`, and when the log is short of space, and none while
   the log stays still? Can it spin without waiting, wait for ever while a trigger holds, or spend
   the disk-full reserve on a checkpoint that frees nothing? Does a full disk let writers go on
   once space is freed?
8. Can two checkpoints run at once, or a checkpoint overlap `close`? What does a dropped
   `Store::checkpoint` future leave behind? Does an error of the task reach every later request
   and `close`?
9. Can the `pages` checker miss a violation of questions 1 to 3? Look at `World::compare` (prefix
   matching, `first`, pages that are `Unmapped`), at what it accepts in a round with faults, at
   crash points drawn at random within 400 I/Os instead of at every I/O, and at the faults it never
   turns on: lost writes, misdirected writes and bit rot (`DiskFaults::lost_write_ppm`,
   `misdirected_write_ppm`, `bit_rot_ppm`), which step 6 promises ("the faults of step 1").
10. Are the errors of `Store` right: SQLSTATE, text and hint of `StoreError`, and does a corrupt
    log or page lead to `XX001` with a hint that keeps the WAL and the manifest?
11. Is recovery bounded in time and memory? Does `redo` hold one pin at a time, and can a log of
    many segments or many dirty pages exhaust the pool or the budget while the writers run in
    recovery mode?

**Blocking:** a "no" to 1, 3 or 6 (first question); a "yes" to the first question of 2; a page used
in question 4 that may be stale; a panic or a non-`XX001` answer to corrupt input in 5; for 9, a
violation that the checker is meant to find and accepts. A missing caller in 7 blocks unless the
design defers it.

## How to try to break it

- Tests go in `crates/storage/src/store/tests.rs` or the `tests` module of
  `testing/sim/src/pages.rs`.
- Commands: `cargo test -p columnite-storage store::` (about 3 s);
  `cargo test -p columnite-sim pages` (300 seeds, about 15 s); many random runs:
  `cargo run -q -p columnite-sim --profile sim -- pages --from 0 --seeds 100000` (about three
  minutes after the build). Linux: `sh docker/test.sh cargo nextest run -p columnite-storage
  -p columnite-sim`.
- Ideas:
  - A deliberate bug: in `Store::open`, pass `opening.end()` instead of `anchor.redo` as the redo
    LSN of `Pool::start`, so that no page gets an image until the first checkpoint. The `pages`
    scenario should fail with torn pages. Then swap the manifest update and `remove_below` in
    `advance`.
  - A fixed workload with a crash and with a kill after every single I/O of one checkpoint, not at
    a random one, and a comparison with the model after each.
  - Turn on `misdirected_write_ppm` and `bit_rot_ppm` for `pages/main.db` in `World::faults`. Check
    that every opening either matches the model or refuses with `XX001`.
  - A log that holds a record without an image for a page not yet written by this redo. Build it
    with `WalGroup::append` directly and see whether opening refuses it.
  - Fill the log (small `capacity`), take no checkpoint by hand, and see whether writes ever work
    again.

## Lenses

**Lens A, durability and correctness.** Questions 1 to 8: the prefix property, torn pages,
checkpoint order and its interruptions, fsync after a failure, refusals, clean failure of opening,
when checkpoints happen.

**Lens B, checker, errors, interface and performance.** Questions 5 and 7 to 11: what the `pages`
checker misses, error texts and SQLSTATEs, misuse of `Store`, bounds of recovery, agreement between
design, specification and code.
