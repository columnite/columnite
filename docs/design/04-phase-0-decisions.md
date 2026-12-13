# Phase 0 implementation decisions

Status: **accepted after EGM review** (Dec 11, 2026). Scope: `columnite-base`, `columnite-sys`
(interfaces, `sim` and `uring` backends) and `testing/sim`. Requirements come from
[Architecture and rules](02-architecture-and-rules.md) and the Phase 0 section of the
[Phase plan](03-phase-plan.md).

Constraints behind every decision:

- The development machine is macOS arm64, and the product targets Linux only (K2). Portable
  code is tested on macOS through the `sim` backend. `uring` is `cfg(target_os = "linux")` and
  runs in Docker locally (aarch64) and on native CI runners (x86-64 and aarch64).
- Line coverage of at least 95% is a merge gate (see D8).
- Rules C1 (where `unsafe` may live), C4 (`panic = abort`), C10 (no `dyn` or allocation on hot
  paths), M2 (OS access only in `columnite-sys`), M7 (no global mutable state) and M9 (no tokio).

## Review record

Three EGM reviewers read the first draft: `egm-design` (architecture, durability, security),
`egm-inventive-catalyst` (contradictions with the rules) and `egm-zoom-out` (scope). How each
finding was handled appears under its decision. One reviewer claim was checked and rejected:
on the pinned toolchain (Rust 1.98.1), calling `__crc32cd` / `_mm_crc32_u64` without `unsafe`
still requires `#[target_feature]` on the *calling* function, even when the feature is enabled
for the whole build. So the CRC hardware path cannot avoid `unsafe` (D1).

## D1. CRC32C: safe software implementation now, hardware path in Phase 1

- **Phase 0:** a safe slicing-by-8 CRC32C in `columnite-base` with tables built by `const fn`.
  No `unsafe`, so `columnite-base` keeps `#![forbid(unsafe_code)]` and rule C1 is unchanged. Tested
  against the RFC 3720 vectors, a bit-at-a-time oracle and proptest.
- **Why:** nothing behind the Phase 0 gate needs fast CRC. Its first real users are the WAL and
  the buffer pool in Phase 1, and Phase 1 item 12 already says such choices are made by
  measurement (zoom-out). The first draft's three-lane interleaved design was premature.
- **Phase 1 work item added:** hardware CRC (SSE4.2, ARMv8 CRC), chosen by benchmark. It needs
  `unsafe` (verified above), so it goes in one module with an ADR amending C1 (preferred over
  moving it to `columnite-sys`, because CRC is pure computation, not OS access). Miri cannot run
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
  through clippy `disallowed_types`, plus the deterministic `columnite_base::hash::FxHashMap`.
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
  shared `Env` contract test suite runs on both `sim` and `uring`. The two executors share one
  task slab (`columnite_sys::task::TaskSlab`); only the scheduling policy differs (seeded choice in
  `sim`, FIFO in `uring`).
- **Kernel floor: Linux 6.1** (ADR 0002). Startup requires the `EXT_ARG` and `NODROP` ring
  features and probes every opcode it restricts to. `ftruncate` goes through the ring where the
  kernel has the opcode (6.9 and later), otherwise it is a direct system call.
- **Event loop.** Ready tasks run in FIFO batches. After each batch the loop hands queued
  submissions to the kernel and reaps completions *without blocking*, so a busy task set cannot
  starve I/O. Only when no task is ready does it block in `io_uring_enter`, until a completion or
  the earliest timer. `EBUSY`/`EAGAIN` from a full completion queue is backpressure, not an error.
  Completions are reaped in place, with no allocation per call.
- **Timers are in user space**, as in `sim`: a min-heap of deadlines, fixed when `sleep` is
  called, with liveness flags so a dropped sleep costs no system call and is pruned lazily. The
  ring wait carries the next deadline as its timeout. **Deadlock** is reported when no task is
  ready, no operation is in flight and no live timer exists.
- **Synchronous calls, by decision:** `close(2)` when the last reference to a descriptor drops;
  `socket`, `bind`, `listen` and `setsockopt` (once per connection; the ring opcodes need 6.11);
  directory listing (`getdents` has no opcode; the directory itself is opened through the ring
  relative to the data directory); `ftruncate` before 6.9.
