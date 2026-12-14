# Review brief: Phase 1 as a whole, the storage engine end to end

Phase 1 built a single-node storage engine without transactions. A table's change is one atomic group in
the write-ahead log (WAL), and every answer waits until the log is durable up to what it saw. Below the
tables:
- a B+tree;
- a buffer pool with a page mapping, full page images and checkpoints;
- the WAL;
- a manifest;
- a page file whose pages carry checksums.

`columnitectl check` checks a stopped database. A deterministic simulator runs every scenario with crashes
and disk faults. Each of the eleven steps has already been reviewed on its own, twice. This review is item 1
of [ADR 0021](../../adr/0021-reviews-per-milestone.md): it looks at **what lies between the steps**. It
asks whether the layers keep each other's promises, whether a fault in one is handled by the next, and
whether the whole meets the goals of the phase. Reviewers get the [prompt](../s4-review-prompt.md) with this
brief and one lens below. Each lens has two parts, and each part is a session of its own.

## Scope

- **Design:** `docs/design/05-phase-1-decisions.md`, all of it. Most relevant:
  - P1-A15 to P1-A28;
  - P1-D6, recovery and checkpoints;
  - P1-D12, verification;
  - P1-D13, measurements and the gate.
- **Goals:** the exit gate of Phase 1 in `docs/design/03-phase-plan.md`. The rules M1–M9, C1–C10 and
  S1–S8 are in `docs/design/02-architecture-and-rules.md`.
- **Specifications:** `docs/format/` (page, WAL, manifest, mapping, B+tree, key, hot, system).
- **Code, from the top down:**
  - `crates/storage/src/` (`database.rs`, `table.rs`, `store.rs`, `store/checkpointer.rs`, `create.rs`,
    `manifest.rs`, `manifests.rs`, `system.rs`, `check.rs`, `verify.rs`);
  - `crates/hot/src/page.rs`;
  - `crates/btree/src/`;
  - `crates/buffer/src/` (`pool.rs`, `pool/mapping.rs`, `mapping.rs`, `page.rs`, `access.rs`);
  - `crates/wal/src/`;
  - `crates/sys/src/` (the `Env` traits; the simulator in `sim/`; the Linux backend in `uring/`);
  - `tools/columnitectl/src/`;
  - `testing/bench/engine/src/lib.rs`.
- **Checkers:** the scenarios in `testing/sim/src/` and their oracle `oracle.rs`. What they accept is a
  claim of the author too.

Out of scope: questions that a single step answers alone, unless the answer changes because of another layer.
Also out of scope: the empty crates of later phases (SQL, transactions, protocol), and the measurement rig
of ADR 0018, which needs cloud machines.

## Questions

1. **A change, from the call to the disk.** Follow `Table::update` of a row that moves, in a table with
   indexes, all the way down. The path goes through the leaves and splits of `columnite-btree`, then
   `Pool::with_write`, the credit and group of `columnite-wal`, the writer's `fsync`, the writeback of the
   pages, and a checkpoint that runs at the same time. Is there a point where a page reaches the page file
   before the log that describes it is durable? Is there a point where an answer is given before its group
   is durable? Is there a point where a failed I/O leaves memory and disk disagreeing while the database
   goes on serving?
2. **Groups and their limits across layers.** A group may contain:
   - pages of several trees;
   - a page of rows;
   - new pages from the mapping;
   - full page images after a checkpoint.

   Is every group bounded by the log buffer (`MIN_LOG_BUFFER`) and by the pins of the permit, whatever the
   order of the awaits? Can two writers of different tables deadlock on credit, pins, the pool's turn to
   allocate, or a checkpoint that waits for them?
3. **Checkpoints and writers together** (P1-A26). Can a checkpoint:
   - take a redo position that skips a group whose pages are not yet written;
   - write a page whose log is not durable;
   - recycle a log segment that recovery still needs?

   Also check what happens when the disk becomes full in the middle, and when `close` runs while
   writers wait.
4. **Opening, from the directory to the first answer.** Follow the lock, the two manifest copies, the
   scan of the log and the choice of its end, redo for every resource manager, the mapping, `prepare`, and
   the first checkpoint. Is every state that a crash at any I/O of a previous run can leave either opened
   with all acknowledged changes, or refused with `XX001` or another error? Is that also true when the
   crash happened during an earlier recovery?
5. **Redo and the formats, together.** Every record type of every resource manager is applied by `apply`
   during redo, on a page that may hold:
   - an older version;
   - a full image;
   - nothing.

   Is redo deterministic? Is a record that cannot apply always an error and never a silent skip? Can a
   record of one resource manager land on a page of another type and be accepted?
6. **`columnitectl check` against the server.** Does `check` accept exactly what the server would open
   and serve, no more and no less? Look in particular at:
   - the log end it compares `page_lsn` with;
   - a database that needs recovery;
   - the overlay that keeps its writes in memory.

   Does any state exist that `check` reports as `ok` and the server then refuses, or the reverse?
7. **The simulator as evidence.** The gate rests on simulation: ten million seeds without a lost
   acknowledged write. For the scenarios `storage`, `table`, `tree`, `pages`, `wal` and `manifest`:
   - Do the oracle's rules (exact state, any prefix, skip) leave a class of bug that no scenario can see?
   - Do the simulated faults (torn, lost and misplaced writes, bit rot, `fsync` errors, a full disk)
     cover what real disks do, as P1-D12 claims?
   - Do the scenarios run the same code as the server, or something else?
