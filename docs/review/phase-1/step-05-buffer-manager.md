# Review brief: Phase 1 step 5, buffer manager

Step 5 of the order of work in `docs/design/05-phase-1-decisions.md` is the page pool of
`columnite-buffer`. It reads pages into frames, lets an operation change several pages in one
synchronous step that appends one log group, and writes dirty pages back with eight writer tasks
under the rule "log before data". It also owns the fsync of the page file and the first-change
image rule of checkpoints. Design note P1-A19 governs. It replaces P1-D7 where they differ (one
thread, no `unsafe`, no latches). P1-D2 (LSN convention), P1-A16 (`PageMut` writes only the body)
and P1-A14 (the reader's error type) apply too. Reviewers get the [prompt](../s4-review-prompt.md)
with this brief and one lens below. The brief [`wal-buffer-s4.md`](../wal-buffer-s4.md) is about
the log's own buffer and credit, not this pool. Read it only for what `WalCredit` promises.

## Scope

- Design: `docs/design/05-phase-1-decisions.md`, P1-A19 (all sections), P1-D7, the LSN convention
  in P1-D2, the step 5 item in P1-A16, and P1-A1 and P1-A2 as changed by P1-A19.
- Specification: `docs/format/wal.md`, Page records; `docs/format/page.md`, Reserved bytes and
  Verification.
- Code: `crates/buffer/src/pool.rs`, `crates/buffer/src/pool/error.rs`,
  `crates/buffer/src/access.rs`, `crates/buffer/src/change.rs`.
- Tests: `crates/buffer/src/pool/tests.rs` (tests that are not about the mapping), the `tests`
  modules of `access.rs` and `change.rs`.
- Used: `crates/buffer/src/page.rs` (seal and verify), `crates/wal/src/writer.rs` (`Wal`,
  `WalGroup`, `WalCredit`, `insert_position`, `durable`, `wait_durable`, `stop`),
  `crates/sys/src/io.rs` (`read_all`, `write_all`), `crates/sys/src/sim/disk.rs` for what the
  simulated disk may do.

Out of scope: the mapping and allocation (`crates/buffer/src/mapping.rs`,
`crates/buffer/src/pool/mapping.rs`, `Permit::page`, `Permit::allocate`, `Pool::with_new`) are
step 7. The way recovery and checkpoints call `Pool::redo`, `begin_checkpoint` and
`flush_before`, and the `pages` scenario, are step 6. The B+tree is step 8. Shuttle, loom and
Miri are deferred to Phase 3 by P1-A19.

## Questions

1. Is a page written to `pages/main.db` only after the log is durable up to the `page_lsn` of
   the exact bytes written? Follow `Pool::write` from the copy through `seal` and `wait_durable`
   to `write_all`, in recovery mode (`Log::Recovering`) and after `attach`.
2. Does the first change of every page whose `page_lsn <= image_from` carry a full image of the
   page as it was before the change? Is `image_from` the redo LSN of the opening until the first
   `begin_checkpoint`, and is there any path (two changes of one page in one closure, a fresh
   page, a page evicted and read again) where a page with an old `page_lsn` is changed without
   an image?
3. Is `flush_before(R)` reported done only when every change that started below R is in the file
   and an fsync that began after the last such write has succeeded? Trace `Frame::dirty`,
   `Frame::later` and `writing` when a change lands between the writer's copy and the end of its
   write, and when an fsync of a growth is already running.
4. After any failed write or fsync, can anything still be read, written or reported as durable?
   Is the log stopped too? Is fsync ever retried, or is a later fsync's success taken as proof?
5. Is `with_write` all or nothing? If the closure returns `Err` before any change, is the page
   unchanged and no record appended? Do `page_lsn` and `Frame::dirty` agree with the record ends
   given by `GroupEnds`? Is the dirty start (`insert_position` before `finish`) never above the
   start of the group's first record, also when the group follows a segment-end filler?
6. Can permits, pins and frame waits deadlock? Assume P1-A19's order (permit, pins, credit, no
   await while credit is held) and a pool that cannot grow. Do writers always find an unpinned
   dirty frame to write when pinners wait for frames? Can a dropped future (a `permit`, `load`,
   `flush_before` or `close` that is not awaited to its end) leave a ticket, a `permitted` count,
   a `reads` count or a frame in a state that blocks others?
