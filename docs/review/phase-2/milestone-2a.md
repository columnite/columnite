# Review brief: milestone 2A, transactions end to end

Milestone 2A put transactions on the storage engine of Phase 1. A transaction changes rows in place, keeps older
versions in memory, and logs what its undo needs. Every answer waits until the log is durable up to what it saw.
New in 2A:

- timestamps, snapshots, row locks, deadlock detection, savepoints, and undo in the background and after a crash;
- READ COMMITTED and REPEATABLE READ (snapshot isolation);
- indexes with stale entries, and the task that removes them;
- a memory limit for old versions, and log space reserved for undo;
- tables and indexes created and dropped in transactions, and the catalog;
- pages of dropped tables given back and used again;
- pages written before the clean ones in memory run out.

Nothing of 2A has had an independent review yet. This review is item 1 of
[ADR 0021](../../adr/0021-reviews-per-milestone.md): correctness and durability, security, and performance of the
whole, with weight on **what lies between the parts**. Reviewers get the [prompt](../s4-review-prompt.md) with this
brief and one lens below. Each part of a lens is a session of its own.

## Scope

- **Design:** `docs/design/06-phase-2-decisions.md`: P2-D1 to P2-D9, P2-D14, P2-D15 and P2-A1 to P2-A12. A later
  amendment replaces what it contradicts. `docs/design/05-phase-1-decisions.md` for what lies below.
- **Rules:** M1–M9, C1–C10 and S1–S8 in `docs/design/02-architecture-and-rules.md`.
- **Specifications:** `docs/format/` (WAL and manifest format 2, page, mapping, hot, system, catalog, btree, key).
- **Code:**
  - `crates/txn/src/manager.rs`;
  - `crates/storage/src/` (`transaction.rs`, `transaction/`, `versions.rs`, `stale.rs`, `turn.rs`, `table.rs`,
    `table/`, `database.rs`, `store.rs`, `store/`, `system.rs`, `check.rs`, `verify.rs`, `manifest.rs`,
    `manifests.rs`);
  - `crates/catalog/src/`;
  - `crates/hot/src/page.rs`;
  - `crates/wal/src/` (`credit.rs`, `writer.rs`, `record.rs`, `scan.rs`, `open.rs`);
  - `crates/buffer/src/` (`pool.rs`, `pool/mapping.rs`, `mapping.rs`, `change.rs`);
  - `testing/bench/engine/src/lib.rs`.
- **Checkers:** `testing/sim/src/`: `anomaly`, `isolation`, `table`, `catalog`, `lists`, `pages`, `wal`,
  `manifest`, `tree`. What they accept is a claim of the author too.

Out of scope: SQL, sessions and the protocol (2B, 2C), what the design names as a known limit, and questions of
Phase 1 whose answer 2A has not changed.

## Questions

1. **Isolation.** Does a statement in READ COMMITTED see exactly one snapshot, plus its own changes, and an updated
   row again after a wait? Does REPEATABLE READ refuse with `40001` every change of a row that was changed after its
   snapshot? Can any order of the awaits give a dirty read, a lost update, or a row seen twice or not at all when it
   moves to another page or is read through an index?
2. **Commit and what is seen.** Can a transaction, also a reading one, be told of success before everything that its
   answers rest on is durable? Can a commit become visible to others and then be missing after a crash, while an
   answer that depends on it was given?
3. **Locks, waits and ends.** Row locks, the turns of tables and of the database, permits, log credit and version
   memory can all be waited for. Is there a circle that the deadlock detector does not see? Is each wait ended by a
   rollback, an eviction, an error of the log, closing, and a dropped future, and does nothing stay behind?
4. **Undo.** Does undo, whether in a savepoint, in the background or after a crash, restore rows, index entries, locks,
   versions, table and index states exactly? Look at runs (P2-A11), rows that moved, rows changed several times, and
   transactions that also create and drop.
5. **Log space for undo.** Is what a transaction has reserved always enough for its undo and for its commit, on a full
   disk, after savepoints, and in recovery? Can `UndoSpace::step` panic in a state that a user can bring about?
6. **Recovery.** Crash at any I/O, also during recovery and its undo, several times. Is every acknowledged commit
   there, and nothing of any other transaction? Are `undo_from`, the next timestamp and the anchors in the manifest
   right in each case? Is a log whose end was lost (P2-A8) told apart from damage?
7. **Unique indexes and stale entries.** Can two committed rows have the same unique key? Can a key be refused that
   nobody has? Can the removal of stale entries, or freeing of versions, take an entry that some snapshot, or an undo
   that is still possible, needs?
8. **Tables, indexes and the catalog.** Can anybody use a table or an index that is not there in their snapshot, or miss
   one that is? Is an index that is switched on complete for everybody who may read by it? Do catalog and system root
   agree after any crash and rollback?
