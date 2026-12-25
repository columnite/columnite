# Code architecture and rules

> Translated from the Turkish original: [tr/02-kod-mimarisi-ve-kurallar.md](tr/02-kod-mimarisi-ve-kurallar.md).

This tab defines Columnite's code structure, its persistent formats and the rules to follow. Crates carry the `columnite-` prefix; the server binary is named `columnite` and the administration tool is named `columnitectl`.

## Settled decisions

The ten decisions below determine the rest of the architecture. K1–K3, K9 and K10 are the project owner's decisions; K4–K8 are design choices derived from them, and each enters the repository as an ADR.

| No | Topic | Decision | Direct consequence |
| --- | --- | --- | --- |
| K1 | Compatibility | Postgres wire protocol v3 and an SQL dialect that is close to Postgres but independent. Exact Postgres compatibility is not a goal. | Postgres drivers connect. There is no full `pg_catalog`, no PL/pgSQL and no Postgres extensions. |
| K2 | Platform | Linux only (x86-64 and aarch64), kernel 6.1 and above | Single I/O backend: io\_uring and O\_DIRECT. No portability layer is written. |
| K3 | Gem order | analytics, then agent (together with vector), then realtime, then search | The core is designed for analytics from day one; the page indirection needed for branches is built in Phase 1. |
| K4 | Execution engine | Its own vectorized engine. DataFusion does not go into the product; DuckDB and PostgreSQL are used only as test comparison oracles. | A single type system and a single expression evaluator; the OLTP and analytical paths give the same result; the binary stays small. |
| K5 | Runtime | Its own thin runtime: one worker per core and one io\_uring ring per worker. There is no tokio in the core crates. | For deterministic simulation, the clock, disk, network and scheduling are fully under control. |
| K6 | Vector format | Its own `Vector` types internally, layout-compatible with Arrow. At the boundaries (gems, Parquet, export) the Arrow C Data Interface. | Gems and external tools see a standard format; the core does not depend on the Arrow library. |
| K7 | Distribution | Single node. Replicas via WAL streaming in Phase 7. Sharding is out of scope. | No distributed transaction complexity. |
| K8 | GUI and pay-as-you-go service | Both after 1.0. Already in the core: per-query resource metering, the `sys` schema, the management HTTP API, per-database quotas. | The service and the GUI do not require patching the core later. |
| K9 | License | Server core and official gems AGPL-3.0. Drivers, client SDKs, the gem interface and the gem SDK Apache-2.0. Control plane closed source. | A user who installs it on their own server is not affected. Anyone who modifies Columnite and offers it as a service publishes their changes. Embedding it in a closed-source application requires a commercial license. |
| K10 | Object storage | AWS S3, Cloudflare R2 and Google Cloud Storage are supported through the S3-compatible API. Three uses: external files, backup and WAL archive, cold tier. Azure Blob Storage after 1.0. | Hot data and the WAL stay local. The S3 client is written by hand, because the off-the-shelf libraries depend on tokio. |