- **Deferred:** multiple pinned workers with a worker count of `min(affinity mask,
  ceil(cpu.max quota / period))` and optional pinning (design #17), cross-thread wake-ups, and
  registered buffers. Multiple workers come with the Phase 1 runtime measurements; registered
  buffers are chosen by the Phase 1 item 12 measurement.
- **Safety invariants (design #2, #3, #15):**
  - Each in-flight operation owns its memory (buffer, path, `statx` buffer, socket address) and a
    reference to every descriptor its SQE names (the file *and* the data directory for `*at`
    calls) in a slab slot keyed by `user_data` with a generation tag. Dropping the future never
    frees the slot; the completion does. A descriptor closes only when its last reference drops,
    so a reused fd number never receives a stale SQE.
  - **Dropping the runtime** takes the ring out first, submits `ASYNC_CANCEL` for every
    operation still in flight (an operation whose task is still alive counts as abandoned),
    waits until none remain, applies the abandon rule of operations that completed unobserved,
    closes the ring, and only then destroys the tasks and timers. If the ring fails during
    this drain, the slots are leaked rather than freed under the kernel. The drain runs user
    code (stored wakers, destructors of abandoned values); if that code panics, the drain is
    resumed until it finishes and the first panic is re-raised afterwards (later panic payloads are
    leaked, since dropping one runs user code that may panic again), because unwinding
    out of it would close the ring and free the slots while the kernel may still write into
    them. Destroying the tasks after the drain means their destructors push no cancels and run
    no wakers, so a panic there cannot skip the drain (S4 Gemini F4: tasks used to go first,
    and a full submission queue then ran wakers outside the drain's `catch_unwind`). Each task
    and timer is then dropped under its own `catch_unwind`, and the first panic from any of
    these steps is re-raised at the end. That guards only against an abort (two panicking
    destructors, or a drain payload dropped during an unwind), not against skipping the drain;
    the Phase 1 wake queue does not remove it, since task destructors are user code either way.
    A panic is not re-raised from a destructor that runs while the thread is already
    unwinding; it is leaked, as a second panic there would abort. Release builds abort on panic
    (C4), so all of this matters for dev, test and simulation builds. Tasks spawned after
    shutdown are dropped at once.
  - **Completion overflow.** Under `IORING_FEAT_NODROP`, completions that do not fit the
    completion queue wait on a kernel list until an `io_uring_enter` with `GETEVENTS`, which can
    move them only into free completion queue entries. The non-blocking poll between task
    batches therefore reaps the completion queue first, then enters the kernel whenever
    `IORING_SQ_CQ_OVERFLOW` is set, not only when submissions are queued (`submit_and_wait`
    adds `GETEVENTS` then). If the
    kernel ever drops a completion (`NODROP` failed to allocate), the slot bookkeeping no longer
    matches the kernel, so the process aborts as for an unknown completion.
  - **Forgotten futures.** An operation whose future is passed to `mem::forget` keeps its slot,
    buffer and descriptor until the runtime drops; for a stream it also keeps the read or write
    claim. This is a leak, never a free under the kernel. The future holds the runtime only
  weakly, so it does not keep the data-directory descriptor or open files alive after every
  handle is gone.
  - **Dropped futures.** Network operations submit a cancel; disk operations run to completion
    (D3). Dropping a future never enters the kernel, so it never runs a waker inside a
    destructor: if the submission queue is full, the cancel waits in a list (`Ring::cancels`)
    that the next poll, blocking wait or shutdown drain queues (S4 Gemini follow-up F1). An `accept` or `open` that completes anyway has its descriptor closed. A `read` that
    completes anyway keeps its bytes (or its error) in the stream, and the next read returns them
    first: dropping a read never loses data. A dropped `write` poisons the stream, because how
    much was sent is unknown.
  - **One reader and one writer per stream**, on both backends: a second concurrent read or write
    fails with `InvalidInput`, as does an empty read buffer (indistinguishable from end of
    stream). These rules are in the shared contract suite.
- **Argument rules shared with `sim`** (`columnite_sys::path`): path syntax, O\_DIRECT alignment,
  `offset + len` and file lengths within `i64::MAX`, empty `allocate` accepted, renaming a
  directory refused.
- **Security (design #18):** the ring is created with `IORING_SETUP_R_DISABLED`, restricted with
  `IORING_REGISTER_RESTRICTIONS` to the opcodes Columnite uses (no SQE flags, no later `register`
  calls), then enabled. A test checks that an opcode outside the set (`NOP`) is refused. The
  restrictions do not cover the arguments of allowed opcodes (paths and descriptors are checked
  in Rust only), `io_uring_enter` flags, or completions posted into this ring by another ring
  through `IORING_OP_MSG_RING`; `process_completions` trusts every CQE, so code that obtains
  the ring descriptor could forge one. That needs code inside the process and is out of scope. At
  startup one cancel round trip proves `io_uring_enter` works; failures name the step and, for
  ring steps only, explain the `io_uring_disabled` sysctl and seccomp. Tests fail rather than skip
  when io_uring is unavailable. Docker tests use `docker/seccomp-columnite.json`, Docker's default
  profile (moby/profiles at a recorded commit) plus the three io\_uring syscalls, never
  `seccomp=unconfined`, and run on a named volume (ext4 inside the Docker VM) because bind mounts
  from macOS do not support O\_DIRECT. The test image and tools are pinned by digest and SHA-256.
- **C2 substitute.** Miri cannot execute system calls, so the `unsafe` in `uring` (SQE pointers
  into owned memory) is covered by the contract suite on both backends, the drop and cancellation
  tests above, and descriptor-leak checks through `/proc/self/fd`. Memory shared with the kernel
  lives only in `AlignedBuf` or `Vec`, which hold raw pointers: moving them into a slot neither
  moves the heap contents nor retags them under Stacked Borrows, so the address in the SQE stays
  valid in the aliasing model too. Paths are NUL-terminated `Vec<u8>` and the `statx` buffer and
  `connect` address are one-element `Vec`s; a `Box` or `CString` would be retagged by the move,
  which invalidates the pointer (S4 Gemini review, F2). The test
  `uring::tests::kernel_pointers_survive_moves_into_the_slab` makes no system calls, so Miri
  runs it nightly under Stacked and Tree Borrows; with a `Box` it reports undefined behaviour. The S4 reviews (ADR 0015) are
  recorded in `docs/review/reports/`.
- **Slab limits.** The slot slab stops at `u32::MAX` slots (`ENOMEM` beyond): a larger slab would
  truncate an index into a live slot, and `pack(u32::MAX, u32::MAX)` equals the cancel key. The
  task slab panics at the same size: an index that does not fit saturates to `u32::MAX`, so
  that index is never handed out.
- **C10 status.** No `dyn` and no allocation per operation on the I/O path, except one `Vec` per
  path, per `statx` buffer and per `connect` address (cold paths) and the waker clone when a task
  first waits.

### Second EGM review (uring backend)

All five reviewers (`egm-design`, `egm-inventive-catalyst`, `egm-zoom-out`,
`egm-implementation-readiness`, `egm-codebase-details`) read the first implementation. None
found a memory-safety defect. The findings folded in: I/O starvation under busy tasks (reap after
every batch); a duplicated executor (shared task slab); kernel-side timeouts replaced by user-space
timers; poisoning on dropped reads replaced by salvage; the single reader/writer rule and the
empty-buffer rule on both backends; FileId reuse after wrap-around; the 6.1 floor with the
`ftruncate` fallback; the data-directory descriptor held by `*at` operations; `list` opened through
the ring instead of a stored path; the setup hint limited to ring steps; shared range checks;
directory renames refused as in `sim`; spawn after shutdown; and failure injection for every setup
step (D8). Tests added for each.

**Phase 1 items from this review:** a restriction policy for SQE flags and registered buffers
(register them while the ring is still disabled); `MSG_RING` or an eventfd for cross-thread wakes,
which changes the deadlock rule; a FileId namespace per runtime once there are several; a buffer
trait so registered buffers fit the owned-buffer API; slot kinds for multishot and `SEND_ZC`;
`SINGLE_ISSUER`/`DEFER_TASKRUN`; `openat2` with `RESOLVE_BENEATH` (until then a symbolic link
placed inside the data directory is followed, so the directory must be trusted; done in P1-A24); and a
`TCP_NODELAY` policy (always on for now).

### Unsafe audit (before the S4 reviews)

An agent audit of every `unsafe` site in `columnite-sys` ran on 2026-12-11. Its findings and how
each was handled are in `docs/review/audits/2026-12-11-unsafe-audit.md`. It found one
soundness defect, in the shutdown drain on a panic, and it was fixed as described above. The
EGM review of the fix (`egm-design`, `egm-zoom-out`, `egm-inventive-catalyst`,
`egm-codebase-details`) chose to resume the drain instead of leaking the slots, because resuming
also closes late descriptors. It also preferred resuming to `ManuallyDrop` slots, which would
have added an `unsafe` call. **Phase 1 items:** run wakers and abandon rules after the ring borrow
is released, through a reusable wake queue. That removes the rule that a waker must not touch
the runtime, and with it S4 lens B finding F3: an `Op` dropped by user code while the ring is
borrowed panics before `abandon`, so a stream read is not marked abandoned. Also from the S4
reviews:
- read the device's O_DIRECT alignment from `statx` (`stx_dio_mem_align`,
  `stx_dio_offset_align`) instead of assuming 4 KiB;
- bound the shutdown drain in time. It waits for every completion, so a hung device blocks
  `Drop` (safe, but not live). A completion the kernel drops now aborts instead;
- run wakers and drop them after the ring borrow is released (the wake queue above). Every
  place the ring wakes or drops a `Waker` must move it out: `process_completions`, `poll_op`
  (the replaced waker), `abandon` (the overwritten waker), `Abandon::Read`, and `release`
  (dropping the stream state). Then the drain runs no user code and `Ring::drop` needs no
  `catch_unwind` loop. `Ring::cancels` can then go too: `cancel` may make room by entering
  the kernel once doing so runs no waker.

The S4 reviews and their handling are in `docs/review/reports/`.

## D7. Dependencies (ADR 0013)

- Runtime: `io-uring` and `libc` (Linux only, `columnite-sys`).
- Tooling: `serde_json` (xtask).
- Dev only: `proptest`, `criterion`, `loom` (with the `cfg(loom)` atomics shim in `columnite-base`).
- **Written in-house, by decision:** the PRNG (D4), the configuration parser (a small TOML
  subset, no dependency), and the hash function (`columnite_base::hash`).
- **Deferred, with their first users:** `shuttle` (latch tests, Phase 1), a global allocator
  (chosen by measurement, Phase 1), `libfuzzer-sys` (the fuzz workspace under `testing/fuzz`
  stays outside the main workspace; first target: the config parser, Phase 0 nightly), and
  benchmark-driver clients (Phase 0 item 9 is out of this round's scope, see A1).

## D8. Coverage

Coverage is measured with `cargo llvm-cov`.

- On macOS for portable code. `uring` is not compiled there and is not counted.
- On Linux (Docker locally, CI on x86-64 and aarch64) for everything, including `uring`.

The ≥95% line gate applies to each run. Excluded: only the `main` functions of binaries, which
are thin wrappers over tested library functions. Every setup step of `uring` has a test-only
failure hook, so each error message is tested. The remaining uncovered lines are defensive
branches for kernel misbehaviour (a completion for an unknown operation, a ring failure during
shutdown).

## Phase 0 amendments (gate rule 2: scope changes are explicit)

| No | Phase 0 item | Change | Moved to |
| --- | --- | --- | --- |
| A1 | 9 benchmark rig and PostgreSQL/ClickHouse baselines; 10 name reservation | Not done in this round (needs fixed measurement machines and accounts) | Remains open in Phase 0 |
| A2 | 7 `uring` backend | One ring and one thread; no pinning, no morsel stealing queue, no registered buffers | Workers: Phase 1; pipeline scheduler: Phase 3; registered buffers: Phase 1 item 12 |
| A3 | 5 object storage interface and its in-memory sim | Deferred until it has a user | Phase 5 |
| A4 | 8 shrinking failing seeds | Failing seeds are recorded with full parameters; no shrinking | Phase 1 |
| A5 | 6 fault injection | Phase 0 faults as listed in D5; lost writes, bit rot, disk full and latency deferred | Phase 1 item 10 |
| A6 | (new) hardware CRC32C | Added | Phase 1 |
| A7 | (Phase 1 item 9) `columnitectl` | Skeleton pulled forward with one command, `check-config`; the rest stays in Phase 1 | Phase 1 |
| A8 | 3 CI | Cross-architecture trace equality is checked by a pinned 1000-seed digest on every machine; P2's regression gate waits for the A1 machines (ADR 0014) | — |
