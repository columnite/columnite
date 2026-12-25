# Phase 2 implementation decisions

Status: **accepted after four rounds of EGM review** (Dec 14, 2026). Scope: Phase
2 of the [Phase plan](03-phase-plan.md): transactions, the SQL core and the protocol. Requirements come from
[Architecture and rules](02-architecture-and-rules.md) (sections "Transactions, isolation and recovery", "Query
layer", "Protocol and SQL surface", "Memory management") and from what Phase 1 built and left
([Phase 1 decisions](05-phase-1-decisions.md), its amendments and its [gate report](../gates/phase-1.md)).

Constraints behind every decision:

- The technical preview is Phase 3: a format may still change without a migration (rule S6). Phase 2 changes three
  formats (P2-D15); each change is documented under `docs/format/` with the code that first writes it.
- One maintainer with an AI agent. The phase has three milestones, each closed by the broad reviews of ADR 0021
  before the next starts. The plan's dates assumed two or three engineers; the dates move, the gate stays (gate
  rule 2), and each milestone states its size when it starts.
- Rule C1: no new `unsafe`. Rule C7: every new dependency gets an ADR. Rule S4 holds for cryptography and for code
  that parses network input.
- Rules S5 and T4: the oracle first. The anomaly checker comes before the transaction manager, the differential
  runner before the executor, two drivers before the protocol.
- The gate asks for one million seeds per scenario (P1-A29).

## Review record

`egm-design`, `egm-inventive-catalyst`, `egm-zoom-out` and `egm-codebase-details` read the first draft. They
agreed on the defects below; the draft is rewritten around them (D = design, I = inventive, Z = zoom-out, C =
codebase).

- An update that does not fit gets a new RowId in Phase 1; the draft assumed it kept its own, and READ COMMITTED
  would have lost updates of moved rows (D B1, C W1) → P2-D2 "Moves".
- Early lock release could not be expressed: the lock was "an uncommitted chain head", stamped only after the
  fsync, so waiters stayed blocked, and a snapshot could see a value change during the fsync (D B2, I 1) → the
  transaction states of P2-D5.
- The uniqueness probe was safe in Phase 1 only through the per-table turn, which the draft removed (D B3, I 4)
  → P2-D7.
- Segments are removed below the redo LSN, but a long transaction's undo reaches below it (D B4, C 6) → P2-D6.
- Undo of index records cannot be physical after a split, and undo must never need room it cannot find (D M1, M2)
  → P2-D6.
- Compaction would drop the bytes that old snapshots need; deletes removed index entries (D M3, M4; C W5, W6) →
  P2-D2, P2-D7.
- The checkpoint record has no sections since P1-A20; the WAL refuses the transaction fields; there is no "has
  versions" bit; the system root has no fixed IDs (C W2, W3, W4; D M7) → P2-D15, P2-D9.
- The TPC-C kit and the drivers need SQL and catalog the draft placed later: `SELECT … FOR UPDATE`, `COUNT(DISTINCT
  …)`, a `pg_catalog` subset (Z) → P2-D10, P2-D13, amendments.

Second round (`egm-design`, `egm-inventive-catalyst`, `egm-codebase-details`):

- "Keep the bytes after the horizon" could not survive redo: `COMPACT` has no body and keeps only live slots;
  undo of a delete had no page record; undo of an update to NULL or a longer value needed room (D Q2, C 1–3) →
  readers take old values from the undo buffer, deleted rows included, and the page only reserves room for
  rollback, as a logged counter (P2-D2).
- A statement could return a committing value that a crash removes, and snapshots at the durable horizon gave
  spurious `40001` on hot rows (D Q1, I 1) → snapshots include committing commits; a statement that used one waits
  for its durability before it returns (P2-D5).
- The per-table turn also protects placement and the room check, not only uniqueness (C 7); the unique test
  ignored the transaction's own changes and the row's current key (I 3, D Q3) → P2-D7 keeps the turn per table.
- Segments are removed at opening, below the older manifest copy's redo LSN (C 8); an 8 KiB section with waits
  could stall checkpoints (I 5, D Q4) → the checkpoint's redo LSN is never above the first record of the oldest
  active transaction, and analysis rebuilds the table of transactions (P2-D6).
- CREATE outside the transaction's chain leaked on undo; `remove` broke gap-free IDs; no record for CREATE INDEX
  (D Q2, C 9); log space for compensation records (D Q2); `check` refuses stale entries (C 5) → P2-D6, P2-D9,
  P2-D14, P2-D15.

Third round (`egm-design`, `egm-codebase-details`):

- The redo LSN is also the boundary of full-page images in Phase 1, so it cannot be lowered to the oldest
  transaction (D Q3, C 1) → a separate `undo_from` in the manifest's anchor (P2-D6).
- Credit for compensation records cannot come from the log buffer's credit (C 2) → a reservation of log headroom.
- Undo could still lack room: a shrink in place reserved only the difference, restore takes the heap path (D Q1,
  C 3); recovery did not rebuild the reservations of active transactions (D Q1) → P2-D2.
- The durability wait missed decisions from absent rows and catalog reads, and streamed results (D Q2) → P2-D5.
- The system root has no spare bytes for a flag, and `add_index` breaks packing and gap-free index IDs (C) →
  P2-D9, P2-D15.

Fourth round (`egm-design`, `egm-codebase-details`), targeted: no wrong claims; three gaps closed in P2-D6 (the
disk-full checkpoints against a pinned `undo_from`, the lane and size of the undo reservation, the anchor checks of
opening) and the format versions stated in P2-D15.

## Milestones

```mermaid
flowchart LR
  A["2A · Transactions<br/>MVCC, locks, commit, undo, recovery v2, GC, catalog"] --> B["2B · SQL core<br/>parser, binder, optimizer, OLTP executor, functions, session, embedded, a thin wire slice"]
  B --> C["2C · Protocol and measurement<br/>full pgwire, TLS, SCRAM, COPY, pg_catalog subset, drivers, TPC-C, dialect document"]
```

- **2A** works through the table interface of Phase 1, now with a transaction. Its checkers (anomalies, crashes,
  kill loop) run through the embedded session from 2B on and through the wire at the end of 2C: the gate's
  evidence comes from the finished system (Z).
- **2B** runs SQL in-process and starts the wire early: startup, simple query, psql and one driver, so that
  protocol surprises come while there is time (Z).
- **2C** completes the protocol and closes the gate: the eight drivers, TPC-C, the dialect document.

## P2-D1. Timestamps and transactions

- One 64-bit counter gives start and commit timestamps (`Ts`). An uncommitted version carries its transaction's
  `Stamp::uncommitted` (top bit set; `TxnId` itself is 63 bits, 0 is the system) (C 5).
- Taking a commit timestamp and appending the commit record happen in one step without a yield, so commit order
  and log order agree; Phase 3's workers must keep that invariant (D N1).
- Timestamps outlive a crash: the commit record carries the commit timestamp, the checkpoint's transaction section
  the next one, recovery continues from the highest it finds.

## P2-D2. Versions

The newest value is on the page; older values are deltas in memory.

- **Undo buffer per transaction**, charged to the version budget (P2-D8). An update copies the old values of the
  changed columns; an insert records "inserted"; a delete copies the whole row. Readers of old snapshots take old
  values from here, never from bytes left on a page, so compaction may reclaim any garbage at once.
- **Version map per table**: RowId → newest entry, for rows with versions; a reader probes it only for pages in a
  per-table set of pages with versions, which covers pages of updated, inserted, deleted and moved rows (D N4). The
  slot state byte has room for a flag but stays as it is: setting and clearing it would cost log records, and an
  unlogged hint is PostgreSQL's hint-bit problem (I 2, C W3). This amends the slot flag of the architecture.
- **Visibility** by snapshot (P2-D5): the page value if its writer committed at or before the snapshot (`ts ≤ s`),
  else the deltas back along the chain; an insert after the snapshot makes the row absent, a delete after it
  present with the copied values.
- **Moves**: an update that does not fit deletes the row and inserts it under a new RowId, in one transaction, as
  in Phase 1. The old row's entry records "moved to RowId n". READ COMMITTED re-evaluation follows the link;
  REPEATABLE READ gives `40001` when the mover commits, which reveals a commit that is not yet durable; the client retries, and the error waits for durability like any other result (P2-D5). Indexes get entries for the new RowId; the old ones become
  stale (P2-D7).
- **Room for rollback** (replaced by P2-A2: no counter, holds in memory, only growth is held): undo writes old values back with the page's heap path, which needs the whole old value as
  gap. Each page of rows gets a *reserved* counter in its header (bytes 50..64 are free). A change by an active
  transaction reserves the **whole old value** of each column it replaces (an update in place included) and the
  whole row it deletes; if the page cannot hold the reservation, the update moves the row instead. Free space
  excludes reserved; `restore` and `undelete` consume it. `COMPACT` gets a body: the new reserved value, the sum of
  what active transactions hold on the page, kept in memory per page and per transaction. Redo replays the counter
  exactly; analysis and redo rebuild the reservations of the transactions recovery will undo (their records carry
  `txn`), so compaction during undo stays exact; after recovery nothing is active and the next compaction releases
  what committed transactions left, which the compaction trigger counts as reclaimable. Invariants:
  `reserved ≤ gap + garbage`; a page of rows is never freed while its counter is not zero. Reservations end when
  their transaction does, not when readers are done (D Q1–Q2, C 1–3, I 2).
- **Overflow chains** (2B) that an update or delete frees stay allocated until the transaction ends, so `restore`
  only relinks them and never allocates. The undo buffer and the records carry the pointer, not the chain (D Q1).

## P2-D3. Isolation

| Level | Snapshot | Write conflict |
| --- | --- | --- |
| READ COMMITTED (default) | per statement | wait for the writer; then re-read the newest version, follow a move, re-check the statement's condition |
| REPEATABLE READ | per transaction | wait for the writer; `40001` if it commits (or moved the row), go on if it aborts |

SERIALIZABLE is Phase 9; asking for it gives REPEATABLE READ with a notice, which the dialect document lists.
`SELECT … FOR UPDATE` takes the row locks of P2-D4 without changing the row; TPC-C needs it (Z).

## P2-D4. Locks

- **Row locks are the chain heads**: a row whose newest entry belongs to an active transaction is locked by it.
- **Waiting** on the owner's completion; a wait-for graph checked when a wait starts, which includes table-lock
  waits and the upgrade from shared to exclusive; the youngest active transaction in a cycle gets `40P01`, never one
  that is committing (D N2, M6). `lock_timeout` gives `55P03`.
- **Table locks**: shared by DML, exclusive by DDL, to the end of the transaction.

## P2-D5. Commit, durability of what is seen, rollback

A transaction is **active**, **committing(ts)** or **durable** (I 1).

1. Take the commit timestamp and append the commit record (P2-D1); the transaction is committing: its row locks are
   released (the lock test is "active"), without touching versions. Exclusive table locks of DDL are released only
   when durable (D Q1).
2. The group commit makes the record durable; the transaction is durable and acknowledged.

- **Snapshots** include committing transactions (`ts ≤ s`), so a commit is visible as soon as its record is
  appended and hot rows do not see spurious `40001` (I 1).
- **Dependencies**: a statement keeps the highest commit timestamp of a committing transaction behind any decision
  it made: values read, rows found absent or skipped (a row count of 0, a count, a skipped index entry), catalog
  reads at binding (a committing DROP), a `23505`, a lock taken after a committing owner. Simplest form, used: if
  its snapshot contained any committing transaction, or it met a newer one while re-evaluating, it holds the
  highest. Before each flush of results to the client (each batch of data rows, a suspended portal, COPY TO
  buffers), before each yield to an embedded caller, and before an error or the command's completion, it waits
  until the log is durable up to that commit; the same as `confirm` in Phase 1. A statement that met none never
  waits (D Q1, Q2).
- A failed fsync stops the engine (Phase 1), so a committing transaction is never aborted and a value that depends
  on it cannot vanish without a restart. The anomaly checker tests "nothing returned reads an undurable write".
- **ROLLBACK** applies the undo buffer in reverse, each step logged as a compensation record (P2-D6), then
  releases the locks. SAVEPOINT marks a position in the undo buffer.

## P2-D6. Log records and recovery v2

- **Records of a transaction** set flag bit 1 with `txn` and `prev`, which the WAL refuses today: a WAL format
  version (C 1). `check()` refuses a flagged record too short for the fields (D N3).
- **What is undone**: row changes on pages of rows, with new hot record kinds: `restore` writes old values back
  (consuming reserved room, P2-D2), `undelete` makes a deleted row live with its values taken from the log record
  or the undo buffer; undo of an insert is a delete; undo of a move does both. The hot `UPDATE` record carries the
  old values of the changed columns, and `DELETE` the row, for undo after a crash. Index entries and row ID tree entries are not undone: index entries may be stale anyway (P2-D7) and
  GC removes them; a range in the row ID tree with only deleted rows is valid. So undo stays physical on pages
  that do not split (D M1).
- **Resource manager `txn`**: `commit` (timestamp), `abort`, and compensation records (what was undone,
  `undo_next`), redo-only.
- **Checkpoint**: the redo LSN keeps its meaning (the start of redo and the boundary of full-page images). The
  manifest's anchor gains `undo_from`: the first record of the oldest transaction active when the checkpoint began
  (or the redo LSN if none). A transaction is registered as active in the same step that appends its first record.
  Analysis reads from `undo_from` without applying, redo from the redo LSN, undo follows `prev` below both; segments
  are kept from the lesser of the older copy's redo LSN and its `undo_from`, at opening too. The checkpoint record's
  body is the next timestamp, 8 bytes (C W2). The checkpoint trigger keeps measuring from the redo LSN, so a long
  transaction does not make checkpoints run back to back. "Space is short" is judged from the segment of the lesser
  of the redo LSN candidate and the oldest `undo_from`, not from the oldest segment that exists; when the disk is
  full and `undo_from` is what holds the log, the oldest transaction is aborted first (its compensation records
  come from its own reservation), then the checkpoints that free space are taken. A simulation scenario covers a
  full disk with a long transaction (D Q3, C 1; fourth round).
- **Opening checks `undo_from`**: `undo_from ≤ redo`; the Backwards and Contradiction checks of the manifest cover
  it (it never goes down, since a transaction is registered in the step of its first record); the checks that the
  log exists start at its segment; the scanner starts there and verifies the chain to the end's CRC (fourth round).
- **Log space for undo**: a reservation of log headroom (segment space, not the buffer's credit), held per
  transaction for its compensation records and released when it ends. It is taken or grown as part of the forward
  change's credit request, so a change that could not be undone fails with `53100` before it is made. Per undo step
  it counts the compensation record, one page image (the step may be a page's first change after a checkpoint began,
  and after recovery every page's is) and a possible `COMPACT`, since `restore` needs gap and may compact first (no longer, P2-A2: the record compacts by itself). The
  floor of ordinary requests and the decision to add a segment count the reservations held; compensation records
  have their own lane in the credit, like checkpoints, outside the FIFO of ordinary requests. Recovery computes the
  need of the transactions it undoes during analysis and reserves it before undo (C 2; fourth round).
- **Undo during recovery** runs after the pool has switched from redo to normal logging, since it writes records
  (D nit).
- **Recovery**: analysis, redo as in Phase 1 (repeating history), then undo of transactions without commit or
  abort, newest record first, each step a compensation record, then an abort record. It ends with no versions in
  memory and only committed values on pages.
- **Steal**: the pool may write pages with uncommitted values, as it does now; undo in the log makes that safe.
  Undo bytes are the old columns of updates and the rows of deletes; inserts carry none (I 3).

## P2-D7. Indexes under MVCC

- Entries stay `(key, RowId)`; the tree's key ends with the RowId, so one key can have several entries (I 4). A
  reader re-checks the key against the version it sees.
- **Deletes and key changes keep the old entries** until GC (Phase 1 removes them now; that changes) (C W6, D M4).
  Inserting an entry that exists is a no-op (key A → B → A); a missing old entry is no longer damage (C 6).
- **The per-table turn of Phase 1 stays** for every write, released when its group is appended to the log, not when
  durable; it serializes placement, the room check and the unique probe (C 7). It is never held while waiting.
- **Uniqueness**, for inserts and for updates that change a unique key (a move with an unchanged key does not probe):
  scan every entry with the key; for each, look at the row as this transaction sees its newest state, its own
  changes included, committing ones counted as committed; it conflicts only if that row is live and its current key
  is this key (a stale entry does not). Locked by another active transaction → release the turn, wait, start again;
  a conflict → `23505`, after waiting for the durability of what it saw (P2-D5); otherwise insert (D Q3, I 3).
- **GC** removes an entry once no snapshot can see a version with that key, and never one whose key matches the
  current version.

## P2-D8. Garbage collection and memory

- The horizon is the oldest active snapshot, including committing transactions not yet durable (D N2). Undo
  entries older than it are freed, stale index entries removed, kept bytes released at the next compaction.
- **Version budget**, a child of `memory.limit`. A long reader that holds it full is cancelled with "snapshot too
  old" (`72000`). Undo of active transactions cannot be freed: a writer whose undo would exceed the budget fails
  with `53200` and its transaction is rolled back (D M5).
- The log buffer limit follows `memory.limit` (broad review B2).

## P2-D9. Catalog and DDL

(P2-A6 replaces what is said here about the system root, the locks and the order of work.)

- The catalog is ordinary tables (`sys.tables`, `sys.columns`, `sys.indexes`, `sys.roles`, `sys.privileges`), created
  first at bootstrap so that they get table IDs 1 to 5 from the system root in a fixed order (C W4); read through
  the same MVCC as data. Their schemas live in code.
- **DDL** is transactional. CREATE allocates trees and system-root entries in atomic groups that carry the
  transaction's fields, so undo finds them; undo of a create is a system-root `drop`. DROP marks the catalog rows and
  the system root's entry dropped after commit; IDs are never reused, so the entry stays, with the dropped flag in
  the top bit of its index count (the entry has no spare byte); the trees are freed once past the horizon. CREATE
  INDEX on an existing table is a system-root record of its own, `add_index`, which rewrites the entries after the
  table's; index IDs rise across the database instead of in table order, so the rule of gap-free IDs becomes
  "rising and unique" for indexes (D Q2, C).
- **Statements** bind at their snapshot, then take the table locks, then check that the catalog version they bound
  against is still the one their transaction sees; otherwise they bind again (D M6).
- **Schema versions**: a table's version rises with each change and pages carry it; the rule of Phase 1 that all
  pages of a table agree becomes "a page's version is known to the catalog" (C W7). ALTER TABLE is Phase 4.
- Column IDs in the page directory become stable IDs from the catalog (P1-A22, 8A).

## P2-D10. SQL front end

- **sqlparser-rs**, PostgreSQL dialect (dependency ADR). A dialect filter refuses what is not supported with
  `0A000`, naming it.
- **Binding** resolves names, checks types, adds implicit casts by a fixed table, and produces the logical plan.
- **Optimizer**: constant folding, predicate pushdown, index selection by rule (equality on a prefix, then range),
  joins in the order written.
- **Prepared statements** are typed at prepare time. The cache keyed on normalized text is deferred (Z): prepared
  statements give the OLTP path its gain, and a cache keyed on the catalog version must also know a transaction's
  own DDL (D M6).
- **Surface**: the architecture's Phase 2 list (CREATE/DROP TABLE and INDEX, primary key, unique, NOT NULL,
  default; INSERT, UPDATE, DELETE, SELECT; inner and outer joins; ORDER BY, LIMIT; basic aggregates; transactions,
  savepoints; SET, SHOW; roles and table privileges), plus what the TPC-C kit needs (Z): `FOR UPDATE`, and whatever
  else its queries and consistency checks use, found by running it at the start of 2B and recorded as an
  amendment (`COUNT(DISTINCT …)` is expected, DISTINCT being Phase 3 in the architecture).

## P2-D11. OLTP executor, functions, types

- A row interpreter over the physical plan: index lookup, short range scan, index join, nested loop join, small
  sort, limit, basic aggregates; INSERT, UPDATE, DELETE. Memory per query from a reservation; past it, `53200`.
- `scalar_fn!` defines a function once; Phase 2 generates the row entry point, Phase 3 the vector loop.
- Types of Phase 2: numeric(38), date, time, timestamp, timestamptz, interval, uuid join. Overflow pages lift the
  2 KiB limit (P1-A11).

## P2-D12. Sessions and the embedded face

- A session holds the transaction state, settings (SET, SHOW), the current role and prepared statements.
  Privileges are table-level, checked at binding.
- The embedded face v0 is the session interface in-process, the client of 2A's and 2B's checkers.

## P2-D13. Protocol and cryptography

- Protocol v3: startup with the parameters drivers read (`server_version` in PostgreSQL's format, Columnite's own
  version beside it, `client_encoding`, `DateStyle`, `integer_datetimes`, `standard_conforming_strings`), simple
  and extended query, text and binary formats, portals, cancellation (a key from the system's randomness, ADR 0020
  rule 4), errors with SQLSTATE, COPY FROM/TO STDIN in text and CSV.
- **`pg_catalog` subset** in 2C (moved from Phase 4 by amendment): what the eight drivers query when they connect
  and describe statements (`pg_type` above all), found by running them (Z).
- **TLS 1.3 with rustls**, the provider behind rustls's `CryptoProvider` and a cargo feature, decided in its own
  ADR before 2C, outside the milestone's path (Z). Proposed: aws-lc-rs by default, which has X25519MLKEM768 built
  in, and a pure-Rust feature with classical key exchange until a maintained RustCrypto provider has the hybrid
  group; no key-exchange group of our own (I, both rounds).
- **SCRAM-SHA-256**, primitives in the cryptography crate at layer 0 (ADR 0020 rule 2), created with it. Channel
  binding when a driver needs it (Z).
- **Simulation**: protocol and SCRAM in the simulator; TLS outside it.

## P2-D14. Verification

- **Anomaly checker** (first item of 2A): transactions record reads and writes; the checker builds the dependency
  graph and finds the anomalies each level forbids, plus "nothing returned reads an undurable write" (P2-D5).
- **Simulation**: bank transfers, a TPC-C-like mix, long transactions with GC, several tables, DDL; on the
  `storage` fault model; crashes at every I/O point.
- **`check` and `verify`** accept stale index entries: an entry must point to an existing row, and every live row
  must have the entry of its current key; the counts and "one entry per row" rules of Phase 1 change (C 5).
- **Kill loop**: the server under a workload, killed with `kill -9` at random, restarted and checked against the
  acknowledged commits; 24 hours, through the wire, at the end of 2C.
- **SQL tests**: sqllogictest and a differential runner against PostgreSQL 19 in Docker; the permitted differences
  generate `docs/sql/postgres-differences.md`, which is a gate item of 2C.
- **Drivers**: two (psql and one other) on every pull request from 2B; all eight nightly, each with connect, query,
  prepared statement, transaction and COPY tests (Z, I).
- **TPC-C**: the go-tpc kit of the rig, not a driver of our own, with its `check` as the consistency oracle (Z);
  the comparison with PostgreSQL 19 on the rig closes 2C.

## P2-D15. Format changes and items carried from Phase 1

Format changes, each with its document. Each raises its format's version (the manifest's format, the system root's
and hot rows' type formats, the WAL's), since a Phase 1 reader refuses the new fields (non-zero reserved bytes, an
index count above 16, the transaction flag); no data exists to migrate (rule S6):

