# A Unified (HTAP) Database in Rust: Research and Architecture Design

> Translated from the Turkish original: [tr/01-arastirma.md](tr/01-arastirma.md).

Dec 7, 2026 · @Hasan

## Summary

There is no theoretical barrier to merging Postgres and ClickHouse into a single engine. The barrier is the opposing design choices of the two systems and the engineering cost of carrying both in one codebase.

- **Proof that it can be done:** TU Munich's Umbra engine and its commercial derivative CedarDB use a single storage engine that keeps hot data as rows and cold data as compressed columns. In their own measurements it processes roughly 3 times as many transactions as Postgres on TPC-C and beats the specialist systems of both categories on the mixed CH-benCHmark ([Colibri, VLDB 2024](https://cedardb.com/blog/colibri/)).
- **There is a Rust implementation of the same idea:** [pgrust](https://github.com/malisper/pgrust) reached v0.4-beta in October 2026: a threading model, a vectorized and JIT-compiling executor, and column tables with WAL. It is licensed under AGPL-3.0, with a production target of the first quarter of 2027.
- **Realistic goal:** On a single node under mixed workloads, beat Postgres by 1.3–3x on OLTP and by two to three orders of magnitude on analytics; be on par with ClickHouse on single-node ClickBench. The range comes from CedarDB and pgrust figures published today.
- **Unrealistic goal:** Beating both on every benchmark in the first release, and matching ClickHouse's distributed scale and Postgres's 30-year extension ecosystem.
- **The product's edge will not come from speed:** "A fast Postgres written in Rust" is not distinctive on its own in 2027. What is distinctive is the combination in a single binary of a small memory footprint, a sandboxed gem system, real-time subscriptions, and instant branches for agents.
- **Today's 8 GB problem is solved by configuration:** ClickHouse's memory consumption comes largely from default settings (the mark cache cap alone is 5 GB). A ready-made settings set exists for 4–8 GB machines ([Altinity KB](https://kb.altinity.com/altinity-kb-setup-and-maintenance/configure_clickhouse_for_low_mem_envs/)).

Detailed design and implementation plan: [Code architecture and rules](02-architecture-and-rules.md) and [Phase plan](03-phase-plan.md).

## Architectural constraints of PostgreSQL

Postgres's slowness on analytics and its need for maintenance under load stem from a few design decisions made decades ago. None of them can be fully removed with an extension.

| Decision | Consequence | Counterpart in the new engine |
| --- | --- | --- |
| One operating system process per connection | Many connections require a pooler (PgBouncer); parallel queries work through shared memory between processes | Single process, thread pool, asynchronous networking |
| An update writes a full copy of the row (append-only MVCC) | Even if only one column changes, the whole row is copied; dead versions stay in the same pages as live data | In-memory delta version chain; only the current version in the table |
| Secondary indexes hold the physical row address | Every non-HOT update modifies all indexes on the table | Logical row identifier in indexes |
| A background process (vacuum) cleans up dead versions | Default threshold is 20% of the table; long transactions block cleanup; freed space is not returned to the operating system | Versions are dropped from memory once no longer needed; no vacuum |
| Row-at-a-time interpreting executor, row-based heap | Falls far behind column engines on scan and aggregation queries | Vectorized execution, column blocks for cold data |

The figures come from Andy Pavlo and Bohan Zhang's [MVCC review](https://www.cs.cmu.edu/~pavlo/blog/2023/04/the-part-of-postgresql-we-hate-the-most.html). Among OtterTune customers, about 46% of updates benefit from the HOT optimization; that is, more than half update all indexes. In the article's example table, 40 million dead rows against 10 million live rows waste 40 GB of a 50 GB table.

Postgres is making progress in these areas but is not changing the foundation. [PostgreSQL 19](https://www.postgresql.org/about/news/postgresql-19-released-3449/), released on Nov 19, 2026, brought `REPACK (CONCURRENTLY)`, parallel autovacuum and self-scaling asynchronous I/O; JIT, meanwhile, was [disabled by default](https://getvoroa.com/blog/postgresql-19-whats-new/). These make bloat easier to manage; they do not remove the cause of bloat.

The side worth preserving is the wire protocol, the SQL dialect and the driver/ORM ecosystem. These are what most determine whether a new database gets adopted.

## Architectural constraints and memory consumption of ClickHouse

ClickHouse's speed comes from writing data as immutable, sorted parts. The same decision makes transactions, single-row updates and point queries expensive.

| Decision | Consequence |
| --- | --- |
| Every INSERT creates an immutable "part", merged in the background | Small, frequent writes inflate the part count; the recommended path is batched writes (for example 20,000 rows) or asynchronous inserts |
| Sparse primary index: one entry per 8,192-row granule | At least one granule is read and decompressed for a single row; point queries are expensive compared to a B-tree |
| A classic update is a mutation that rewrites the part | Not atomic; a concurrent SELECT may see a mix of old and new data |
| A lightweight update writes a "patch part" | Adds the cost of applying patches to SELECT; patch parts count toward the part limit |
| No multi-statement ACID transactions | Statements are generally not ACID; new inserts are not fsynced under the default setting |
| Replication is eventually consistent | Read-your-writes guarantees are left to the application |

Source: ClickHouse's [VLDB 2024 paper](https://clickhouse.com/docs/academic_overview) and [update documentation](https://clickhouse.com/docs/concepts/features/operations/update/overview). Lightweight updates kept improving in 2026 (a new on-disk format in 26.8 LTS), but they still have sharp edges in production. [A user report](https://github.com/ClickHouse/ClickHouse/issues/116120) measured about a 19x CPU increase when lazy materialization was disabled on a patched table.

**The 8 GB of memory is a result of default settings, not an architectural necessity.** The defaults target large servers: the mark cache cap alone is 5 GB and background pools open dozens of threads ([summary](https://pulse.support/kb/clickhouse-low-memory-configuration)). The [official recommendation](https://clickhouse.com/docs/guides/oss/best-practices/tips) is to lower the mark cache on machines under 16 GB; it goes as low as 500 MB. [Altinity's low-memory settings set](https://kb.altinity.com/altinity-kb-setup-and-maintenance/configure_clickhouse_for_low_mem_envs/) for 4–8 GB nodes disables unused ports and log tables, and reduces the mark cache to 256 MB and the server memory ratio to 0.75.

Lesson for the new engine: memory should be managed from a single budget setting, and the engine should be able to start with a few hundred megabytes.

## HTAP attempts and the market's 2025–2026 direction

Instead of a single engine, the large vendors moved toward a "Postgres + separate analytics engine + replication between them" bundle. Single-engine, open-source HTAP that runs on a small machine is still unclaimed.

| Approach | Examples | Cost |
| --- | --- | --- |
| Single engine, hybrid storage | [CedarDB](https://cedardb.com/blog/colibri/) (Umbra), SingleStore, [pgrust](https://github.com/malisper/pgrust) | Hardest engineering; CedarDB is closed source |
| Two engines, managed replication | [ClickHouse Managed Postgres](https://clickhouse.com/blog/postgres-managed-by-clickhouse) + ClickPipes CDC + pg\_clickhouse; Databricks Lakebase (Neon); Snowflake Postgres + pg\_lake; TiDB (TiKV + TiFlash) | Two copies of the data, replication lag, the memory and operational load of two engines |
| Analytics engine inside Postgres | pg\_duckdb, TimescaleDB hypercore, pg\_mooncake (the team joined Databricks, project stalled) | Postgres's process model and heap stay in place |

For the current state of the third row: [comparison of Postgres analytics extensions](https://clickhouse.com/resources/engineering/best-postgres-extensions-for-analytics-2026) and [pg\_lake / pg\_duckdb overview](https://hikmahtechnologies.com/blog/postgres-iceberg-pg-lake/).

Zhou Sun's May 2025 article ["HTAP is Dead"](https://neon.com/blog/htap-is-dead) attributes the failure to four causes. Companies rarely replace their core OLTP database. Most workloads do not need distributed OLTP. Cloud architecture shifted to shared disk on top of object storage. OLTP is the product team's responsibility, OLAP the data team's, and there is no reward for simplifying the stack.

These four causes apply to large organizations and distributed systems. For a small team running several databases on a single server the situation is the reverse: there is no entrenched system to replace, the data fits on one machine, and OLTP and analytics are the same person's job. This segment should be the project's target audience.

ClickHouse's own strategy confirms this too: the company launched its own Postgres service in 2026 and advocates the ["Postgres for OLTP, ClickHouse for OLAP"](https://clickhouse.com/blog/ai-best-of-breed-data-stack) pairing. In other words, it does not remove the two-database tax; it turns it into a managed service.

## Design lessons from academic research

The last decade of database research has solved the parts of a single-node hybrid engine separately; the work is to combine them in one system.

| Finding | Source | Effect on the design |
| --- | --- | --- |
| Hot data can be kept in uncompressed row blocks and cold data in large compressed column blocks. A B+tree ordered by row ID connects the two; updating a cold row becomes a delete + re-insert. | [Colibri, VLDB 2024](https://db.in.tum.de/~schmidt/papers/colibri.pdf) | Main template for the storage engine |
| A low-overhead buffer manager with variable-size pages approaches in-memory system speed for the working set that fits in memory. | [Umbra, CIDR 2020](https://vldb.org/cidrdb/2020/umbra-a-disk-based-system-with-in-memory-performance.html) | Write your own buffer manager |
| Using mmap instead of a buffer pool causes correctness and performance problems; several systems later had to abandon it. | [Crotty, Leis, Pavlo, CIDR 2022](https://db.cs.cmu.edu/mmap-cidr2022/) | Do not use mmap |
| A query is split into small pieces of data (morsels) that are distributed to threads at runtime; the degree of parallelism can change while the query runs. Over 30x speedup on 32 cores. | [Morsel-driven parallelism, SIGMOD 2014](https://db.in.tum.de/~leis/papers/morsels.pdf) | Scheduler for parallel execution |
| Vectorized and compiled execution are both efficient. Vectorization hides cache misses better; compilation executes fewer instructions. The cost of compilation is latency. | [Kersten et al., VLDB 2018](https://ir.cwi.nl/pub/28470/28470.pdf); [Incremental Fusion](https://www.cs.cit.tum.de/fileadmin/w00cfj/dis/papers/inkfuse.pdf) | Start vectorized, leave JIT for later |
| Blindly dropping io\_uring in place of older interfaces gains little; an I/O path designed for it more than doubles performance. | [Jasny et al., PVLDB 19](https://arxiv.org/abs/2512.04859) | Build the I/O layer around io\_uring from the start |
| When working with data, agents produce many repetitive, exploratory queries ("agentic speculation"). | [CIDR 2026](https://vldb.org/cidrdb/2026/supporting-our-ai-overlords-redesigning-data-systems-to-be-agent-first.html) | Rationale for the agent gem |
| Postgres extensions can change the entire state of the database; isolation and security are limited; 19% of extensions copy Postgres code. | [Kim et al., PVLDB 18](https://www.vldb.org/pvldb/vol18/p1962-kim.pdf) | Narrow, versioned interface in the gem system |

Measurements from the Colibri paper: on TPC-C with 64 clients, CedarDB processed roughly three times as many transactions as PostgreSQL, the best competitor in the test. On the mixed CH-benCHmark it beat both its transactional and analytical competitors in their own categories by more than 3x. The test machine was a server with 1 TiB of RAM and eight NVMe SSDs; the same ratios are not guaranteed on a small machine.

## The Rust ecosystem: what to take off the shelf and what to write

The parts that must be written "from scratch" are the storage engine, the transaction manager and the OLTP execution path. For the rest there are mature Rust libraries, and rewriting them would make the 2027 target impossible.

| Layer | Off-the-shelf option | Decision |
| --- | --- | --- |
| SQL parsing | sqlparser-rs | Use |
| Analytical execution and optimizer | [Apache DataFusion](https://spice.ai/learn/apache-datafusion) | Not part of the product; the engine writes its own vectorized executor. DuckDB and PostgreSQL serve as test comparison baselines |
| In-memory columnar format | Apache Arrow | Own vector types internally; Arrow at the gem and export boundary |
| File formats | Parquet; to watch: Vortex and Lance | Import and export in the analytics gem; own format for cold blocks |
| Catalog and prototype storage | [fjall](https://github.com/fjall-rs/fjall), redb | Not used; the catalog lives in the engine's own tables |
| Buffer manager, WAL, hybrid table store | None | Write; this is the core of the project |
| Full-text search | Tantivy | Use (search gem) |
| Postgres wire protocol | pgwire | Not used (depends on tokio); the protocol is written by hand |
| WASM runtime | Wasmtime | Use (gem sandbox) |
| Async runtime and simulation | tokio, turmoil, madsim | Not used; own thin runtime and simulation backend |
| Verification | Kani, proptest, cargo-fuzz, sqllogictest, SQLancer, shuttle, loom, Miri | Use |

**Execution engine decision.** DataFusion will not be used for the analytical path; the engine will write its own vectorized executor. Because only protocol compatibility is targeted, the SQL surface to be written has shrunk. A single executor removes the risk of the OLTP and analytical paths returning different results for the same query, keeps the binary small, and manages memory from a single budget. The cost is the time to write the operators and the optimizer; details are in the [Code architecture and rules](02-architecture-and-rules.md) tab.

**The economics of rewriting with AI have changed.** The author of pgrust writes that he started in April 2026, reached 250,000 lines of Rust in two weeks and passed the entire Postgres regression test suite in June 2026, spending about $100,000 on model usage to do so ([project log](https://malisper.me/category/pgrust/)). Producing code is no longer the bottleneck; the bottleneck is proving correctness and earning trust in production.

## Proposed architecture

Proposal: a single-node engine running in one process, keeping hot data in row pages and cold data in column blocks, with a single MVCC transaction layer on top of both.

```mermaid
---
title: One process, two storage formats, one transaction layer
---
flowchart TB
    subgraph clients[" "]
        direction LR
        PG["Postgres protocol"]
        HTTP["HTTP / WebSocket"]
        EMB["Embedded library"]
    end
    SQL["<b>SQL layer</b><br/>parser · binder · cost-based optimizer · plan cache"]
    subgraph exec[" "]
        direction LR
        OLTP["<b>OLTP fast path</b><br/>point queries, short transactions<br/>prepared plan, row-at-a-time"]
        VEC["<b>Vectorized engine</b><br/>scan, join, aggregation<br/>morsel parallelism, SIMD"]
    end
    TXN["<b>Transaction manager</b><br/>MVCC version chains · snapshot isolation · WAL and group commit"]
    subgraph storage["Storage engine"]
        direction LR
        HOT["<b>Hot row store</b><br/>PAX pages, B+tree<br/>new and changed data"]
        COLD["<b>Cold column store</b><br/>compressed, immutable<br/>zone maps, min/max"]
        IDX["<b>Secondary indexes</b><br/>B-tree, vector, text<br/>logical row id"]
        HOT -- freeze --> COLD
    end
    BUF["<b>Buffer manager and I/O</b><br/>own page pool · direct I/O (io_uring) · single memory budget"]
    GEMS["<b>Gem hooks</b><br/>type · function · index<br/>table engine · background job · protocol<br/><i>WASM sandbox or native Rust</i>"]
    clients --> SQL --> exec --> TXN --> storage --> BUF
    GEMS -.- SQL
    GEMS -.- exec
    GEMS -.- TXN
    GEMS -.- storage
    GEMS -.- BUF
    style TXN fill:#e3eefb,stroke:#2a74d5
```

The diagram reads top to bottom: client, SQL, two execution paths, a single transaction layer, storage. The arrow from the hot store to the cold store shows blocks that have not been updated for a while being frozen into columnar format in the background. Gems connect to every layer from the column on the right.

1. **Storage.** New and updated rows are written to hot pages with a PAX layout. Blocks that have not been touched for a while are frozen into compressed, immutable column blocks. Updating a cold row becomes a delete marker plus a re-insert into the hot store.
2. **Compression.** Lightweight encodings that do not break random access (dictionary, frame-of-reference, RLE, bit-packing) are the default on cold blocks. This way a point query reads a single row without decompressing the whole block. Heavy compression (ZSTD) is used only in the archive tier.
3. **Transactions.** Versions are kept in memory as a delta chain; only the current row is in the table. Default isolation is snapshot isolation, with serializable optional. The WAL is fsynced at commit; group commit spreads this cost across concurrent transactions.
4. **Execution.** The same plan runs along two paths. Queries that touch a few rows through an index run row at a time with a cached plan. Scans and aggregations run vectorized and in parallel, morsel-based. No JIT in the first release.
5. **Memory.** The buffer pool, query memory and caches share a single `memory_limit` budget. When the limit is approached, the query using the most memory is cancelled; the server does not go down. Design target (not a measurement): under 50 MB when idle, able to run with a 256 MB budget.
6. **I/O.** Own buffer manager and direct I/O; only Linux is targeted and io\_uring is used; no mmap.
7. **Concurrency.** Optimistic lock coupling in B-trees. Connections are asynchronous tasks; queries run on as many workers as there are cores.
8. **Interface.** Postgres wire protocol and a SQL dialect close to Postgres; an embedded library mode of the same engine.
9. **Out of scope for the first release.** Distributed sharding and multi-writer clusters. For high availability, read replicas via WAL streaming come in the second stage.

## Gem system

Gems should be offered in three tiers: compile-time features, sandboxed WASM gems and signed native gems. The hybrid storage engine is not a gem; it is the core.

| Tier | What for | Security | Cost |
| --- | --- | --- | --- |
| Cargo feature (compile time) | Official gems; those who want a small binary turn them off | Same trust level as the core | No runtime cost |
| WASM gem (Wasmtime) | Third-party functions, types, aggregates, table functions, stored procedures | Sandbox; only the capabilities granted | Boundary-crossing cost; batched calls via an Arrow batch interface |
| Native gem (dynamic library with a C ABI) | Performance-critical parts such as index types and table engines | No sandbox; requires a signature and administrator approval | Fastest; the ABI must be versioned |

Because Rust has no stable ABI, the native gem interface should be defined as a narrow C ABI. DuckDB went the same way: a single extension binary built against its stable C API loads into every version from 1.4.4 to 2.0.x ([quack-rs](https://quack-rs.com/publishing.html)). In Postgres, because extensions bind directly to internal structures, even a minor release like 17.1 could break the ABI ([Extensions for Everyone](https://pig.pgsty.com/article/extensions-for-everyone/)).

**Why the column store stays in the core.** If the column store were plugged in as an extension, it would have to be integrated separately with transactions, the WAL and the optimizer. The result would be the "two engines inside" structure seen in Postgres analytics extensions. Gems add capabilities on top of the core; they do not change the core's data path.

### First gems

| Gem | What it adds | What it builds on | System to compare against |
| --- | --- | --- | --- |
| `analytics` | Incremental materialized views, approximate aggregates (HLL, t-digest), Parquet and Iceberg import/export | Core column store, Arrow | ClickHouse, DuckDB |
| `vector` | Vector type; HNSW in memory, DiskANN-style graph on disk; RaBitQ quantization; search that applies filters while traversing the graph | Core index interface | pgvector + pgvectorscale, Qdrant |
| `search` | BM25 inverted index, hybrid ranking with vectors (RRF) | Tantivy | ParadeDB, Elasticsearch |
| `realtime` | Query subscriptions (pushes changes over WebSocket), WASM procedures running inside the database, spatial index, tick scheduler | WAL change stream, WASM tier | SpacetimeDB |
| `agent` | Instant copy-on-write branches, MCP endpoint, LLM-friendly schema summary, dry runs with row and time budgets, point-in-time rollback | Core MVCC and page sharing | Neon / Lakebase, Turso |

Development order: analytics (Phase 5), agent and vector (Phase 6), realtime (Phase 8), search (Phase 9).

**Vector.** When the index does not fit in memory, a disk-based graph becomes decisive: in a pgvectorscale measurement, DiskANN came out 9x faster than HNSW in p95 latency at equal recall ([The Build](https://thebuild.com/blog/on-pgvectorscale-and-hybrid-search-without-an-elasticsearch-sidecar/)). The same article notes that applying the filter after the search is the main cause of the "I asked for 10 and got 3 results" bug. RaBitQ gives strong compression with higher recall than binary quantization ([roundup](https://effoma.com/blog/vector-database-performance-benchmark-comparison-2026/)).

**MMORPG (realtime).** The direct competitor is SpacetimeDB 2.0. Game logic runs as modules inside the database and changes go to subscribed clients automatically; the entire server side of BitCraft Online is a single database ([docs](https://spacetimedb.com/docs/intro/what-is-spacetimedb/)). It is licensed under BSL 1.1, which does not fall under the open-source definition ([summary](https://ascii.co.uk/news/article/news-20260302-fb6c0b45/spacetimedb-merges-database-and-application-server-into-sing)). The difference in this project: game state, persistent economy records and player analytics in the same database.

**Agent.** The demand has been measured. Neon says a branch is created in about one second regardless of database size ([Neon Lakebase](https://neon.com/lakebase)). According to Databricks' 2026 report, 97% of branches on the platform are created by agent requests ([news](https://devtoolhub.com/database-provisioning-ai-agents/)). The CIDR 2026 paper lists four properties of agent queries: scale, heterogeneity, redundancy and steerability. The redundancy property makes a cache that shares the results of common subqueries valuable.

## Benchmark strategy

Beating Postgres is the expected outcome of the architecture; catching ClickHouse on a single node is possible but not guaranteed. Credibility is determined not by the size of the number but by how the measurement was done.

| Benchmark | What it measures | Competitor | Expectation based on today's evidence |
| --- | --- | --- | --- |
| TPC-C (HammerDB TPROC-C) | Write-heavy OLTP | PostgreSQL 19 | Can be beaten. CedarDB reports about 3x at 64 clients; 30% for pgrust v0.2 |
| YCSB, pgbench | Point reads and writes | PostgreSQL 19 | Can be beaten; small margin |
| ClickBench (43 queries, single table) | Scans and aggregations | ClickHouse, DuckDB | Parity should be the target. According to the [Tinybird comparison](https://www.tinybird.co/blog/clickhouse-vs-umbra), Umbra/CedarDB is faster than ClickHouse on a single node; pgrust says "3x in the best case" |
| TPC-H | Join-heavy analytics | DuckDB, ClickHouse | Depends on optimizer quality; the part that matures last |
| CH-benCHmark | TPC-C and analytics at the same time | Postgres + ClickHouse pair | The main showcase: compare against the pair's total memory and data latency |
| Small-machine mixed workload (2 vCPU, 1 GB) | Behavior under memory constraints | Postgres + ClickHouse on the same machine | A category specific to the project |

Areas where ClickHouse is not expected to be surpassed: multi-node scale, very large data volumes and its broad range of integrations (more than 90 file formats, more than 50 external systems).

**Reporting rules.** The rules of the [rupg-bench](https://github.com/tamnd/rupg-bench) project are a good template. Every claim includes a single machine, a single metric and a measured baseline. Both sides are measured by the project; published figures are for reference only. Durability settings are the same on both sides and the default configuration is used. Each system's memory and CPU are measured in its own cgroup. Missed targets are published in the same detail.

Figures of the form "N times faster in the best case" lose trust in the database community. A single, reproducible headline number is more effective than dozens of cherry-picked query results.

## Security and correctness

Trust in a new database is earned not by speed but by provable correctness. The test infrastructure should be written together with the engine's first lines.

- **Deterministic simulation testing (DST).** Clock, network, disk and randomness are put behind interfaces. In tests, a single-threaded, seedable scheduler controls all of them and injects faults such as torn writes, fsync errors and crashes. This is the method of FoundationDB and TigerBeetle. AWS developed the turmoil framework in Rust for Aurora DSQL ([paper](https://arxiv.org/pdf/2607.13276)); S2 applied the same approach on top of Tokio ([post](https://s2.dev/blog/dst)). DST cannot be added later; it is an architectural decision.
- **SQL correctness.** The sqllogictest corpus, logic-bug hunting with SQLancer, and differential testing against Postgres. pgrust used Postgres's 46,066 regression tests as its yardstick.
- **Formal verification.** Kani for pure functions. pgrust reports verifying 1,397 functions this way.
- **Memory safety.** `unsafe` is used only in the buffer manager, SIMD kernels and at the FFI boundary; these modules run under Miri and fuzzing.
- **Durability default.** A commit is not acknowledged until the WAL is fsynced. ClickHouse's default is the opposite.
- **Access security.** TLS, SCRAM authentication, role-based authorization, row-level security and audit logging are part of the core.
- **Gem security.** WASM gems run only with explicitly granted capabilities; file and network access are off by default, and memory and time quotas are enforced. Native gems are not loaded unsigned.

## Competitors, positioning and license

Heading into 2027, there are at least three implementations of the idea of a database "written in Rust, speaking Postgres, fast at analytics". If the project is introduced with the same sentence, it cannot be told apart.

| System | Language and license | Status (December 2026) | Difference from this project |
| --- | --- | --- | --- |
| [CedarDB](https://cedardb.com/docs/licensing/) | C++, closed source | Free Community Edition limited to 64 GiB of data | Strongest HTAP technology; not open |
| [pgrust](https://github.com/malisper/pgrust) | Rust, AGPL-3.0 | v0.4-beta; production target 2027 Q1; does not accept outside PRs | Aims for exact compatibility with Postgres; cannot load C extensions |
| [Turso](https://www.theregister.com/databases/2026/07/29/after-rewriting-sqlite-in-rust-turso-turns-its-sights-on-postgres/5279835) | Rust | SQLite-compatible engine; an experimental Postgres front end on the same core was announced in July 2026 | Embedded and per-agent databases; no analytics focus |
| [rupg](https://github.com/tamnd/rupg-bench) | Rust | Early stage; targets defined against PostgreSQL 19, ClickHouse and DuckDB; no published results | Same claim |
| [ClickHouse Managed Postgres](https://clickhouse.com/blog/postgres-managed-by-clickhouse) + ClickHouse | C and C++ | Public beta in 2026 | Two engines, connected via CDC |
| [Databricks Lakebase (Neon)](https://neon.com/lakebase) | Postgres-based | Generally available since February 2026 | Branching and scale-to-zero; cloud service |
| [SpacetimeDB 2.0](https://spacetimedb.com/docs/intro/faq/) | Rust, BSL 1.1 | Running an MMORPG in production | Real-time game focus; no analytics |

**Positioning proposal.** "One binary, one memory budget: starts in 256 MB, speaks like Postgres, scans like a column engine, grows with gems." None of the competitors offers all four of these in a single open-source package: mixed workloads on a small machine, a sandboxed gem system, real-time subscriptions and agent branches.

**Conditions for getting attention in 2027.** A single reproducible headline measurement (for example "does the job of the Postgres + ClickHouse pair in 1 GB of RAM"), one-command installation, working with existing Postgres drivers, and openly publishing the evidence of correctness. In a year when AI-written databases are multiplying, the community will look most closely at the last one.

**License.** Decision: the server core and official gems are AGPL-3.0; drivers, client SDKs and the gem interface are Apache-2.0; the control plane is closed source. Users who install it on their own servers take on no additional obligations; anyone who modifies Columnite and offers it as a service must publish their changes. AGPL does not prohibit hosting; the real differentiation comes from the control plane, the brand and expertise. Licenses such as BSL and SSPL are not considered open source and therefore conflict with the goal. Per-component details are in the [Code architecture and rules](02-architecture-and-rules.md) tab.

## Roadmap

The proposed plan reaches open beta in four quarters; each stage ends with a measurable gate that must be met before moving on to the next. The schedule is a proposal and depends on team size.

```mermaid
---
title: Open beta in four stages, each with an exit gate (assumes 2–3 full-time engineers plus AI agents)
---
flowchart LR
    S1["<b>1. Storage</b><br/>2027 Q1 · Phase 0–1<br/>WAL, buffer manager,<br/>B+tree, row store"]
    S2["<b>2. Transactions, SQL</b><br/>2027 Q2 · Phase 2<br/>MVCC, SQL core,<br/>Postgres protocol"]
    S3["<b>3. Analytical engine</b><br/>2027 Q3 · Phase 3<br/>cold column store,<br/>vectorized engine"]
    S4["<b>4. Open beta</b><br/>2027 Q4 · Phase 4–5<br/>optimizer, gem interface,<br/>analytics gem"]
    G1{{"Durability gate<br/>no data loss in simulation"}}
    G2{{"Correctness gate<br/>TPC-C consistent, no anomalies"}}
    G3{{"Speed gate<br/>ClickBench and CH-benCHmark"}}
    G4{{"Trust gate<br/>TPC-H correct, 3 pilots"}}
    S1 --> G1 --> S2 --> G2 --> S3 --> G3 --> S4 --> G4
    style S4 fill:#e3eefb,stroke:#2a74d5
```

The next stage does not start until the previous stage's gate is passed; if the schedule slips, the date changes, not the scope.

1. **Storage (Phase 0–1).** Simulation infrastructure, buffer manager, WAL and recovery, B+tree, hot row store. Gate: no data loss in simulation with random crashes and disk errors injected.
2. **Transactions and SQL (Phase 2).** MVCC, SQL core, OLTP executor, Postgres wire protocol. Gate: TPC-C consistency conditions are met and there are no isolation anomalies.
3. **Analytics engine (Phase 3).** Cold column store, freezer, vectorized operators, morsel scheduler. Gate: ClickBench's 43 queries return correct results, CH-benCHmark runs. The technical preview is released on Sep 30, 2027.
4. **Open beta (Phase 4–5).** Cost-based optimizer, broad SQL, gem interface and the analytics gem. Gate: TPC-H is correct, three pilot users ran for 30 days without data loss. The open beta is released on Dec 17, 2027.

2028 schedule: agent and vector gems, replication and operations, the realtime gem, then the search gem and 1.0 in December 2028. Task lists and exit gates for the ten phases are in the [Phase plan](03-phase-plan.md) tab.

Basis and limit of the schedule: pgrust went from scratch to beta in about six months with two people and AI agents. However, that project rewrote an existing design against a ready-made correctness yardstick of 46,066 tests. A new design has no such yardstick; building the correctness infrastructure is the most uncertain item in the schedule.

## Risks and open decisions

The biggest risk is not technical: failing to stand out among projects implementing the same idea, and failing to earn trust in correctness.

| Risk | Impact | Mitigation |
| --- | --- | --- |
| pgrust or Turso filling the same space in early 2027 | High | Differentiate not on speed but on small footprint, the gem system, realtime and agent features |
| A bug that causes data loss | Very high | Deterministic simulation from day one; an explicit "do not use in production" warning throughout the beta |
| Optimizer quality (join order, cardinality estimation) | High | Start with proven algorithms; use DuckDB as the comparison baseline; measure TPC-H early |
| Scope creep (core and five gems at once) | High | Core and a single showcase gem; the others after the third stage |
| Interaction of the freeze operation with point queries and updates | Medium | Follow the Colibri design; run CH-benCHmark in continuous integration |
| Postgres compatibility expectations | Medium | Declare the compatibility level clearly; document and publish incompatibilities |

**Decisions made (Dec 7, 2026)**

| Topic | Decision |
| --- | --- |
| Project name | Columnite; availability verified by the project owner |
| License | Server core and official gems AGPL-3.0; drivers, SDKs and the gem interface Apache-2.0; control plane closed source |
| Postgres compatibility level | Only the wire protocol and a SQL dialect close to Postgres; exact compatibility is not a goal |
| Gem order | analytics, agent (together with vector), realtime, search |
| Target platform | Linux only |
| Execution engine | Own vectorized engine; DataFusion will not be used |
| GUI and managed service | After 1.0; pay-as-you-go model; Google Cloud, AWS, Azure, in that order |
| Team and budget | Team is not a constraint. Cash budget is limited; AI agent usage is covered by the Claude Max plan |
| Object storage | Support for AWS S3, Cloudflare R2 and Google Cloud Storage: external files in Phase 5, backup and cold tier in Phase 7; Azure Blob Storage after 1.0 |

**Phase 0 tasks arising from the decisions**

- [ ] Add the license files (unmodified AGPL-3.0 and Apache-2.0 texts), the gem exception note and a contributor license agreement (CLA) taken from a ready-made template to the repository.
- [ ] Reserve the crates.io name, the GitHub organization and the domain name.

Deliberately not done: legal review, trademark registration, paid security review and paid consistency audit. Instead, standard license texts, continuous fuzz testing and consistency tests published in the repository that anyone can rerun are used. The managed service and cloud infrastructure are post-1.0 work.

## Sources

The review was done through the systems' architecture papers and official documentation; source code repositories were not read line by line. All performance figures are measurements published by the respective projects themselves and were not independently reproduced.

**Pages read in full**

- [HTAP is Dead](https://neon.com/blog/htap-is-dead), Zhou Sun, May 2025
- [Colibri: hybrid storage engine](https://cedardb.com/blog/colibri/), CedarDB, August 2024
- [The Part of PostgreSQL We Hate the Most](https://www.cs.cmu.edu/~pavlo/blog/2023/04/the-part-of-postgresql-we-hate-the-most.html), Pavlo and Zhang, 2023
- [ClickHouse: Lightning Fast Analytics for Everyone](https://clickhouse.com/docs/academic_overview), documentation version of the VLDB 2024 paper
- [pgrust repository](https://github.com/malisper/pgrust) and [project log](https://malisper.me/)
- [rupg-bench repository](https://github.com/tamnd/rupg-bench)

**Pages used via their search-result summaries**

- Postgres: [PostgreSQL 19 announcement](https://www.postgresql.org/about/news/postgresql-19-released-3449/), [PostgreSQL 19 overview](https://getvoroa.com/blog/postgresql-19-whats-new/)
- ClickHouse: [low-memory settings (Altinity)](https://kb.altinity.com/altinity-kb-setup-and-maintenance/configure_clickhouse_for_low_mem_envs/), [usage recommendations](https://clickhouse.com/docs/guides/oss/best-practices/tips), [updates](https://clickhouse.com/docs/concepts/features/operations/update/overview), [Managed Postgres announcement](https://clickhouse.com/blog/postgres-managed-by-clickhouse)
- Research: [Umbra](https://vldb.org/cidrdb/2020/umbra-a-disk-based-system-with-in-memory-performance.html), [mmap](https://db.cs.cmu.edu/mmap-cidr2022/), [morsel parallelism](https://db.in.tum.de/~leis/papers/morsels.pdf), [compilation and vectorization](https://ir.cwi.nl/pub/28470/28470.pdf), [io\_uring](https://arxiv.org/abs/2512.04859), [agent-first data systems](https://vldb.org/cidrdb/2026/supporting-our-ai-overlords-redesigning-data-systems-to-be-agent-first.html), [extension systems review](https://www.vldb.org/pvldb/vol18/p1962-kim.pdf), [HTAP survey](https://arxiv.org/html/2404.15670v1)
- Competitors: [CedarDB license](https://cedardb.com/docs/licensing/), [Turso's Postgres announcement](https://www.theregister.com/databases/2026/07/29/after-rewriting-sqlite-in-rust-turso-turns-its-sights-on-postgres/5279835), [SpacetimeDB](https://spacetimedb.com/docs/intro/what-is-spacetimedb/), [Neon Lakebase](https://neon.com/lakebase)
- Testing: [Aurora DSQL paper](https://arxiv.org/pdf/2607.13276), [S2: DST for async Rust](https://s2.dev/blog/dst), [TigerBeetle: protocol-aware DST](https://tigerbeetle.com/blog/2026-08-20-protocol-aware-dst)
- Vector search: [pgvectorscale and hybrid search](https://thebuild.com/blog/on-pgvectorscale-and-hybrid-search-without-an-elasticsearch-sidecar/), [2026 vector database roundup](https://effoma.com/blog/vector-database-performance-benchmark-comparison-2026/)
