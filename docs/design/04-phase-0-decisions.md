# Phase 0 implementation decisions

Status: **accepted after EGM review** (Dec 11, 2026). Scope: `kars-base`, `kars-sys`
(interfaces, `sim` and `uring` backends) and `testing/sim`. Requirements come from
[Architecture and rules](02-architecture-and-rules.md) and the Phase 0 section of the
[Phase plan](03-phase-plan.md).

Constraints behind every decision:

- The development machine is macOS arm64, and the product targets Linux only (K2). Portable
  code is tested on macOS through the `sim` backend. `uring` is `cfg(target_os = "linux")` and
  runs in Docker locally (aarch64) and on native CI runners (x86-64 and aarch64).
- Line coverage of at least 95% is a merge gate (see D8).
- Rules C1 (where `unsafe` may live), C4 (`panic = abort`), C10 (no `dyn` or allocation on hot
  paths), M2 (OS access only in `kars-sys`), M7 (no global mutable state) and M9 (no tokio).

## Review record

Three EGM reviewers read the first draft: `egm-design` (architecture, durability, security),
`egm-inventive-catalyst` (contradictions with the rules) and `egm-zoom-out` (scope). How each
finding was handled appears under its decision. One reviewer claim was checked and rejected:
on the pinned toolchain (Rust 1.98.1), calling `__crc32cd` / `_mm_crc32_u64` without `unsafe`
still requires `#[target_feature]` on the *calling* function, even when the feature is enabled
for the whole build. So the CRC hardware path cannot avoid `unsafe` (D1).

## D1. CRC32C: safe software implementation now, hardware path in Phase 1

- **Phase 0:** a safe slicing-by-8 CRC32C in `kars-base` with tables built by `const fn`.
  No `unsafe`, so `kars-base` keeps `#![forbid(unsafe_code)]` and rule C1 is unchanged. Tested
  against the RFC 3720 vectors, a bit-at-a-time oracle and proptest.
- **Why:** nothing behind the Phase 0 gate needs fast CRC. Its first real users are the WAL and
  the buffer pool in Phase 1, and Phase 1 item 12 already says such choices are made by
  measurement (zoom-out). The first draft's three-lane interleaved design was premature.
- **Phase 1 work item added:** hardware CRC (SSE4.2, ARMv8 CRC), chosen by benchmark. It needs
  `unsafe` (verified above), so it goes in one module with an ADR amending C1 (preferred over
  moving it to `kars-sys`, because CRC is pure computation, not OS access). Miri cannot run
  these intrinsics, so the C2 substitute is a differential test against the software version
  over every length 0..3×4096+64 and every start alignment, plus block-boundary tests.

## D2. Memory budget: CAS walk now, elastic pool and leases with the buffer pool