| Format | Change |
| --- | --- |
| WAL | a format version in which flag bit 1 (`txn`, `prev`) is allowed; resource manager `txn` (commit, abort, compensation) |
| Checkpoint record | a body: the next timestamp |
| Manifest | the anchor gains `undo_from`; the anchor checks of opening (possible, Backwards, Contradiction, log exists) cover it |
| System root | `drop` (a dropped flag in the top bit of the index count) and `add_index` records; index IDs rising and unique, not in table order |
| Hot rows (bytes fixed in P2-A2, without the counter and the `COMPACT` body) | a reserved counter in the header (bytes 50..64); `COMPACT` with a body; `UPDATE` with old values and `DELETE` with the row; `restore` and `undelete`; overflow pages; stable column IDs; every space check and the compaction trigger count reserved |
| Index entries | behaviour: inserting an existing entry is a no-op; `check` accepts stale entries |

Carried from Phase 1:

| Item | From | Where |
| --- | --- | --- |
| Overflow pages, values over 2 KiB | P1-A11 | 2B |
| Several tables at once in the simulation | broad reviews A1, A2 | 2A |
| Log buffer tied to `memory.limit` | broad review B2 | with the server's configuration (P2-A5) |
| Stable column IDs | P1-A22 (8A) | 2A |
| Errors that carry the slot as data | P1-A24 | 2B |
| Criterion benches for B+tree search and insert | broad review B2 | 2B, off the critical path |
| The rig round of the Phase 1 gate | Phase 1 gate report | with the first TPC-C measurement |

Carried from 2A to 2C, by P2-A11: a time limit for idle transactions, in the engine, so that the embedded face has it too (gate: an idle
transaction that fills `versions`, or keeps old log while the page file is full, ends by itself); loads without undo into a table that
the same transaction created.

Deferred as amendments: the plan cache on normalized text; SCRAM channel binding until a driver needs it; the
eight drivers on every pull request.

## Order of work in 2A

1. The anomaly checker and the transaction workloads of the simulator on a model (oracle first).
2. Formats: the WAL version and resource manager `txn`, the manifest's `undo_from`, the hot-row and system-root
   changes, each with its document and EGM review where the code first writes it.
3. Transactions on the table interface: versions, visibility, locks, commit with dependencies, rollback.
4. Recovery v2 and the log reservations; checkpoints with `undo_from`.
5. Indexes under MVCC, GC, the version budget.
6. The catalog and DDL; several tables in the simulation.
7. The broad reviews of 2A (ADR 0021).

## Phase 2 amendments (gate rule 2)

### P2-A1. The log and the manifest with transactions, reviewed before implementation

Status: **accepted after two rounds of EGM review** (Dec 22, 2026). Fixes the bytes of the first three rows of P2-D15 (step 2
of 2A) and closes gaps that P2-D1, P2-D2 and P2-D6 left; where it differs from them, it replaces them. Hot rows
follow in an amendment of their own; the system root's records come with the DDL code that first writes them.

**Review record.** `egm-design`, `egm-inventive-catalyst`, `egm-zoom-out` and `egm-codebase-details` read the first
draft (D, I, Z, C):

- The draft closed each undo step with an `undone` record and a rollback with `abort`. Both repeat what `prev` can
  say; the reservations of P2-D2 could not be rebuilt from them and P2-D6 did not reserve their room (I 1–3, Z 4–5,
  D 3, D 5) → one flag bit, and neither record.
- "The oldest transaction" by ID loses undo, because waits for credit reorder first writes; transactions being
  undone did not count as active; *R* and the set must be read in one step (D 1, D 2, C 6) → "`undo_from`" below.
- An undo step was undefined for a move (D 4, Z 2) → one step, one record.
- Wrong chains passed every rule (D 6) → "What the reader checks".
- Rules that `Record::check` cannot decide, since a record has no position before its group is placed; the pool's
  allocation window outlives a group that ends with a record it does not see (C 2–4, T1) → where each rule is
  checked, and a commit is a group of its own.
- Format 1 would have been reported as damage (C 1); "format 2" would have named several formats (D 7, Z 3).
- A build between steps 3 and 4 could take uncommitted values for committed ones (Z 1) → "What is written when".
- `SELECT … FOR UPDATE` needs an ID without a write (I 5).

Second round (`egm-design`): `prev` of a forward record named the last flagged record, also a compensation. After a
rollback to the start, new work and a full rollback, the last compensation then pointed at an older one, perhaps below
`undo_from`, and a healthy database did not open → `prev` is the undo position and never names a compensation. The
simulator must run this sequence with another transaction holding `undo_from` between the two rollbacks.

**WAL format 2.**

| Flag bit | Meaning |
| --- | --- |
| 1 | `txn` and `prev` follow the header: undo has to reverse this change, or the record is a commit |
| 3 | *compensation*: this change reverses another one and is never reversed. Only together with bit 1, only on page records |

- `txn` is 1 to 2^63 − 1.
- `prev` says **where undo goes on**, 0 for nowhere. A transaction has an *undo position*: 0 at first; after a forward
  record that record's start; after a compensation the compensation's `prev`. A forward record and a commit carry the
  undo position before them, a compensation the `prev` of the record it reversed. So `prev` never names a compensation.
- Undo starts at the transaction's last flagged record. Only that one can be a compensation, which is passed over;
  every record reached through `prev` is a forward one and is reversed. So nothing is reversed twice, also after a crash
  during undo or after ROLLBACK TO SAVEPOINT.
- (Dropped by P2-A2: nothing is rebuilt.) The reservations of P2-D2 are rebuilt from the forward records reached this way, not from all flagged ones.
- **One undo step reverses exactly one flagged record**; a move is two steps. The step is one group (since P2-A2 without the `COMPACT`): a `COMPACT` if
  it needs one, then the page record with bits 1 and 3. Page change and progress are the same record, so nothing
  can separate them. This is the compensation record of P2-D6, and its reservation holds as written there.
- Unflagged page records are only repeated: splits, index entries, row ID tree entries, compactions.
- All flagged records of a group belong to one transaction. The caller gives the `prev` of the first; the log fills
  in the others when it places the group. Placing returns the start of the group and of each record: undo needs
  each, `undo_from` the group's.
- Resource manager 5 is `txn`, with one record, `commit` (kind 1): bits 0 and 1, body the commit timestamp (8),
  above `txn` and at most 2^63 − 1. It is a group of its own, like a checkpoint. A transaction that logged nothing
  writes none.
- **There is no abort record.** A transaction is finished if its last flagged record is a commit, or a compensation
  whose `prev` is 0. One that rolled back to a savepoint at its start looks the same and also has nothing to undo; if
  it goes on, its next record says so. The price: a dump cannot tell the two apart.

**One counter.** Transaction IDs come from the counter of the timestamps (P2-D1), drawn at the transaction's first
write or row lock, so all are different and a commit timestamp is above its transaction's ID. The body of the
checkpoint record is 8 bytes: the next value when the record is appended, 1 to 2^63 − 1. It covers all that was drawn
before; what was drawn later is in the records after it. Recovery continues above the largest value it finds in any
checkpoint body, `txn` or commit timestamp it reads. An ID that never reached the durable log may be drawn again. A
new database starts at 1. At the last value the counter stops with `54000` instead of wrapping.

**Manifest format 2.**

| Offset | Size | Field |
| --- | --- | --- |
| 80 | 8 | `undo_from` |
| 88 | 4004 | zero |

- **`undo_from` is the least of *R* and the first group starts of all active transactions**, whatever their IDs. A
  group's start, because a reader can begin only between groups and an unflagged record may come first.
- A transaction is active from the append of its first flagged group (registered in that same step) until its
  commit is appended or its full ROLLBACK has ended; a rollback to a savepoint does not end it. Recovery registers every transaction it will undo, with its first
  group's start, before undo or any checkpoint runs.
- *R* and `undo_from` are taken in the same synchronous step.
- It is a normal position, a multiple of 8, in a segment that can exist; in a new database it is *R*. It never goes
  down from one copy to the next.
- *K*, below which segments are removed, is the older copy's `undo_from`, in place of its *R*. The check that the log
  exists uses `undo_from` too.
- Opening reads from `undo_from`. Records below *R* are only looked at, those from *R* on are applied. *C* verifies
  every record from `undo_from` to *M*.

**What the reader checks**, each a corruption if broken:

| Where | Rule |
| --- | --- |
| a record alone | lengths, flags and their combinations, `txn`, `prev` a multiple of 8, the commit's body; the checkpoint's body is checked by recovery, which defines it |
| with its position | `prev` is below the record's start |
| within a group | one transaction; a commit alone; no group reaches across *R* |
| analysis, transaction seen before | nothing follows its commit; the `prev` of a forward record or commit is the undo position; that of a compensation is the `prev` of the last flagged record if this was a forward one, else below the `prev` of that compensation |
| analysis | flagged records only of managers whose changes undo can reverse (3, 4) or 5; commit timestamps rise; a checkpoint's body is above every value before it |
| undo | each `prev` followed is a forward flagged record of the same transaction, not below `undo_from` |

If `undo_from` = *R*, no reader can check that it lies between groups, as before.

**Formats 1** of the log and the manifest are refused as not supported (`0A000`), not as damage: they are intact, and
no data exists to upgrade (rule S6). Format 0 stays corruption. The hint must not recommend a newer version for them.
**Format 2 is the format of Phase 2 and provisional until 2A closes**: later records of 2A join it without a new
number, and databases of builds in between are to be thrown away.

**What is written when.** From this step on: the checkpoint body (the counter keeps its recovered value) and
`undo_from` = *R*. Flagged records and commits are read and checked, but not written. **The commit that first writes a
flagged record also registers transactions and writes the true `undo_from`**, and until recovery can undo (step 4),
opening a log with an unfinished transaction is refused with `0A000`. Then also: 16 more bytes of credit for every
flagged record, "space is short" judged by `undo_from`, and the `wal` and `manifest` scenarios of the simulator with
`undo_from` below *R*.

### P2-A2. Pages of hot rows with undo, reviewed before implementation

Status: **accepted** after two EGM rounds. Fixes the bytes of the "Hot rows" row of P2-D15 except
overflow pages, which come in 2B. Where it differs from P2-D2, P2-D6, P2-D15 and P2-A1, it replaces them.

**Versions.** The page format becomes a number per page type; hot rows get 2, all others stay 1. Hot rows format 1 is
refused as not supported (`0A000`), not as damage. The page file's format stays 1: no page type is new, and the
manifest's format 2 already keeps Phase 1 builds out. Format 2 is provisional until overflow pages land in 2B.
The init record sets the format of its page type; an empty page without a type keeps format 1.

**Page.** The header does not change; there is no counter of reserved bytes in it. A column in the directory becomes:
type (1), zero (1), column ID (2), offset of its null bitmap (2), offset of its values (2). IDs are at least 1 and rise
from column to column. Until the catalog assigns them (step 6, which starts with the same numbers), a column's ID is its
position + 1. Records name columns by position, so redo needs no catalog.

**Records.** The *variable bytes* of values are the lengths of the text and bytea values among them; null and other
types count 0. *Room* = gap + garbage.

| `kind` | Name | Body | Undone by |
| --- | --- | --- | --- |
| 1 | init | as before, but per column: type (1), nullable (1), ID (2) | – |
| 2 | insert | as before | 8 |
| 3 | delete | slot (2), then the row as in insert | 7 |
| 4 | update | slot (2), number of columns (2), per column: number (2), new length (2), new bytes, old length (2), old bytes; a length `0xFFFF` is null | 6 |
| 5 | compact | empty, as before | – |
| 6 | restore | slot (2), number of columns (2), per column: number (2), length (2), bytes | – |
| 7 | undelete | as insert, for a deleted slot below the count | – |
| 8 | remove | slot (2) | – |

- **Records compact by themselves.** If the bytes that 2, 4, 6 or 7 put into the heap do not fit the gap, applying the
  record first compacts the page, with the values it replaces as garbage, and then writes all its values to the heap.
  Otherwise a value that is not longer than the one it replaces is written in place, as before. This depends only on
  the page and the body, so redo repeats it. The plan checks the whole page before anything is written.
- **Undelete** leaves the count as it is, and counts no garbage for the reference it overwrites: the delete did.
- **Old values are checked** in 3 and 4, byte by byte (not as values: NaN, −0.0). Another value on the page is damage.
- Kinds 2, 3 and 4 will carry flag bit 1; 6, 7 and 8 bits 1 and 3; 1 and 5 neither. Until step 3 the log refuses the
  flags: 2, 3 and 4 are written without, and 6, 7 and 8 are applied and tested but not written by the table.
- An update of no columns is still one record.

**Room for undo is kept in memory.** With O and N the variable bytes before and after, summed over the record's columns:

| Change | Needs | Holds until undone or committed |
| --- | --- | --- |
| insert | its variable bytes | 0 |
| update | max(0, N − O) | max(0, O − N) |
| delete | 0 | the row's variable bytes |

*Available* = room − the sum of what unfinished transactions hold on the page, and a forward change is made only if it
finds what it needs available. An update that does not moves the row, and never into its own page: `place` refuses that
page by its ID, since a commit between the two checks could have made room there.

- **Why undo always has room.** A forward change lowers *available* by what it needs and by nothing else. A restore or
  undelete gives back its forward record's hold in the same step, so it never lowers *available*. So
  held ≤ room always, and a step that must grow the row by O − N finds that much room, since it is held.
- **When holds change.** A hold begins in the synchronous step that appends the forward record, ends in the step that
  appends its compensation, and what is left ends in the step that appends the commit. A transaction being rolled back
  is unfinished. Dropping holds before the commit is appended would let others use room that undo needs after a crash.
- **Stale checks.** Between a forward change's check and its write there are waits. The table's turn keeps other forward
  changes out; undo steps and commits may come between, and never lower *available*. The gap may shrink, which does not
  matter since the record compacts by itself.
- **Recovery rebuilds nothing.** Pages are repeated from the log, so held ≤ room holds at its end for the transactions
  without a commit; undo then runs before any new change. If a later phase accepts writes while that undo runs, holds
  must be rebuilt first.
- Nothing on the page shows an accounting error. So debug builds and the simulator assert held ≤ room after every
  change of a page, and the simulator also when recovery starts to undo.

**Freeing a page** requires that no unfinished transaction has a change on it that is not undone, also one that holds
nothing (rows of integers). This replaces the rule on the counter in P2-D2.

**Long updates.** A change with a page image and the transaction fields has 16,392 bytes for its body. That is the limit
from the start, also for records without the fields. An update above it is preceded by a compact in its group: the image
goes to a page's first record, so the update has none, and its limit is 32,712. Old and new values each fit one page
beside 8 bytes of directory and at least 4 of array per variable column, so the body stays below that. No other
record can exceed 16,392. The credit counts the compact, the image and the update.

**Costs accepted.** Shrinking a value and growing it again in one transaction needs the difference twice, and may move
the row; holding only up to a row's largest version would avoid it and can be added without a change of bytes. A redo of
2, 4, 6 and 7 may rewrite the heap.

**Done when**, besides the usual tests: a property test applies random forward changes and commits of several
transactions to a page, undoes the unfinished ones in any interleaving, and finds that every step fits and the rows are
back; the bounds of long updates are tested with 1 and with the most columns; the simulator reaches long updates.

