# Phase plan

> Translated from the Turkish original: [tr/03-faz-plani.md](tr/03-faz-plani.md).

The plan consists of ten phases: in 2027, the core, the analytical engine and the analytics gem; in 2028, agent, operations, realtime and 1.0. Durations are estimates that assume 2–3 full-time engineers and AI agent support through the Claude Max plan.

## Overview

The open beta is targeted for December 2027 and the 1.0 release for December 2028. 2027 is devoted to the core and analytics; 2028 to agent, operations and realtime.

```mermaid
gantt
    title Open beta December 2027, 1.0 December 2028 (ten phases, three releases; durations are estimates)
    dateFormat YYYY-MM-DD
    axisFormat %Y-%m
    section 2027
    Phase 0 · Foundation :p0, 2027-01-04, 2027-01-29
    Phase 1 · Storage :p1, 2027-02-01, 2027-03-31
    Phase 2 · Transactions, SQL :p2, 2027-04-01, 2027-06-30
    Phase 3 · Analytical engine :p3, 2027-07-01, 2027-09-30
    Technical preview :milestone, m1, 2027-09-30, 0d
    Phase 4 · Optimizer :p4, 2027-10-01, 2027-11-19
    Phase 5 · analytics gem :p5, 2027-10-18, 2027-12-17
    Open beta :crit, milestone, m2, 2027-12-17, 0d
    section 2028
    Phase 6 · agent, vector :p6, 2028-01-03, 2028-03-31
    Phase 7 · Operations :p7, 2028-02-01, 2028-05-31
    Phase 8 · realtime gem :p8, 2028-04-03, 2028-08-31
    Phase 9 · 1.0 and search :p9, 2028-07-03, 2028-12-15
    1.0 release :milestone, m3, 2028-12-15, 0d
```

Bars show phases, diamonds show releases; the dashed line is the open beta date. Phases 4 and 5, and the phases in 2028, run partly in parallel because they are the work of different people.

| Release | Date | Content | Promise made |
| --- | --- | --- | --- |
| Technical preview | Sep 30, 2027 | Single node; OLTP and analytics in the same engine; connection via Postgres drivers; first comparative measurements | For trying out; disk format may change; not for production use |
| Open beta | Dec 17, 2027 | Cost-based optimizer, broad SQL, gem interface, analytics gem, local backup | Data-loss bugs are fixed at the highest priority; there is an export-and-restore path between versions |
| 1.0 | Dec 15, 2028 | agent, vector, realtime and search gems; replication; point-in-time recovery; frozen formats | In-place upgrade; format and gem interface compatibility |

## Phase discipline and division of work

Each phase is defined by four parts: goal, numbered work items, a measurable exit gate, and what is deliberately not done. A phase does not close until every item in its gate is satisfied.

**Gate rules**

1. A gate item must be measurable: a test passes, a number is measured, a report is published.
2. If the schedule slips, the date changes; the gate is not loosened and the scope is not silently narrowed.
3. Gate results are published in the repository as `docs/gates/phase-N.md`: each item, its evidence and the measurement command.
4. If the performance targets in a gate are not met, the phase can still close; the condition is that the gap is measured and published and its cause enters the next phase's work list. Correctness items have no such flexibility.
5. At the end of each phase there is a demo, a comparative measurement report and a retrospective; the next phase's work list is updated accordingly.

**Three work streams**

| Stream | Crates it owns | Center of gravity in 2027 |
| --- | --- | --- |
| A · Storage and transactions | buffer, wal, btree, hot, cold, encoding, txn, storage, catalog | Phase 1–2: core; Phase 3: column store and freezer |
| B · Query and execution | types, parser, plan, binder, optimizer, functions, exec | Phase 2: OLTP path; Phase 3: vectorized engine; Phase 4: optimizer |
| C · Infrastructure and edges | sys, sim, sqltest, bench, session, pgwire, http, gem-api, gem-host, releases and documentation | Phase 0: simulation and measurement; Phase 2: protocol; Phase 5: gem interface |

