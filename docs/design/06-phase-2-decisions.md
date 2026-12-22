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
| Log buffer tied to `memory.limit` | broad review B2 | 2A |
| Stable column IDs | P1-A22 (8A) | 2A |
| Errors that carry the slot as data | P1-A24 | 2B |
| Criterion benches for B+tree search and insert | broad review B2 | 2B, off the critical path |
| The rig round of the Phase 1 gate | Phase 1 gate report | with the first TPC-C measurement |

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