**First round, what was done with it.** Taken: no counter on the page, holds only for growth, records that compact by
themselves (inventive); the times of holds, the stale check, the limit with transaction fields, the rule for freeing
(design); a format per type, refusal of format 1, bytewise comparison, undelete's traps (codebase); the file format left
alone, the property test (zoom-out). Not taken: moving the row when an update is long (zoom-out), since such updates
are not rare once old values need no room, and the row could be placed into its own page again; splitting them
(first draft), since a part may lack room when the whole does not.

**Second round** (design, on this text): no blocker and no major finding; the claims on room, stale checks, crashes, redo
and the limits hold. Taken: who writes format 2, and that a move never takes the row's own page.

### P2-A3. Transactions in memory and on tables

Status: **accepted after two EGM rounds**; the change of the log's credit gets a targeted review with its code. Fixes how step 3 of 2A is built: the manager in `columnite-txn`
(first committed as 014c0a6, before its review; corrected with this text), versions, statements, conflicts and
rollback. No bytes change. Where it differs from P2-D2 to P2-D8, it replaces them.

**Order.** The table must not write a flagged record before an opening can undo it, also with a full disk; otherwise
`main` would hold databases that do not open after a crash. So, each part tested:

1. **Logging.** The pool logs flagged records, counts their 16 bytes and returns the start of the group and of each
   flagged record. Redo skips resource manager 5 as it skips the log's own. The checkpointer uses the manager:
   `undo_from` in the step that takes *R*, the counter in the step that appends the record (P2-A1), not together.
   The log space for undo comes here too, see "Log space" below.
2. **Recovery's undo**, with reading one record of an open log, and the chain rules of P2-A1 in the analysis.
3. **`check` and `verify` accept stale index entries** (P2-D14): an entry's row ID was used, and every live row has at
   least one entry. Without a schema they cannot tell that a stale entry hides a missing one; the simulator can.
4. **The table**, with the index rules of P2-D7, since a rollback cannot bring back an entry that a delete removed.

The refusal with `0A000` that P2-A1 planned for the time between is not needed. Removal of index entries (P2-A4) and the
version budget stay in step 5.

**The manager.**

- A transaction is one shared object: ID, status, first group, undo position, whom it waits for. A version refers to
  the object, not to a stamp, so a commit touches no version. Status: *active* (also while it is undone),
  *committed (ts)*, *gone*.
- **Durability of what was seen** is one log position per transaction, which only rises. Taking a snapshot, and meeting
  anything beyond it (a writer waited for, a unique key, a serialization failure), raises it to the end of the last
  commit record at that step; that covers every commit it can have met, since commits are in the log in the order of
  their timestamps. The session waits for it before it returns results, an error, or the end of a transaction without
  a commit record. This replaces `Unconfirmed`; the wait stays when the statement is gone.
- The last value of the counter, 2^63 − 1, is never drawn, since a checkpoint body could not say that it is used up.
- Snapshots are registered while they are held; the oldest is the horizon. A commit that is not yet durable need not
  hold it back (P2-D8 said so): in memory it is never undone, and recovery uses the log.
- **Waiting** is for one transaction at a time, so each has at most one edge. Its state is one cell: *not waiting*,
  *waiting for X*, *look again*, *deadlock*. When X ends, or gives up locks by a partial undo, every *waiting for X*
  becomes *look again* in that step, before the waiter runs. So no edge outlives its reason. A new edge closes at most
  one circle, found by following the edges; its youngest, by the order of beginning, gets `40P01` and its edge is gone at
  once. Everyone in a circle waits, so none is committing.
- An exclusive table lock (step 6) waits for its holders one after another. A deadlock through a later one is found
  only when it is that one's turn; accepted for DDL.
- If the log or the pool stops, or the database closes, all waits end with that error and new ones are refused:
  nobody will end the transactions they wait for.
- Who waits holds no turn, no pin, **no permit** of the pool and no credit: others need them to end.

**Versions.** Per table a map from row ID to a chain, newest first:

| Entry | Keeps | An older reader sees |
| --- | --- | --- |
| inserted | – | no row |
| updated | old values of the changed columns | the row with them |
| deleted | the row, and the new ID if it moved | the row |
| locked | – | the row as it is |

- Each entry has its writer and its number in the writer's **undo list**. An item of that list names the table, row,
  page, the `prev` of its record, and its hold; the old values are only in the chain. `prev` of the first flagged record
  of a group is the undo position before it, of the next one the start of the one before. A move is two items.
- **No set of pages with versions** (P2-D2): the rows of a page have consecutive IDs, so one range lookup tells whether
  a page has any versions.
- A page and its entries change in one step, and a reader looks at both in one step. It goes from the page back along
  the chain, past locks and entries that it does not see, to the first that it sees: writers lock the row, so a chain
  is in commit order.
- **Holds** (P2-A2): per page a list of writers with the sum of their holds. Only active writers count, so a commit ends
  all its holds by its status and touches no page. *Available* is the room less all holds, those of the transaction
  itself included.
- **Freeing.** A commit moves its whole undo list, as one object with its timestamp, to a queue. One that has only
  locked rows has no timestamp; its list goes to a queue of its own, which is emptied first (P2-A5). While the front is at or below the horizon,
  its items are taken in order: the entry is always the last of its chain. A task of the database does it, woken when a
  transaction or a snapshot ends, in portions with a yield between them, until the front is above the horizon. So the
  end of a long reader stops nobody, and the queue cannot grow faster than it is emptied. Step 5 needs more: rolled back changes and crashes leave stale
  index entries too, which never pass this queue.