In a two-person team, streams A and C run together in Phases 0–1, and stream B starts in the second half of Phase 1. When the third person arrives, they take over stream C.

**Where AI agents will be used**

| Type of work | Agent use | Why |
| --- | --- | --- |
| SQL functions, operators, dialect details | Heavy | PostgreSQL and DuckDB are ready-made comparison oracles; errors show up immediately |
| Protocol and driver compatibility | Heavy | Driver test suites are the oracle |
| Encodings and SIMD kernels | Heavy | Round-trip and scalar comparison tests are the oracle |
| Test generation, simulation workloads, fuzz targets | Heavy | More tests are always a win |
| Buffer manager, WAL, recovery, MVCC, latches | Humans write; agents help with review and test writing | Subtle invariants; the cost of a bug is data loss |
| Persistent format design, gem ABI design | Human | The most expensive decisions to reverse |

Agent use runs through the Claude Max plan. Because the plan's usage limits determine agent throughput, priority goes to work marked "heavy" in the table that has a ready-made comparison oracle. The only item in the plan that requires cash is the measurement machines; there are no lawyers, trademark registration or paid audits.

## Phase 0 · Foundation (Jan 4–29, 2027)

Goal: establish the rules, the simulation infrastructure and the comparison baseline before the first line of the engine is written.

**Work items**

1. **Repository skeleton.** Workspace with 25 empty crates, pinned compiler, `rustfmt` and `clippy` settings, `cargo-deny`, `xtask check-layers`, license file, contribution guide, ADR template.
2. **First ADRs.** One record for each of decisions K1–K9; the license files, the gem exception text and the contributor license agreement (CLA) are added to the repository in this phase.
3. **CI.** PR pipeline (build, lint, unit tests, layer check) and nightly pipeline (long simulation, Miri, fuzzing, benchmarks). x86-64 and aarch64 runners.
4. **`columnite-base`.** Identifier types, error skeleton and SQLSTATE table, configuration loader, `MemoryBudget` and `MemoryReservation`, CRC32C, metric counters.
5. **`columnite-sys` interfaces.** `Disk`, `Net`, `Clock`, `Rng`, `Executor`; aligned buffer type; object storage interface and an in-memory sim implementation.
6. **`sim` backend.** Single-threaded deterministic executor, virtual clock, in-memory disk (with a write cache in which un-fsynced data can be lost), fault injection hooks, reproduction from a seed.
7. **`uring` backend.** One ring per worker, core pinning, O\_DIRECT file operations, registered buffer pool, TCP accept and read/write, timers, work-stealing morsel queue.
8. **Simulation runner skeleton.** Seed loop, workload and checker interfaces, shrinking and recording of failing seeds.
9. **Measurement harness and baselines.** TPC-C, ClickBench and YCSB drivers; measuring each system's memory and CPU in its own cgroup. PostgreSQL 19 and ClickHouse baseline measurements on the same machines. Two fixed machines: ClickBench's standard instance type and a small 2 vCPU / 2 GB machine.
10. **Name and identity.** The name has been set as Columnite. Its availability has been verified. Remaining work: reserve the crates.io name, the GitHub organization and the domain name.

**Exit gate**

- [ ] The same seed produces a byte-for-byte identical event trace in two separate runs; this check is in CI.
- [ ] The "write, fsync, crash, read" scenario on the sim disk gives the expected semantics across one million seeds.
- [ ] The `uring` backend passes file round-trip and TCP echo tests on both architectures.
- [ ] PostgreSQL 19 and ClickHouse baseline measurements were taken on both machines and published in the repository.
- [ ] The layer check and forbidden-API lints are mandatory in CI.
- [ ] License files, the gem exception note and the CLA are in the repository; SPDX and CLA checks are in CI.

**Out of scope.** Any code related to storage, SQL or the protocol.

**Amendments.** Scope changes made while implementing Phase 0 are listed in [Phase 0 decisions](04-phase-0-decisions.md) (A1–A8); gate evidence is in the [Phase 0 gate report](../gates/phase-0.md).

## Phase 1 · Storage core (Feb 1 – Mar 31, 2027)