- **Phase 0:** a tree of nodes. A reservation walks to the root; at each node a
  compare-and-swap adds the bytes only if `used + bytes <= limit`, computed with `checked_add`
  so an absurd size from a query is refused instead of aborting the server (design #9). On
  refusal, nodes already charged are rolled back. `Relaxed` ordering, since the counters guard no
  other data (all three reviewers). Rollback is model-checked with loom.
- **Known limitation, accepted:** while a reservation that the root will refuse briefly holds
  bytes at a child, a sibling at that child can be refused too. It is the same kind of transient
  false refusal as `fetch_add`/`fetch_sub`, only narrower (design #10, inventive #2).
- **Phase 1 design, recorded now** (from inventive #1, #2 and design #10): each node counts
  `hard` and `reclaimable` bytes separately. Admission uses only `hard`. The buffer pool's usage
  above its floor is reclaimable, and the pool evicts toward `limit - hard` itself. Nodes get
  floors so OLTP and connection buffers cannot be starved. Shrinking the pool returns a result
  the caller can await. Per-worker credit leases (for example 1 MiB chunks, shrinking near the
  limit) keep most reservations off the shared root cache line, within the 10% accounting
  deviation that memory rule 5 allows. The largest-reservation victim index (memory rule 4)
  arrives with query memory in Phase 3. None of this has a user in Phase 0.

## D3. Asynchronous interfaces, dispatch and morsels

- `Disk`, `Net` and `Clock` are traits with `async fn`, plus a synchronous `Rng`. Futures are
  not `Send`: connection tasks never leave their worker. An `Env` trait bundles the backends as
  associated types, so the engine is `Engine<E: Env>` with static dispatch (C10). Buffers are
  owned and passed in and out, because io_uring needs a buffer to outlive a cancelled future.
- **`Disk` includes file-metadata operations now** (design #4): `create`, `open`, `read_at`,
  `write_at`, `fsync`, `set_len`, `allocate`, `remove`, `rename`, `list` and `sync_dir`. Phase 1
  (WAL segments, manifest) and Phase 3 (freezer cleanup) depend on them, and the interface is a
  Phase 0 deliverable.
- **Must-complete operations:** `write_at`, `fsync` and `sync_dir` must be awaited to
  completion. In `sim`, dropping one while it is in flight panics, which catches the
  "rewritten range lands out of order" bug class (design #3).
- **Morsels** (design #11, inventive #3, #4): a morsel is a synchronous `FnOnce + Send` job, not
  a future. Operator compute is synchronous (M3); async I/O stays in source and sink tasks on one
  worker. In Phase 3 the scheduler queues *pipelines*, not morsels: workers pick a pipeline by
  priority and decay rule and claim the next morsel range with one `fetch_add`, so there is no
  per-morsel allocation and no work-stealing deque. Phase 0 therefore ships no morsel queue
  (amendment A2).
- **`ObjectStore` is deferred to Phase 5**, its first user (zoom-out #8; amendment A3). An
  interface designed with no consumer tends to be wrong.

## D4. Deterministic simulation executor

- Single thread. Tasks live in a slab with **generation-tagged ids**, so a stale waker cannot
  poll a reused slot (design #21). A seeded RNG picks the next runnable task.
- **Separate RNG streams** for scheduling, faults and workload, each derived from the seed
  through SplitMix64. Adding a random draw in one area then does not shift the others
  (design #12). The PRNG (xoshiro256\*\*) is in-house, fixed and versioned (`RNG_VERSION`).
- Wakers use `std::task::Wake`, one `Arc` per task holding a `Mutex` queue (no `unsafe`). A
  wake from any thread other than the simulation thread panics (design #8).
- **Virtual time moves on every step** by a small seeded amount, not only when the executor is
  idle, so timeouts race against CPU-bound work (design #16). When nothing is runnable, the clock
  jumps to the next timer. A step limit catches livelock, and a pending main future with no
  runnable task and no timer is reported as a deadlock.
- **Trace:** each event (poll, timer, I/O submit/complete, fault, crash) has a canonical byte
  encoding, folded into a pinned 64-bit hash and kept in a bounded ring log. CI runs the same seed
  in **two separate processes** and compares hashes; on mismatch it dumps both logs for diffing
  (design #8, zoom-out #6). Traces must match across macOS and Linux and across arm64 and x86-64,
  so a CI seed reproduces on a laptop. Nondeterminism sources are banned by lint: `RandomState`
  through clippy `disallowed_types`, plus the deterministic `kars_base::hash::FxHashMap`.
- **Panics:** release builds abort (C4), so the simulator builds in a dedicated `sim` profile
  with `panic = "unwind"` and runs each seed under `catch_unwind`. A failing seed is recorded with
  its full parameters (seed, workload size, fault settings, `RNG_VERSION`, commit) in
  `testing/sim/regressions.txt` (design #7).
- **Shrinking is deferred to Phase 1** (amendment A4). It needs structured workloads, which
  Phase 0 does not have (zoom-out #5, design #12).

## D5. Simulated disk and crash model

Sector size 4 KiB. Torn writes happen at 512-byte granularity. The model exists to catch real
durability bugs, so it errs toward what Linux and real devices can do (design #1, #5, #6, #13).

- **Write lifecycle.** A write is *in flight* from submission until a seeded completion time,
  then *pending* until a covering fsync makes it *durable*. `fsync` makes durable only the writes
  that completed before the fsync was submitted.
- **Overlap rule.** Two in-flight writes to overlapping ranges, or an in-flight read and write on
  the same range, is an engine bug, and the simulator panics.
- **Versions.** Every pending version of a sector since the last fsync is kept. At a crash, each
  sector independently ends up as its durable content, *any* of its pending versions, or a torn
  mix of two adjacent versions. In-flight writes take part in the same choice.
- **Length.** After a crash, a file's length is chosen independently, anywhere between its
  durable length and the largest written end. Unwritten ranges read as zeros. Size and data can
  therefore persist separately, as on ext4 and xfs.
- **Metadata.** `create`, `remove`, `rename` and `set_len` are pending until `sync_dir` (for
  directory entries) or `fsync` (for the file's own size). A crash can independently undo each
  pending metadata change.
- **O\_DIRECT rules are enforced.** Buffer address, offset and length must be 4 KiB aligned,
  otherwise the call fails with `InvalidInput`, as Linux returns `EINVAL`.
- **Faults in Phase 0:** crash after the N-th I/O; torn and partial outcomes at crash; fsync
  failure with Linux errseq semantics (pending sectors are independently lost, persisted or torn,
  and the *next* fsync succeeds); I/O errors; short reads and writes.
- **Deferred to Phase 1** (zoom-out #4; amendment A5): lost writes after a successful fsync, bit
  rot, disk full and latency profiles. Each needs a classified oracle, because the engine must
  *tolerate* some faults (no acknowledged loss) and only *detect* others (refuse, never return
  wrong data); that split is design #14. Phase 1 also gets nightly cross-validation of the model
  against a real kernel (LazyFS or dm-log-writes on the `uring` backend).

**Phase 0 checker ("write, fsync, crash, read").** After crash and restart, for every file:
(1) every byte covered by a completed fsync reads back unchanged; (2) every 512-byte unit written
but not fsynced reads as its durable content or one of its written versions, and nothing else;
(3) the length lies between the durable length and the largest written end, and the tail beyond
the durable length is zeros or written data; (4) a file whose creation was made durable by
`sync_dir` exists. A deliberately broken model variant in the test suite proves that the checker
catches violations.

## D6. io_uring backend: one ring, one thread in Phase 0

- **Phase 0 scope** (zoom-out #3; amendment A2): one ring on the calling thread. O\_DIRECT file
  operations (all `Disk` calls), TCP listen, accept, connect, read and write, and timers. A
  shared `Env` contract test suite runs on both `sim` and `uring`.
- **Deferred:** multiple pinned workers with a worker count of `min(affinity mask,
  ceil(cpu.max quota / period))` and optional pinning (design #17), cross-thread wake-ups, and
  registered buffers. Multiple workers come with the Phase 1 runtime measurements; registered
  buffers are chosen by the Phase 1 item 12 measurement.
- **Safety invariants (design #2, #3, #15):**
  - Each in-flight operation owns its buffer and fd reference in a slab slot keyed by
    `user_data` with a generation tag. Dropping the future never frees the slot; the completion
    does.
  - **Dropping the ring** submits `ASYNC_CANCEL` for every in-flight operation and waits until
    none remain before freeing slots. A test drops a ring with operations pending.
  - **Dropped `accept`, `read` and timer futures** submit a cancel. An accept that completes
    anyway has its fd closed. A read that completes anyway with data marks the stream poisoned,
    so later reads fail instead of silently desynchronizing the protocol. (A cancel-safe buffered
    reader arrives with the protocol layer in Phase 2.)
  - **Closing** a file or socket goes through the ring, only after every operation on that
    handle has completed (reference counted), so a reused fd number never receives a stale SQE.
- **Security (design #18):** the ring is created with `IORING_SETUP_R_DISABLED`, restricted with
  `IORING_REGISTER_RESTRICTIONS` to the opcodes Kars uses, then enabled. At startup a probe
  checks that io_uring works and fails with a clear error otherwise (including when the
  `io_uring_disabled` sysctl or seccomp blocks it). Tests fail rather than skip when io_uring is
  unavailable. Docker tests use `docker/seccomp-kars.json`, Docker's default profile plus the
  three io\_uring syscalls, never `seccomp=unconfined`, and run on a named volume (ext4 inside
  the Docker VM) because bind mounts from macOS do not support O\_DIRECT.

## D7. Dependencies (ADR 0013)

- Runtime: `io-uring` and `libc` (Linux only, `kars-sys`).
- Tooling: `serde_json` (xtask).
- Dev only: `proptest`, `criterion`, `loom` (with the `cfg(loom)` atomics shim in `kars-base`).
- **Written in-house, by decision:** the PRNG (D4), the configuration parser (a small TOML
  subset, no dependency), and the hash function (`kars_base::hash`).
- **Deferred, with their first users:** `shuttle` (latch tests, Phase 1), a global allocator
  (chosen by measurement, Phase 1), `libfuzzer-sys` (the fuzz workspace under `testing/fuzz`
  stays outside the main workspace; first target: the config parser, Phase 0 nightly), and
  benchmark-driver clients (Phase 0 item 9 is out of this round's scope, see A1).

## D8. Coverage

Coverage is measured with `cargo llvm-cov`.

- On macOS for portable code. `uring` is not compiled there and is not counted.
- On Linux (Docker locally, CI on x86-64 and aarch64) for everything, including `uring`.

The ≥95% line gate applies to each run. Excluded: only the `main` functions of binaries, which
are thin wrappers over tested library functions. Error paths in `uring` are covered by injecting
failures through the probe and cancel paths.

## Phase 0 amendments (gate rule 2: scope changes are explicit)

| No | Phase 0 item | Change | Moved to |
| --- | --- | --- | --- |
| A1 | 9 benchmark rig and PostgreSQL/ClickHouse baselines; 10 name reservation | Not done in this round (needs fixed measurement machines and accounts) | Remains open in Phase 0 |
| A2 | 7 `uring` backend | One ring and one thread; no pinning, no morsel stealing queue, no registered buffers | Workers: Phase 1; pipeline scheduler: Phase 3; registered buffers: Phase 1 item 12 |
| A3 | 5 object storage interface and its in-memory sim | Deferred until it has a user | Phase 5 |
| A4 | 8 shrinking failing seeds | Failing seeds are recorded with full parameters; no shrinking | Phase 1 |
| A5 | 6 fault injection | Phase 0 faults as listed in D5; lost writes, bit rot, disk full and latency deferred | Phase 1 item 10 |
| A6 | (new) hardware CRC32C | Added | Phase 1 |