The model for K1 is Spanner's PostgreSQL interface. Google's documentation states plainly that this interface offers PostgreSQL-compatible schemas, types, queries and clients, but does not support all PostgreSQL features, and that migrating an existing application will most likely require rework ([Spanner PostgreSQL interface](https://docs.cloud.google.com/spanner/docs/postgresql-interface)). This project makes the same promise: your driver works, your application does not port over unchanged.

K4 replaces the "DataFusion in the prototype" recommendation in the [Research](01-research.md) tab. Rationale: once the exact-compatibility goal was dropped, the SQL surface that has to be written narrowed; and the risk of two separate executors giving different results for the same query is the most expensive class of bug to remove.

## Repository and crate layout

The repository is a single Cargo workspace. Crates are split into five layers, and a crate may depend only on crates in its own layer or below; this rule is checked automatically in CI.

```mermaid
---
title: "Dependencies only flow down: five layers, 26 crates"
---
flowchart TB
    L4["<b>L4 · Endpoints</b> — client-facing surfaces<br/>pgwire · http · embedded · server"]
    L3["<b>L3 · Session and gems</b> — session state, plan cache, gem registry<br/>session · gem-api · gem-host"]
    L2["<b>L2 · Query</b> — from SQL text to result<br/>parser · plan · binder · optimizer · functions · exec"]
    L1["<b>L1 · Storage</b> — persistent data and transactions<br/>buffer · wal · btree · encoding · hot · cold · txn · storage · catalog"]
    L0["<b>L0 · Foundation</b> — system calls, clocks and randomness only inside sys<br/>crc32c · base · sys · types"]
    L4 --> L3 --> L2 --> L1 --> L0
    style L0 fill:#e3eefb,stroke:#2a74d5
```

The highlighted bottom layer carries the project's testability: everything that touches the operating system sits behind `columnite-sys` and is replaced with a fake implementation in simulation.

```
/
├─ Cargo.toml              # workspace, shared lints and build profiles
├─ rust-toolchain.toml     # pinned compiler version
├─ deny.toml               # license and security policy (cargo-deny)
├─ crates/                 # 26 core crates (table below)
├─ gems/                   # analytics, agent, vector, realtime, search
├─ testing/
│  ├─ sim/                 # deterministic simulation runner and checkers
│  ├─ sqltest/             # sqllogictest and differential runner
│  ├─ bench/               # TPC-C, ClickBench, CH-benCHmark, YCSB drivers
│  └─ fuzz/                # cargo-fuzz targets
├─ tools/columnitectl/            # administration tool: check, dump, backup, gem
├─ xtask/                  # layer checking, lint, release tasks
└─ docs/
   ├─ adr/                 # architecture decision records
   ├─ format/              # page, WAL, cold block, manifest format documents
   └─ sql/                 # dialect reference and differences from Postgres
```

| Crate | Layer | Responsibility | May depend on |
| --- | --- | --- | --- |
| `columnite-crc32c` | L0 | CRC32C checksums with the CPU's instructions and a software fallback. Separate because it needs `unsafe` ([ADR 0019](../adr/0019-hardware-crc32c.md)). | none |
| `columnite-base` | L0 | Identifier types (`TableId`, `RowId`, `Lsn`, `TxnId`, `Ts`), error skeleton, configuration, memory budget, metric counters; re-exports crc32c. Does no I/O. | crc32c |
| `columnite-sys` | L0 | `Clock`, `Rng`, `Disk`, `Net`, `Executor` interfaces; `uring` and `sim` backends. The only crate allowed to make system calls. The object storage interface and the S3-compatible client also live here. | base |
| `columnite-types` | L0 | SQL types, `Datum`, `Vector`, schema, sortable key encoding | base |
| `columnite-buffer` | L1 | Page pool, optimistic latch, eviction, read-ahead, logical-to-physical page mapping | base, sys |
| `columnite-wal` | L1 | Log record format, group commit, segments, checkpoint record | base, sys |
| `columnite-btree` | L1 | B+tree, range scan, optimistic latches (Phase 3) | buffer |
| `columnite-encoding` | L1 | Column encodings and SIMD decoders | types |
| `columnite-hot` | L1 | PAX-layout hot row pages, overflow pages | buffer, types |
| `columnite-cold` | L1 | Immutable column blocks, zone map, delete bitmap | sys, encoding, types |
| `columnite-txn` | L1 | Timestamps, version chains, visibility, commit, GC, lock waiting | wal, types |
| `columnite-storage` | L1 | Table interface: row ID tree, hot and cold stores, indexes, freezer, recovery and checkpoint management | btree, hot, cold, txn, types |
| `columnite-catalog` | L1 | Schema objects, system tables, transactional DDL | storage, hot, types |
| `columnite-parser` | L2 | sqlparser-rs wrapper and dialect filter | base |
| `columnite-plan` | L2 | Logical plan, physical plan and expression intermediate representation | types |
| `columnite-binder` | L2 | Name resolution, type checking | parser, plan, catalog |
| `columnite-optimizer` | L2 | Rewrite rules, cost model, join ordering, statistics | plan, catalog |
| `columnite-functions` | L2 | Built-in scalar and aggregate functions; function registry | types |
| `columnite-exec` | L2 | OLTP fast path, vectorized operators, pipelines, morsel scheduler | plan, functions, storage, sys |
| `columnite-session` | L3 | Session, prepared statements, plan cache, transaction control, settings, authorization | binder, optimizer, exec |
| `columnite-gem-api` | L3 | Gem interface: Rust traits, C ABI header, WIT definition. Versioned with semver. Apache-2.0 licensed and self-contained. | none (may not depend on core crates) |
| `columnite-gem-host` | L3 | Gem registry, loader, Wasmtime, permission checks | gem-api, session, types, plan |
| `columnite-pgwire` | L4 | Protocol v3, TLS, SCRAM, type OID mapping, COPY | session |
| `columnite-http` | L4 | Management API, metrics and health endpoints; WebSocket later | session, gem-host |
| `columnite-embedded` | L4 | In-process library surface | session, gem-host |
| `columnite-server` | L4 | Executable binary: configuration, startup, recovery order, signals | all |

External dependencies are deliberately few: sqlparser-rs (parsing), rustls (TLS), wasmtime (gem sandbox), io-uring (kernel interface), a memory allocator, and parquet in the analytics gem. The protocol layer is written by hand, because the off-the-shelf pgwire crate depends on tokio and conflicts with K5.

## Runtime and concurrency model

The server is a single process and runs as many worker threads as there are cores; there is no process or thread per connection.

**Workers.** Each worker is pinned to a core and has its own io\_uring ring, local task queue and aligned buffer pool. The number of workers defaults to the number of cores the cgroup allows.

**There are two kinds of work.**

| Work kind | Example | Scheduling |
| --- | --- | --- |
| Connection task (async) | Protocol read/write, OLTP query, commit wait | Stays on the worker the connection was assigned to; not moved to another core |
| Morsel job | A data chunk of an analytical pipeline, freezing, checkpoint, GC, statistics | Shared queue; idle workers steal work |

**Priority.** In each round a worker first runs connection tasks, then morsel jobs. A morsel is sized to be roughly one millisecond of work; so while an analytical query is running, the wait time of an OLTP request is bounded by one morsel. Long-running queries lose priority as they run. Background jobs have the lowest priority and do not use separate threads.

**Synchronous compute, asynchronous I/O.** Operators' compute code is synchronous and does no I/O. Disk and network access happen in only three places and are async: the pipeline source (scan), the pipeline sink (write, send to client) and index lookup. There is no blocking system call anywhere.

**Page concurrency.** Readers access pages without taking a lock, validating with a version counter (optimistic latch). Writers take a short-lived exclusive latch per page. The B+tree uses optimistic lock coupling.

**Row-level conflicts.** There is no separate lock table. The uncommitted version at the head of a row's version chain is that row's write lock. A second writer waits for that transaction to finish; if a cycle forms in the wait graph, the youngest transaction is aborted.

**Simulation.** In the `sim` backend the same code runs on a single thread with a seeded scheduler; task order, I/O completion times and faults are derived from the seed. Real multi-threaded races are not caught this way; primitives such as latches, queues and counters are additionally tested with shuttle and loom.

```rust
// columnite-sys: the only surface through which the core sees the outside world (summary)
pub trait Disk {
    async fn open(&self, path: &Path, opts: OpenOptions) -> Result<FileId>;
    async fn read_at(&self, f: FileId, off: u64, buf: AlignedBuf) -> (Result<usize>, AlignedBuf);
    async fn write_at(&self, f: FileId, off: u64, buf: AlignedBuf) -> (Result<usize>, AlignedBuf);
    async fn fsync(&self, f: FileId) -> Result<()>;
    async fn allocate(&self, f: FileId, off: u64, len: u64) -> Result<()>;
}
pub trait Clock { fn now(&self) -> Instant; fn sleep(&self, d: Duration) -> Sleep; }
pub trait Rng   { fn next_u64(&self) -> u64; }
pub trait Executor {
    fn spawn_local(&self, task: LocalTask);          // connection task
    fn spawn_morsel(&self, job: MorselJob, prio: Priority); // shared, stealable
}
```

## Disk layout and persistent formats

There are four formats written to disk: manifest, WAL, page file and cold block. Each carries a version number and a checksum; the sizes below are starting values and will be finalized by Phase 1 measurements.

```
data/
├─ MANIFEST.a, MANIFEST.b   # format version, cluster ID, last checkpoint LSN; two alternating copies
├─ wal/
│  └─ 0000000000000001.wal  # 64 MiB, preallocated segments
├─ pages/
│  └─ main.db               # 16 KiB pages: hot row pages, B+trees, mapping tree
├─ cold/
│  └─ <table>/<block>.col   # immutable column blocks
├─ tmp/                     # query spill files; deleted at startup
└─ gems/                    # installed WASM and native gems
```

**Page header (32 bytes, common to all page types)**

| Field | Size | Meaning |
| --- | --- | --- |
| `checksum` | 4 | CRC32C of the rest of the page |
| `type` | 1 | Hot row, B+tree internal, B+tree leaf, overflow, mapping, free |
| `flags` | 1 | Page-type-specific flags |
| `format` | 2 | Page format version |
| `page_lsn` | 8 | LSN of the WAL record that last modified this page |
| `page_id` | 8 | Logical page ID |
| `owner` | 4 | The table or index the page belongs to |
| `count` | 2 | Number of rows or keys |
| `free` | 2 | Start offset of free space |

**Torn write protection.** A 16 KiB page is not written atomically on a device with 4 KiB sectors. Therefore a page is written to the WAL as a full image on its first modification after a checkpoint; recovery repairs a corrupted page from this image.

**Logical and physical page IDs.** The rest of the engine sees only logical page IDs. A mapping tree holds the location in the file. This indirection is built in Phase 1, because the copy-on-write branch in Phase 6 is exactly a copy of this tree.

**WAL record**

| Field | Size | Meaning |
| --- | --- | --- |
| `len` | 4 | Record length |
| `crc` | 4 | CRC32C of the header and body |
| `txn` | 8 | Transaction ID; 0 for system records |
| `prev` | 8 | LSN of the same transaction's previous record (undo chain) |
| `rm` | 1 | Resource manager: page, B+tree, hot store, cold store, transaction, catalog |
| `kind` | 1 | Resource-manager-specific operation code |
| body | variable | Redo data and, if needed, undo data |

The LSN is the record's byte offset within the WAL. Segments are preallocated and zeroed; so file metadata does not change during commit and fsync writes only data.

**Cold block file**

```
[header]    magic number, format version, table, RowId range, row count, schema version
[columns]   encoded data per column; as mini vectors of 1,024 rows
[index]     per column: offset, encoding, min, max, null count, estimated distinct count
            per mini vector: offset and min/max (zone map)
[trailer]   index offset, CRC32C of the file
```

The mini vector layout does two jobs at once: a scan hands the 1,024-row chunks directly to vectorized operators, while a point query decodes only the relevant mini vector. A block is written once, fsynced, and never changes again.

**Format rule.** Every PR that changes one of the four formats updates the document under `docs/format/`, bumps the version number and adds a migration test that reads the old version.

## Storage engine

A table consists of four parts: the row ID tree, hot row pages, cold column blocks and secondary indexes. `columnite-storage` combines them behind a single table interface.

**Row ID (RowId).** Every row gets a 64-bit ID that increases monotonically within the table. The ID is fixed for the lifetime of the row and contains no physical location. A new ID means new data; this gives the hot/cold split for free.

**Row ID tree.** A B+tree maps contiguous RowId ranges to either a hot page or a cold block. A leaf entry is the triple `(first RowId, row count, target)`; the row's position within the target is the difference `RowId - first RowId`.

**Hot row page (PAX).** Fixed-width columns are laid out column by column within the page; variable-length values sit in an area that grows from the end of the page body. So for OLTP the page arrives in a single read like a row store, while for scans it is already in columnar layout. Rows do not move within the page; a value that does not fit goes to an overflow page. There is no per-row transaction header in the page.

**Primary key.** The primary key is a unique secondary index that maps the key to the RowId. A point query walks two trees: the key index and the row ID tree. This is the known cost of the Colibri design; by writing a last-seen page hint into the index leaf, the second walk is skipped in most cases.

**Secondary indexes.** A B+tree holds `(key, RowId)` pairs. The index carries no visibility information; visibility is checked in the table. When a non-indexed column of a row is updated, no index changes, because the RowId is fixed.

**Freezer.** Runs as a background job and follows these steps:

1. Choose candidates: consecutive hot pages that have not changed for a certain time and have no active versions on them.
2. Read the rows, choose the best encoding per column by sampling, write the cold block file and fsync it.
3. With a single WAL record, switch the entries in the row ID tree from the hot pages to the cold block.
4. Free the hot pages.

If a crash happens before step 3, the half-written block file is deleted at startup; if it happens after step 3, the block is valid. A write that comes in during freezing cancels the candidate.

**Modifying cold data.** A delete is recorded in a delete bitmap kept in memory for the block and written to the WAL; the bitmap is written to disk at checkpoint. An update consists of a delete plus an insert with a new RowId into the hot store, and the relevant index entries are refreshed. Blocks whose deleted-row ratio exceeds a threshold are rewritten.

**Encodings.** For integers, frame-of-reference with bit packing, delta and RLE; for low-cardinality columns, dictionary; for text, dictionary and FSST; for floating point, ALP. All of them allow random access within a mini vector. General-purpose compression (ZSTD) is used only in the analytics gem's archive policy.

**Table interface (summary)**

```rust
pub trait Table {
    async fn insert(&self, tx: &Txn, rows: &RowBatch) -> Result<RowIdRange>;
    async fn update(&self, tx: &Txn, id: RowId, cols: &ColumnPatch) -> Result<()>;
    async fn delete(&self, tx: &Txn, id: RowId) -> Result<()>;
    async fn get(&self, tx: &Txn, id: RowId, proj: &Projection) -> Result<Option<Row>>;
    fn scan(&self, tx: &Txn, req: ScanRequest) -> ScanSource;   // source that produces morsels
    fn index(&self, id: IndexId) -> &dyn Index;
}
pub struct ScanRequest {
    pub projection: Projection,
    pub filters: Vec<PushedFilter>,   // applied on zone maps and encoded data
    pub range: Option<RowIdRange>,
    pub order: ScanOrder,
}
```

## Object storage

Columnite uses S3-compatible object storage for three jobs: reading and writing external files, taking backups, and moving cold data to cheap storage. Hot data and the WAL always stay on local disk.

| Use | What it does | Phase |
| --- | --- | --- |
| External files | Reads and writes Parquet, CSV and JSON files in object storage via table functions and COPY | 5 (analytics gem) |
| Backup and WAL archive | Base backup and continuous WAL archive; point-in-time recovery | 7 |
| Cold tier | Moves cold blocks to object storage by table policy; keeps a cache on local disk | 7 |

| Provider | Connection method | Phase |
| --- | --- | --- |
| AWS S3 | S3 API | 5 |
| Cloudflare R2 | S3 API | 5 |
| Google Cloud Storage | S3 compatibility interface, with an HMAC key | 5 |
| MinIO and other S3-compatible stores | S3 API; test environment in CI | 5 |
| Azure Blob Storage | Its own API; requires a separate backend | after 1.0 |

```sql
-- syntax draft
CREATE STORAGE archive TYPE s3
  ENDPOINT 'https://<account>.r2.cloudflarestorage.com'
  BUCKET 'columnite-cold'
  CREDENTIALS (access_key = '...', secret_key = '...');

SELECT count(*) FROM read_parquet('archive://events/2027/*.parquet');
COPY (SELECT * FROM orders) TO 'archive://exports/orders.parquet';
ALTER TABLE events SET (cold_storage = 'archive', tier_after = '30 days');
```

**Design rules**

1. **Interface.** The `ObjectStore` interface lives in `columnite-sys`: range read, write, multipart upload, delete, list, metadata query. The client is written by hand (SigV4 signing, retries); the off-the-shelf `object_store` crate and the AWS SDK depend on tokio and therefore violate rule M9.
2. **Credentials.** Keys are stored encrypted in the catalog, under a root key kept outside the data directory ([ADR 0020](../adr/0020-cryptography-policy.md)), and are never shown in any `sys` view. Using a storage connection requires role-based permission.
3. **Write order in the cold tier.** The block is uploaded first and its checksum verified; only after that does a single WAL record make the row ID tree point to the remote block. It is the same rule as local freezing.
4. **Indexes stay local.** Block indexes and zone maps are kept on local disk. Pruning runs without making remote requests; only the needed column chunks are fetched with range requests.
5. **Local cache.** Fetched chunks are kept in the `cache/` directory with a size limit, and the least recently used are evicted. This is a disk budget separate from the memory budget.
6. **Deletion.** A remote block that no snapshot or branch points to is deleted after a grace period. Since Google Cloud Storage's S3-compatible interface does not support batch deletion, deletion there is done one by one.
7. **Error behavior.** Timeout and throttling responses are retried with exponential backoff. If the storage is unreachable, only queries that touch remote blocks fail; OLTP and local data are unaffected.
8. **Cost.** Since providers charge per request, blocks are kept large and no small files are produced.
9. **Simulation.** The `sim` backend has an in-memory object store; latency, throttling, partial upload and lost response faults are injected.

Keeping the cold tier in object storage is the prerequisite for later separating compute from storage in the managed service and for a database that shuts down when idle.

## Transactions, isolation and recovery

The engine uses multi-version concurrency control that keeps versions in memory: the newest value always sits on the page, and old values live as deltas in the transaction's undo buffer.

**Timestamps.** A single 64-bit counter produces both start and commit timestamps. An uncommitted version is marked with a transaction ID whose top bit is 1; so the question "is it committed" is a single comparison.

**Version chain.** When a row is updated, only the changed columns of the old values are copied into the undo buffer and the new value is written in place. The chain runs from newest to oldest. A row without versions (the vast majority of a table) is read at no extra cost; a one-bit flag in the page slot tells the reader whether it needs to look at the chain.

**Reads.** A reader constructs the version it should see by applying back the deltas newer than its own snapshot timestamp. Cold blocks have no versions; only timestamped delete records are checked.

**Isolation levels**

| Level | Snapshot | On write conflict | Phase |
| --- | --- | --- | --- |
| READ COMMITTED (default) | Per statement | Waits for the previous writer, then re-evaluates the current state of the row | 2 |
| REPEATABLE READ | Per transaction (snapshot isolation) | Error 40001 if the previous writer commits | 2 |
| SERIALIZABLE | Per transaction, read-write dependencies tracked (SSI) | Error 40001 if a dangerous structure forms | 9 |

READ COMMITTED being the default is deliberate: it is the same default as Postgres, and common patterns such as `UPDATE counter SET n = n + 1` work without writing retry logic.

**Commit order**

1. Get a commit timestamp.
2. Write the commit record to the WAL buffer.
3. Release row locks (early lock release); waiting writers can proceed.
4. Wait for the group commit task's fsync.
5. Mark the versions with the commit timestamp and send the acknowledgment to the client.

The client does not receive an acknowledgment before fsync completes. If a crash happens between steps 3 and 4, consistency is not broken because no one has been acknowledged.

**Garbage collection.** Versions older than the oldest active snapshot are freed. Version memory has a budget; if a long-running reader exhausts the budget, that reader is aborted with a "snapshot too old" error, and writers are not stopped.

**DDL.** The catalog is also multi-versioned and DDL runs inside transactions. Adding a column is a metadata-only change; cold blocks carry the schema version they were written with and are adapted to the current schema at read time.

**Recovery.** Three passes are made at startup:

1. Analysis: the WAL is scanned from the last checkpoint; incomplete transactions and dirty pages are identified.
2. Redo: the record is reapplied to every page whose `page_lsn` is less than the record's LSN.
3. Undo: changes of transactions without a commit record are rolled back by following the `prev` chain, and each undo is logged with a compensation record.

When recovery finishes there are no versions in memory and every value on disk is committed.

**Checkpoint.** Runs fuzzily: it writes dirty pages at a rate limit without stopping writers, then updates the checkpoint record and the manifest. Old WAL segments are reused. Recovery time is bounded by the checkpoint interval; this will determine the cold start time of the scale-to-zero service later.

## Query layer

An SQL statement goes through five stages and ends up on one of two execution paths; both paths use the same plan representation and the same function kernels.

1. **Parsing.** sqlparser-rs produces a syntax tree with the Postgres dialect. The dialect filter rejects unsupported constructs with a `0A000` error and a message saying what is not supported.
2. **Binding.** Names are resolved from the catalog, types are checked, implicit casts are added. The output is a logical plan.
3. **Optimization.** Rule-based rewrites, followed by cost-based join ordering.
4. **Physical planning.** Operator selection (index lookup or scan, hash join or index join) and path selection.
5. **Execution.** The OLTP fast path or vectorized pipelines.

**Plan cache.** The key is the normalized statement text plus the catalog version. Prepared statements and repeated queries skip stages 1–4. Most of the OLTP latency is won here.

**Path selection**

|  | OLTP fast path | Vectorized path |
| --- | --- | --- |
| Selection criterion | The plan contains only index lookups, short range scans and small sorts; the estimated row count is below the threshold | All other plans |
| Where it runs | In the connection's own task, without going through the scheduler | As morsel jobs on all workers |
| Data unit | Single row | Vector of 2,048 values |
| Memory | Per-query arena, target of zero heap allocations | Per-query reservation, spilling to disk if needed |

If the estimate turns out wrong, the fast path stops once it exceeds the row threshold and the query is restarted on the vectorized path.

**Vector model.** A vector consists of a value array, a validity bitmap and an optional selection vector. There are four formats: flat, constant, dictionary and string view (16-byte string header: length, prefix, pointer). The dictionary format comes from the cold block without decoding; filtering and grouping operate on the codes.

**Operators and phase order**

| Operator | Note | Phase |
| --- | --- | --- |
| Index lookup, index join, nested loop join | OLTP path | 2 |
| Scan | Filter pushdown, zone map pruning, late materialization | 3 |
| Filter, projection | SIMD kernels; AVX2, AVX-512 and NEON selected at runtime | 3 |
| Hash aggregation | Per-worker pre-aggregation, then partitioned merge | 3 |
| Hash join | Partitioned build, early elimination with a bloom filter | 3 |
| Sort, Top-N, limit | Sorted runs and merge | 3 |
| Window functions, set operations |  | 4 |
| Aggregation, join and sort that spill to disk | Large queries under a memory limit | 4 |

**Pipelines.** The physical plan is split at pipeline breakers (hash table build, sort). Each pipeline consists of a source, a chain of synchronous operators and a sink. The source produces morsels; the scheduler distributes morsels to workers; the degree of parallelism is not baked into the plan and changes while the query runs.

**Optimizer**

- Rewrites: constant folding, predicate pushdown, unused column pruning, redundant join elimination, subquery decorrelation (Phase 4).
- Join ordering: dynamic programming (DPhyp) up to 12 relations, a greedy method above that.
- Statistics: min, max, null count and HyperLogLog collected for free during freezing on cold blocks; sampling on hot data; histograms and most common values in Phase 4.
- The cost model reduces to a single number: estimated CPU time. I/O and memory are converted into it.

**Single function kernel.** Every built-in function is defined once, over a single value. A macro generates both the row entry point and the vector loop from this definition. This way overflow, null and rounding behavior cannot diverge between the two paths.

```rust
// columnite-functions: one definition, two entry points
scalar_fn! {
    name: "add", args: (a: i64, b: i64) -> i64,
    null: propagate,
    body: a.checked_add(b).ok_or(SqlError::NumericOverflow)?
}
// generated: add_row(Datum, Datum) -> Result<Datum>
//            add_vec(&Vector, &Vector, &mut Vector, sel: &Selection) -> Result<()>
```

## Protocol and SQL surface

The goal is for common Postgres drivers to connect and run queries without modification; an application written for Postgres running unchanged is not a goal.

**Protocol coverage**

| Feature | Status | Phase |
| --- | --- | --- |
| Startup, TLS 1.3 (rustls), SCRAM-SHA-256 ([ADR 0020](../adr/0020-cryptography-policy.md)) | Yes | 2 |
| Simple query and extended query (Parse, Bind, Describe, Execute, Sync) | Yes | 2 |
| Text and binary value formats, portals and row limits | Yes | 2 |
| Cancel request, error and notice messages, SQLSTATE codes | Yes | 2 |
| COPY FROM / TO STDIN (text, CSV) | Yes | 2 |
| COPY binary format | Yes | 4 |
| Replication protocol, LISTEN/NOTIFY, large objects, function call protocol | No | not a goal |

The server reports the `server_version` value that drivers parse in Postgres format and gives its own version in a separate parameter. Error codes are Postgres's SQLSTATE codes in every case where the meaning overlaps; drivers' retry logic relies on codes 40001 and 40P01.

**Tested drivers.** psql and libpq, pgx (Go), JDBC, tokio-postgres and sqlx (Rust), psycopg 3 and asyncpg (Python), node-postgres, Npgsql (.NET). For each, connect, query, prepared statement, transaction and COPY tests run in CI.

**Types**

| Group | Types | Phase |
| --- | --- | --- |
| Numeric | boolean, smallint, integer, bigint, real, double precision, numeric(38) | 1–2 |
| Text and binary | text, varchar(n), bytea | 1–2 |
| Time | date, time, timestamp, timestamptz, interval | 2–3 |
| Other | uuid | 2 |
| Semi-structured | json, jsonb, arrays | 4 |
| Gem types | vector(n), hll, tdigest | 5–6 |

Each type uses its OID from Postgres; drivers do not have to make extra queries to recognize types.

**SQL coverage**

| Phase | Added |
| --- | --- |
| 2 | CREATE/DROP TABLE and INDEX, primary key, unique, NOT NULL, default; INSERT, UPDATE, DELETE, SELECT; inner and outer joins; ORDER BY, LIMIT; basic aggregates; BEGIN, COMMIT, ROLLBACK, SAVEPOINT; SET, SHOW; roles and table-level privileges |
| 3 | GROUP BY, HAVING, DISTINCT, uncorrelated subqueries, CTE, CASE, LIKE, regular expressions, date and text functions, EXPLAIN |
| 4 | Window functions, correlated subqueries, UNION/INTERSECT/EXCEPT, RETURNING, ON CONFLICT, views, ALTER TABLE, foreign keys, CHECK, JSON operators, `information_schema` |
| 5 and later | Materialized view (analytics), CREATE BRANCH and AS OF (agent), SUBSCRIBE and CALL (realtime), recursive CTE, MERGE |

**Deliberately absent.** PL/pgSQL and stored procedure languages (WASM gems instead), Postgres extensions, triggers (change listeners instead), inheritance, the rule system, custom operator and type definitions, the full `pg_catalog`, advisory locks.

**Catalog.** The system's own catalog is the `sys` schema: `sys.tables`, `sys.columns`, `sys.indexes`, `sys.sessions`, `sys.queries`, `sys.settings`, `sys.gems`, `sys.metering`. The standard `information_schema` views arrive in Phase 4. From `pg_catalog`, only the small subset that drivers query while connecting is emulated.

**Dialect differences document.** `docs/sql/postgres-differences.md` lists every behavior that diverges from Postgres and is generated from the same source as the list of allowed differences in differential testing. A difference not in the document is a bug.

## Memory management

All memory the server uses is tied to a single `memory_limit` setting; there are no separately configured caches as in ClickHouse.

**Budget tree**

```
memory_limit                      # default: 70% of the cgroup memory limit
├─ buffer pool                    # elastic; uses spare budget, shrinks under pressure
├─ version store                  # MVCC deltas; capped
├─ query memory                   # per-query reservation
│  ├─ query A: hash tables, sort runs
│  └─ query B ...
├─ metadata caches                # plan cache, cold block indexes, catalog
├─ gem memory                     # WASM linear memories, per-gem quota
└─ connection buffers             # fixed per connection, small
```

**Rules**

1. Every allocation above 64 KiB goes through a `MemoryReservation`. When the reservation is released (dropped), the budget is returned automatically.
2. When an operator requests memory, one of three outcomes occurs: it is granted; it is granted by shrinking the buffer pool down to its floor value; it is refused.
3. A refused operator spills to disk (Phase 4). If it cannot spill, only that query is aborted with error `53200`.
4. If total usage hits the limit, the analytical query with the largest reservation is aborted. Short OLTP transactions are not chosen as victims.
5. The difference between accounting and actual usage is published as a metric. A deviation above 10% is a bug.

**Allocation strategy.** Execution state is allocated from per-query arenas (bump allocator) and released all at once when the query ends. Long-lived structures use the general allocator. Page frames and I/O buffers are allocated as needed, not at startup; so idle memory stays small.

**Targets (not measurements; measured at the Phase 1 and 3 gates)**

| Situation | Target |
| --- | --- |
| Empty database, no connections | under 50 MB |
| Smallest budget it can run on | 256 MB |
| Per idle connection | under 32 KiB |

```rust
pub struct MemoryBudget { /* tree node: limit, usage, parent node */ }
impl MemoryBudget {
    pub fn child(&self, name: &'static str, limit: Limit) -> MemoryBudget;
    pub fn try_reserve(&self, bytes: usize) -> Result<MemoryReservation, OutOfBudget>;
}
pub struct MemoryReservation { /* returns the budget when dropped */ }
impl MemoryReservation {
    pub fn try_grow(&mut self, bytes: usize) -> Result<(), OutOfBudget>;
    pub fn shrink(&mut self, bytes: usize);
}
```

## Gem interface and the first three gems

A gem adds capabilities to the core only through the `Registry`; it cannot access the core's internal structures directly.

```rust
// columnite-gem-api (summary)
pub trait Gem: Send + Sync {
    fn manifest(&self) -> &GemManifest;   // name, version, api version, requested permissions
    fn register(&self, reg: &mut Registry) -> Result<()>;
    fn on_enable(&self, cx: &GemContext) -> Result<()> { Ok(()) }   // per database
    fn on_disable(&self, cx: &GemContext) -> Result<()> { Ok(()) }
}

impl Registry {
    pub fn scalar_function(&mut self, def: ScalarFunctionDef);
    pub fn aggregate_function(&mut self, def: AggregateFunctionDef);
    pub fn table_function(&mut self, def: TableFunctionDef);
    pub fn data_type(&mut self, def: TypeDef);
    pub fn statement(&mut self, def: StatementDef);          // new statements such as CREATE BRANCH
    pub fn background_job(&mut self, def: JobDef);
    pub fn change_listener(&mut self, def: ListenerDef);     // stream of committed changes
    pub fn endpoint(&mut self, def: EndpointDef);            // HTTP or WebSocket route
    pub fn index_method(&mut self, def: IndexMethodDef);     // native and compile-time only
    pub fn optimizer_rule(&mut self, def: RuleDef);          // compile-time only
}
```

**Permissions by tier**

| Hook | Compile-time | WASM | Native (C ABI) |
| --- | --- | --- | --- |
| Scalar, aggregate, table function; data type | Yes | Yes | Yes |
| Background job, change listener, endpoint | Yes | Yes, with quota | Yes |
| New SQL statement | Yes | No | No |
| Index method | Yes | No | Yes |
| Optimizer rule | Yes | No | No |

**Lifecycle.** `INSTALL GEM` installs the gem on the server and requires administrator privileges. `ENABLE GEM` turns it on in a database and lists the permissions it requests; the gem does not run until the permissions are approved. Installed gems appear in the `sys.gems` table.

**Data boundary.** Data passes between a gem and the core as Arrow batches: zero-copy via the C Data Interface for native gems, a single copy into linear memory for WASM gems. Functions are called once per batch, not row by row.

**WASM limits.** File and network access are off by default. Every call has a fuel and time limit, and every gem has a memory quota. A call that exceeds its limit only brings down its own query.

**Versioning.** `columnite-gem-api` follows semver. The server supports the current and the previous major version of the interface. The WASM interface is published as a WIT world; the native interface is a C header file and is frozen at 1.0.

### analytics gem (Phase 5)

The core already contains the column store and the vectorized engine; the gem adds analytical product features on top.

| Feature | Content |
| --- | --- |
| Approximate aggregates | Distinct count (HyperLogLog), percentiles (t-digest), top-k values; intermediate states as storable types |
| Time series helpers | `time_bucket`, gap filling, `first` / `last`, moving window shortcuts |
| Incremental materialized view | First aggregation over append-only tables; then delta maintenance for updates and deletes |
| File formats | Parquet read and write (table function and COPY format), CSV and JSON schema inference; files on S3, R2 and Google Cloud Storage via defined storage connections, HTTP sources with network permission |
| Lifecycle policies | Row aging (TTL), archiving old blocks with ZSTD |
| Sampling | `TABLESAMPLE` and approximate queries over a sample |
| ClickHouse aliases | Frequently used function names such as `uniq`, `quantile`, `toStartOfHour`; eases porting existing queries |

### agent gem (Phase 6)

| Feature | Content |
| --- | --- |
| Branch | `CREATE BRANCH name FROM main [AS OF time]`; a copy-on-write copy of the page mapping tree, cold blocks shared with reference counting |
| Time travel | `SELECT ... AS OF time`; retention window is configurable |
| Diff and merge | Schema and data diff between two branches; merge if there are no conflicts |
| MCP endpoint | List schemas, describe a table, run a query, explain a plan, create and diff branches; read-only by default |
| LLM-friendly schema summary | Column descriptions, sample values, cardinality and relationships in a single call |
| Guardrails | Per-role row, time and byte budgets; cost estimate without running; dry run that tries writes on a temporary branch and shows the diff |
| Repeat cache | Shares results of repeated queries and subplans on the same snapshot |
| Audit log | Agent identity, tool called, number of rows affected |

The vector gem arrives in the same phase as agent, because agent memory needs vector search: the `vector(n)` type, SIMD distance functions, the HNSW index, filtered search and RaBitQ quantization. HNSW is the first user of the native index interface.

### realtime gem (Phase 8)

| Feature | Content |
| --- | --- |
| Subscription | `SUBSCRIBE TO <query>`: initial result and then incremental diffs on every commit; first single-table filter and projection, then joins |
| Reducer | A WASM procedure that runs inside the database as a transaction; triggered with `CALL` or by a scheduler (tick) |
| In-memory tables | Per-table durability option: `wal`, `async`, `none` |
| Spatial index | Grid and R-tree; "entities near me" subscription |
| Client SDKs | TypeScript, Rust, C# (Unity); code generation from table and reducer types |
| Connection | WebSocket, binary frames, identity token, backpressure and resume-where-left-off on reconnect |

## Observability, administration and service readiness

The GUI and the pay-as-you-go service are deferred to after 1.0, but the four contracts both will rely on are written together with the core: the wire protocol, the `sys` schema, the management HTTP API and the JSON query plan.

**What to do now, and phases**

| Preparation | What it will be used for | Phase |
| --- | --- | --- |
| Per-query resource counters: CPU time, rows read and written, bytes scanned (hot and cold separately), WAL bytes, I/O count, peak memory | Billing unit; slow query diagnosis | 3 |
| `sys.queries`, `sys.sessions`, `sys.tables` (size, rows, hot/cold ratio), `sys.metering` | Data source for the GUI | 4 |
| `EXPLAIN (ANALYZE, FORMAT JSON)`, with a stable schema | Plan visualization in the GUI; the agent's cost estimate | 4 |
| Prometheus metrics endpoint, JSON structured logs, slow query log | Operations | 4 |
| Management HTTP API `/v1`: health, configuration, listing and terminating sessions, starting backups, installing gems, branch operations | The surface the control plane will talk to | 7 |
| Multiple databases per server and resource groups: CPU weight, memory share, storage and connection limits | Multi-tenant service | 7 |
| WAL archive and base backup to object storage; point-in-time recovery | The service's durability promise | 7 |
| Fast startup and clean shutdown | Scale to zero: shut down when idle, start on connection | 7 |

**Service-friendly aspects of the architecture.** Cold blocks are immutable files; tiering them to object storage requires no redesign. A branch is a copy of the page mapping tree; a per-tenant development environment is nearly free. The single memory budget forms a hard limit on the resources given to a tenant.

**Separate repositories.** The GUI and the control plane do not go into the core repository. They use only the four contracts above; a GUI that binds to the core's internal API breaks with every change to the core.

**License model (K9).** The server is AGPL-3.0, its surroundings Apache-2.0, the control plane closed source. Goal: anyone can download and install Columnite like Postgres, applications and gems can connect without license concerns, and the managed service's differentiation stays in the control plane.

| Component | License | Location |
| --- | --- | --- |
| Server core (25 crates other than `columnite-gem-api`) and official gems | AGPL-3.0 | `crates/`, `gems/` |
| Gem interface and gem SDK | Apache-2.0 | `crates/gem-api/`, `sdk/gem/` |
| Drivers and client SDKs (including realtime clients) | Apache-2.0 | Separate repositories |
| Protocol, format and SQL documents | Apache-2.0 | `docs/` |
| Third-party gems | Author's choice | Author's repository |
| Control plane and billing | Closed source | Separate, private repository |

Rules this model brings to the codebase:

1. `columnite-gem-api` may not depend on any core crate. It defines its own stable types and Arrow C Data Interface structures; translation to core types happens inside `columnite-gem-host`. Otherwise Apache-licensed gems would be linked to AGPL code. `xtask check-layers` checks this.
2. An explicit exception is added to the license file stating that gems working through the gem interface are not considered derivative works.
3. Every source file carries an SPDX license header; CI rejects files missing the header.
4. `cargo-deny` rejects dependencies with licenses incompatible with AGPL-3.0.
5. External contributions require a contributor license agreement (CLA) based on the Apache Software Foundation's agreement; a bot checks it on the PR. The CLA makes it possible to grant commercial licenses for embedded use.
6. Usage rules for the name and logo are published in the repository; trademark registration is done once the project generates revenue.

No legal review is done. The AGPL-3.0 and Apache-2.0 texts are used unmodified, Apache's individual contributor license agreement is taken as the template for the CLA, and the gem exception is written by the project as a short, clear note. A commercial license template is prepared when the first request comes in.

## Engineering rules

Most rules are enforced by tooling; a rule that cannot be enforced by tooling is looked for in review. If a rule needs to be broken, the rule is changed through an ADR; it is not silently bypassed.

### Architecture rules

| No | Rule | How it is enforced |
| --- | --- | --- |
| M1 | Dependencies only go to the same or a lower layer. | `xtask check-layers`, CI |
| M2 | System calls, clocks, randomness, threads and sleep are used only inside `columnite-sys`. | clippy `disallowed_methods` and `disallowed_types` |
| M3 | Operators' compute code does no I/O; I/O happens only in the source, sink and index lookup stages. | Operator trait is synchronous; review |
| M4 | Every SQL function has a single definition; row and vector entry points are generated from it. | No registration accepted outside `scalar_fn!` |
| M5 | Every persistent format carries a version number and a checksum and is documented under `docs/format/`. | A format change does not merge without a migration test |
| M6 | Every allocation above 64 KiB uses a `MemoryReservation`. | Review; accounting deviation metric |
| M7 | There is no global mutable state; everything is reached from the `Engine` handle. Multiple engines can run in the same process. | clippy; the simulation opens multiple engines in the same process |
| M8 | Crates' public surface is small; default visibility is `pub(crate)`. | `cargo public-api` diff is visible on the PR |
| M9 | No tokio or other runtime enters the core crates. | `cargo-deny` ban list |

### Code rules

| No | Rule |
| --- | --- |
| C1 | `unsafe` is allowed only in `columnite-sys`, `columnite-crc32c` ([ADR 0019](../adr/0019-hardware-crc32c.md)), `columnite-buffer`, the `columnite-encoding` and `columnite-exec` kernels, and `columnite-gem-host`. Every target (library, binary, test, benchmark) of every crate that contains none carries `#![forbid(unsafe_code)]`; `cargo xtask check-unsafe` requires it. |
| C2 | Above every `unsafe` block there is a `// SAFETY:` comment explaining why it is safe, and a test that runs it under Miri. |
| C3 | Every error arising from user input or the environment is returned via `Result`. `unwrap` and `expect` are forbidden in production code. |
| C4 | A violation of an internal invariant stops the process with `assert!` (`panic = abort`). Continuing with corrupted state is worse than data loss; recovery is the most tested path. Expensive checks become `debug_assert!`. |
| C5 | Integer overflow checking is also on in release builds. SQL arithmetic uses `checked_*` and turns overflow into an SQL error. |
| C6 | Error types are one enum per crate. The SQLSTATE mapping lives in a single table. An error message says what happened and what the user can do. |
| C7 | A new external dependency requires an ADR. License and security are checked with `cargo-deny`, the supply chain with `cargo-vet`. |
| C8 | `rustfmt` and `clippy -D warnings` are mandatory. Every public item has a doc comment. |
| C9 | Code, comments, commit messages and documents are in English. |
| C10 | Dynamic dispatch (`dyn`) and allocation are not used on the hot path; if they are used, it is justified with measurements. |

### Test rules

| No | Rule |
| --- | --- |
| T1 | Every bug fix comes with a test that reproduces the bug: a simulation seed or an sqllogictest file. |
| T2 | Every seed that finds a bug in simulation is added to the permanent regression list. |
| T3 | SQL results are compared against PostgreSQL and DuckDB. A difference is either a bug or written in the dialect differences document. |
| T4 | Untestable code does not merge. A new module comes with its test harness first. |
| T5 | A flaky test is fixed or deleted within 24 hours; it is not ignored. |

### Performance rules

| No | Rule |
| --- | --- |
| P1 | Every PR that makes a performance claim includes before and after measurements. |
| P2 | A regression above 5% in the nightly benchmark freezes the main branch until the cause is found. |
| P3 | Every published number follows the reporting rules: single machine, single metric, baseline measured in the same run, same durability, default settings. |
| P4 | Missed targets are published too. |

### Process rules

| No | Rule |
| --- | --- |
| S1 | Architecture decisions are recorded as `docs/adr/NNNN-title.md`: context, decision, options, consequences. |
| S2 | The main branch is always green. PRs are small and focused on a single topic. |
| S3 | Every PR is reviewed by a human other than its author. AI-generated code is subject to the same rule. |
| S4 | AI agents open PRs but cannot merge them. Agent PRs that touch a persistent format, `unsafe` code, transaction logic or cryptography require two independent reviews, human or AI, with different lenses; AI reviews follow the independence and evidence rules of [ADR 0015](../adr/0015-s4-independent-agent-reviews.md), and the maintainer decides on every finding and merges. |
| S5 | Before an agent is given a task, that module's comparison oracle (a model, differential test or simulation checker) must be ready. Agent code is not accepted in a module without an oracle. |
| S6 | Until 1.0 the disk format may break, but every break comes with an export and restore path. After 1.0, in-place upgrade is mandatory. |
| S7 | Security vulnerabilities are reported through a private channel (`SECURITY.md`); details are not disclosed before the fix is released. |
| S8 | No work from the next phase enters the main branch before the phase gate is passed. |

## Test and verification architecture

Correctness is tested with nine separate methods; each method catches a class of bugs the others cannot see.

| Method | Tool | Bug class it catches | When it runs |
| --- | --- | --- | --- |
| Unit and property-based | cargo-nextest, proptest | Encoding round-trips, key ordering, arithmetic edge cases | Every PR |
| Model-based | In-memory reference model (`BTreeMap`, simple MVCC map) | Storage and transaction logic bugs | Every PR |
| Deterministic simulation | `testing/sim` | Crash recovery, torn and lost writes, disk full, operation ordering bugs | Every PR 10 minutes; nightly 8 hours |
| Concurrency | shuttle, loom | Real races in latches, queues and counters | Nightly |
| Memory safety | Miri, AddressSanitizer | Undefined behavior in `unsafe` code | Nightly |
| SQL corpus | sqllogictest | SQL semantic bugs | Every PR |
| Differential | PostgreSQL 19 and DuckDB comparison | Wrong results; divergence between the two execution paths | Every PR (small set); nightly (full) |
| Logic bug hunting | SQLancer | Optimizer bugs that change results | Nightly, from Phase 4 on |
| Fuzzing | cargo-fuzz | Parser, protocol decoder, page and block reader, gem inputs | Continuously |

**How simulation works.** A run is derived from a single seed: workload, task order, I/O latencies and faults. The simulated disk emulates fsync semantics: a write that has not been fsynced may be lost in a crash, partially written, or reordered. Checkers run after every step.

| Checker | What it checks |
| --- | --- |
| Durability | Every acknowledged commit is readable after crash and recovery |
| Atomicity | No part of an unacknowledged transaction is visible |
| Isolation | The history contains no anomalies other than those the chosen isolation level permits |
| Structural invariants | B+tree order and balance, page checksums, free space accounting, reference counts |
| Model equivalence | The engine's state equals the reference model's state |
| Path equivalence | The same query gives the same result on the OLTP path and the vectorized path |

**Fault types.** Crash at every I/O point, torn page write, lost write, bit rot, fsync error, disk full, slow disk, hitting the memory limit, connection drop.

**Failed run.** The seed is shrunk (shorter workload, fewer faults), saved together with a reproduction command, and enters the regression list.

**Performance testing.** In the nightly run, TPC-C, ClickBench and CH-benCHmark run on a fixed machine; results are written to the repository and a trend chart is published. The PostgreSQL and ClickHouse baselines are re-measured at least every 30 days.

**Open verification.** No paid security audit or consistency audit is commissioned. What takes their place: continuous fuzzing for the protocol decoder, authentication and the gem sandbox; dependency scanning with cargo-audit; replication and isolation tests written with the open-source Jepsen framework and published in the repository; an open reporting channel via SECURITY.md. Anyone can re-run the test code and results.