Goal: a crash-safe page store, B+tree and hot row store that do not yet have transactions.

**Work items**

1. **Buffer manager.** 16 KiB frames, page table, optimistic latch (version counter and exclusive bit), eviction with the clock algorithm, dirty page writer, read-ahead, flexible size bound to `memory_limit`.
2. **Page mapping layer.** Tree that translates a logical page ID into a file location, free space management, file growth. The indirection needed for branches is built here.
3. **WAL.** Record format, 64 MiB segments, LSN allocation, group commit task, full page images, segment recycling.
4. **Recovery v1.** Analysis and redo passes, fuzzy checkpoint, dual-copy manifest.
5. **B+tree.** Variable-length keys, prefix truncation, search, insert and delete with optimistic lock coupling, WAL-logged split and merge, range scanner, bulk loading.
6. **`columnite-types` v1.** Basic types, `Datum`, comparison and byte-level sortable key encoding.
7. **Hot row page.** PAX layout, null bitmap, variable-length area, overflow pages.
8. **Row ID tree and table skeleton.** RowId allocation; transactionless `insert`, `get`, `update`, `delete`, `scan`; secondary index maintenance.
9. **Tools.** `columnitectl check` (checksums and tree invariants), `columnitectl dump-wal`, `columnitectl dump-page`.
10. **Simulation scenarios.** Random operation sequences, a crash at every I/O point, an in-memory ordered map as the reference model. Faults: torn writes, lost writes, bit corruption, disk full, slow disk.
11. **Concurrency tests.** Concurrent searches and inserts as tasks in the simulator; Miri for `unsafe` modules. Shuttle scenarios for latches and the B+tree come in Phase 3 (P1-A19).
12. **Micro-benchmarks.** B+tree search and insert speed, commit latency, page miss cost; io\_uring options (registered buffers, batched submission) are chosen by measurement.
13. **Early start of stream B.** Parser wrapper, dialect filter and draft plan representation; runs in parallel because it does not depend on storage.

**Exit gate**

- [ ] Simulation: across ten million seeds, no acknowledged write is lost and no unacknowledged write appears partially.
- [ ] Every injected bit corruption is caught by a checksum; no silent corruption.
- [ ] Full page images repair every torn page during recovery.
- [ ] The B+tree was loaded with one billion keys and verified; concurrent search and insert are clean in the simulator. (Shuttle moved to the gate of Phase 3, P1-A19.)
- [ ] Modules containing `unsafe` are clean under Miri.
- [ ] The empty engine's memory use was measured and compared with the 50 MB target.
- [ ] Documentation of the four persistent formats is under `docs/format/`.

**Out of scope.** MVCC, SQL, protocol, column store.

## Phase 2 · Transactions, SQL core, protocol (Apr 1 – Jun 30, 2027)

Goal: an ACID-compliant row database that can be reached with a Postgres driver and can run TPC-C.

**Work items: transactions (stream A)**

1. **Transaction manager.** Timestamp generator, active transaction table, delta version chain, visibility rules.
2. **Isolation.** READ COMMITTED (snapshot per statement, wait and re-evaluate on conflict) and REPEATABLE READ (snapshot isolation, 40001 on conflict).
3. **Write conflicts.** Chain-head lock, wait queue, deadlock detection with a wait-for graph, `lock_timeout`.
4. **Commit pipeline.** Commit record, early lock release, group commit, fsync before acknowledgment; ROLLBACK and SAVEPOINT.
5. **Recovery v2.** Undo data in the WAL, three-pass recovery, compensation records.
6. **Garbage collection.** Oldest snapshot horizon, version memory budget, "snapshot too old" policy.
7. **Indexes and MVCC.** Uniqueness checks, cleanup of stale index entries.
8. **Catalog.** Bootstrapping of system tables, transactional DDL, schema version.

**Work items: query (stream B)**