**Reading.** A statement is a snapshot (its own in READ COMMITTED, the transaction's in REPEATABLE READ) and the length
of the undo list when it began. It sees an entry of its own transaction only below that length; else an update that
moves rows to the end would meet them again. Three reads, all return row IDs with rows that it sees: `get`, `scan`, and
`scan_index` over a range. The last compares the entry with the key of the version it sees, within the table, so
that a row whose key has changed comes once. Raw entries are for `check` and step 5.

**Changing a row.** The executor computes from the row that its statement saw, outside the turn, and passes plain values:
`update(id, values)`, `delete(id)`, `lock(id)`. Under the turn:

1. If the row's newest entry, a lock included, is of another active transaction: give up everything, wait, begin again.
2. If the statement itself has changed the row, it is passed over.
3. If the newest change is not in the snapshot: REPEATABLE READ fails with `40001`. In READ COMMITTED, if the row moved,
   begin again at 1 with its new ID, for every move: the row there may be locked, or changed by this statement. A
   deleted row gives *gone*. Else the newest row gets a lock entry, and the answer is *changed*, with its ID and
   values. The executor checks its condition again, with any reads it needs, and calls again or leaves it. The row is its
   own now, so this happens once. What it leaves stays locked.
4. A change that finds less room available than it needs moves the row.
5. In one step: the group is logged and applied, the entry goes to the front of the chain, the item into the undo
   list, the hold is counted, the transaction notes the group.

A row that is locked by the same statement's *changed* counts as seen in 3. A unique key is probed as in P2-D7 before 5: all
entries with the key, not only the first; an entry's row counts if it is live and has this key. If its newest change is
of another active transaction, the probe waits as in 1. A lock alone is not waited for. An index entry that is there
already is not written again; none is removed here (P2-A4).

**Undo.** Any error of a statement, and a call dropped before its end that changes or locks (a cancel, a timeout), **fails
the transaction**, as in PostgreSQL: it is undone to its last savepoint, or whole, and until then accepts only ROLLBACK or
ROLLBACK TO. So half a statement can never be committed, and the victim of a deadlock frees what it locked since its
last savepoint without waiting for its client; for what it locked before, others wait on, as in PostgreSQL. A statement
that only reads can be closed at any time, for example a cursor, and fails nothing.

- **One call at a time** changes, locks or waits in a transaction; the interface takes the transaction by `&mut` for it. Open
  cursors may be read in between. The transaction is marked as failed in the step of the error or the drop, not
  when the task first runs, and step 5 above checks the mark again. A ROLLBACK during an undo lowers its target; a
  ROLLBACK TO waits for the undo and then goes further if its savepoint is older.

- There is one routine. It has a target length and takes items from the end of the undo list until it is reached, for
  an error, a drop, ROLLBACK, ROLLBACK TO and a transaction dropped unfinished. For each change: one group with one
  compensation (6, 7 or 8); in the same step the entry leaves the chain, the hold ends and the undo position goes
  back. A lock only leaves its chain. At the target the waiters look again, or the transaction ends.
- It runs in a task that the database spawns; callers only wait for it. So dropping a caller never stops it.
- It does not need the table's turn (P2-A2), but takes a permit.
- A savepoint is a length of the undo list, since a lock has no position in the log. A rollback to it ends every
  statement begun after it, since the numbers are used again.
- **The undo step is shared with recovery**: it takes the forward record's kind and old values and its `prev`. Recovery
  gets them from the log, the task from the chain. It lies below the table, since recovery has no schema.
- Its log space was reserved with the forward change, so a full disk does not stop it. Without memory for a page it
  tries again. If a page cannot be read after a few tries, the database stops with that error: the next opening
  repeats the undo or reports the damage. If the log or the pool has stopped, the transaction stays active.
- Closing the database waits for undo under way, unless the log has stopped. A transaction that is still held
  is left to the next opening, as after a crash; everything is closed in any case.

**Recovery's undo.** Analysis keeps for each unfinished transaction its ID, the start of its first group and its undo
position (P2-A1). After redo the pool gets its log and the transactions are registered with the manager. They are undone
one after the other, and only then the checkpointer starts (P2-D6 had it before): so nothing else takes log space, and
none has to be reserved again. Their rows do not overlap, and holds made room independent of the order. Each record is
read from the log by its position; only its own checksum can be checked there, the chain was checked by the analysis,
and what P2-A1 says of undo is checked. Its two buffers of 36 KiB (one for the transfer) come from the budget. Only blocks below the
durable end are read, since the flusher may write those after it. A step that would not fit to its page is tried on a
copy first, so that damage is an error with the record's position and not a panic. A second crash repeats it.
**Memory of the analysis**: every transaction in the log that is read has an entry, also the committed ones, whose IDs
show that nothing follows a commit. It is reserved from the budget until undo begins, about 24 bytes for a commit: some
230 MB for 1 GiB of the smallest transactions. The log that an old transaction holds has no limit, so this has none.

**Commit.** Credit first, then in one step: timestamp, record, status, the undo list joins the queue. If the undo position
is 0 there is nothing in the log that anyone could see, no record is written and no credit is needed. In any case the
caller gets the position that has to be durable before it is acknowledged; without a record that is what the transaction
depends on.

**Log space.** Replaces the bullet "Log space for undo" of P2-D6.

- (P2-A11 replaces how much is reserved, and what a step is.) A forward record reserves what its undo step can take at most: min(32,768, its length without an image + 16,320 for
  one) + 4,112 of padding; for a small row about 20.5 KB. A compensation is never longer than its forward record,
  so the pool can tell without knowing rows. The undo item keeps the figure; the step uses it up. Unflagged
  records reserve nothing. A forward request is granted only if its own need fits too.
- *held* is the sum over all transactions. Always: headroom ≥ outstanding + held + what the reserve still owes. A
  checkpoint, too, is granted only beside *held*; otherwise it could use up what undo was promised.
- Undo steps and **commits** have a lane of their own, paid from what their transaction holds. So a transaction can
  commit on a full disk. While the lane waits for the buffer, no ordinary request is granted.
- Each waiting request is tested by itself, and its need counts when the log decides to add a segment; else one whose
  need does not fit would wait for ever.
- **Space is short** if the disk is full, a segment lies below both the present one and that of `undo_from`, and a
  checkpoint fits beside *held*. The log learns `undo_from` from the handles by which transactions hold space, so the
  end of one wakes the checkpointer in that step.
- While the disk is full and an open transaction keeps every segment, a checkpoint is granted only if the whole reserve
  stays beside *held*:
  it is for checkpoints that free space and for openings. Otherwise checkpoints that somebody asks for would use it up
  while a transaction holds the log, and then none could free space when that ends.
- If ordinary requests are refused for want of log space and no checkpoint can free any, the transaction with the
  first change (`undo_from`) is failed with `53100` and undone whole, one at a time. Its client gets the error with its next call; a call under way
  ends with it. Otherwise one idle client could keep the disk full for ever.
  Reservations can be in the way too: a transaction that fills the disk alone has all its changes in the present
  segment, so no old log is the reason. Then the one that has reserved most is failed, not the first, and nobody as long
  as any undo or commit is giving space back. If the request would not fit without transactions either, or would fit by
  now, nobody is failed. Whoever is refused looks for it, in the step in which it learns of the refusal, so no task is
  needed. A transaction that waits for the space of its commit record is left alone, since its end is near and is paid for.
- Two limits of this. Without automatic checkpoints nobody is failed while a checkpoint could free a segment: it has to
  be asked for. And it is about the log: if the page file cannot grow, that alone ends no transaction, though old log
  that one keeps may be what fills the disk. Carried to 2C (P2-A11).
- One object owns the transaction and its handle, and passes both to the undo task if it is dropped unfinished: a
  handle that goes alone gives up space that undo still needs.
- **The cost.** One image and one padding for each run of neighbours on a page: P2-A11.

**Done when**, besides the usual tests:

- The `table` scenario of the simulator has a map of versions by commit timestamp as its model. Every `get`, `scan` and
  `scan_index` equals it at the statement's snapshot with its own earlier changes; index entries are those expected
  and stale ones. It crashes, fills the disk, rolls back to savepoints, drops statements at any wait, and runs with
  the smallest pool. An update that meets one row twice, and one that follows a move to a locked row, are in it.
- On a full disk: a commit succeeds; an idle old transaction is ended and the others go on; 25 openings, each cut
  off during undo, and then undo finishes.
- The anomaly checker, as an independent oracle, runs on real tables under both levels.
- Each of these defects, built in on purpose, is found: no wait for durability; no comparison of an index entry with
  the row; own changes visible within a statement; holds that end before the commit; a snapshot that is not registered;
  a statement half committed.
- The simulator runs the sequence of P2-A1 (rollback to the start, new work, full rollback, while another transaction
  holds `undo_from`). Held ≤ room is asserted after every change and when recovery begins to undo.
- A few hundred seeds with each step; the millions belong to the milestone.

**How the simulator does it.** The scenario `table` runs clients with transactions of several statements beside the
single operations. The scenario `lists` runs the list-append workload on real tables and gives what the clients were
told to the anomaly checker; it shares no model with `table`. Built in on purpose, 150 seeds each:

| Defect | `table` | `lists` |
| --- | --- | --- |
| an answer does not wait for the commits it rests on | found | found |
| a refused key does not count as something seen | found | |
| an index entry is not compared with the row | found | |
| own changes visible within a statement | found | |
| the room that undo needs is ignored | assertion | |
| a snapshot is not registered | assertion | assertion |
| part of a statement can be committed | found | |
| a lock of another statement counts | found | |
| a rollback to a savepoint keeps one change | found | |
| a change after the snapshot is overwritten | found | found |
| a snapshot shows newer commits | found | found |
| a snapshot shows uncommitted changes | found | found |

- "Assertion": the engine stops itself before a client could see anything wrong.
- Part of a statement: one row changes in one step, so an interrupted call leaves nothing. The defect is a commit of
  the statement's earlier rows. The client therefore tries to commit after an interrupted change, and must be refused.
- Held ≤ room is not asserted when recovery begins to undo, since holds are only in memory and not rebuilt. Instead
  every reversal is tried on a copy of the page first, and one that does not fit refuses the opening, which the
  simulator reports.
- The end of an idle transaction on a full disk is rare in the scenario (a few in 150 seeds); the tests of the storage
  crate cover it directly. The 25 openings are a test there too, and all 25 are cut off.

**First round, what was done with it.** `egm-design` (D), `egm-inventive-catalyst` (I), `egm-zoom-out` (Z),
`egm-codebase-details` (C). All agreed on the model of versions and on undo before the table. Blockers: a full disk left a
transaction that could neither commit nor roll back (D 1, Z 2, C 7); the counter was taken too early, and redo failed on
the first commit (C 1, C 2). Taken as well: failing the transaction on every error (D 3, D 4, Z 5), one undo routine
with a target and one undo step (I 1, I 5), one edge and *look again* (I 3, D 2, C 6), no permit while waiting (D 5), the
undo list as the queue (I 4, D 6, C 11), plain values instead of closures (Z 1, D 8), the three reads (Z 3), the
position on the transaction (Z 7, I 6), no record without changes (I 7), `check` first (Z 4, C 8), and what an item keeps
(C 5). Changed: holds are not computed from the chains (I 2), which costs a search per insert, but listed per page by
writer, which also leaves a commit nothing to do.

**Second round** (`egm-design`, `egm-codebase-details`). The model of versions, holds, freeing order and the single wait edge
held. Two blockers, both in the reservation: checkpoints could use it up, and requests were not tested with their own
need → "Log space", which follows the numbers of the second reviewer. Taken: the end of the transaction that holds a
full disk, waits that end with the engine, moves that begin again at 1, cursors that close without failing the
transaction, one call at a time with the mark set at once, pages that cannot be read, freeing by a task, the
checkpointer after recovery's undo, commits paid from the reservation, and a commit that always tells what to wait for.
Postponed with a duty: the cost of the reservation.

**Review of the log space's code** (`egm-design`): no blocker; the invariant, the waiting and the return of space held. Taken: the
rule for checkpoints that free nothing, whom to fail on a full disk, a step takes no more out of *held* than its charge
until it is placed, one owner for a transaction and its handle. For the table: changes on new pages need their
own form of the transaction's credit and must return the records' places.

**Review of recovery's undo** (`egm-design`): no blocker; no healthy log is refused, and nothing is missed or undone twice. Taken: the
checkpointer counts the records of undo as growth of the log, else every later opening would read the same log again;
a step gives up what its change reserved, not what its undo needs; reading the record and reversing the change are
two functions, and the second is for the undo task too; timestamps below the counter and the last value of it are
damage. Left: a record across the end of the reader's window is read twice.

**Review of the tables' code** (`egm-design`, `egm-codebase-details`): no blocker; atomicity in one step, the unique check, the room
for undo, the order of waiting, and live undo against that of recovery held. Taken: a lock names the statement that has
seen the row or was told of it, since a lock of a later statement let an earlier one in READ COMMITTED overwrite a
commit that it had not seen; the checkpoint task watches the log also without automatic checkpoints, and ends all waits
for locks when the log stops; the room noted for committed transactions is given back when their versions are freed,
not only when the page changes again; a key that is free because of somebody's commit counts as something the
transaction rests on.

**Review of the end of a blocking transaction** (`egm-design`): no blocker; a rollback that begins during a call of the transaction held
at every wait. Taken: whom to fail when reservations are the reason, since the first one could go for a large one that
came later, and more after it; the check whether the request would still be refused; the error of a call that was
overtaken by the rollback. Written down as limits: no automatic checkpoints, and a page file that cannot grow.

### P2-A4. Removing old index entries

Status: accepted, after a review by four agents before the code. Replaces the bullet "GC" of P2-D7 and "stale index
entries removed" of P2-D8. No bytes change: an entry is removed by the tree's record `REMOVE`, unflagged.

**Terms.** The *versions* of a row are its values on the page, if it is live, and all those that its chain gives back,
also uncommitted ones. An entry `(key, row ID)` is *stale* if no version of the row has this key.

**When an entry becomes stale.** Only in a step in which a version goes: the oldest, when it is freed, or the newest, when
its change is undone, whole or to a savepoint. That step puts the keys of the version into a queue. The task that looks
at one drops it if another version has the key: when that one goes, the key comes again. So each is looked at once, and
nothing waits for a horizon.

**Where the keys come from.** An update keeps the old keys that it replaced, beside the old values. Those of a deleted row
are computed from the row in its version when it is freed; so a move reports the old row ID for every index. Undo
of an insert or of a change of keys reads the row from the page, which it needs anyway, before the change is reversed. So
an insert stores nothing. The versions of a table know its schema for that; recovery's undo does not, and reports nothing.

**Removing.** One task for each table, which runs while its queue has something. It pins the row's page and the leaf and
gets ordinary log space. Then in **one step**: if a version of the row has the key, or the entry is not there, nothing
happens; if the leaf is not the right one any more, it begins again; else the removal is logged and applied.

It needs no turn of the table. A writer finds the place of its entry and writes it in the step in which its version
appears: it either finds the entry gone and writes it, or its version is there and the entry stays. A removal only adds
room to the leaf that a writer has chosen, which matters, since a writer does not try again there.

**Others at the same time.**

- A scan has copied entries of a leaf and looks at the rows afterwards. A removed one is of a row that no snapshot sees
  with this key. Positions between calls are keys, not places.
- That a unique key is free may rest on a commit that is not yet durable, and nothing in the index may tell of it any more.
  So a probe that finds the key free always notes the last commit.
- The log keeps the order: whoever finds a removal in it also finds the commit or the compensation before it.

**The queue** is one per table, holds each entry once, and takes 1 MiB. To lose an entry is always safe: it stays as after a
crash. If the queue is full, freeing waits for it, since a large deletion would otherwise leave most of its entries; its
versions stay until then, and the version budget will count them. Undo does not wait, because it holds locks: what it
cannot report is counted as missed. While the disk is full or memory is short nobody waits.

**After a crash or a close** the queue is gone. Readers find what is left: `scan_index` and the probe put an entry into
the queue if the row has **no chain** and the page has another key or no such row. That is one lookup. With a chain, a
mismatch proves nothing, and the key will be reported or met later.

**Errors.** On a full disk or without memory the task gives back pins and permit, puts the entry back and tries again after
a second; each attempt may try to create a segment. It never has a transaction ended for its sake. If a page cannot be
read, the entry counts as missed. Closing waits for the step under way, not for the queue.

**Limits.**

- What is missed, or left by a crash, and never read again, takes space until indexes are swept as a whole. That belongs to
  a later phase, with merging of empty leaves: for rising keys the removal saves time, not space.
- To look at one entry takes O(length of the chain), so many changes of one row's keys under an old snapshot cost the
  square of their number when they are freed.
- DROP TABLE (step 6) has to discard the queue and wait for the task before the trees are freed. When single indexes can
  be dropped, the queue has to name them by their IDs instead of their numbers.

**Done when.** In the simulator's round without faults, one reading of each index is enough to find what crashes have
left; and when all work is done and nothing goes on in the background, each index has exactly the entries of the live
rows. A test of the table does the same without reading an index, so that readers cannot hide what freeing or undo
forget. Defects built in and found: see the review below.

**Review before the code** (`egm-design`, `egm-inventive-catalyst`, `egm-zoom-out`, `egm-codebase-details`): no blocker; nobody
found an order of events in which a needed entry goes. Taken: the bound and no duplicates; the cheap question of readers,
which would have cost the square of the changes with every scan; no keys stored for inserts; pins given back before a
pause, else the smallest pool could stop the undo that frees the disk; the stop at closing; the condition above, which
readers would have satisfied alone. Changed: the reviews would drop what the queue cannot take, also when freeing.
Not taken: removing the entry before the version is freed, which saves the stored keys, but then a full disk or a slow
page would keep versions in memory.

**Review of the code** (`egm-design`): no blocker; the check in the step of the removal, the borrows, the wakeups and the
lifetime of the task held. Taken: a yield after every 32 entries, since with everything in memory nothing else made the
task wait; keys that undo could not read count as missed; nobody waits for the queue when the log has stopped; closing
drops a removal that has not come to its last step, so it does not wait for a page or a permit. Built in on purpose and
found, by the simulator (S), by tests of the table (T):

| Defect | Found by |
| --- | --- |
| the removal ignores the chain | T |
| the removal ignores the page | S, T |
| the check is not in the step of the removal | T |
| undo reports nothing | S, T |
| freeing an update reports nothing | S, T |
| readers report nothing | S, T |
| an update does not keep the keys that it replaced | S, T |
| the probe of a free key notes no commit | T |

The third needs a writer that brings a key back while the task reads the leaf of its entry. The simulator did not meet
that in 200 seeds, so a test builds it, with 200 different delays.

### P2-A5. Memory for old versions

Status: accepted after two rounds of review. Details P2-D8, "Version budget". Nothing in a file changes.

**The budget.** The storage configuration gets a field `versions`, in bytes. All of it is reserved from the memory
budget when the database opens, as for the log, and given back when it closes. The pool grows until the budget refuses
and gives nothing back before it closes; with a plain child budget one large scan would make every later write fail.
Charges are made against this reservation only, so no other part of the server can refuse one. It is taken before the
store is opened: recovery lets the pool grow, and could leave too little. If the limits do not fit together, the
opening fails with `53200`; if `versions` is below what the largest single change and a row lock need (a constant, 128
KiB), it is refused as a wrong limit.

**The charge** is a number in the entry of the chain, for the entry and its item of the undo list together: a constant
for the structures, the size of a value for each value that is kept, their text and bytes, and the replaced keys. The
constant includes what the lists allocate in advance and the page's hold. A test computes the bytes from the
capacities, for a lock, a narrow update, a wide deletion and many keys: the charge is at least that, and at most three
times as much, which only the smallest entries reach. Chains and undo lists shrink when they are mostly empty, and an
undo list when a rollback to a savepoint is done. Known deviation: a list that is being freed keeps its buffer until
its last item, and that is one list at a time. The queue of P2-A4 has its own bound, about 1 MiB for each table, and
is not counted here; that is settled with the catalog, when the number of tables matters.

**Four sums**, which together are what is used:

| Sum | Holds | Goes when |
| --- | --- | --- |
| *granted* | given to a call, change not made yet | the change is made, or the call is dropped |
| *active* | entries of transactions that are open | the transaction ends or goes back |
| *undoing* | entries of transactions with an undo under way | soon |
| *ended* | entries of transactions that have committed | freed, see below |

Each transaction knows its own total and moves it whole, in O(1): to *undoing* when an undo begins, the rest back to
*active* when it has reached a savepoint, to *ended* with the commit. A new goal of a running undo moves nothing.
Closing gives back the whole reservation, whatever the entries say; a charge that is returned later does nothing.

**Row locks of ended transactions** are needed by no reader. A list with nothing but locks goes to a second queue that
is freed without regard to the horizon and to the queue of P2-A4 (this replaces a rule of P2-A3). Entries are freed by
writer and number, searched from the old end for a change and from the new end for a lock. The task empties the queue
of locks before each item of the other one, so nothing but locks can be older than a change that is freed, and that is
asserted.

**Asking.** `write` asks at its start, when the sizes are known, before it takes log space or splits a leaf of an
index. Only a page for new rows may have been added before; the next attempt uses it. A row lock has a constant size
and is asked for before the turn is taken; what is not used is returned. A call that is refused gives up turn, permit
and pins, as when it waits for a transaction, and queues for the memory. Who asks while others queue goes behind them.
The first of the queue gets its bytes as a grant that the call keeps when it begins again, so nobody can take them
from it. If it then needs more and that does not fit at once, it returns the grant and queues again. It also returns
it before it waits for a transaction. Undo asks for nothing.

**Making room** is done only for the first of the queue, for its *n* bytes:

1. They fit: granted.
2. *active* + *n* is over the limit: `53200`, and the transaction fails as after any error. No reader is touched.
3. *granted* or *undoing* is not zero, or a list can be freed: wait.
4. Else the first ended list is above the horizon. If the versions that a protected snapshot of the asking transaction
   keeps are too many, even when all older snapshots give way, it alone fails, with `72000`. Otherwise all snapshots
   below the first list lose their protection, the freeing task is started in the same step, and it goes on with 3.

There is no fifth case: after 2 and 3, something is *ended*. Lists are freed in order of their commits, so every
snapshot below the first list has to give way before one byte is free; no choice among readers would spare one.

The first of the queue looks again after: a grant that is used or returned, a portion that is freed or undone, an undo
that has reached its goal, a commit, the end of a snapshot, and when the one before it has left. The place in the
queue and the grant belong to the transaction, not to the call: when it is evicted or fails, both go in that step,
also if its client does not go on with the call. The wait is one of the transaction manager, without an edge for
deadlocks, so that a stopped log and closing end it too. It also ends, in the same step, if the transaction is evicted
or has failed, and if undo has given up.

**Snapshots without protection.** The manager keeps one rising timestamp, *unprotected below*, and drops the snapshots
under it from the horizon in the same step. No new snapshot can be under it: it is the timestamp of a commit. Such a
snapshot is not wrong yet. Each table notes the highest commit whose change, not lock, it has freed, in the step of
the freeing. A statement is asked for its view of a table's versions, in the step in which it looks at a page and
them; the check before a change is the most important place. If its snapshot is unprotected and the table has freed
something above it, the answer is *snapshot too old*, `72000`. Else every version that it needs is there, and it reads
on: a report on quiet tables survives a busy one. An index entry is removed only after its version was freed, and a
scan of an index asks once more at its end.

**What `72000` does.** It fails the transaction back to its last savepoint, also if it comes from a read, unlike other
errors of reads. So an `INSERT ... SELECT` cannot leave half a statement. A cursor can be read while a change of the
same transaction waits; that wait ends in the same step, as with an eviction. In REPEATABLE READ the snapshot stays
the same after a rollback to a savepoint, so the next read of that table fails again. A transaction that reads nothing
more can commit: its changes were checked when they were made. The error tells of a commit, so it depends on that
being durable, as `40001` does.

The savepoints move to the part of the transaction that its statements know. The manager notes the snapshots of each
transaction; one that ends, or is undone as a whole, gives them up at once, whoever still holds a cursor.
`Transaction::snapshot` is no longer public: it goes around the view.

**No circle.** Who queues holds row locks and the log space reserved for its undo, but no turn, permit, pin or grant.
Freeing waits only for room in the queue of P2-A4, and nobody waits for that queue on a full disk. Undo waits for a
permit and for no row lock, and its log space is reserved. Who holds a grant may wait for turn, permit and log space.
None of their holders waits for memory, and a full disk refuses instead of letting wait; the eviction that follows
ends the wait for memory too.

**Limits.**

- One idle transaction can hold most of the budget, and then others fail with `53200` until its client acts. For the
  disk the largest transaction is evicted in this case. Not so for memory (P2-A11): the
  price would be a load of hours lost to one small insert. A time limit for idle transactions is carried to 2C.
- A client that holds a grant or is the first of the queue, and does not go on with its call, lets all others wait, as
  it does with the turn of a table. So the server has to run each change in a task of its own, or drop it.
- Versions in the middle of a chain that no snapshot needs stay until the lists before them are freed.
- Trees of a dropped table (step 6) must wait for reads that are under way, not only for the horizon: an unprotected
  reader does not hold it.
- The share of `memory.limit`, and the log buffer that follows it, come with the server's configuration, not in 2A.

**Done when.** The simulator's `table` scenario runs some seeds with a small `versions`; `72000` and `53200` are
accepted only there, and every read that succeeds equals the model.

- After every operation, with transactions open, the sums equal a new count over all chains; when no transaction is
  open they are zero.
- Asserted in the engine: a change has a grant for its versions; when protection is taken, there is a list, and it can
  be freed afterwards. The rest follows from the order of the rules, which are one function.
- After `72000` a client tries to commit and must be refused, or goes back to its savepoint and reads again.
- Counts show snapshots that lost protection, readers and writers that failed for it, and writers that went on after
  waiting. Reads that go on without protection need a second table, which only a direct test has.
- Tests: the pool has filled the budget; opening after a crash with a tight budget; a grant is kept while others ask;
  an idle cursor; a rollback under way; a lock below a freed change; a cursor that fails while a change waits for a
  row, with and without a savepoint; the asker holds the oldest snapshot; eviction, a stopped log and closing during
  the wait; closing with an open transaction.
- Defects built in and found: a view that is not asked for after a wait; *freed* not noted; freeing not started; a
  charge not returned by undo; a grant lost by a dropped call; *undoing* counted as *active*; the last question of an
  index scan left out; changes freed before locks; a failing read that leaves the wait.

**Review.** Four reviews of the first draft, two of the second. Taken from the first: the reservation at opening, the
queue with grants, *undoing* and *granted*, locks without horizon, one timestamp in place of marks, protection in
place of cancelling, the charge from allocated bytes. From the second: locks before changes, the end of a wait by a
failing read, snapshots by transaction, shrinking lists, the reservation before recovery, waiting for grants. Not
taken: eviction of the largest transaction (see Limits); freeing by the writer itself; dropping values in the middle
of a chain, for which the charge is kept in the entry. The review of the code found that a transaction that has to go
kept its grant and its place until its client went on, that rule 4 could take protection in vain, and that single
operations told of a commit before it was durable.

### P2-A6. Tables in transactions

Status: **accepted after two rounds of EGM review** (Dec 22, 2026). Fixes how a transaction creates and drops tables
at the storage level. Where it differs from P2-D4, P2-D5, P2-D9 and P2-D15, it replaces them.

**Four parts.** Step 6 is built in this order, each with its own review:

1. Tables in transactions: create, drop, table locks, undo, recovery (this amendment).
2. Indexes on an existing table: create and drop, with records that name them by ID, and the queue of P2-A4 by ID too.
   Their undo does not change the length of the page either. An index that is new must not be read by an older
   snapshot, nor one that is dropped by a statement that begins later.
3. The catalog: names, columns, which tables a statement finds, and the memory of the queues of P2-A4. It keeps the
   storage ID of a table apart from its own identity, so that TRUNCATE can be a create, a drop and an update of one
   column.
4. Giving back what a dropped table or index used: its pages, and its entry in the system root. No page is freed today
   (P1-A6), so this changes the format of the mapping and the rules of redo. The freezer of Phase 3 needs the same. 2A
   does not close before it.

Until part 4 a dropped table keeps its pages, and its entry keeps the roots. That is why the flag below is on the page
and not only in the catalog: after a crash it still names what has to be freed. P2-D9 kept the entry for ever; the
system root is one page, so tables created and dropped again and again would fill it.

**What is in the log.** The entry of a table in the system root gets a bit: bit 31 of its number of indexes,
*dropped*.

| `kind` | Body | Change |
| --- | --- | --- |
| 2 `add` | the table, as before | it is added at the end, not dropped |
| 3 `drop` | ID of the table (4), zero (4) | *dropped* is set; it must not be set before |
| 4 `restore` | ID of the table (4), zero (4) | *dropped* is cleared; it must be set before |

- In a transaction `add` and `drop` are flagged records. What reverses `add` is `drop`, what reverses `drop` is
  `restore`. No undo changes the length of the page, so none can lack room, and those of different transactions can
  come in any order.
- A create is one group: the new pages and their mapping, the empty roots, and `add` as its only flagged record. The
  empty roots are not undone. They belong to the entry, which says *dropped* after the undo. The pool needs a new form
  of writing for that: an allocation with the credit of a transaction, which reserves the undo of `add` and returns
  the places of the records.
- As for rows, the transaction notes the group in the step in which it is logged.
- So after an opening, when undo is done, *dropped* means one thing: nobody can ever see this table again. A create
  that was rolled back and a drop that was committed look the same.
- IDs are used up by a create that is rolled back. From now on IDs of tables rise and those of all trees are unique,
  but neither needs to be without gaps; the next IDs on the page are above all of them. Parts 2 and 4 need that.
- The type format of the system root becomes 2. `check` and `verify` still walk the pages of dropped tables, because
  these are given out, but count neither the tables nor their rows and indexes.

**The table is a row.** Row IDs begin at 1. Row 0 of the versions of a table stands for the table itself, and its
*dropped* bit, copied in memory in the step in which it changes, is what the page is for other rows. Two kinds of
entries are new, *created* and *dropped*; *locked* is there already. They are charged, freed and undone like those of
rows, so savepoints, errors, dropped futures, deadlocks and evictions need no rules of their own.

| Newest entry of row 0 | For changes of its own transaction | For changes of others | For readers |
| --- | --- | --- | --- |
| none, or its writer has committed | as the bit says | as the bit says | as their snapshot says |
| *created*, active | there | wait | not there |
| *locked*, active | as the bit says | wait, unless they are users | as the entries below say |
| *dropped*, active | gone | wait | as the entries below say |

A reader, also one of the same transaction, walks along the chain with its snapshot and its place in the undo list, as
for any row. So a statement that began before the own drop still sees the table, and a table that one transaction
creates and drops is never there for anybody else. When the bit is set and there is no entry, the table is gone for
everybody, whatever the snapshot: so after the undo of a create, and after an opening.

**Who changes something** looks at row 0 at the start of each attempt, when it has the turn of the table:

1. If the newest entry is of another active transaction and its own has an entry in this table already (it is a
   *user*), it goes on: whoever waits to drop the table waits for it. It is found by a search from the end of its undo
   list, only in this case. Nobody can have dropped the table then, which is asserted.
2. If it is no user, it gives up everything, waits for that transaction and begins again.
3. If the table is gone, the call ends with *gone*, and the last commit is noted. If the transaction keeps a snapshot
   (REPEATABLE READ) that has the table, that is `40001`, as for a row that was changed since: it would find the same
   table again. Otherwise the call has done nothing and does not fail the transaction. If the statement has not
   changed or locked anything before, in any table, the session can bind the name again, with a new statement, and
   find another table; if there is none the client gets `42P01`. Otherwise the session has to fail the transaction,
   since half a statement must never be committed. A transaction that was evicted meanwhile gets that error and not
   *gone*.

**A drop**

1. takes the turn, looks at row 0 like the others, but waits also as a user, and puts a *locked* entry there. From
   then on nobody becomes a user;
2. looks whether any row has an active newest entry of another transaction. If so, it gives up the turn, waits for
   that one, takes the turn again and looks again;
3. if there is none, logs the drop with the turn and puts the *dropped* entry there in the same step. The memory for
   that entry was granted before the turn was taken; if it is not to be had at once, the drop waits for it without the
   turn and goes on at 2.

- An attempt holds the turn from its look at row 0 until its change is logged. So with the turn a drop knows that no
  change is under way, also none of a call whose transaction was evicted meanwhile and that nobody polls.
- Two users that both want to drop: the second waits for the first and the first for the second, a circle, so the
  youngest gets `40P01`.
- A transaction that is being undone is active until its undo is over, so nobody drops a table on whose pages undo
  still works.
- A transaction that goes back to a savepoint is no user any more if nothing of it is left in the table. Those who
  wait look again then, as for rows.

**A create** asks for its memory before it takes its place among those who create, and puts the *created* entry there
and makes the table known in the step in which the group is logged, not when it is durable.

**The end of the exclusive lock.** P2-D5 kept it until the drop is durable. It ends with the commit like all locks:
whoever changes something afterwards has a later place in the log, and whoever is told something waits for the commits
that it has met.

- `Database::tables()` has no transaction. It looks at the page and at row 0 in one step, with a snapshot of that step,
  and answers when all commits in it are durable. The position of the page is not enough: a commit comes later and
  changes no page. `Database::table(id, schema)` waits like this only before it says that there is no table: a handle
  promises nothing, and whoever reads or changes something with it is told.
- A single operation waits before it returns *gone*, as with a unique key.

**Interface.** `Database::create_table_in(&mut Transaction, Schema)` and `Database::drop_table_in(&mut Transaction,
&Table)`. `create_table` and a new `drop_table` do it in a transaction of their own and return when it is durable; a
`create_table` whose future is dropped is rolled back or complete. `table(id, schema)` opens a table unless it is gone
for everybody. `tables()` lists what is committed, also a table whose drop is not. `index_entries` reads raw entries
and looks at nothing. On a full disk create and drop make room like changes of rows.

**Limits.**

- 1,016 trees in one database (338 tables with two indexes), those of dropped tables included until part 4, and those
  of rolled back creates. More live tables need a second page; bytes 40 to 64 of the first have room for a link.
- A waiting drop stops all new writers of the table, also when it waits for a long transaction. The client can cancel
  it.
- A drop finds a deadlock through a later user only when it is that one's turn (P2-A3). Each look costs O(rows with
  versions).