8. **Untrusted bytes everywhere.** The data directory is input. Any of these may come from a crafted or
   damaged directory: a manifest copy, a log segment, a page with a right checksum but a broken format, a
   link, or a file of the wrong size. Can any of them cause a panic (`panic = "abort"`), an unbounded
   allocation, an endless loop, a read outside a buffer, or a write outside the data directory, in the
   server, in recovery or in `columnitectl`?
9. **Damage that passes the checksum, across layers** (P1-A21, P1-A22). Each layer promises `XX001` and
   never a panic, and no record adds damage. Is that true along whole paths? For example: a mapping page
   that points two page IDs at one slot, a tree whose child belongs to another tree, a system root whose
   roots are pages of rows, or a page of rows whose row ID tree entry names another table.
10. **Errors that reach a user.** Is every error from the lower layers mapped to the right SQLSTATE by
    the time it leaves `Database` or `columnitectl`? This covers the pool, the log, the disk, the
    manifest and the formats. Do hints name settings a user can change? Is a full disk distinguished
    from damage, and an unsupported newer format from damage? Do exit codes of `columnitectl` separate
    "damaged" from "could not check"?
11. **Performance along the hot paths.** Bound the cost of a point lookup, an insert, an update in place
    and a commit in pages touched, copies of 16 KiB pages, CRC32C passes, allocations, log bytes and
    `fsync` calls. Where does a check against damage run on every operation instead of once? Are there
    O(n²) paths in the page sizes or the number of tables, pages or segments, for example in the system
    root, the mapping, the scan of the log, `check` or `verify`?
12. **Memory and resources.** The empty engine's target is 50 MB, and the pool has a memory limit. Can
    memory grow beyond the configured budget? Examples: the log buffer, page images, the per-table state,
    the overlay of `check`, buffers read at opening, or the simulator's own disk. Are file descriptors,
    tasks and timers bounded and released on every error path, including `close` after an error?
13. **Measurements.** Do `columnite-bench` and the benchmarks in `crates/*/benches` measure what P1-D13 and the gate
    name (rows per second, commit latency, page misses, memory), on the code the server runs? Can a run
    report success without having done its work?

**Blocking:**
- a "yes" to any of the three questions of 1;
- a group in 2 that exceeds its limits, or a deadlock;
- a checkpoint in 3 that loses a change;
- a state in 4 that opens without an acknowledged change;
- a record in 5 that is silently skipped or accepted on a foreign page;
- a database in 6 that `check` calls `ok` and the server refuses, or that has lost data;
- a panic, unbounded allocation or write outside the directory in 8 or 9;
- for 7, a bug class that the gate claims to cover and that no scenario can see.

## How to try to break it

- **Where tests go:**
  - `crates/storage/src/database/tests.rs`: tables on a simulated disk; see `start`, `checked`, and the
    helpers that tamper with sealed pages.
  - `crates/storage/src/verify/tests.rs`.
  - `tools/columnitectl/src/check/tests.rs`: real directories, with `database` and `edit`.
  - The `tests` modules of the scenarios in `testing/sim/src/`.
- **Commands:**
  - Everything, about 3 minutes: `cargo xtask ci`.
  - One crate: `cargo test -p columnite-storage`.
  - The scenarios: `cargo run -q -p columnite-sim --profile sim -- <scenario> --from 0 --seeds 10000`,
    for `storage`, `table`, `tree`, `pages`, `wal`, `manifest`, `crash-durability` and `determinism`.
    Each takes seconds to minutes on 10 cores after the build.
  - A failing seed prints the command that runs it again.
  - Linux with the `uring` backend: `sh docker/test.sh cargo nextest run`.
  - The fuzz targets: `cd testing/fuzz && cargo +nightly fuzz run --fuzz-dir . <target>`, with targets
    `pages`, `wal_scan`, `manifest`, `page_decode`, `key` and `config_parser`.
- **Ideas:**
  - Crash during the recovery of a crash: kill at every I/O of `Database::open` on a directory left by a
    killed writer, then open again and compare with what was acknowledged.
  - A checkpoint racing a moving update and a split: count groups, pins and credit, and check `storage::check`
    after a crash at each I/O.
  - A directory built by hand from pieces of two databases: one manifest copy from each, a segment of
    another cluster, a page sealed for another slot. Feed it to the server and to `columnitectl check` and
    compare their verdicts.
  - A deliberate bug in one layer that a higher layer should catch. For example:
    - the pool writes a page back before its log is durable;
    - redo skips a record of resource manager 4;
    - the writer reports a group durable one batch early.

    Some scenario must fail; if none does, that is a finding for question 7.
  - Time a million point lookups and inserts with `columnite-bench`, then profile where the time goes.

## Lenses

**Lens A, part 1: durability and correctness of the running engine.** Questions 1, 2, 3, and 7 as far as
it concerns them: a change from the call to the disk, groups and limits across layers, checkpoints
together with writers.

**Lens A, part 2: durability and correctness of opening and checking.** Questions 4, 5, 6, and 7 as far
as it concerns them: opening after any crash, redo across all formats, `columnitectl check` against the
server.

**Lens B, part 1: security and errors.** Questions 8, 9 and 10: untrusted bytes in every file of the data
directory, damage that passes the checksum along whole paths, and the errors and exit codes a user sees.

**Lens B, part 2: performance, resources and measurement.** Questions 11, 12 and 13: the cost of the hot
paths, memory and resources against the budget and the 50 MB target, and whether the measurement tools
measure what the gate needs.