9. **Binder.** Name resolution, type checking, implicit cast rules.
10. **Simple optimizer.** Predicate pushdown, rule-based index selection, join order as written.
11. **OLTP executor.** Row program interpreter: index lookup, short range scan, index join, nested loop join, small sort, limit, basic aggregates; INSERT, UPDATE, DELETE.
12. **Function core.** `scalar_fn!` macro; arithmetic, comparison, logic, basic text and date functions.
13. **Plan cache and prepared statements.**

**Work items: edges and testing (stream C)**

14. **Session layer.** Transaction state, settings, roles, table-level privileges.
15. **Protocol.** Startup, TLS, SCRAM, simple and extended query, text and binary formats, cancellation, COPY (text and CSV).
16. **Driver matrix.** Connect, query, prepared statement, transaction and COPY tests for eight drivers.
17. **Embedded face v0.** The same session interface, in-process.
18. **Simulation.** Bank transfer and TPC-C-like workloads; isolation anomaly checker; long transaction and garbage collection scenarios.
19. **SQL tests.** sqllogictest runner, PostgreSQL differential runner, list of permitted differences.
20. **TPC-C.** Driver, consistency checks, first comparative measurement against PostgreSQL 19.

**Exit gate**

- [ ] TPC-C consistency conditions hold after every run.
- [ ] Ten million seeds in simulation: no anomalies beyond those permitted by the chosen isolation level.
- [ ] A random `kill -9` loop ran for 24 hours; no loss of acknowledged data.
- [ ] The test suites of all eight drivers pass.
- [ ] The TPC-C measurement was taken on the same machine as PostgreSQL 19 and published. Target: at least equal transaction rate per core and lower memory on the small machine.
- [ ] The first version of the dialect differences document is published.

**Out of scope.** Analytical queries, parallel execution, column store, foreign keys, views.

## Phase 3 · Column store and vectorized engine (Jul 1 – Sep 30, 2027)

Goal: run analytical queries on the same tables at column-engine speed and publish the technical preview.

**Work items: storage (stream A)**

1. **Encodings.** Dictionary, frame-of-reference and bit packing, delta, RLE, constant; FSST for text; ALP for floating point. Encoding selector using per-block sampling.
2. **Cold block format.** Writer and reader, mini vectors, zone maps, block directory, checksums.
3. **Freezer.** Candidate selection, block writing, atomic switchover with a single record, freeing of hot pages, backpressure based on write load.
4. **Changes on cold data.** Timestamped delete bitmap, handling updates as delete plus insert, rewriting heavily deleted blocks.
5. **Cold point access.** RowId to block and position, decoding a single mini vector, block directory cache.
6. **Bulk loading.** Parallel COPY and a load path that produces cold blocks directly.
7. **Statistics v1.** Per-block min, max, null count and HyperLogLog; table row count.

**Work items: execution (stream B)**

8. **Vector types.** Flat, constant, dictionary and array view vectors; selection vector; validity bitmap.
9. **SIMD kernels.** Comparison, arithmetic, hashing, bit-unpacking; runtime selection for AVX2, AVX-512 and NEON; a comparison test of every kernel against its scalar equivalent.
10. **Scan.** Filter pushdown, zone map pruning, filtering on encoded data, late materialization; a single source interface for hot pages and cold blocks.
11. **Operators.** Filter, projection, hash aggregation, hash join (with bloom filter), sort, Top-N, limit, union.
12. **Pipeline builder and morsel scheduler.** OLTP priority, query cancellation, priority decay for long queries.
13. **Path selection.** Cost threshold, fallback from the fast path to the vectorized path.
14. **SQL expansion.** GROUP BY, HAVING, DISTINCT, uncorrelated subqueries, CTEs, CASE, LIKE, regular expressions, the functions required by ClickBench and CH-benCHmark, EXPLAIN.
15. **Resource counters.** Per-query measurement of CPU, rows, bytes and memory; query memory reservation.

**Work items: testing and release (stream C)**

16. **DuckDB differential runner.** Comparison oracle for analytical queries.
17. **Path equivalence test.** The same query is run on both paths and the results are compared.
18. **Simulation expansion.** Crash during freezing, updates concurrent with freezing, cold block corruption, hitting the memory limit.
19. **Benchmarks.** ClickBench, CH-benCHmark driver, small-machine mixed workload; compression ratio comparison.
20. **Release preparation.** Statically linked binary and Docker image, single-command installation, quick start documentation, list of known limitations, measurement report.