- A create has the turn of the database while it waits for space in the log or for a page. If nobody polls it any more,
  others cannot create a table, or open one that is not open yet, until it is dropped.
- Undo of a create undoes every row that was written into the table, one by one, and each has reserved log space for
  it. Neither is needed: nobody can see them then. Planned for 2C (P2-A11): as long
  as the creating transaction has not set a savepoint since the create, its changes in the table are logged without a
  flag. The first savepoint ends that for good, also if it is released.

**For part 4.** The pages can be freed when the bit is set and the table has no versions any more: the lists of ended
transactions are freed in the order of their commits, so the *dropped* entry goes after all others. The freeing of
that entry raises the table's *freed*, so an old unprotected statement gets `72000`. The one who frees takes the turn
and stops the task that removes index entries and its queue. Reads under way have to be counted, `index_entries` and
the opening of a table included, and a read has to ask for its view before it goes down a tree. The entry goes no
later than its roots are given out again.

**Done when.**

- The simulator has several tables, created and dropped in transactions of several statements with savepoints, by
  clients that change and read them at the same time, with crashes and a full disk. Its model knows which tables there
  are; every opening lists exactly the committed ones, or those of a commit whose answer was lost.
- Tests: each row of the table above, by commit, rollback, rollback to a savepoint, a dropped future at every wait,
  eviction and a crash after each record; the records with their padding; create and drop in one transaction, undone
  at each point, with others and `tables()` looking on; *gone* at both levels; two droppers; a second drop with an old
  handle, and one of an undone create; a user that changes something while a drop waits; a drop that waits for a user
  which goes back to a savepoint; a reader before, during and after the drop, at both levels; `tables()` before the
  commit is durable, then a crash.
- Defects to be built in: undo of a create leaves the entry; a user waits for the dropper; a drop does not look again
  after a wait; the *locked* entry comes only after the wait; *gone* notes no commit; `tables()` waits for the page
  only; a drop does not take the turn; an opening lists a dropped table; the group is not noted; readers see a table
  that is created and dropped in one transaction.

**Review.** Four reviews of the first draft (`egm-design`, `egm-inventive-catalyst`, `egm-zoom-out`,
`egm-codebase-details`), no blocker in the design. The draft had a set of users, an owner and a state of its own for
each table. Taken: row 0 in their place; users go on while a drop waits; a second drop is refused; `tables()` and
single operations wait for commits; the turn; IDs with gaps; bodies of 8 bytes; the write form of the pool; indexes as
a part, and freeing as the last one; *gone* does not fail the transaction; the right number of trees. Not taken: the
roots as rows of the catalog, since a deleted row may be compacted away before its trees are freed; the lock as a row
lock in the catalog, since those are only exclusive; freeing before the catalog, which does not need it; fixing the
bytes of index records now, since format 2 is open until 2A closes. Put off: loading without undo. Second round
(`egm-design`), no blocker: readers of a table that one transaction creates and drops, *gone* after a change of
another table and in REPEATABLE READ, no wait for memory with the turn.

Review of the code (`egm-design`), no blocker: `40001` only if the kept snapshot has the table; open tables are found
without the turn of the database.

### P2-A7. Indexes on an existing table

Status: **accepted after two rounds of EGM review** (Dec 23, 2026). Part 2 of P2-A6. Fixes how a transaction creates an
index on a table that has rows, and drops one. It uses the rules of P2-A6 for tables; what is not said here is as
there. It replaces the layout of the entries of the system root in P2-A6, and `add_index` in P2-D9 and P2-D15.

**What is in the log.** The system root becomes a list of trees, 16 bytes each, in place of a list of tables. So a new
index comes to the end like a new table, its undo sets a bit, and no entry of another table moves.

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 4 | ID of the table |
| 4 | 4 | bits 0 to 30: ID of the index, 0 for the rows of the table; bit 31: *dropped* |
| 8 | 8 | root |

| `kind` | Body | Change |
| --- | --- | --- |
| 2 `add` | one or more entries | they are added at the end |
| 3 `drop` | the first 8 bytes of an entry, without *dropped* | *dropped* is set; it must not be set before |
| 4 `restore` | the same | *dropped* is cleared; it must be set before |

- *count* on the page is the number of trees. The limit of 1,016 trees stays, and so does the number of the format,
  since format 2 is not released before 2A closes.
- An `add` that begins with index ID 0 is a new table, not *dropped*, with all its trees. Another one is a single
  index, *dropped* from the start, of a table that is there and not *dropped*.
- Each table has one entry with index ID 0, before those of its indexes; these need not be neighbours. IDs of tables
  rise, those of indexes and the roots are unique. The page can have more than 16 indexes of a table, since the limit
  of 16 counts only those that are not *dropped*.
- A tree is dead if its own bit or that of its table's rows is set. One function says so.
- In a transaction three kinds of records are flagged: `add` of a table and `drop`, as before, and now `restore`. What
  reverses `restore` is `drop`. A `restore` that itself reverses a `drop` is a compensation, and is never reversed.

**First filled, then there**

1. *Lock.* As a drop of a table: a *locked* entry on row 0, then the wait until no other transaction has an active
   entry in the table. In the step in which the wait ends, *since* is noted, the latest commit of another transaction
   among the entries of the rows, 0 if there is none, and the last commit is noted as seen. Only the memory for the
   lock is asked for, and what is left of the grant is given back. Then the turn of the table is given up: with it was
   seen that no change is under way, and nobody can become a user.
2. *A tree.* With the turn of the database one group, not flagged: a new page, an empty root and `add` of the index. In
   the step of the group it asks whether its transaction can still go on, and looks at the page again. If the system
   root has no room, that is *too many tables*; the table is locked by then, so it fails the transaction.
3. *Fill.* Page after page, the keys of the rows as they are on the page now, each put into the tree as an insert does
   it, not flagged. For a unique index each key is looked up first as in an insert (`probe`). Before each entry is
   written, and before anything is concluded from `probe`, it asks in the same step whether its transaction can still
   go on: if it was rolled back meanwhile, others may change the rows. Only if it can go on, somebody to wait for is a
   broken assertion. Every 32 rows it yields, and takes its permit anew; a page counts like a row, since it can have
   none. It holds no turn and no grant.
4. *There.* Without permit, turn or credit it asks for the memory of the entry; if it has to queue for it, the lock
   stays, and `53200` is possible also here. Then in one step: it asks again whether it can go on, logs `restore`,
   flagged, and puts the *created* entry of the index on row 0 and the index into the table's list.

- An index that is not *dropped* is complete, at every place in the log. A crash, an error, an eviction or a dropped
  future before step 4 leave a tree that is dead already: there is nothing to undo.
- The pages have the newest state of all rows, and that is committed or of this transaction, since nobody else has an
  active entry. So the index has the key of each row as every later snapshot sees it, but not those of older versions.
- Until step 4 nothing of the transaction is in the log unless it has changed something before. So checkpoints can free
  the log while an index is filled.
- The log has the entries before `restore`, and that before the commit.

**Dropping an index** locks in the same way and then logs `drop`. It waits for users since these would not maintain an
index whose drop may still be undone. One could let them go on and maintain it until the commit; put off, since it is
rare.

**In memory.** The versions of a table have the list of its indexes: ID, definition, *dropped* and *since*. The trees
are in a map of the table by ID, and stay there as long as the table is open. The entries *created* and *dropped* of
row 0 name a tree, the rows or an index. An index leaves the list when its *created* entry is undone or its *dropped*
entry is freed.

- Everything names an index by its ID, not by its place: the queue of P2-A4, the keys that a version keeps, the error
  of a unique key, `scan_index_in` and `index_entries`.
- The walk along row 0 for the table looks only at entries of the table's rows, that for an index only at entries of
  this index. All others are passed over, seen or not. If no entry says otherwise, the bit counts.
- Every table has the queue and its task from the beginning, also without indexes.
- The cleaning and the noting of keys skip an ID that is not in the list. They go on while an index is *dropped* and in
  the list, or an undone drop would leave old entries. For the same reason the undo of an update notes the keys of all
  indexes in the list whose columns it changes, not only of those that the update has maintained. A key that cannot be
  made was never in the index and is skipped. An index that is gone when the cleaning looks again leaves nothing to do.

**Who may read by an index.** A statement may use an index if all of this is so:

1. its view sees the index on row 0;
2. its snapshot is not older than *since*. That can only be wrong for the creator, in REPEATABLE READ, whose snapshot
   is older than the lock: the index lacks the versions before what others have changed between them. If some of these
   are freed already, the snapshot is too old anyway;
3. if somebody else has dropped the index and the snapshot does not see that, the statement sees no change of its own
   transaction in this table. The drop has waited for users, so each such change came after it and has no entry. This
   needs a search in the undo list, only in this case.

None of these answers changes while a statement goes on. Without own changes such an old statement can use a dropped
index: it has the keys of all versions that it can see, since entries go only when no version has them, and what others
write after the drop it does not see.

`Table::indexes(&Statement)` lists the ID and the definition of each index that the statement may use. An index that is
not listed is no error for a query: there is always the scan of the rows. A read by another one ends with *no such
index*, which fails nothing; the session plans again. Every read asks for its view first, so `72000` comes before it.

**Who has to maintain it.** Changes look at the list when they have the turn and have looked at row 0, not before, and
take all that are not *dropped* now, whatever their snapshot sees. An insert computes its keys only there.

**What a create or a drop finds.** With the turn, in this order: row 0; whether the table is there; whether the index
is there, or whether there are already 16 that are not *dropped*; only then the *locked* entry, unless its own is
there. So *no such index* and *too many indexes* have done nothing and do not fail the transaction. If the next
statement of the transaction could still use the index, it is `40001`, as for a table. The definition is checked before
anything else. A single operation waits for the commits that it has seen before it returns an error that depends on
rows or on the list: a key that is there twice or too long, *no such index*, *too many indexes*. An insert or update
notes the commits when it takes the list, since a key can be too long for an index that has just come.

**Undo.** Savepoints go back in the order of the undo list. So when a change of a row is undone that is older than a
new index, the index is *dropped* already; and when a drop is undone, all changes of rows after it have been undone,
and the index has an entry for each row again.

**Opening.** `Database::table` gets the definitions of indexes with their IDs. Every index that is not *dropped* needs
one, others are ignored, so a caller can give all that it ever knew. For a table that is open already the version and
the columns are compared, and those definitions whose index is in the list. One that is missing is no error then: the
index may be of a transaction that has not committed. `Database::tables()` lists the indexes that its snapshot sees, by
the same walk and in the same step.

**Checking.** `check` compares the entries of an index with the rows only if the tree is not dead. Of dead ones it
walks the pages: rows that were changed after a drop have no entry there.

**Interface.** `Database::create_index_in(&mut Transaction, &Table, IndexSchema) -> IndexId`, `drop_index_in(&mut
Transaction, &Table, IndexId)`, and both in a transaction of their own.

**Limits.**

- Others cannot change the table while an index is filled. There is no `CREATE INDEX CONCURRENTLY` in Phase 2.
- An index is filled key by key in the order of the rows: a record for each key, and an image of each leaf that is
  touched after a checkpoint. Measured with `columnite-bench index` (below, before P2-A12):
  keys in random order are slow if the index does not fit into the pool. P2-A12 brings the last line to 180 s and
  989 MiB, and says when the keys will be sorted; that changes neither a format nor the interface. Writing whole pages
  comes with bulk loading (P1-A10, Phase 3).
  | 2 million rows, `uring` in Docker on arm64 | time | log | page misses |
  | --- | --- | --- | --- |
  | rising keys, pool of 1 GiB | 2.7 s | 164 MiB | 3,098 |
  | rising keys, pool of 16 MiB | 3.8 s | 167 MiB | 16,593 |
  | random keys, pool of 1 GiB | 3.1 s | 176 MiB | 0 |
  | random keys, pool of 16 MiB | **492 s** | **3,857 MiB** | 5,673,038 |

- An old index entry can stay until a reader meets it, as after a crash, if an update that is older than the index has
  a version in memory with the same key. Reads compare each entry with the row, so they are right.
- The tree of a filling that has ended early is dead, as after each `CREATE UNIQUE INDEX` that finds a key twice. Its pages are given back (P2-A10).

**For part 4.** While the server runs, *dropped* on the page alone does not say that a tree may be freed: an index that
is filled has the bit too. A tree is handed over by the end of the filling, by the undo of its *created* entry or by
the freeing of its *dropped* entry; only an opening goes by the bit. The entries of the indexes of a dropped table
leave the page before that of its rows, or in the same group.

**Done when.**

- The clients of the simulator that create and drop tables also create and drop indexes on them, unique or not, with
  rows there and with others that change and read. Every read by an index is compared with a scan of the same
  statement; after a crash the indexes are as after the same commit, and `check` finds an entry for each row.
- Tests: rollback to a savepoint before and after changes of rows; a dropped future and an eviction during the filling;
  a crash after `add`, in the middle of the filling, after `restore` and after `drop`; an eviction in the middle of a
  portion, after which somebody else changes a row that is in the tree already; an eviction before `add`, with a table
  of the same transaction; a writer of another table that needs memory for versions during a filling; the creator in
  REPEATABLE READ, with and without a commit of others between; a checkpoint during a filling; a filling on a disk that
  becomes full; other clients that make progress meanwhile; a unique index over rows that are not unique, over deleted
  ones and over nulls; a key that is too long; an old snapshot of others and of the creator; an older statement of the
  creator; two indexes, of which the snapshot sees only the later one; a reader that inserts, updates and moves a row
  after somebody else has dropped the index; a writer that began before the index came; a second drop; the 17th index;
  a table that begins without indexes and gets more old entries than the queue takes; an opening with too few, too many
  and exchanged definitions.
- Defects to be built in: *since* is not asked; own changes after a foreign drop are ignored; the walk stops at an
  entry of something else; the index is maintained only by those who see it; keys are computed before the turn; a drop
  does not wait for users; the lock comes before the look at the list; the filling does not ask whether it can go on;
  `restore` is not flagged; `check` compares a dead index.

**Review.** Four reviews of the first draft (`egm-design`, `egm-inventive-catalyst`, `egm-zoom-out`,
`egm-codebase-details`). One blocker, found by two of them: in REPEATABLE READ a dropped index lacks what the reader
itself wrote after the drop. Taken: the third condition; first filled, then there, in place of an `add` that the
transaction has to undo and that keeps the log; one walk for each tree; the yield; IDs at the opening; the order of the
looks before the lock; errors that wait for commits; the queue of every table; the rules of the list. Not taken:
*since* as a flag of the entry, which saves nothing now; the object of the index in the *dropped* entry in place of the
bit in memory. Put off: a drop that lets writers go on; sorting before the filling. Second round (`egm-design`), no
blocker: the question before each entry, no grant during the filling, *since* from the entries of the rows again, since
the last commit of the database would keep the creator from its own index.

### P2-A8. Pages ahead of a log whose end was lost

Status: **accepted after one round of EGM review** (Dec 25, 2026). Corrects what the simulator expects after P1-D12's
loss of the last durable batch. The engine and the formats stay.

**Found by** the nightly run: `storage`, seed 174584, one of 500,000. A write to the log was lost after its fsync. In
between, page 41 had been written with a change from there, as it may be: its log was durable. Recovery ended the log
below the `page_lsn` of the page, had no record for it from the redo LSN on and so did not read it, and then undid
other transactions, which took the log past that LSN. The page was accepted, with a change that is neither committed nor
undone.

P1-D12 leaves the loss out of scope, and review 11A of Phase 1 knew that the server serves such pages. But the oracle
still expected the state after *some* prefix of the commits. That is wrong: the state may never have existed.

**The oracle.**

- Before each opening, also one that fails, the scenario reads the page file and the log from the disk. Its evidence is
  a page with a valid checksum and a `page_lsn` above the end of the log, after a fault in the log since the last
  good opening. It is kept, because an opening that fails may already have made the log longer.
- With that evidence any wrong answer is excused, not only wrong rows: the page can be one of an index or of the system.
  The seed ends there also if nothing is wrong, and is counted (`ahead`).
- A page above the highest position that was ever durable is a violation with any fault, and also in `table`: it was
  written before its log. After an opening that failed nobody knows that position, and the check rests.

**Not now: detection by the engine.** Phase 3, with lost writes of pages (P1-A7). Candidates: fillers behind the open
record after an unclean end, so that the log continues above every page that can be ahead, and a refusal of pages in
between; or the number of the opening in every page. Rejected: reading all pages at each opening; a bit per slot for
pages written since the opening, which forgets a page that nobody reads before the next one.

**Review.** `egm-design`, `egm-inventive-catalyst`, `egm-zoom-out` and `egm-codebase-details` agreed that the oracle
changes and not the engine. Their blockers in the draft: it excused only wrong rows; it lost the evidence with a failed
opening; it asked for the faults after the opening had been noted as good. Also taken: the upper bound; the end of the
log from the scanner in place of a new accessor.

### P2-A9. The catalog

Status: **accepted after two rounds of EGM review** (Dec 25, 2026). Part 3 of P2-A6. Fixes how the database keeps the names of
tables, columns and indexes itself. Where it differs from P2-D9, it replaces it. P2-A6 and P2-A7 stay as they are: they say what a
table or an index is for storage, this says what it is called.

**Three changes**, each with its own commit: stable column IDs; one limit for the queues of old index entries; the catalog.

**Two tables**, in the crate `columnite-catalog`, above storage. They are ordinary tables; their definitions are in code.

| Table | Columns | Indexes |
| --- | --- | --- |
| `sys.relations` | `table_id`, `id`, `storage`, `schema`, `name`, `version`, `is_unique`, `is_primary`, `columns` | unique (`schema`, `name`); unique (`table_id`, `id`) |
| `sys.columns` | `table_id`, `id`, `name`, `type`, `nullable`, `default` | unique (`table_id`, `id`) |

- `sys.relations` has a row for each table, with `id` 0, and one for each index, as the system root has. So a table and an index cannot
  have the same name, as in PostgreSQL, and one range has the whole definition. `version` is null for an index, the last three columns are
  null for a table.