7. Does a page that fails verification, or whose `page_lsn` lies above the end of the log, never
   stay cached? Do all who wait for it get the error, and can a later `load` try again? Can a
   short read or a read error leave a frame without its buffer?
8. Does `close` end only after every write, fsync, `allocate` and read task of the pool is over,
   so that no old write can land after the next opening? Is anything still spawned after
   `close` has returned?
9. Is `access.rs` tight? Does `PageMut` refuse every write outside `BODY` except the typed header
   setters? Does `copy_within` check both ranges? Is a 64-byte reserve with a set byte never
   produced by `restore`, `clear` or a write-back? Does `change::decode` refuse every body that
   `encode` cannot produce?
10. Are the errors right: SQLSTATE, text and hint of each `PoolError`, including `TooManyPins`
    and `OutOfMemory` (`53200`), `Closed`, `InUse` (`XX000`) and `Page` with file, slot and page
    ID (P1-A14)? Does any hint lead an operator to delete WAL or manifest files?
11. Are there performance traps? Look at the scan of `State::dirty` in `State::work` (it skips
    pinned and writing frames without counting them toward `LOOK_AHEAD`), `wake_all`,
    `Queue::leave`, and waking all eight writers on every unpin while pinners wait. Is memory
    bounded by `max_frames` and the budget?
12. Can a caller misuse the interface without noticing? Examples: a `Pin` of one pool passed to
    another, the same pin twice, a call into the pool from inside a closure, `credit` that is too
    small, `with_write` before `attach`, `redo` after it. Each should panic (rule C4) or be
    impossible by type, as the doc comments say.

**Blocking:** a "no" to 1, 2 (first question), 3, 5 (first question) or 8; a "yes" to the first
question of 4 or a "no" to its second; a deadlock or a blocking leftover in 6; a cached damaged page
in 7; a write outside `BODY` in 9.

## How to try to break it

- Tests go in `crates/buffer/src/pool/tests.rs`. It has helpers that start a pool on a new log
  (`start`, `make`, `value`, `close`) and a test resource manager (`apply`).
- Commands: `cargo test -p columnite-buffer` (about 5 s); only the pool:
  `cargo test -p columnite-buffer pool::`. Under crashes and faults, through recovery:
  `cargo run -q -p columnite-sim --profile sim -- pages --from 0 --seeds 100000` (about three
  minutes after the build). Linux: `sh docker/test.sh cargo nextest run -p columnite-buffer`.
- Ideas:
  - A deliberate bug: in `Pool::run_writer`, set `frame.dirty = None` instead of `later` after a
    write. Check that a test or the `pages` scenario fails. Then try `<` for `<=` in the image
    test of `write_group`.
  - A change between the writer's copy and the end of its write, with `begin_checkpoint` in
    between. Then a crash right after `flush_before` returns, and a check of the file against
    the log.
  - A pool with as many frames as one permit, several tasks, every page dirty and pinned in turn.
  - A failed fsync during `flush_before` while a growth waits for its own fsync. Check that
    neither returns success.
  - Drop each async call of the pool at its first `Pending`, then check `permitted`, the queues
    and `reads` (through later calls that must not hang).

## Lenses

**Lens A, durability and correctness.** Questions 1 to 8: log before data, images, the end of a
flush, stopping after errors, atomic changes, deadlock and dropped futures, closing.

**Lens B, tests, errors, interface, security and performance.** Questions 6, 7 and 9 to 12, and
whether the tests in `pool/tests.rs` and the `pages` scenario would notice a violation of
questions 1 to 5.