**Exit gate**

- [ ] ClickBench's 43 queries give the same results as DuckDB.
- [ ] CH-benCHmark: TPC-C consistency is preserved while analytical queries run; the increase in OLTP p99 latency was measured and published.
- [ ] ClickBench hot total time is at most twice ClickHouse's on the same machine. The parity target is in Phase 4.
- [ ] On the 2 vCPU / 2 GB machine the mixed workload completes without exceeding the memory limit; a comparison with the combined memory of a PostgreSQL and ClickHouse pair on the same machine was published.
- [ ] The path equivalence test and simulation are clean across ten million seeds.
- [ ] Concurrent search and insert in the buffer pool and the B+tree are clean under shuttle, before a second worker runs (from Phase 1, P1-A19).
- [ ] The technical preview was released.

**Out of scope.** Cost-based join ordering, spilling to disk, window functions, gems.

## Phase 4 · Optimizer, SQL breadth, hardening (Oct 1 – Nov 19, 2027)

Goal: produce good plans for complex queries, complete large queries under a memory limit, and bring the SQL surface to beta level. Runs in parallel with Phase 5; streams A and B are here.

**Work items**

1. **Cost-based join ordering.** Dynamic programming up to 12 relations, a greedy method above that; cost model.
2. **Cardinality estimation.** Histograms, most common values, sampling; `ANALYZE` and automatic statistics in the background.
3. **Subquery decorrelation.** Converting correlated subqueries into joins; semi and anti joins; bloom filter propagation across joins.
4. **Spilling to disk.** Partitioned spilling for hash join, hash aggregation and sort; `tmp/` management.
5. **SQL expansion.** Window functions, set operations, RETURNING, ON CONFLICT, views, ALTER TABLE, foreign keys, CHECK, the JSON type and operators, arrays.
6. **In-block sorting.** Per-table `CLUSTER BY` option: the freezer sorts rows within a block by the chosen key; zone map pruning becomes sharper.
7. **Catalog faces.** The `sys` schema, `information_schema`, the subset of `pg_catalog` that drivers query.
8. **Observability.** `EXPLAIN (ANALYZE, FORMAT JSON)`, slow query log, Prometheus metrics, structured logging.
9. **Local backup.** Consistent online backup from checkpoint and WAL; `columnitectl backup` and `columnitectl restore`.
10. **SQLancer.** Hunting optimizer bugs that change results; every bug found becomes a regression test.
11. **TPC-H.** Correctness and measurement of the 22 queries; plan regression suite (each query's plan and duration are tracked).
12. **Performance pass.** Profile-driven optimization: the gap is closed with ClickHouse on ClickBench and with PostgreSQL on TPC-C.

**Exit gate**

- [ ] TPC-H's 22 queries give the same results as DuckDB at scale 10; timings were published side by side with DuckDB and ClickHouse.
- [ ] ClickBench hot total time is at parity with ClickHouse (within 20 percent). If not met, the gap and its cause are published.
- [ ] TPC-H scale 10 completes with a 4 GB memory budget; the spill path was exercised in simulation.
- [ ] SQLancer found no new bugs for 72 hours.
- [ ] Backup and restore drill: a backup taken under load passes the consistency checks when restored.
- [ ] The `EXPLAIN` JSON schema is documented and versioned.

**Out of scope.** SERIALIZABLE, recursive CTEs, MERGE, replication.

## Phase 5 · Gem interface and the analytics gem (Oct 18 – Dec 17, 2027)

Goal: make the gem system work, release analytics as the first gem, and move to open beta. Stream C takes the interface, stream B the gem content.

**Work items: gem infrastructure**

1. **`columnite-gem-api` v0.** The `Gem` trait, manifest, `Registry`, `GemContext`; compile-time gem registration.
2. **Lifecycle.** `INSTALL GEM`, `ENABLE GEM`, `DISABLE GEM`; `sys.gems`; per-database enablement; permission approval.
3. **WASM tier.** Wasmtime embedding, WIT world, Arrow batch transfer, fuel and time limits, memory quota, permission model. Scalar, aggregate and table functions.
4. **Developer tools.** `columnitectl gem new`, `build`, `test`, `package`; Rust SDK and macros; example gem; gem authoring guide.
5. **Negative tests.** Unauthorized file and network access, infinite loops, memory overflow, malformed batches; each must bring down only its own query.

**Work items: analytics gem**

6. **Approximate aggregates.** HyperLogLog, t-digest, top-k most frequent values; intermediate states as storable types.
7. **Time series helpers.** `time_bucket`, gap filling, `first` and `last`.
8. **Incremental materialized views.** First, aggregation over append-only source tables; then delta maintenance for updates and deletes. The first user of the change listener interface.
9. **Parquet and object storage.** Read and write table functions, `COPY ... (FORMAT parquet)`; S3-compatible client (signing, range reads, multipart upload, retries) and storage connection definitions; reading and writing files on AWS S3, Cloudflare R2, Google Cloud Storage and MinIO; HTTP sources with network permission; schema inference for CSV and JSON.
10. **Lifecycle policies.** Row aging (TTL), archiving of old blocks with ZSTD.
11. **Sampling.** `TABLESAMPLE` and approximate queries over a sample.
12. **ClickHouse aliases.** Names of commonly used aggregate and date functions; for queries migrated from ClickHouse.

**Work items: beta preparation**

13. **Cross-version path.** Export and restore tool; format version check.
14. **Security hardening.** Fuzz targets and negative tests for the protocol decoder, authentication, authorization and the gem sandbox; dependency scanning with cargo-audit; SECURITY.md and a vulnerability disclosure channel.
15. **Documentation.** Installation, SQL reference, dialect differences, operations guide, gem guide, measurement reports.
16. **Pilots.** Three real workloads; the first should be one of our own projects that today runs PostgreSQL and ClickHouse together.

**Exit gate**

- [ ] A WASM gem cannot access files or the network without permission; an infinite loop is cut off by the time limit; exceeding the quota brings down only the query concerned.
- [ ] The materialized view result is identical to a full recomputation after every commit in simulation.
- [ ] The Parquet round-trip test is clean in cross-reading with DuckDB; the same test passes on MinIO in CI and, run manually, on S3, R2 and Google Cloud Storage.
- [ ] Three pilots ran for 30 days without data loss.
- [ ] Protocol and gem sandbox fuzzing found no crashes over seven days; no open security findings.
- [ ] The open beta was released.

**Out of scope.** A stable ABI for the native gem tier, Iceberg, projections.

## Phase 6 · The agent gem and vector (Jan 3 – Mar 31, 2028)

Goal: make the database something AI agents can use safely: instant branching, bounded execution, machine-readable schema and vector search.

**Work items: core**

1. **Copy-on-write branches.** Copying the page mapping tree, copying pages on write, reference counting for cold blocks, per-branch catalog and timestamp line; `CREATE BRANCH`, `DROP BRANCH`.
2. **Time travel.** Historical snapshots with `AS OF`; retention window and its interaction with garbage collection.
3. **Diff and merge.** Schema and data diff between two branches; merge when there are no conflicts; conflict report.
4. **Native index interface.** A narrow interface so that gems can add index methods: build, insert, delete, search, persistence and recovery hooks.

**Work items: agent gem**

5. **MCP endpoint.** List schemas, describe a table, run a query, explain a plan, create, drop and diff branches. Role-based permissions; read-only by default.
6. **Schema summary.** Column descriptions (`COMMENT ON`), sample values, cardinality, key relationships; in a single call, sized to fit in the model's context.
7. **Guardrails.** Per-role row, time and byte budgets; cost estimation without execution; a confirmation token for destructive statements.
8. **Dry run.** Execute a write statement on a temporary branch, return the diff of affected rows, discard the branch.
9. **Repeat cache.** Sharing the results of repeated queries and subplans on the same snapshot; invalidation by snapshot version.
10. **Audit log.** Agent identity, tool call, statement, number of affected rows.

**Work items: vector gem**

11. **Type and functions.** `vector(n)`, cosine, inner product and Euclidean distance with SIMD.
12. **HNSW index.** Build, incremental insert, delete, persistence; applying filters during traversal.
13. **Quantization.** Compressed search with RaBitQ and reranking with full vectors.
14. **Agent memory template.** A recall function combining vector similarity, time and text filters.

**Exit gate**

- [ ] Branch creation time is independent of database size: measured at 1 GB and 100 GB, both under one second.
- [ ] Simulation: no reference count leaks and no premature frees in branch, crash and garbage collection scenarios.
- [ ] An agent query that exceeds its budget is cut off at the limit; a dry run leaves no changes on the main branch.
- [ ] The MCP endpoint was tested end to end with at least two common agent clients.
- [ ] Vector: the recall versus query speed curve was measured on the same machine as pgvector and published.

**Out of scope.** Disk-based vector index (DiskANN-style), full-text search.

## Phase 7 · Operations and service readiness (Feb 1 – May 31, 2028)

Goal: make the engine operable in production and complete the capabilities that the managed service to be built later will rely on. Runs in parallel with Phase 6; streams A and C are here.

**Work items**

1. **Physical replication.** Asynchronous read replica via WAL streaming; then a synchronous commit option. Read-your-writes on the replica with "wait until this LSN".
2. **Failover.** Manual promotion (promote), rejoining of the old primary, fencing token for split-brain protection.
3. **Backup and cold tier.** WAL archiving and base backups to object storage; point-in-time recovery. Cold tier: moving cold blocks to object storage by table policy, local disk cache, keeping block directories local, delayed deletion of remote blocks that are no longer referenced.
4. **Management HTTP API v1.** Health, configuration, sessions, backup, gem and branch operations; token authentication; listens only on the local interface by default.
5. **Multiple databases and resource groups.** Per-database CPU weight, memory share, storage and connection limits; integrated with the scheduler and memory budget.
6. **Metering stream.** `sys.metering` and an outbound event stream; definition of billing units (CPU seconds, bytes scanned, byte-hours stored).
7. **Scale-to-zero trial.** Clean shutdown when idle, startup on first connection; measurement and improvement of cold start time.
8. **Encryption at rest.** At page, WAL and cold block level; key rotation. Rules: [ADR 0020](../adr/0020-cryptography-policy.md).
9. **Row-level security.** Policy definitions and embedding them in the planner; a prerequisite for subscriptions.
10. **In-place upgrade.** Format migration framework; cross-version upgrade tests.
11. **Multi-node simulation.** Replication checkers under network partitions, latency, message loss and node crashes.
12. **Packaging.** deb and rpm packages, systemd unit, Helm chart for Kubernetes.

**Exit gate**

- [ ] Multi-node simulation: in synchronous mode no acknowledged commit is lost on failover.
- [ ] Recovery drill: a randomly chosen point in time passes the consistency checks. A table whose cold tier is in object storage is read in full after the local cache is deleted; a crash during upload causes no data loss in simulation.
- [ ] The deviation between the metering counters and the values measured by the operating system is under 5 percent.
- [ ] Cold start of an idle database is under one second.
- [ ] A heavy query in one resource group does not push OLTP latency in another group above the specified limit; the measurement was published.
- [ ] In-place upgrade from the beta release to this release works without data loss.

**Out of scope.** Automatic failover and consensus, sharding, control plane.

## Phase 8 · The realtime gem (Apr 3 – Aug 31, 2028)

Goal: make the database usable as the backend for multiplayer games and live applications: clients subscribe to queries, game logic runs inside the database.

**Work items: core**

1. **Change stream interface.** A backpressured stream of committed row changes with their before and after images, in commit order. The analytics gem's materialized views also move onto it.
2. **In-memory tables.** Per-table durability option: `wal` (full), `async` (delayed fsync), `none` (memory only).

**Work items: realtime gem**

3. **Subscription engine, first stage.** Filter and projection over a single table with `SUBSCRIBE TO`; the initial result followed by incremental diffs.
4. **Predicate index.** Finding which subscriptions a change affects in time independent of the number of subscriptions.
5. **Subscription engine, second stage.** Subscriptions with joins; incremental maintenance.
6. **WebSocket endpoint.** Binary frames, identity token, subscription authorization via row-level security, backpressure, resuming where it left off on reconnect.
7. **Reducers.** WASM procedures that run as transactions inside the database; triggered by `CALL` and by a scheduler (tick); clock and randomness are provided by the server, so execution is deterministic.
8. **Spatial index.** Grid and R-tree; area-of-interest management for "entities near me" subscriptions.
9. **Client SDKs.** TypeScript, Rust and C# (Unity); type-safe code generation from table and reducer definitions; client-side cache.
10. **Load test harness.** Tens of thousands of concurrent subscribers, per-tick latency budget, connection storms.
11. **Example game.** A small, open-source multiplayer demo: movement, inventory, chat and an in-game economy; a player analytics dashboard in the same database.

**Exit gate**

- [ ] Subscription consistency: in simulation, after every commit the client's accumulated state equals the full result of the query.
- [ ] With 10,000 concurrent subscribers, the p99 of the time for a change to reach the client was measured and published.
- [ ] Reducer determinism: the same call sequence produces the same state on every run.
- [ ] A client whose connection drops neither misses nor duplicates any change when it reconnects.
- [ ] The example game and SDKs were released.

**Out of scope.** World partitioning (sharding), client-side prediction and rollback, voice and media.

## Phase 9 · 1.0, search, managed service and GUI (Jul 3 – Dec 15, 2028)

Goal: freeze the formats and interfaces and release 1.0; start the first versions of the managed service and the GUI in separate repositories.

**Work items: core**

1. **Format freeze.** Page, WAL, cold block and manifest formats are fixed as 1.0; the compatibility promise is put in writing.
2. **Gem interface 1.0.** The WASM interface and the native C ABI are frozen; signing and verification for native gems.
3. **SERIALIZABLE.** Serializable snapshot isolation that tracks read-write dependencies.
4. **JIT evaluation.** The gain from compilation beyond where the vectorized engine leaves off is measured; if the gain is significant, it enters the 1.x roadmap.
5. **Long-term stability.** Mixed workload tests lasting weeks; monitoring of memory leaks and fragmentation.
6. **Open consistency tests.** Replication and isolation tests written with the open-source Jepsen framework are published in the repository; anyone can rerun them.

**Work items: search gem**

7. **Full-text index.** BM25 inverted index on top of Tantivy; integration with transactions and recovery.
8. **Hybrid search.** Rank fusion of text and vector results (RRF); filter, text and vector in a single query.
9. **Disk-based vector index.** A DiskANN-style graph for collections that do not fit in memory.

**Work items: service and GUI (separate repositories)**

10. **Control plane alpha.** Database creation and deletion, shutdown when idle and startup on connection, backup scheduling, metering-to-billing flow.
11. **Pricing model.** Pay-as-you-go units: CPU time, storage, data scanned; a free quota for small projects.
12. **GUI alpha.** Query editor, schema browser, plan visualization, branch and diff view, gem management. Uses only the wire protocol, the `sys` schema, the management API and the JSON plan.

**Exit gate**

- [ ] For 90 days, no open bug leading to data loss or wrong results.
- [ ] In-place upgrade from the open beta to 1.0 was tested.
- [ ] Jepsen tests are clean; the test code and results were published.
- [ ] Four gems (analytics, agent and vector, realtime, search) compile against the 1.0 interface and their test suites pass.
- [ ] Documentation is complete: SQL reference, operations, gem authoring, format documents, upgrade guide.
- [ ] 1.0 was released.

**Post-1.0 candidates.** Automatic failover, an Azure Blob Storage backend, Iceberg read and write, recursive CTEs and MERGE, projections, general availability of the GUI and the service.