- IDs, `schema` and `version` are `integer`; names and `default` are `text`; `type` is the OID of the declared type; `columns` is
  `bytea`, for each column its ID and whether it is `DESC`. `schema` is 1 for `sys` and 2 for `public`; there is no `CREATE SCHEMA` in Phase 2.
- `default` is the text of the expression. The catalog does not read it; the binder does (2B).
- The two tables have no rows about themselves. `sys` is found in code. Nobody can create or drop anything there, and the binder refuses to
  change rows there.
- `sys.tables` and `sys.indexes` of the architecture become views, since they show sizes too. Roles and privileges come with sessions
  (2B). Privileges will refer to `table_id`, and GRANT takes the lock below, so that a drop leaves none behind.
- The bytes are in `docs/format/catalog.md`. The version of the format is the schema version in the pages of the two tables.

**Identity and storage.** `storage` is the ID in the system root. `table_id`, and `id` of an index, is what everything else that is stored
calls it. It never changes, and is the first `storage`. Storage never gives out an ID again that anything durable names, so no
counter is needed. TRUNCATE is then: create storage, drop the old one, update `storage`.

**Column IDs** (P1-A22). A column gets the next number of its table, from 1, and keeps it. `Column` of the page gets the field `id`, INIT
writes it, and a page with other IDs than the schema is damaged. They must rise, so their order is the order of the columns, and no
position is stored. The schema is checked for that before anything is logged: redo refuses such a page, and the server would stop. No
byte changes, since every column still gets its position + 1; that ends with ALTER TABLE (Phase 4). Until then the version in the pages
of all tables of users is 1, and not stored in the catalog.

**The beginning.** The catalog has no rows at first, only empty trees. So these are made in the group that makes the system root: tables 1
and 2, indexes 1 to 3. A group is in the log whole or not at all. The opening gets the number of indexes of each system table for that. At each
later opening tables 1 and 2 must be there with exactly these indexes, none *dropped*; else it is `XX001`. Nothing else would notice an
index that is missing. A database from before the catalog, or from before a new system table, is refused by that too (rule S6: there is none).

**Reading.** `Catalog::table(&Statement, schema, name)` finds the row by its name, then the definition by `table_id`, all with the statement's
snapshot. Who sees the row sees the table (P2-A6), because one commit has made both. A transaction finds what it has created itself,
and a statement does not find what a later one of its transaction has created.

- An index in the definition can be one that the statement must not use: for that it asks `Table::indexes` (P2-A7).
- Storage may answer *gone* when a table is opened or read whose row the statement has found. That is never `42P01`. The statement says what
  it is, in one step after the last wait and in this order: why its transaction has failed (`53100`, `25P02`), since that gives up its
  snapshots; *closed*, if a rollback to a savepoint has undone what it saw; `72000`, if its snapshot has lost its protection (P2-A5), which fails
  the transaction and notes the last commit; only then `XX001`. The table is not asked, since its object goes in part 4.
- **After binding.** A *change* that finds the table gone has met a later commit, which is no damage. If its statement has changed or locked
  nothing yet, in any table, the name is looked up again with a new statement. Otherwise the transaction fails with `40001`. There are no table locks to be taken and no version to be compared, as P2-D9 had it: the columns cannot change in Phase 2, and
  storage maintains the indexes that are there.
- There is no cache. For the plan cache (2B): (`table_id`, `version`) names a definition, but only a committed one. After a rollback the
  same number can come again, so a plan is not kept that was made while its transaction had own DDL.

**One order for all DDL.** The row of the table in `sys.relations` is the head of its definition. Whoever changes anything of an existing table

1. looks the name up with a new statement; for `DROP INDEX` the index, which leads to its table;
2. locks the head. If somebody else has changed it since, READ COMMITTED begins again at 1, and REPEATABLE READ gets `40001`;
3. reads the definition again with a new statement, also the name of an index to be created. Nobody else can change it now. The definition is
   as at 1, or the lock would have told; but another table or index can have taken the name while this one waited;
4. changes storage, which waits for users of the table (P2-A6). No statement is open meanwhile: its snapshot would keep versions for as long as an
   index is filled, and be too old at the end. If the table is *gone*, a new statement says why, as above;
5. changes the rows with a new statement, and raises `version` of the head.

- Without 2 and 5 a DROP TABLE in REPEATABLE READ would not see the row of an index that somebody has created since its snapshot, and
  leave it behind for ever.
- The head is locked first and changed last. A change is in the log, and would keep it while an index is filled; a lock is not.
- CREATE TABLE has no head to lock. It looks the name up, creates storage and inserts the rows. Two that create the same name at the same
  time meet at the unique index: the second waits, and gets `42P07` if the first commits. Its storage is undone, and its entries in the
  system root stay until part 4. The same holds for two indexes of one name on different tables.
- In REPEATABLE READ, `CREATE TABLE` gives `42P07` for a table that others have dropped since its snapshot.

**Half a statement.** One DDL is several calls of storage. `Transaction::several` gives an object that lends the transaction to them. Dropped
before its end, it fails the transaction if anything has come to the undo list since: a lock is in that list too. It goes by the serial
number of the last item, which is never used again, unlike a length. A session uses the same for an
`INSERT` of many rows, or a `DROP TABLE a, b`.

"Nothing to do" (`42P07`, `42P01`, `42704`), found at 1 or 3, is an end and fails nothing, for `IF EXISTS` and `IF NOT EXISTS`. After a restart the
head may be locked by then; it stays so. In a statement with several names, the object of the session decides. If the client gets an error, the session fails the transaction in any
case (P2-A3).

**What is checked here** is what protects the format or depends on the locked definition; the rest is for the binder. Names have 1 to 63
bytes and no zero byte (`42602`); columns have different names (`42701`); an index has 1 to 32 columns as in PostgreSQL (`54000`), each of them there
(`42703`); there is at most one primary index, unique, over columns that cannot be null, created with its table (`42P16`), and no `DROP INDEX` of it
(`2BP01`); `DROP TABLE` of an index and the reverse are `42809`; a default has at most 2,048 bytes (`54000`), which is checked before
storage is created; nothing in `sys` (`42501`). Only `23505` of (`schema`, `name`) is `42P07`; of the other indexes it is `XX001`. A row that breaks its format is `XX001`.

**Memory of the queues** (P2-A4, P2-A5). Each table's queue of old index entries takes up to 1 MiB, uncounted: with 300 tables 300 MiB. Now
all queues of a database share one limit of 1 MiB, reserved from the budget in addition to `versions`.

- *stuck* stays with each table: a task that succeeds says nothing about another one's. Freeing waits while the limit is reached **and** a
  table with entries is not stuck. The bytes and the number of such tables are in one shared cell, so the question costs O(1).
- Undo and readers do not wait, so they can miss entries because of another table's queue. So does freeing while all tables with entries are
  stuck. They stay as after a crash.
- The charge of an entry covers the worst case of the tree that has them, computed from the size of its nodes. For that all entries of a
  table are in one set. A key is cut to its length first, since the room that it was made with can be twice that. One node for each table
  with entries is not counted, less than 0.5 KiB.
- A table counts as one that can make room only while a task works on its queue. Part 4, which lets the objects of tables go, has to keep
  that: such a queue is given up, and those who wait are woken.
- What a task has in its hand, and the last row taken, can be above the limit: one entry for each table, one row.
- The objects of open tables stay uncounted; the system root limits their number.

**Limits.**

- The catalog takes 5 of the 1,016 trees of a database.
- DDL needs memory for versions: a table with 256 columns has as many rows, more than the least `versions` allows (`53200`).
- An old snapshot that has lost its protection can bind nothing any more as soon as one later DDL is freed, also for a quiet table: all
  names are in one table.
- `23505` can name an index that the statement's definition lacks, if somebody has created it since. The session finds its name in a
  transaction of its own.
- Types have no parameters yet: `varchar(n)` and `numeric(p, s)` get a column with their types in 2B.

**Done when.**

- A new scenario `catalog` of the simulator: clients create and drop tables and indexes by a few names, in transactions of several statements
  with savepoints at both levels, are cut off, and meet crashes and a full disk. Each table has a row with a number that no other has, to show
  that the name leads to the right storage; rows and indexes themselves are the business of `table`. Its model maps names to definitions
  after each commit. Each lookup equals it at the statement's snapshot with its own changes.
- `Catalog::check`, after every opening and when nothing goes on: each table and index of storage that is there has one row, and the other way
  round, except for the two tables of the catalog; columns belong to a table.
- Tests: a crash in the first opening; two creators of a name, with commit and rollback of the first, also a table and an index;
  two droppers; `IF EXISTS` after a restart; a drop in REPEATABLE READ after an index of somebody else; a drop of a table whose name was
  created again since; a DDL dropped at every wait, then a commit; rollback to a savepoint; an old snapshot that finds a dropped table,
  protected and not; a rollback to a savepoint between the lookup and the opening of the table, and in storage an eviction; a DDL that takes long
  while others need the memory for versions; damaged rows; column IDs that do not rise; in storage, two queues of which one is stuck and the other is not.
- Defects to be built in: no lock of the head; `version` not raised; the definition not read again after the lock; a failed DDL that does not
  fail the transaction; `42P01` in place of `72000`; `XX001` for a table that others have dropped; a limit for each queue; one *stuck* for all.

**Review.** Four reviews of the first draft (`egm-design`, `egm-inventive-catalyst`, `egm-zoom-out`, `egm-codebase-details`), no blocker. The draft had
three tables, found after an opening by their smallest IDs, since a transaction that creates them can use IDs up. Taken: one table for
tables and indexes; the beginning in one group; the statement decides on `72000`; the object for half a statement in storage, armed by the
undo list; "nothing to do" after a restart; *stuck* for each table; `version` only for committed definitions; what happens after
binding; the check of column IDs; the document of the format; the queues as a change of their own; a narrow scenario; no version of the pages in the
catalog. Not taken: leaving out `schema`, which costs nothing and is part of a unique index; the row before the storage, which would keep the
log while an index is filled. Second round (`egm-design`), no blocker: the order of the answers for a table that is gone, and that a change may
find it so; the serial number; the exact check of the trees; the shared cell. Not taken: a new version of the manifest for databases without a
catalog, since there are none.

**Review of the code.** `egm-design` and `egm-codebase-details`, no blocker. Fixed: a DDL in READ COMMITTED kept its snapshot while it filled an
index or waited, and could fail with `72000` at the end; `Catalog::check` accepted two names of one index, and nothing compared the schema of
an index with that of its table; the scenario did not compare the columns of indexes and accepted some refusals without the right reason. Left: a
damaged `storage` that names another open table with the same columns is found only by `Catalog::check`; a savepoint set inside
`several` has to be released there. The choice between a new lookup and `40001`, when a change finds its table dropped, is the session's, so its
test belongs to 2B.

### P2-A10. Giving back pages

Part 4 of step 6. Replaces P1-A6 ("no page is freed"), and "never reused" for page IDs in P1-D3. P1-D3 wanted to design free space together with
the branches of Phase 6; dropped tables need it now. Uses what P2-A6 and P2-A7 say "for part 4".

**The idea.** A free page keeps its ID *and* its slot: its entry in the mapping stays as it is. All that redo and the checks of the page file rest
on stays true: a slot belongs to one page, an intact page in a slot is that page, an entry of the mapping never changes. One thing is
new: a page can start from empty more than once.

**Which trees, and when.** A tree is *handed over* in the step after which no new use of it can begin:

| Tree | Handed over by |
| --- | --- |
| A dropped table with its indexes, a dropped index | the freeing of its *dropped* entry (P2-A6, P2-A7): every snapshot sees the commit |
| A table whose creation was undone, with all its indexes; an index whose creation was undone | the undo of its *created* entry |
| An index whose filling has ended early, also by a dropped future | the end of the filling, until the step that logs *restore* |
| Any that is *dropped* on the system root | an opening, after its undo. It does not wait for the freeing |

The bit on the system root is the durable list of what is left to do; a crash forgets nothing. In memory there is a set of tree IDs, not of roots, so a
tree that is handed over twice (an index, then its table) is there once. The task looks up the root when it begins. No entry means that
nothing is left to do.

**Uses under way.** Reads, changes, the filling and the task that removes index entries can all be in a tree when it is handed over; an evicted transaction
can still be in the middle of an insert. All of them hold a permit of the pool from before they go down until after their last step.

- The pool numbers its permits. The task notes the newest number after the handing over and waits until none up to it is left. Later ones do not matter,
  so a busy table cannot hold it up. It holds nothing while it waits, and one wait serves all trees that are in the set.
- The handing over takes the tree out of the table object. A tree is looked up there only *with* a permit (the function asks for one), and again with each new
  permit. So who gets a permit later finds *gone*, and then asks the view or `call.check()` which error that is. This holds also for
  `index_entries`, which has no view. Today `scan_index_in` and `remove_entry` look first; the filling uses one handle for many permits.
- The tree of the rows is looked up in the same way, and the handing over also forgets the last page of rows, which `place` and `add_page` use without going down a tree.
- A permit gets its number when it is granted. A request that still waits has none; it looks up later.
- A table object does not take trees that are *dropped* on the system root when it is made.

*Not taken:* a count of the readers of a table. On a busy table it is never 0 when only an index goes, and it has to be in every path.

**Freeing.** One task for the database takes one tree after the other, from its right end:

1. It goes down the last children to the lowest inner node, in the tree of the row IDs to the leaf, whose entries lead to pages of rows. Those children are
   not read.
2. One group gives back this node and all its children, and removes its entry from the parent. If that was the only one, the parent goes in the same
   group, and so on upwards. So no inner node is ever empty, which `Node::problem` forbids.
3. When the root goes, the same group removes the entry of the tree from the system root. A tree whose root is its only node begins here. The rows of a
   table are begun only when the system root has no index of it any more. If one of them is damaged and stays, the rows stay too, whole.

After each group the tree is whole but for its right end, and a crash or a close goes on from there. A node has at most 1,161 children, so a group gives at
most those and one node of each level: 10 KiB. It pins the page that keeps on
living (the parent or the system root), the space page, the first list page and a new one. The cost is 8 bytes of log for
each page, a few records and at most three images for each group, and one read for each node that is read.

- *Order:* permit, turn of those who allocate, credit; as for all others. It never takes the turn of the database.
- *It cannot go on* (no log space, no memory): it gives everything back and tries again after a second, like the task of P2-A4. No transaction is ended for it.
- *A damaged tree*, or one that cannot be read, stays as it is, is counted, and the next one is done. The next opening tries again.
- *Checks:* owner and level of each node that is read. Each ID that is given back is a mapped one, not page 1, and there once in the group; if the page is in
  memory, its owner must fit. Pages that are not in memory are believed: a wrong ID under a right checksum would put a used page on the list. Reading each page
  would find that, at the price of reading the whole table. We accept the gap; `check` finds it.
- *Closing* waits for the step under way only. Each wait can be dropped. `quiet` waits for the task. `columnitectl check` opens without it.

**The list.** The space page gets one field, at 48 the ID of the first *list page* (0: none). A list page is a free page itself. Nothing is written to those that it
names. The turn of those who allocate guards the list.

| Offset | Size | Field of a list page |
| --- | --- | --- |
| 28 | 2 | *count*, at most 2,000; owner, flags and *free* are 0 |
| 32 | 8 | ID of the next list page; 0 in the last one |
| 40 | 8 | number of free pages behind it: the list pages that follow, and the IDs on them |
| 48 | 8 × *count* | IDs of free pages; zeros behind them |

- *Giving back* (`Permit::give_back`, `Pool::with_release`, like `allocate` and `with_new`): 1 to 2,000 IDs go to the end of the first list page. If it is full, the next ID
  becomes the first list page and gets the rest. So all but the first are full. A group either allocates or gives back. Nobody may have a pin or a permit for the pages any more; that is up to
  the caller.
- *Allocating:* IDs come from the end of the first list page, then that page itself, then from the second one, which has enough for any operation. Only when the list is
  empty the rest comes from the end of the file; only then the file has to be long enough (`reserve`) and the counters change. The IDs of an
  `Allocation` no longer follow each other.
- The slots come from the mapping, before the new pages are pinned: up to a leaf of it for each page. An allocation needs no pin more than today: if it uses a second list
  page, the first one is one of its new pages, and nothing comes from the end of the file.
- *A damaged list page* fails each allocation and each giving back, as a damaged space page does. It is not passed over.

**The pool.** Freeing a page leaves its frame alone: it is written like any other, once. An allocation takes a page from the list as it finds it:

- In memory: it pins that frame. In the group the page starts from empty; a writer that has the old copy is no problem, as for any page that changes while
  it is written (`Frame::later`). The old contents go with the first record of the new page, not before. So
  nothing has changed if the allocation is dropped, or if the group ends without a change (a split that has to begin again). That matters for a list page, which is live data until
  the group is in the log.
- Being read, for somebody who has given up: it waits for the end of the read. If the read fails, the page gets a new frame; the error does not matter.
- Not in memory: a new frame, without reading. *P2-A14 reads it first, to see its owner.*

*Not taken:* not writing the frames of free pages. It saves at most one pool of writes for each drop, and needs a new state of the frame, a wait for writers and an argument
about checkpoints.

**Records and redo.** Resource manager of the mapping; WAL format 2 is not finished before 2A closes.

| Record | Page | Body | Lets start from empty, once, in its group |
| --- | --- | --- | --- |
| *take* | list page | the last IDs on it, 1 to 64 | those IDs |
| *pop* | space | the ID of the next list page or 0, then all IDs that were on the first one, 0 to 63 | the page that was the first, and those IDs |
| *push* | space | the new first list page | that page, by *list* |
| *list* | the new list page, from empty | next, number behind it | |
| *give* | list page | IDs, at least 1 | |

- A list page that is used up has no record of its own but the first one of its new life. So it is a new page like the others.
- Order in a group: *pop*, *take* or *give* (old first page), *push*, *list*, *give* (new first page); then the counters and entries of the mapping as today, the counters only if
  they rise; then the rest.
- What may start from empty is kept apart from the window of the counters, until the end of the group. It holds also for a page in memory. The slot in the record must be the one that redo has
  seen for this page, or pass the check for images (`free_for`).
- *take* and *pop* are refused if the IDs are not those on the page (*pop* cannot see them: `verify` would); *give* if there is no room; all if an ID is not an ordinary one,
  or page 1. List pages have ordinary IDs, but take only these records of the mapping. The buffer crate checks a list page whenever it comes into memory.

**Table objects.** When a table is handed over, `Database` forgets its object. Its queue of old index entries is given up at once, also if a client still has a
handle: it is closed: it no longer counts as one that can make room (P2-A9), takes nothing more, and those who wait are woken.

**What others see.**

- A create that finds no room on the system root waits while the task can go on with a tree that was handed over, holding nothing, and looks again. It does not wait for
  trees that a snapshot holds, nor for a task that cannot go on. The create gives up after a second in
  which the task has given nothing back: a client may hold a permit in a call that it does not poll, and wait for the create. An entry *dropped* that can be freed now counts as handed over. The lock of the table stays during the
  wait of a CREATE INDEX.
- `Database` tells: pages given out, pages free, trees to be freed, damaged trees left alone. `columnitectl check` prints the free pages.

**Checks.** The list is walked and its pages are checked. Of the pages that they name only the ID and the slot are looked at, never the contents. Each ID that was given out is used
once or free, each slot belongs to a page; so `verify` stays as strict as it is. A tree that is *dropped* may lack its right end: its last node on each level may
have a sibling and a high fence, and rows may be missing. That holds also for the indexes of a dropped table. Faults of the list: an ID twice, not given out, or used too; a wrong number; a page
other than the first with fewer than 64 IDs, which an allocation relies on (tests put fewer than 2,000 on a page).