9. **Pages that are given back** (P2-A10). Can a page be used again while a reader, a pin, a tree, an undo or
   recovery still needs its old contents? Can a page be lost for ever, freed twice, or belong to two owners? Does redo
   stay right when the same page ID appears in the log for two owners?
10. **Early writes** (P2-A12). Can a page reach the file before its log? Can a checkpoint be kept from ending? Can all
    tasks sleep while somebody waits for a frame?
11. **Untrusted bytes.** Every byte of the data directory may be crafted: manifest and WAL format 2, records of
    transactions with a chain of undo positions, list pages, system root, rows of the catalog. Can any cause a panic
    (`panic = "abort"`), an unbounded allocation or loop, or a silent change of other data, in the server, in recovery
    or in `columnitectl check`?
12. **What one client can do to others.** One transaction that stays open, changes millions of rows, holds many locks or
    savepoints, or is dropped at any await: what do others lose, for how long, and does the design say so? Does an
    error tell a client something of data that it must not see?
13. **Errors.** Is each error mapped to the right SQLSTATE (`40001`, `40P01`, `23505`, `53100`, `53200`, `72000`,
    `XX001`)? Does an error leave the transaction, the table and the database in the state that the design names?
14. **Cost and memory.** Bound the cost of a point read, an insert, an update and a commit with one and with many open
    transactions: pages, copies, allocations, log bytes, searches in version chains and in undo lists. Is there a step
    without a pause that grows with the number of rows, versions, locks or tables? Is all memory that grows with the
    work counted against the budget?
15. **The simulator as evidence.** Which classes of defects in 1 to 10 can no scenario see? Do the anomaly checker and
    the oracles accept too much? Is there code of 2A that no scenario reaches?

**Blocking:**

- an anomaly that the isolation level excludes, or an answer that rests on something not durable;
- a lost commit, or a part of a transaction that did not commit, after any crash;
- a wait that never ends, or a panic that a client or a crafted file can cause;
- undo that is refused space, or that restores something else than what was there;
- two rows with one unique key, or an index that lacks a row that its reader should find;
- a page with two owners, or one used again too early;
- memory without a bound that a client can make grow;
- for 15, a class of defects that the simulator claims to cover and cannot see.

## How to try to break it

- **Where tests go:** `crates/storage/src/transaction/tests.rs`, `transaction/runs.rs`, `database/tests.rs`,
  `store/tests.rs`, `table/whole/tests.rs`, `table/index/tests.rs`; `crates/catalog/src/`;
  `crates/buffer/src/pool/tests.rs`; the `tests` modules in `testing/sim/src/`.
- **Commands:**
  - Everything: `cargo xtask ci`. One crate: `cargo nextest run -p columnite-storage`.
  - The simulator's own tests: `cargo nextest run --cargo-profile sim -p columnite-sim`.
  - The scenarios: `cargo run -q -p columnite-sim --profile sim -- <scenario> --from 0 --seeds 10000`, for `table`,
    `catalog`, `lists`, `storage`, `pages`, `wal`, `manifest`, `tree`. A failing seed prints the command that runs
    it again.
  - Linux with the `uring` backend: `sh docker/test.sh cargo nextest run`.
- **Ideas:**
  - Drop the future of each operation at each await, then let others go on and close the database.
  - Kill at each I/O of a rollback, and of the recovery that finishes it.
  - Let a transaction fail (an old snapshot, version memory) while its own commit, savepoint or lock waits.
  - Drop a table while others scan it, create another one that gets its pages, crash, and read both.
  - Two transactions that insert the same unique key, with a rollback, a savepoint and the removal of stale entries
    between them.
  - Change bytes in a log of transactions and in list pages, seal the checksums again, and open.
  - A deliberate defect in one part that a scenario should catch: visibility by `<` instead of `<=`, a lock released
    before the commit is placed, one item of undo left out, a page freed while a snapshot is open. If none fails, that is
    a finding for question 15.

## Lenses

**Lens A, part 1: correctness of the running engine.** Questions 1, 2, 3, 7, 8 and 10, and 15 as far as it concerns
them: isolation, commit, waits, unique keys, tables and indexes in transactions, and early writes.

**Lens A, part 2: correctness of undo, recovery and reuse.** Questions 4, 5, 6 and 9, and 15 as far as it concerns
them: undo in all its forms, the log space for it, crashes at any point, and pages that are given back.

**Lens B, part 1: security and errors.** Questions 11, 12 and 13: crafted files, what one client can do to others, and
the errors that clients see.

**Lens B, part 2: performance and resources.** Question 14, and the measurements in P2-A7, P2-A11 and P2-A12: the cost
of the hot paths with many transactions, steps without a pause, and memory against the budget.