**Formats.** List pages are page type 8, so the page file gets format 2. Format 2 of the space page, format 3 of the system root (*remove*, with the ID of a tree;
it is never undone, and refused for a tree that is not *dropped* and for rows while the table has an index; the next IDs stay).
B+tree: record 3 also removes an entry of an inner node, but not the first. Older databases are refused with `0A000`; there are none.

**Not taken.**

- *New ID for the slot of a free page.* IDs would run out after 16 TiB of allocations in all, which the freezer of Phase 3 reaches.
- *A bit in the entry of the mapping instead of a list.* It would find a page that is freed twice at once, but changes a mapping page for each group of neighbours, and
  free entries have to be searched for.
- *Dead trees as the list:* the pool would have to know trees, and an allocation would read and wait.

**Interfaces of change 2.** `Versions::free` and `undone` return the tree that nobody sees any more. `Transactions` holds the set, shared with `Database`, which has the
map of table objects and the task; it acts after the borrow of the versions has ended. `Pool::newest_permit` and `Pool::passed(number)` for the wait. The B+tree has
a function that finds the lowest right node with its path, and one that removes the entry of a parent; storage puts the group together. A guard hands the tree of a filling over
when it is dropped; it exists from the step that logs the entry. A field of the configuration turns the task off, for `columnitectl check` and for simulator rounds that look at pages while the database is open.

**Limits.**

- The file never gets shorter. Free pages are used again inside the database only.
- 1,016 trees, with those that are not freed yet. A long protected snapshot keeps all that were dropped since.
- Freeing needs no new page, but log. On a disk that is full for the log it waits, like everything else. An operation that needs pages on a full disk can get `53100`
  while the task still works; a later attempt succeeds.
- A client that does not poll a call which holds a permit stops all freeing.
- Pages of an index that has become empty by deletes are not freed.

**For later.** 2B: rows with overflow pages have to be read before their page is given back, at least those of pages with a mark. Phase 3: the freezer gives back pages of a
*live* table; no bit on the system root names them, so they have to be on the list in the group that replaces them, and be held back until the permits are gone.
Phase 6: with shared pages a slot no longer belongs to one page for ever; a page whose entry is shared must not go on the list.

**Built in two changes:** (1) the list, the pool, `verify`, the scenario `pages`; (2) freeing a dead tree as a function, then handing over and permits, then the task;
`table` and `catalog`.

**Done when.**

- Simulator: `pages` frees and allocates at random, with crashes, checkpoints and torn writes; its rule "IDs have no gaps" becomes "used once or free".
  In `table` and `catalog` every quiet end runs `verify`. A table that is created and dropped 5,000 times, waiting for the task,
  leaves the *next slot* where it was after the first rounds.
- Tests, change 1: a crash after each kind of group; a page used again with the old contents in the file, whole and torn; freed and used again while it is written, and
  while an abandoned read is under way; a checkpoint between; a dropped allocation that had taken the list page, and a group with it that changes nothing; an allocation over two list pages, and
  over the end of the list, with a crash after it, and on a full disk; no growth after an opening if the list has enough; a free page that was never written; damaged list pages.
- Tests, change 2: a crash and an eviction of all pages after each group; an eviction of the transaction at each wait of an insert, a split, a new page and a filling, in its own
  table and its own index; the cleaning task in the middle of a dropped index and of a dropped table; an index dropped on a table that is never without a
  read; a reader without protection; a filling whose future is dropped; an index and its table dropped by one transaction; a damaged tree before a whole one; a damaged index of a dropped table, and an opening after it; a create at the
  limit of trees after a drop, also with a reader that is not polled; a full disk; an opening with several dropped trees; a waiting queue when its table goes.
- Defects to be built in: no wait for permits; the number noted before the handing over; a tree looked up without a new permit; *init* accepted without *take*; *list* without
  *push*; an allocation that empties the frame before the group; the file used while the list has pages; the entry removed before the root is free; rows before indexes, or in spite of a damaged one; the list
  not guarded by the turn; the task stops at the first damaged tree.

**EGM review.** `egm-design`, `egm-inventive-catalyst`, `egm-zoom-out` and `egm-codebase-details` read a draft. Blockers, all changed above: redo refused the draft's own list pages;
inner nodes without entries between two groups; only reads were waited for, not changes, the filling and the cleaning. Also from the reviews: permits instead of a
count of readers, frames left alone, whole nodes instead of a new record, a list that is used up before the file grows, no wait or read that depends on the contents of
free pages, tree IDs in a set, errors and figures of the task. Not adopted: reading each page before it is given back; a wait for the task on a full disk.

`egm-design` and `egm-implementation-readiness` read the second version. One blocker: rows freed while a damaged index of the table stays would have left an entry without its
table, and so an unreadable system root. Also changed: *take* and *pop* name the IDs, so a used up list page has no second record in its group; permission to start from empty apart
from the counters; layouts, limits and interfaces; the wait of a create ends.

**Review of the code, change 1** (the list, the pool, `verify`, `pages`). `egm-codebase-details` found no blocker. Changed: a page that is given back twice
was only noticed when an allocation used one frame for two pages, which stops the server; now *give* and the allocation refuse it, as far as the first list page tells.
A page that a later list page names is found by `verify` only. The documents still had format 1 in places. Of the 14 defects that were built in, the three about a log that no
server writes (a permission used twice, in the next group, or for another slot) needed a test of their own. `pages` ran 100,000 seeds before the review.

**Review of the code, change 2** (dead trees, the handing over, permits, the task). `egm-codebase-details` found no blocker. One major, changed: every error but
damage was tried again for ever, so one tree with an unreadable page would have kept all others from going; now only a lack of log space or memory is. Also
changed: a create that waits gives its memory for versions back, and gives up after a second without progress whatever the task waits for.

Of 22 defects that were built in, tests catch 19. The other three change nothing that can be seen today, because the system root or the permit is
looked at again anyway: the rows not taken out of the table object, the last page used without looking the rows up, and one handle for a whole filling. The scenarios alone do not
notice that permits are not waited for; only directed tests do. Not tested: an eviction of all pages after each group, and an eviction at each wait of a filling
(only its future is dropped at each wait).

**After broad review A2.** The list can be damaged and name a page in use. If that is the root of a tree, creating a table or an index is refused with `XX001` before anything is logged; it stopped the server before.

**After broad review B1.** A page of the list that the same operation uses already is refused with `XX001` too; that stopped the
server. (Not every page that is pinned: somebody may still hold a page that is free.) Any other page in use is given out again, and the rows on it are lost. The engine cannot
know without reading all trees; the check of the files finds it ("it is free, but used"). *P2-A14 replaces the last two sentences.* Such a list needs a defect of ours, a write
that the device has lost, or somebody who can write the files. Lost writes are for Phase 3.

### P2-A11. A bound on the log space reserved for undo

Status: **accepted** after two EGM rounds. Replaces "The cost" of P2-A3, "Log space".

**The problem.** Each forward record reserves min(32,768, its length + 16,320) + 4,112 bytes, so that undo can never lack log space. A million rows of 60 bytes in one
transaction reserve 20.6 GB (19 GiB): 16.3 GB for images, 4.1 GB for padding and 0.13 GB for records. It is hardly ever written, but the segments are created for it in advance.
Undo writes far less: an image only for a page that was not changed since the last checkpoint began, and padding only where a batch is cut.

**Runs.** Undo reverses neighbours in the undo list that are on the same page in one synchronous step. No checkpoint can begin and no batch can be cut inside it. So the whole
run takes one image and one padding at most, whatever happens before and after.

- The *size* of an item is `change_len` or `later_change_len` of its record + 16 bytes for the fields of the transaction. A *run* is a stretch of logged items on one page
  that follow each other in the undo list, with no savepoint between them, whose sizes add up to 32,768 at most. Locks between them do not end it, but after 256 of them the next change begins a new one: they go in the same step.
- What a run has paid is what its undo asks for: the sum of the sizes + 16,320 + 4,112. The first item reserves its size and both constants, the others their size only. There is no
  cap at the longest record any more: with one, a long update as the first item would have paid less than is asked for. Recovery uses the same formula.
- An item that begins a run has a mark. Undo goes by the marks and does not look for runs itself: it could cross the savepoint where it has to stop. The transaction knows page and
  size of its present run; a savepoint and every undo end it.
- The largest credit is 32,768 + 16,320 + 4,112 = 53,200 bytes, which the smallest log buffer (64 KiB) grants.

**One step.** First, with waits: the run is chosen by its marks, then permit, pin and credit. Then without a wait, for each item from the last to the first: the compensation and the
new keys from the front of the row's versions, the row from the page, the group, and at once the undo position, the version, the stale entries, the room held on the page, the memory, the item. Locks in
between go in the same step. Nothing of this can be fetched before: the second change of a row hides the first one until it is undone.

- Each compensation stays a group of its own (P2-A1), so the format stays. The credit serves several groups placed in one step. From the first one on the reservation of the run counts as used, and
  the charge is given back at the end. A group gets memory for its own record, not for the whole credit.
- If an item does not fit to its page, those reversed before it stay so, with page, versions and list in agreement. The database stops, as today.
- Undo lets others go on after a number of items, not of runs.

**The commit** takes 48 + 4,112 bytes from what the transaction has reserved. Undo takes whole runs away, so if any change is left, the first item of its run is too, with an image and a padding
that nobody has used: enough for a commit. Without a change there is no commit record. (A bound by pages would not have this, and would need space for the commit apart.)

**Openings.** Recovery does not know the savepoints. It takes the longest runs from the end that the size allows. That gives no more runs than were paid for: no
other way to cut a list into neighbours with a largest size has fewer pieces, and a shorter list never needs more. It reads and copies the records of a run, and one beyond it, before
  the credit; the memory for that is reserved before undo begins.

- *R* is that of the manifest, not above that of the last checkpoint that began. A page changed since the later one was changed since the earlier one, so no more images are
  needed than at the crash.
- A crash can leave the first groups of a run durable. The rest of it takes its records, and an image only if the durable part had none. The padding of the batch
  that was cut short was not written.
- Space that was given back and used by others before the crash: their records lie behind the step that gave it back, so if they are durable, it is too.
- An opening costs one padded record from the reserve; as today, that is enough for 25.

**What it does not bound.** Changes that jump between pages stay at about 20 KB each: updates in random order of the pages, loads that fill two tables in turn, updates that move a row to another
page. Also changes with a savepoint before each, even if it is released: tools that guard single statements do that. The release could give the image and the padding back, since undo cannot stop there any more. P2-A3 promised a bound by the distinct pages of the transaction; this is weaker, and it is what 2A closes with. Trigger for more: a workload of the Phase 2 gate, or a
user, that is refused for reserved space.

| A million rows of 60 bytes, 150 to a page | |
| --- | --- |
| records, 128 bytes each | 128 MB |
| 6,667 runs × (16,320 + 4,112) | 136 MB |
| **sum** | **264 MB** |

**Decisions that were left to this work.**

- *A transaction that fills the memory for versions* (P2-A5) is not evicted. The versions of a million rows take more memory than this log space, so
  `versions` is what stops a large transaction in page order, with `53200` for itself. **Known limit of 2A:** others get `53200` too while it is idle, without a limit in time. A time limit for idle
  transactions, in the engine and so for the embedded face too, is carried to 2C (P2-D15).
- *A page file that cannot grow* while a transaction keeps old log (P2-A3): carried to 2C with the time limit, which ends the usual cause, an idle transaction. Until then others get `53100`.
- *Loading a table without undo in the transaction that creates it* (P2-A6): carried to 2C, where loads are
  measured. It would need no log space; its versions would still be charged.

**Not taken.**

- *One image for each distinct page*, with a refill when a checkpoint begins. It bounds images for any order, but a checkpoint could then be refused at its beginning, needs a request of
  its own, and an idle transaction after a rollback to a savepoint could keep all from beginning. And it leaves the padding.
- *Fewer cuts while space is tight.* With few free frames each step can wait for an eviction and that for a cut: either 4 KiB for each step or a deadlock.
- *A deposit that each group pays for the next cut.* Covers any order, but changes the flusher, the eviction and the smallest pool.
- *Undo batches without padding, whose last block is written again.* P1-D4 excludes it: it relies on the atomicity of sectors.

**Done when.**

- A million small rows in one transaction reserve less than 300 MB, measured once; a test asserts the bytes for each row with 10,000 rows.
- Tests: a savepoint inside a would-be run; a run at the size limit with the smallest log buffer; a long update alone and as the first of a run, with no space beside what is reserved; an insert, an update and a delete of one row in a run; a crash that leaves part of a run durable; 25 openings cut off during
  undo, and the durable compensations, images and padding of undo batches over all of them ≤ what was reserved at the crash; 60 commits after a rollback to a savepoint on a full disk; undo that alternates between two pages with the smallest pool.
- Simulator: `table` with runs of all sizes; what a run writes ≤ what it had reserved, asserted at each run.
- Defects to be built in: a run that goes on over a savepoint; a wait inside a run; recovery that takes smaller runs than were paid for; an image reserved for no item of a run; the cap at the longest record; the values of the row read before the step.

**EGM review, first version** (images for each distinct page, padding undecided). `egm-zoom-out` proposed the runs. `egm-inventive-catalyst` and `egm-design` both found that a commit
would lose its space. `egm-design` showed that the ways to save padding deadlock with a small pool, and that a refill at a checkpoint can fail for the checkpoint's own record.

**Second version.** `egm-design` found no blocker and could not break the count of recovery's runs. Changed: one formula for what is paid and asked for; the order inside the step; savepoints among
the limits; the limit in time for idle transactions, which no document had.

**Review of the code.** `egm-codebase-details` found one blocker: a commit that waits for the log has taken space out of the reservation, and if a read of an old statement fails the transaction meanwhile, the new
check in `UndoSpace::step` would have stopped the server. Changed also: a limit for the locks in a run; no space apart for the commit, which the first version needed and this one does not. Measured: a million rows of a number
and 50 characters reserve 268.6 MB. All 12 defects that were built in are caught, those
of recovery and of the locks by directed tests only.

### P2-A12. Writing pages before the clean ones run out

Status: **accepted after EGM review** (Dec 25, 2026). Changes "Eviction" and "Writing" of P1-A19, which had cut writing
ahead of demand and left the waking of writers to a profile. The counts below are that profile.

**The problem.** Filling an index with random keys was slow with a small pool, but one read of a leaf for each key does
not explain 2.8 reads (P2-A7). Only clean pages are evicted, and the writers wrote for eviction only when no clean page
was left. So nearly all frames were dirty leaves, and the few clean ones were the pages that everybody needs: the
mapping and inner nodes. They were evicted as soon as they had been read. Loads that change more pages than the pool
has, in random order, should be affected in the same way; it is measured only for an index.

**The rule**

- Each eviction of a clean page allows two more pages to be written early, up to the *reserve*: an eighth of the
  frames, at most 1,024. One write replaces the page, the second makes up for pages that change again. Without evictions
  nothing is written early, and never more than two pages for each.
- They are written while fewer frames than the reserve are free or *spare*. Spare is a clean, unpinned page that nobody
  has used since the clock hand last passed, so clean pages that are always in use do not count.
- The oldest first change goes first, as for a checkpoint. A page that is written early loses its mark of use, so it is
  evicted before those that are in use.
- An early write never waits for the log: it takes only pages whose log is durable.
- What a flush waits for goes first, also if it has to wait for its log. Otherwise a page that changes all the time
  could keep a checkpoint from ending.
- An eviction that leaves too few wakes the writers. If they find nothing that is durable, the next one does. Writes
  under way are not counted, so the reserve can be exceeded by a few.
- If no frame is evictable and somebody waits, all is as before. There is no setting and no change of a format.

**Measured** with random keys, `uring` in Docker on arm64:

| | 1 million rows, 8 MiB: before | after | 2 million rows, 16 MiB: before | after |
| --- | --- | --- | --- | --- |
| time | 198 to 214 s | 91 s | 492 s | 180 s |
| log | 1,606 MiB | 448 MiB | 3,857 MiB | 989 MiB |
| pages read | 2,283,231 | 411,319 | 5,673,038 | 809,490 |
| of these, mapping and inner nodes | 1,879,861 | about 7,000 | | |
| pages written | 401,929 | 446,332 | | 888,692 |

The numbers of mapping and inner nodes were counted in a prototype with nearly the same rule. The log is smaller probably because the one task that fills the index
waits less often, so that a batch has more records and less padding; padding was not counted. With a pool of 1 GiB nothing is written early, and the times are as before.

What is left is a read and a write of a leaf for about 40 % of the keys. Only sorting removes that.

**Limits**

- Pages at the front of the order whose log is not durable, or that are pinned, can hide others: a writer looks at about 64. Then it is as slow as before, not stuck.
- Which page changes again soon is not asked. If many early writes turn out to be useless, pages in use could be passed over; the clock would have to clear the mark of dirty pages too.
- A page that was read once does not count as spare either until the hand has passed. So a long scan can cause early writes although most pages are clean; two for each eviction at most.
- A pool of fewer than 8 frames writes nothing early. The smallest one of a database has 43.

**Not taken.** *Writing whenever few pages are clean* (the first draft): pages in use would be written again and again although nobody needs a frame. *Evicting dirty pages by the clock:* the reader waits for the write and perhaps for the log.
*Choosing by the clock alone:* loses the order that checkpoints need. *A lasting place for inner nodes and the mapping:* a limit of its own, for a symptom.

**Sorting the keys of a new index** was the first draft of this note. It is deferred: no gate of Phase 2 needs it. Trigger: a driver suite or a load creates an index on a filled table that is larger than the pool; otherwise it comes with
bulk loading (P1-A10, Phase 3). What its reviews found:

- Portions that go straight into the final tree cost reads and images that grow with the square of the table.
- Sorted runs in a second tree that is *dropped* from the start need no files and no removal after a crash.
- An entry of a unique index has to remember whether a column was null.
- The memory has to be reserved when the database opens, since the pool gives none back.
- The goal has to be a number of reads with a fixed memory, not a time.

**Tests.** Pages in use stay in memory while others change; nothing is written early while the pool can grow or all pages fit; what a writer chooses, with and without a flush. That early writes happen in `pages`, `tree`, `table` and `storage` of the simulator was observed once, no test asserts it.
All 9 defects that were built in are caught by the directed tests: never short; without evictions; a page that is not durable; early before the flush; nobody woken; pages in use counted as spare; a written page that stays marked; no limit for the allowance; one write for each eviction.

**Review of the code.** `egm-codebase-details` found no defect. Three tests proved less than they said and were made stricter; one for the number of writes that evictions allow is new.

### P2-A13. Memory and work that clients can make grow

Status: **accepted** after one EGM round (`egm-design`, `egm-inventive-catalyst`, `egm-zoom-out`), before the code. Answers what
broad review B2 of milestone 2A found, and the two tests that B1 left when it was cut off. It does not replace B1.

**Problem.** P2-A5 bounds the versions of rows. Beside them, some things grow without being counted, or cost work that
grows with what other clients do:

| # | What | Shown by | Where |
| --- | --- | --- | --- |
| 1 | savepoints of one transaction, 16 bytes each, without a change of a row | test: 32 MiB under a budget of 16 MiB | here |
| 2 | open transactions, and statements that are still held | reading | 2B |
| 3 | undo lists of short transactions: a list allocates four slots; its place in the queue and its writer are not charged; the queues never shrink | test: 2,130,312 bytes for a charge of 2,032,112 | here |
| 4 | the end of a transaction looks at every other one for waiters; freeing a lock searches its chain from the newest end, oldest lock first | test: 7 times as long beside 4,096 idle transactions | here |
| 5 | recovery gives its reservation for unfinished transactions back before undo uses the list | reading | here |
| 6 | filling an index decodes all rows of a page at once; so does a scan; listing the catalog gathers all columns | reading | filling here, scans 2B, listing 2C |
| 7 | recovery accepts a compensation that skips a change, if the one before it was a compensation too | test with a log written wrongly on purpose | here |

**1. Savepoints.** The stack keeps one entry for each *length of the undo list*: the length, and the depth of the stack up to
there. A savepoint without a change since the one before only raises the depth. Every further entry has an item of the undo
list below it, whose charge pays for it: `ENTRY` grows by two entries of the stack. So there is no new sum, wait or error.
A handle is the depth and the serial number of the last item of the undo list. Serial numbers are not used twice, so an old
handle that still fits names the same state of the data, and any other gets `NoSavepoint`. The search is binary. `savepoint`
still ends the run (P2-A11). The stack shrinks when it is cut, and goes with a commit and with an undo of the whole: a
statement that is still held keeps the transaction's memory, and an evicted transaction its handle. `rollback_to` therefore looks for an eviction
before it looks for the savepoint.

**2. Transactions and statements** get their limit with the sessions of 2B, which are the first clients. What it must do:
the limit belongs to a place that a session takes once, so that `begin` cannot fail, and the engine's own transactions take
none from clients. A place is free again when the memory of its last transaction is, not when the transaction has ended: an
undo or a held statement outlives that. The memory for all places is reserved at the opening. Until then this is a known limit.

**3. Short transactions.** The first item of an undo list gets a list of one slot; then the capacity is at most twice the
length, which `ENTRY` pays for. A transaction has a base charge beside its entries, for its place in the queue and its writer. It is
asked for with its first change or lock, moves between the sums with the rest, and is returned when its list is dropped, not
with an item. The queues shrink when they are mostly empty. A commit that has only locks, at most 256, frees them in its own
step, from the newest one on: nobody can have an entry above them, so each is found at once, and nothing gets into the queue.

**4. Work.** A transaction counts those that wait for it. At its end it looks for them only if there are any. A count and
not a list: a list would have to lose those that give up, or grow with them. With waiters the end still costs a look at
every open transaction, and T of them on one row cost O(T²) together; trigger for more: a profile that shows it. Longer lists of
locks are still freed in the order of their commits, and search from the newest end.

**5. Recovery.** When the log has been read, the reservation is cut to what undo needs: the unfinished transactions with what
the manager and the log keep for each, and the buffers of undo, which were asked for after redo. It has to be there before
redo, since the pool then takes what it can get and gives nothing back. It ends with undo.

**6. Filling an index** decodes 32 rows at a time and finds its page again for the next.

**7. The chain.** For each transaction, analysis counts the changes that are not reversed: one more with a change, one less with a
compensation. The undo position is 0 exactly if the count is 0, else the log is corrupt; undo that comes to the start has to have reversed
as many as were counted. This does not see a skip in a rollback to a savepoint that is followed by a commit. The simulator
sees that: it keeps its own stack of changes for each transaction, from the records in the files, and
compares each compensation with it. It reads the files before each opening, so it does not see what a checkpoint has removed. None of this protects from somebody who writes logs with valid checksums; they
can write any change of a row as well. It finds defects of our own undo.

Undo itself also refuses a record whose `prev` is not below it: a position inside another record is not seen by the scan, and
could name itself (broad review B1). The counters of IDs on the system root have an upper limit as well.

**Rejected.** Charging savepoints to the versions with a wait: `savepoint` would wait for memory and could be refused, for
16 bytes. A fixed limit of savepoints: PostgreSQL has none, and tools set one for each statement. Handles that are only a
depth: an old one could go back to the wrong point. A limit in `begin`: with all places taken, even a single read would fail.

**Not taken from B2.** The steps that look through one undo list or one version chain (`last_change`, `kept_since`, `has_changed`,
`uses`) stay. Trigger: a profile of the Phase 2 gate.

**Done when**

- `review_savepoint_budget`, `review_savepoints_fit_the_database_budget` and `review_second_compensation_cannot_skip_an_insert` pass.
- `review_lock_burst` is changed, since such lists no longer queue: one test sees that nothing is left after the commit, another
  one takes transactions with one changed row, counts queue, lists, entries and writers after the commit, and finds them charged.
- With 4,096 idle transactions and nobody waiting, no transaction is looked at when another one ends. That is a count, not a time.
- A model test compares savepoints with a plain stack over random sets, releases, rollbacks and changes, with old handles.
- An opening with 10,000 unfinished transactions stays within its budget, and is refused with `53200` if that is too small.
- The simulator finds a compensation with a wrong `prev` that was built in, followed by a commit.

**Built.** `ENTRY` is 528 bytes, a transaction's base charge 2 places in the queue and 1 writer. 18 defects were built in; 13 were found at
once, 4 after more tests, and one showed that a line was not needed. A compensation that skips a change before a commit makes 249 of
300 seeds of `table` fail. The code review found no defect in the engine; it led to an exact check of the base charges and to a look at
the log of the last round.

**After the follow-up of B2** (cut off). Lists now shrink as soon as less than half of them is used, since that is what the charges pay for; a queue that was
three quarters empty took more than was charged. Who waits for an undo and gives up leaves nothing behind: before, each `ROLLBACK TO` that
a client had cancelled left a waker until the next undo ended.

**After the follow-up of B2.** Two things are left for the start of 2B, with the limits of the sessions:

- *The list of a transaction that has committed* keeps its whole buffer until its last item is freed, but each item returns all of its charge at once. So the statement above, that the charges pay for the
  lists, does not hold while such a list is freed: by the reviewer's estimate up to about 30% of `versions` can be in use without a charge, for a short time. Either the rest moves to a new list
  when less than half is left, or the list keeps its share of the charge until it goes. `check_room` has to count it too.
- *Each rollback to a savepoint* cuts the undo list to its exact length, and the next change makes it grow again: two reallocations in each round, of a list that can be long. It is needed only at the end of a
  transaction now.

### P2-A14. A listed page whose owner lives is not taken

Status: **accepted** after one EGM round (`egm-design`, `egm-inventive-catalyst`, `egm-zoom-out`, `egm-codebase-details`), before the
code. Answers F1 of the follow-up of broad review B1. Replaces in P2-A10 that a free page is never read, and that the engine cannot know whether it is in use.

**Problem.** The list of free pages can be damaged, under right checksums, and name a page in use. P2-A10 refuses that only for the root of a new tree and for
a page of the same operation. Any other page is started from empty. The review showed that more than its rows is lost:

- An open transaction has changed rows on it, and the room that undo needs is not there any more: an assertion stops the server.
- With a little less to hold, the rollback cannot put the rows back: the database stops, and the next opening is refused with `XX001`.

**Rule.** A page gets on the list only from a tree that was handed over (P2-A10), and IDs of tables and indexes are not used again. So the owner in the header of
a free page is no tree in use, whichever old version of the page is in the file or in memory: older versions have older owners, which were handed over
before the page went to the next one. A page that was written has its log on the disk, so a crash does not change that.

*One exception:* a disk that loses the durable end of the log (P2-A8, out of scope by P1-D12). A page can then be on the list again and name the tree that had taken it,
and once the log has grown past its LSN, a read accepts it. So a page that looks used can be free, and the answer must not be to stop.

**What happens then.** The allocation leaves the list as it is and takes all its pages from the end of the file. Nothing in use is overwritten, and a wrong
suspicion costs some space, not the database. `Database::space` counts these cases, so they are not silent, and `check` finds the fault. On a full disk
such an allocation gets `53100`. The list is still looked at each time; pages that are given back later lie before the bad one and are used.
A list page that is damaged itself still refuses, as before.

**Which owners.** The pool keeps the set of owners in use, at most 1,016. Storage says when one begins and ends:

- *Begins:* in the step that logs *add* on the system root, for a table with its indexes and for a new index. In an opening, before anybody can allocate: every table that is not
  dropped, and its indexes that are not; also the first tables of a new database. The bit of an index of a *dropped table* is clear, but it is dead.
- *Ends:* in the step of the handing over (`Transactions::bury`). A table ends with all the trees that its object has, read before it forgets them. That includes an index that is
  still being filled, which the versions do not know. Ending twice does nothing.

The *dropped* bit is not enough: a table that an open transaction has dropped, or that a snapshot still sees, has it and can come back.
The set repeats what the system root and the trees that were handed over say. `Database::check_owners` compares them; the simulator asks at its quiet ends.

**Where.** `Permit::allocate`, before anything is logged and for every caller: new rows, splits, new trees. For each page from the list:

- In memory, or being read for somebody else: its header is looked at.
- Not in memory: it is read now.
- The page is taken only if it is in memory from the slot that the mapping names, or *intact in that slot*: checksum, ID, header and content. A slot holds one intact page at most, so this shows
  that the slot is its own, whatever the mapping says of others. One that is torn, was never written, is another page or is ahead of the log is not taken, nor is one whose slot was not given out yet.
  The page stays pinned from this look to the group. (See the amendment.)
- After an I/O error on the free page it is not taken either: it says nothing about the page, and the next allocation asks again. This has a count of its own, `unread`. An error on a list page or on the
  mapping ends the allocation, as do those of a pool that has stopped.
- A list page on a list is not taken either, except the one that this allocation uses up.

`give_back` looks in the same way at the page that it makes a list page of, one in 2,000. If that is in use, the tree that names it is damaged and stays.

**Cost.** One read for each page that is used again and is not in memory, while the turn of those who allocate is held. Nothing for pages from the end of the file. If loading a table after a
large drop takes more than 1.25 times as long as before, with a pool smaller than the table, the next pages of the list are read ahead.

**What stays open,** and what it can do:

- *A page of a tree that was handed over and is not freed yet.* It gets a new owner and is given back a second time by the old tree. No open transaction can have changes on it. The
  look at the owner then keeps it from being used again.
- *A page whose header was changed as well,* by somebody who writes the files.

**Alternatives.**

- *Look only at the versions of the table* (`in_use` in `add_page`): nothing for other tables, indexes and splits, and the rows are still lost.
- *Refuse with `XX001`* (the first draft): one bad ID at the end of the list would block every allocation, also after a restart.
- *The state of a page in its entry of the mapping:* no read, and it would see all cases, but it breaks "an entry never changes", needs a new format, and more
  pins than an allocation has. For Phase 3 to consider.
- *Mark each page when it is given back:* a record and a write for each page of a dropped table.
- *Ask the system root each time:* no set, but a pin more, a page to decode, and it has to know what was handed over anyway.

**Later.** The freezer of Phase 3 gives back pages of a table that lives, so the rule does not hold for them. Its design has to keep the rule or limit it, together with the protection from lost writes (P1-A7).

**Done when**

- The two tests of the review pass, and the same with a page of another table, of an index through a split, of a table that an open transaction has dropped, and of a table of a new
  database that was never opened again. Other tables grow after the fault, also after an opening.
- No false suspicion: a table with an index is dropped, and the server crashes before the freeing; a transaction that creates a table and fills an index on it is evicted, and its
  client does not poll.
- A free page that was never written or is torn is left alone, and the server goes on. The check for a page twice in one group keeps a test of its own.
- `table` and `catalog` compare the set and see no suspicion without a silent fault. (`pages` and `tree` have no owners.) The scenarios do not reach the fault itself; the directed tests do.
- Built-in defects: a table ends without its indexes; it ends at the drop; no *begins* for a new index, in an opening, or for the first tables; indexes of a dropped table begin; no look at pages in memory, or at others.
- The load after a large drop is measured.

The other findings of that review: an unfinished transaction whose undo position lies before its first change is refused with `XX001` when the log has been read (F2), and
the loop of undo is known to end by two checks, of which a test can only see one (F3).

**EGM review.** Two reviewers found a blocker in the first draft, both changed above: indexes of a dropped table would have been taken for used after an opening, and it said that a page
ahead of a lost log end is never accepted. `egm-design` proposed to go on at the end of the file instead of refusing; that also makes any other mistake in the set harmless. Not adopted: the
owners asked from the system root each time (`egm-zoom-out`); `check_owners` compares them instead.

**Built.** 12 defects were built in, and tests caught all of them (F2 only with debug assertions, as in the review). No false suspicion in 4,000 seeds of `table` and 2,000 of `catalog`. Filling an index of 3,000,000 rows on pages of a
dropped one, with a pool of 16 MiB on `uring` in Docker, five runs each: 3.80 s before, 4.44 s now, 1.17 times as long, with 10,443 reads instead of 4,687. So nothing is read ahead. A
disk with slower reads pays more; trigger for reading ahead: a load of the Phase 2 gate that shows it.

#### P2-A14, amendment: a listed page is taken only on proof

Status: **accepted** after one EGM round (`egm-design`, `egm-inventive-catalyst`, `egm-zoom-out`, `egm-codebase-details`). Answers three follow-up reviews. The first two fixes were
committed without an EGM round; this one covers them.

**Problem.** P2-A14 took a page that could not be read as free. A damaged mapping can give a free page the slot of another page, and then that page was overwritten:

1. The other page is intact in the slot. The read said `WrongPage`, which counted as "cannot be read".
2. Two free pages have one torn slot. One allocation took both, and the next opening was refused.
3. The slot is torn in the file, and the other page is changed in memory. The read got the torn bytes; then the other page was written and evicted; the look for it in memory came too late.

Each fix looked harder for the other page. There is always one more way to miss it.

**Rule.** The other way round: the free page has to show that the slot is its own, by being in memory from there or intact there, and stays pinned until the group. So no page from the list is ever
created in a slot. In case 3 the read gets torn bytes, the other page, or a mix that
fails the checksum, before, during or after the write; none of them is the free page. So the look at all frames and the comparison within one allocation went away.

**Is a free page of an undamaged database always intact?** Yes: a page that is allocated is started from empty in the same group; it is written before the redo LSN passes that record, also if it is free by then;
and a crash that tears it leaves the record in the log, so redo restores it. The simulator compares: no suspicion without silent damage of the file, with crashes and torn writes.

**Cost.** Nothing more is read. A free page with damaged bytes is not repaired by writing over it any more:

- At the end of the list it keeps the pages before it from being used, also after an opening. Pages that are given back later are used. The file grows meanwhile. Each allocation that
  meets it reads it again, one read while it holds the turn. `distrusted` counts it. `check` finds
  a slot of two pages, but it does not read free pages, so it does not find one with damaged bytes. A repair (Phase 3, with the protection from lost writes) can drop it from the list.
- If it would become a list page, the freeing of that tree ends until the next opening (P2-A10). An I/O error does the same: to try again for ever would keep the other trees from going.

**What a damaged file can do in an allocation.** It can waste space, and it can refuse with `XX001`: an ID on the list that is there twice, was not given out or is not mapped contradicts the list
itself, which has no innocent reason. It never overwrites a page in use, except:

- (a) a page whose header, in the file or in memory, does not name its present owner: it was changed as well, or the disk lost the last write and holds an older version;
- (b) a page of a tree that was handed over and is not freed yet (above);
- (c) a page whose slot the counters of the space page give out again. `extend` compares them with the last page only (`05-phase-1-decisions.md`, "A new slot is not in use"). So an entry of an earlier
  page that names a slot past the counter is not noticed, nor are two counters that are damaged in agreement: the last ID is not mapped then, and there is no slot to compare.
  The fourth follow-up showed it with a free page: its entry names the next slot, and the file holds an intact copy of it there. The first allocation refuses it, but gives that slot to a new page; the
  second one finds the free page "intact" and overwrites the new one. This takes two crafted places that agree. `check` finds the entry before that happens. To close (c), each new page would read its slot
  first, as redo does; for Phase 3 to consider.

Everything else is a defect.

**Alternatives.**

- *One page of a slot in memory, kept by the pool* (the first draft): refuses to read an intact page while the free one is being read. A rollback that needs it gives up after five tries and stops
  the database (`egm-design`).
- *Look at all frames before the read as well* (the reviewer's proposal): closes case 3, but costs a scan for each page that is used again.
- *Accept torn pages, but compare more:* what the first two fixes did.

**Not simulated:** the read for the free page can overlap the write of the other one. The simulated disk forbids that, because the engine orders its I/O if the mapping is right. The checksum covers a mix.

**After a last look by `egm-design`** at the code, before the commit. It found that the proof did not last: a page in memory was let go after the look and could be created again in another slot, if its entry was
damaged since. It is pinned now, and its slot compared. A page ahead of the log had been taken without a look at its owner; it is left alone now, which costs space only.

### P2-A15. The simulator judges waits and deadlocks

Status: **accepted** after one EGM round (`egm-design`, `egm-inventive-catalyst`, `egm-zoom-out`), and built. Answers F2 of broad review A1.

**Problem.** The scenarios accepted every `40P01`, and nobody noticed a waiter that was not woken. Three built-in defects passed 3,000 seeds of each scenario, and only directed tests caught them:

1. No wake after a rollback to a savepoint: waiters stay until the owner ends. Owners in the scenarios end soon, so this only looked like a longer wait.
2. The oldest in a circle goes, not the youngest.
3. Whoever waits for somebody who also waits gets a deadlock, though there is no circle.

**Rule.** The scenario `lists` judges both, from what its clients do; the engine tells it nothing. That works there because a transaction wants one key at a time, and nothing else makes it wait.

- *Deadlocks.* The scenario notes who wants a key and who holds it. At a `40P01` it follows these from the victim. They have to lead back to it, and the victim has to be the last of the circle to have begun.
  The others in the circle cannot have moved: each waits for the next one, and the locks of the victim are still there.
- *Wakes.* A transaction takes a key that nobody else knows, lets another one wait for it, goes back to a savepoint, and stays open until the other one has gone on. If that is not woken, nothing can
  move, and the simulator says so. There is no time limit to choose.

**Not covered**

- Waits for a table lock or for a key of another row in an index, and waits in `table` and `catalog`: a `40P01` there is still accepted. The search for circles is the same code, and a property test in
  `columnite-txn` compares it with a graph of its own (`nobody_waits_for_ever`).
- Whether a wait was needed. One that is not is only slower.

**Alternatives.**

- *An observer in the transaction manager* that tells a model when waits begin and end (the first draft): covers every kind of wait, but needs a hook in the engine for ever. `egm-design` found
  three ways in which its events gave false alarms or hid the defect. To be looked at again if `lock_timeout` (P2-D4) or DDL gets its own way to wait.
- *Owners that stay open, with a time limit* (the reviewer's proposal): the wake above, but a limit that is too short gives false alarms.

**Built.** The three defects and one more (the state is set, but the waker is not called) fail in the first 200 seeds: 200, 106, 200 and 200 of them. If circles are not looked for at all, some seeds stop with
"Deadlock" at once, and others run for minutes, because timers of the engine keep going; a run that does not end is the sign then. 6,000 seeds without a defect pass. 300 seeds have 220 deadlocks,
17 of them of more than two, and 5,844 waiters that had to be woken; the test asks for some of each.
