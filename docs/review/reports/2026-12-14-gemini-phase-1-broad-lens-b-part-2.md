# Phase 1 broad review, lens B, part 2 (performance, resources, measurement), commit 55edbfc

- **Reviewer:** Gemini 4 Carbon, high effort, run by the maintainer (`agy`)
- **Author model:** Claude Opus 5.5
- **Brief:** [milestone.md](../phase-1/milestone.md), lens B, part 2
- **Verdict:** approve with findings. All findings were checked; what was done with each is under
  [Disposition](#disposition).

The report follows as pasted from the terminal, which wrapped its lines; the links to files were shortened to
repository paths and the table of costs was set as a list. The `git diff` of the reviewer's tests, which the report
printed, follows it as the reviewer left it in the checkout. Spaces at line ends were removed.

````text
Phase 1 Milestone Review — Lens B, Part 2 (Performance, Resources, and Measurement)
  1. Verdict
  approve with findings
  None of the defects found within Questions 11–13 fall into the brief's eight blocking classes (docs/review/phase-1/milestone.md:124-132, scoped to Q1–Q9). However, three High-severity defects break bounded-budget
  operation and Phase 1 gate measurements: Pool and Wal contend destructively over a shared MemoryBudget, memory grows past configured limits via unbudgeted structures and uncleaned Pool::close frames, and columnite-bench both omits required gate metrics and reports
  Ok when doing zero work.
  ──────
  2. Findings
  F1 — Pool greedily consumes the shared MemoryBudget, permanently starving Wal writes and checkpoints (53200)

  • Severity: High (Q12)
  • Location: crates/storage/src/store.rs:160-178, crates/buffer/src/pool.rs:308-337, crates/wal/src/open.rs:390-395,
  crates/wal/src/writer.rs:124-131, crates/wal/src/credit.rs:227-232, crates/wal/src/credit.rs:250-270
  • Scenario: Store::open passes the same config.budget to both Wal and Pool. At open completion, Wal shrinks state.memory to fixed = io_memory + 2 * batch_capacity (~34.2 MiB on 64 MiB segments / 16 MiB log buffer), reserving 0 bytes for in-flight WalCredit groups
  or checkpoint records. On cache misses, State::grab calls Pool::grow, reserving 2 MiB chunks up to max_frames and never releasing frames until Pool::close. Once read traffic warms Pool into the remaining budget, Wal cannot grow state.memory in Credit::grant and
  immediately refuses every write and every db.checkpoint() with WalError::OutOfMemory (SQLSTATE 53200) until restart—even while Pool holds megabytes of clean evictable cache pages. Conversely, Wal never shrinks state.memory after a credit burst
  (crates/wal/src/writer.rs:128-129). No existing test in storage, sim, columnitectl, or bench caught this because every caller passes Limit::Unlimited.
  • Evidence: Adversarial test database::tests::pool_growth_starves_shared_wal_budget (fails on unchanged code).
  • Suggested fix: Partition Store's budget into isolated child budgets (wal pre-reserving fixed + log_buffer + charge(CHECKPOINT_BYTES)—or shrinking back to fixed when outstanding == 0—and pool capped so wal headroom is never invaded), or evict clean Pool frames
  when Wal needs reservation growth.
  F2 — Memory grows past MemoryBudget via per-table bitsets, Pool::close retention, check, and SimDisk
  • Severity: High (Q12, Rule M6)
  • Location: crates/storage/src/table.rs:349, crates/storage/src/table.rs:466-470, crates/storage/src/check.rs:48-50,
  crates/storage/src/database.rs:36, crates/buffer/src/pool.rs:786-806, crates/buffer/src/pool.rs:860,
  crates/storage/src/create.rs:289-326, tools/columnitectl/src/check.rs:88,
  tools/columnitectl/src/check/overlay.rs:234-269, crates/storage/src/verify.rs:265, crates/sys/src/sim/disk.rs:392-395,
  crates/sys/src/sim/disk.rs:1095-1104
  • Scenario & Empty-Engine Accounting:
      • Empty engine vs 50 MB target: Idle open DB reserves ~36.2 MiB (Wal 2 MiB I/O + 2 × 16.08 MiB log buffers; Pool first 2 MiB chunk; plus 128 KiB unbudgeted across 8 pool writers), with ~4–8 MiB physical RSS if untouched LogBuffer pages remain unmapped—meeting
      50 MB at rest. However, Store::open peaks at ~101.2 MiB reserved simultaneously because Opening::replay reserves 64 MiB + 1 MiB (crates/wal/src/open.rs:275-276) while Opening already holds ~34.2 MiB and Pool
      holds 2 MiB.
      • Unbudgeted engine growth: Every open Table (cached forever in Database::tables) holds checked: RefCell<Bits> indexed by global PageId (< 1,018^3). Touching one valid high PageId resizes Vec<u64> up to 131.9 MiB per table (tens of GiB across 500 tables) with
      no MemoryReservation, breaking Rule M6 (> 64 KiB). create::is_unused also allocates 2 MiB unbudgeted (crates/storage/src/create.rs:321).
      • Pool::close retention: Unlike Wal::close (crates/wal/src/writer.rs:488-489), Pool::close never clears state.frames or state.memory (nor waits for state.permitted == 0), keeping up to gigabytes of frames
      reserved after db.close().await returns if any client task still holds a Table clone.
      • check, verify, SimDisk: columnitectl check uses Limit::Unlimited; verify::mapped allocates vec![0u32; next_id] up to 4.22 GiB unbudgeted; Overlay::write inserts zero blocks (None) into BTreeMap without incrementing self.used and Overlay::handle leaks dummy
      SimDisk files on every open; columnitectl check-config calls std::fs::read with no size cap (tools/columnitectl/src/lib.rs:453); SimDisk never frees unlinked inodes/sectors or closed FileId slots.
  • Evidence: Code traces above and adversarial test database::tests::pool_close_retains_frame_reservations_while_table_handle_lives (fails on unchanged code).
  • Suggested fix: Track whole-page checks per buffer-pool Frame (1 bit/frame, 0 extra heap bytes) instead of a global-PageId Bits per Table; clear unpinned frames and state.memory in Pool::close; count BTreeMap entries and clean handles in Overlay; reclaim unlinked
  zero-refcount inodes and free handles in SimDisk.
  F3 — Benchmark suite misses P1-D13/gate metrics, skips read confirmation and budget limits, and reports Ok on zero work
  • Severity: High (Q13)
  • Location: testing/bench/engine/src/lib.rs:170, testing/bench/engine/src/lib.rs:193-196,
  testing/bench/engine/src/lib.rs:304-366, testing/bench/engine/src/lib.rs:375-413,
  testing/bench/engine/src/lib.rs:435-446, crates/base/benches/base.rs:16-57, crates/server/src/lib.rs:5-6
  • Scenario:
      1. Missing micro-benchmarks: Only crates/base/benches/base.rs (crc32c, MemoryBudget, Histogram) exists; btree, hot, buffer, wal, types, and storage have zero benches/ despite P1-D13, P1-A23, and Rule C10.
      2. No page-miss metric & skewed lookups: Pool exposes no miss/hit counter, and columnite-bench verify warms the 1 GiB pool with a full table scan (testing/bench/engine/src/lib.rs:304-316) immediately before
      timing lookups. look_up calls table.scan_index, which clones every remaining entry on the leaf (crates/btree/src/tree.rs:624-628), and neither look_up nor table.get calls table.confirm(...), reading .peek()
      without durability confirmation (testing/bench/engine/src/lib.rs:323, testing/bench/engine/src/lib.rs:352).
      3. Not server code or server budget: columnite-server is still a Phase 0 CLI stub (crates/server/src/lib.rs:58-77); columnite-bench hardcodes Limit::Unlimited
      (testing/bench/engine/src/lib.rs:170); and empty reads /proc/self/status VmRSS/VmHWM rather than ADR 0018 cgroup anon + shmem + kernel.
      4. Zero-work successes & overflow hazard: commit computes end = start + seconds before spawning client tasks (testing/bench/engine/src/lib.rs:378-386); if startup/scheduling reaches end before clients are polled,
      commit returns Ok with commits: 0. empty uses unwrap_or_default() on /proc/self/status (testing/bench/engine/src/lib.rs:436), succeeding with zero memory lines when unavailable. Also next.get() + 1
      (testing/bench/engine/src/lib.rs:388) can overflow u64::MAX (overflow-checks = true in Cargo.toml:82).
  • Evidence: Adversarial test tests::commit_and_empty_report_success_without_doing_their_work (fails on unchanged code).
  • Suggested fix: Add Pool hit/miss counters, separate cold-cache lookup runs from full scans, add an index point-lookup method, call table.confirm on benchmarked reads, pass a bounded MemoryBudget, add pure-function Criterion benches, and fail commit/empty when
  commits == 0 or memory stats cannot be read.
  F4 — O(slots × PAGE_SIZE) CRC32C scan on a single corrupt page in verify, plus O(T³) in System and O(k²S) in WAL opening
  • Severity: Medium (Q11)
  • Location: crates/storage/src/verify.rs:113-126, crates/buffer/src/page.rs:363-375,
  crates/storage/src/system.rs:161-190, crates/storage/src/system.rs:226-240, crates/wal/src/open.rs:158-171,
  crates/wal/src/open.rs:353-367, crates/wal/src/scan.rs:426-438, tools/columnitectl/src/wal.rs:52-66
  • Scenario:
      • Page verification: On one PageError::Checksum (e.g., 1 bit of bit rot), Reader::read calls PageCodec::sealed_for(&page, 1..slots), running a full 16,380-byte CRC32C pass for every slot in pages/main.db (~50–80 GiB hashed for 1 bit flip on the billion-row
      gate DB; 64 TiB on a max-sized file).
      • System root: System::add linearly scans prior roots (O(r²) per System::read, up to 1,016 tables), and create_table + system::apply(ADD) run System::read on every addition, making T table creations or redo records O(T³).
      • WAL opening & scanning: Kept::narrow runs drain + shrink_to_fit, followed immediately by reserve_exact(more) per segment (crates/wal/src/open.rs:168,
      crates/wal/src/open.rs:365), reallocating and copying O(k²S) bytes across k retained segments. LogScanner::look_ahead and dump_wal hash up to MAX_RECORD (32 KiB) every 8 bytes on damaged/crafted segments (4, 096
      × amplification, ~256 GiB hashed per 64 MiB segment).
  • Evidence: Code traces and verify::tests::single_checksum_error_scans_all_file_slots_and_detects_tail_misdirect.
  • Suggested fix: Exploit CRC32C GF(2)-linearity in sealed_for to invert the fixed 16,380-byte suffix &page[4..] once and solve for the 8-byte slot in O(1); check root uniqueness via a hash set; use geometric VecDeque/ring growth in Kept.
  F5 — Hot-path heap allocations (up to ~280 KiB per write) violate Rule C10, and damage checks / tree descents repeat on every operation
  • Severity: Medium (Q11, Rule C10)
  • Location: crates/buffer/src/pool.rs:560-584, crates/wal/src/writer.rs:256, crates/storage/src/table.rs:447-486,
  crates/storage/src/table.rs:663-748, crates/storage/src/table.rs:962-982, crates/hot/src/page.rs:385-400,
  crates/hot/src/page.rs:696-742, crates/btree/src/tree.rs:228-317, crates/btree/src/tree.rs:693,
  crates/buffer/src/mapping.rs:91-103, crates/storage/src/system.rs:119-125
  • Hot-Path Cost Bounds (C columns, t non-empty Text/Bytea values, k trees incl. row-ID tree with heights H₁ … Hₖ, U unique non-null indexes, m changed indexes, i pages needing post-checkpoint full-page images; no split/new page):
    - Point lookup (Table::get + confirm, row-ID tree height Hᵣ): pages Hᵣ + 1; 16 KiB copies 0 on a hit, 0 extra on a normal miss (+1 on a short read); CRC32C 0 on a hit, 1 × 16,404 B per miss; heap allocations ≥ 4 + t (Rc<Permitted>, 2 Vecs in Tree::floor, Vec<Datum> of all C columns + t strings/byteas, + fence Vecs on right-steps); log bytes 0; fsync 0 if durable, else 1 batch wait.
    - Insert (Table::insert + confirm): pages 1 + ∑ⱼ Hⱼ + ∑_{j∈U} Hⱼ (unique trees descended twice); 16 KiB copies 4i (image → encode → Group → LogBuffer → io), +1 if hot::accepts_all compacts, +1 per B+tree leaf relay compaction, +1/page at writeback; CRC32C 1 + k WAL records + 1 filler in the flusher, +1 × 16,404 B per dirty page at writeback; heap allocations ≥ 12 + 4k, incl. Group::sized(bytes + (1+k)*16320) (32–280 KiB allocated per write even when i = 0) + a change::encode Vec per record; log bytes Hot INSERT (40 + body)₈ + ∑ⱼ(52 + keyⱼ)₈ + 16320i + filler to 4 KiB (≥ 4096 B solo); fsync 1 per WAL batch (2 across a segment boundary).
    - Update in place (Table::update + confirm, need <= gap): pages Hᵣ + 1 + ∑{j∈Δ∩U} Hⱼ + 2 ∑{j∈Δ} Hⱼ (2 × descent per changed index); 16 KiB copies 4i (+1 if COMPACT needed; +1 per leaf relay; +1/page at writeback); CRC32C 1 + 2m (+1 if COMPACT) WAL records + 1 filler; heap allocations: full row clone + key Vecs for all k indexes (even unchanged!) + Group::sized(bytes + pins*16320) + change::encode Vecs; log bytes Hot UPDATE + m (INSERT + 48 B REMOVE) (+40 B COMPACT) + 16320i + 4 KiB pad; fsync 1 per WAL batch.
    - Commit (Wal::flush batch): pages 0; copies 0 (1 copy of batch pieces ≤ 1 MiB into AlignedBuf); CRC32C 1 per record in batch + 1 filler (≤ 4,112 B); heap allocations 1 checkpoints Vec (if a checkpoint is in the batch); log bytes: batch padded to a 4 KiB multiple; fsync 1 per touched segment.
  • Repeated damage checks on every operation: Table::has_schema walks all C column headers on every read/write of an already-cached page (crates/storage/src/table.rs:447-486); hot::accepts_all plans (and on compaction
  copies and applies to a 16 KiB scratch buffer) right before hot::apply re-plans the identical record (crates/storage/src/table.rs:978-982,
  crates/hot/src/page.rs:696-742); B+tree leaf writes run Node::open + search 3–4 times and O(n) fits twice (crates/btree/src/tree.rs:236-314,
  crates/btree/src/node.rs:617-633); mapping::counters scans 16,272 zero bytes twice (32,544 B) on every page allocation (crates/buffer/src/mapping.rs:91-103,
  crates/buffer/src/mapping.rs:193); System::read allocates and zero-checks ~16 KiB on every tables() / create_table() (crates/storage/src/system.rs:119-125).
  • Suggested fix: Size Group to actual bytes (reserving image bytes lazily only when lsn <= image_from), stream change::encode directly into Group, validate cached page headers once per load, and reuse leaf pins from conflict.

  F6 — Cancelled timers linger in SimEnv and UringRuntime, and dropping unclosed Database handles leaks tasks/FDs

  • Severity: Low (Q12)
  • Location: crates/sys/src/sim/runtime.rs:204-210, crates/sys/src/sim/runtime.rs:308-338,
  crates/sys/src/uring/mod.rs:447-461, crates/storage/src/store.rs:131-132, crates/storage/src/store.rs:210,
  crates/buffer/src/pool.rs:1065-1068, crates/wal/src/writer.rs:633-637
  • Scenario: When Database::close is called (including after I/O errors), Store::close stops the checkpointer and awaits pool.close(), wal.close(), and disk.close(file) before propagating ?
  (crates/storage/src/store.rs:269-284). However: (1) all 11 background tasks (8 pool writers, 2 WAL tasks, 1 checkpointer) hold strong Rcs to Pool/Wal/Shared, so dropping Database without .close().await leaks all
  tasks, FDs, and reservations until executor teardown; (2) sim::runtime::Sleep has no Drop cancellation, leaving stale TimerEntrys in Core::timers whenever checkpointer::wait wakes early; and (3) UringRuntime::fire_timers only pops !alive timers from the min-heap
  root, so short active timers (e.g. 20 ms sleeps in columnite-bench) trap cancelled 5-minute timers deeper in the heap until deadline.
  • Evidence: Code traces above and database::tests::close_after_io_error_releases_budget_and_handles.
  • Suggested fix: Hold Weak references inside background tasks so Drop of the outer handle triggers shutdown; add an alive flag / generational slab for SimEnv timers and compact dead timers periodically in UringRuntime.
  ──────
  3. Answers
  • Q11: yes — Quadratic/superlinear paths exist in verify's O(slots * PAGE_SIZE) checksum-mismatch scan (crates/storage/src/verify.rs:114-118, crates/buffer/src/page.rs:363-375), System's O(r²) root check / O(T³) table creation & redo (crates/storage/src/system.
  rs:165-189, 232), WAL opening's O(k²S) shrink_to_fit + reserve_exact loop (crates/wal/src/open.rs:168-169, 365), and WAL look-ahead / dump_wal's O(segment * MAX_RECORD) scan (crates/wal/src/scan.rs:426-438, tools/columnitectl/src/wal.rs:52-66); hot-path bounds and
  per-op damage checks are detailed in F5 (crates/storage/src/table.rs:478-486, 962-982, crates/buffer/src/pool.rs:582, crates/buffer/src/mapping.rs:91-103).
  • Q12: yes — Memory can grow beyond the configured budget (and Pool starves Wal on a shared Limit::Bytes budget, crates/storage/src/store.rs:160-178, crates/buffer/src/pool.rs:308-337) via unbudgeted per-table Bits up to 131.9 MiB/table (crates/storage/src/table.
  rs:349, 469, crates/storage/src/check.rs:48-50), Pool::close retaining frames while any Table clone lives (crates/buffer/src/pool.rs:786-806), check's Unlimited budget / 4.22 GiB verify map / uncounted zero-blocks & dummy handles (tools/columnitectl/src/check.
  rs:88, crates/storage/src/verify.rs:265, tools/columnitectl/src/check/overlay.rs:236-260), and SimDisk never freeing unlinked inodes or handles (crates/sys/src/sim/disk.rs:392-395, 1095-1104); FDs and tasks release on explicit close() after errors
  (crates/storage/src/store.rs:269-284), whereas cancelled timers linger in heaps (crates/sys/src/sim/runtime.rs:308-338, crates/sys/src/uring/mod.rs:447-461) and dropping Database without close() leaks strong-Rc tasks.
  • Q13: no — Neither columnite-bench nor crates/*/benches measures all P1-D13/gate metrics on server code (only crates/base/benches/base.rs:16-57 exists; columnite-server is a stub at crates/server/src/lib.rs:58-77; columnite-bench uses Limit::Unlimited at
  testing/bench/engine/src/lib.rs:170, has zero page-miss metrics, warms cache via full scan before unconfirmed scan_index leaf-cloning lookups at testing/bench/engine/src/lib.rs:304-365, and reads VmRSS instead of cgroup memory at testing/bench/engine/src/lib.
  rs:436-445), and yes, both commit (0 commits when end elapses before client poll, testing/bench/engine/src/lib.rs:378-386) and empty (missing /proc/self/status, testing/bench/engine/src/lib.rs:436) can report success without doing their work.
  ──────
  4. Tests
  1. database::tests::pool_growth_starves_shared_wal_budget (crates/storage/src/database/tests.rs)
      • Tries: Opens a populated DB under a bounded Limit::Bytes budget with room for Wal fixed memory + 256 pool frames (max_frames = 512), runs a read-only scan, then attempts a 1-row insert and db.checkpoint().
      • Mutation: Fails on unchanged code (no mutation needed).
      • Output (cargo test -p columnite-storage pool_growth_starves_shared_wal_budget, exit code 101):
        Pool greedily consumed shared MemoryBudget (8626176 B), starving writes and checkpoints:
        insert=Err(Store(Pages(Log(OutOfMemory(OutOfBudget { budget: "bounded", requested: 53368, limit: 8626176, used: 8626176 })))))
        checkpoint=Err(Store(Log(OutOfMemory(OutOfBudget { budget: "bounded", requested: 12328, limit: 8626176, used: 8626176 }))))
      test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 114 filtered out; finished in 1.05s
  2. database::tests::pool_close_retains_frame_reservations_while_table_handle_lives (crates/storage/src/database/tests.rs)
      • Tries: Inserts 1 row under a Limit::Bytes budget, keeps a Table clone across db.close().await, and checks budget.used() == 0 immediately after close() finishes.
      • Mutation: Fails on unchanged code (no mutation needed).
      • Output (cargo test -p columnite-storage pool_close_retains_frame_reservations_while_table_handle_lives, exit code 101):
        assertion `left == right` failed: Pool::close retained 2097152 B of frames/reservations after db.close() finished
          left: 2097152
         right: 0
      test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 115 filtered out; finished in 0.01s
  3. database::tests::close_after_io_error_releases_budget_and_handles (crates/storage/src/database/tests.rs)
      • Tries: Triggers a fatal WAL fsync IO_ERROR, keeps a Wal handle across db.close().await, verifies budget.used() == 0 and clean reopening under the bounded budget.
      • Unchanged run (exit code 0): test database::tests::close_after_io_error_releases_budget_and_handles ... ok
      • Mutation (reverted): crates/wal/src/writer.rs:489: state.memory.shrink(state.memory.size()); → if state.error.is_none() { state.memory.shrink(state.memory.size()); }
      • Mutated run (exit code 101):
        assertion `left == right` failed: MemoryBudget leaked 4501656 bytes after close() while a Wal handle lived
          left: 4501656
         right: 0
      test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 114 filtered out; finished in 0.04s
  4. verify::tests::single_checksum_error_scans_all_file_slots_and_detects_tail_misdirect (crates/storage/src/verify/tests.rs)
      • Tries: Sparsely extends pages/main.db to 2,048 slots, verifies sealed_for identifies a misdirected write from tail_slot = 2047 and exercises full-file CRC32C scanning on a 1-bit flip.
      • Unchanged run (exit code 0): test verify::tests::single_checksum_error_scans_all_file_slots_and_detects_tail_misdirect ... ok
      • Mutation (reverted): crates/storage/src/verify.rs:115: let others = (1..slots) → let others = (1..slots - 1)
      • Mutated run (exit code 101):
        expected misdirected tail slot 2047, got: pages/main.db: page 9223372036854775808: slot 1: checksum mismatch: stored 0x57c5e8a3, computed 0xbfc23cda
        test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 114 filtered out; finished in 2.02s
  5. tests::commit_and_empty_report_success_without_doing_their_work (testing/bench/engine/src/lib.rs)
      • Tries: Runs columnite-bench empty on SimEnv (no /proc/self/status) and columnite-bench commit --clients 1 --seconds 1 with max_step_ns: 2_000_000_000, asserting neither silently returns Ok without doing its measurement/commits.
      • Mutation: Fails on unchanged code (no mutation needed).
      • Output (cargo test -p columnite-bench commit_and_empty_report_success_without_doing_their_work, exit code 101):
        benchmark commands reported Ok without doing their work:
        --- commit ---
        clients: 1
        commits: 0
        commits_per_second: 0
        ...
        --- empty ---
        open_seconds: 0.017
        close_seconds: 0.001
        test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 3 filtered out; finished in 1.31s
  ──────
  5. Limits
  • Linux io_uring and empirical cgroup/RSS numbers: I could not run docker/test.sh or empirically measure Linux io_uring throughput, VmRSS, or cgroup anon + shmem + kernel memory of an empty database because the Docker daemon was not running on this macOS host
  (ERROR: Cannot connect to the Docker daemon). Empty-engine memory bounds above are derived statically from reservation/allocation traces; whether glibc mmap keeps untouched LogBuffer virtual capacity (~32.2 MiB) unbacked in physical RSS on Linux could not be
  verified empirically here.
  • ADR 0018 cloud rig: Out of scope per the brief (docs/review/phase-1/milestone.md:43-44); testing/bench/bench.py and testing/bench/gcp/startup.sh were audited statically only.
  • Rule 1 confirmation: Confirmed. I did not read docs/review/reports/, docs/review/audits/, commit messages, or git history (git log, git show, git blame) at any point before or during the writing of these findings.
  Full Test git diff
diff --git a/crates/storage/src/database/tests.rs b/crates/storage/src/database/tests.rs
index ce23c2a..821d721 100644
--- a/crates/storage/src/database/tests.rs
+++ b/crates/storage/src/database/tests.rs
@@ -1549,3 +1549,172 @@ fn worst_case_move_concurrent_unique_and_crash_after_add_page() {
     })
     .unwrap();
 }
+
+#[test]
+fn pool_growth_starves_shared_wal_budget() {
+    run(|e| async move {
+        // Populate ~200 hot pages (> 1 chunk of 128 frames), checkpoint, and close cleanly.
+        let db = start(&e).await;
+        let table = db.create_table(schema()).await.unwrap();
+        let payload = "p".repeat(1500);
+        for n in 0..1900 {
+            insert(&table, &row(n, &payload, Some(f64::from(n))))
+                .await
+                .unwrap();
+        }
+        db.checkpoint().await.unwrap();
+        drop(table);
+        db.close().await.unwrap();
+
+        // Measure the WAL's resting reservation (`fixed`) on a clean open, then set a real
+        // `Limit::Bytes` budget with room for `fixed` + 2 chunks (256 frames = 4 MiB) of cache,
+        // while `max_frames` allows up to 512 frames.
+        let probe_budget = MemoryBudget::root("probe", Limit::Unlimited);
+        let probe = Database::open(
+            e.clone(),
+            Config {
+                budget: probe_budget.clone(),
+                ..config()
+            },
+        )
+        .await
+        .unwrap();
+        // `prepare` pinned `SYSTEM_ROOT`, allocating `MAX_PINS` frames (`config().max_frames`).
+        let chunk_bytes = 128 * PAGE_SIZE;
+        let wal_fixed = probe_budget.used() - MAX_PINS * PAGE_SIZE;
+        probe.close().await.unwrap();
+        assert_eq!(probe_budget.used(), 0);
+
+        let limit = wal_fixed + 2 * chunk_bytes;
+        let budget = MemoryBudget::root("bounded", Limit::Bytes(limit));
+        let db = Database::open(
+            e.clone(),
+            Config {
+                budget: budget.clone(),
+                max_frames: 512,
+                checkpoints: crate::store::Checkpoints::OFF,
+                ..config()
+            },
+        )
+        .await
+        .unwrap();
+        let table = db.table(TableId::new(1), &schema()).await.unwrap();
+
+        // A read-only table scan warms 256 frames (4 MiB) of clean, evictable cache pages,
+        // consuming the shared budget down to 0 bytes remaining.
+        assert_eq!(rows(&table).await.len(), 1900);
+        assert_eq!(budget.used(), limit);
+
+        // Even with 4 MiB of clean evictable cache frames in `Pool`, `Wal::credit` and
+        // `Database::checkpoint` must still succeed rather than failing permanently with 53200.
+        let ins_res = insert(&table, &row(99_999, "after_scan", None)).await;
+        let ckpt_res = db.checkpoint().await;
+        drop(table);
+        let _ = db.close().await;
+
+        assert!(
+            ins_res.is_ok() && ckpt_res.is_ok(),
+            "Pool greedily consumed shared MemoryBudget ({limit} B), starving writes and checkpoints:\n\
+             insert={ins_res:?}\ncheckpoint={ckpt_res:?}"
+        );
+    });
+}
+
+#[test]
+fn close_after_io_error_releases_budget_and_handles() {
+    use columnite_sys::sim::DiskFaults;
+
+    run(|e| async move {
+        let budget = MemoryBudget::root("bounded_close", Limit::Bytes(32 << 20));
+        create(e.clone(), Geometry::new(1 << 20).unwrap(), &budget)
+            .await
+            .unwrap();
+        let db = Database::open(
+            e.clone(),
+            Config {
+                budget: budget.clone(),
+                max_frames: 256,
+                ..config()
+            },
+        )
+        .await
+        .unwrap();
+        let table = db.create_table(schema()).await.unwrap();
+        for n in 0..20 {
+            insert(&table, &row(n, "ok", None)).await.unwrap();
+        }
+        assert!(budget.used() > 0);
+
+        // Inject guaranteed fsync failure so the WAL flusher stops the engine with IO_ERROR.
+        e.sim_disk().set_faults(DiskFaults {
+            fsync_error_ppm: 1_000_000,
+            ..DiskFaults::default()
+        });
+        let wal = db.store().wal().clone();
+        let err = insert(&table, &row(99, "boom", None)).await.unwrap_err();
+        assert_eq!(err.sqlstate(), SqlState::IO_ERROR, "{err}");
+        drop(table);
+
+        // Keep a cloned `Wal` handle alive across `db.close()`: `Wal::close` must explicitly
+        // release its reservation and buffers even on an error path, and all files must close.
+        e.sim_disk().set_faults(DiskFaults::default());
+        let close_err = db.close().await.unwrap_err();
+        assert_eq!(close_err.sqlstate(), SqlState::IO_ERROR, "{close_err}");
+        assert_eq!(
+            budget.used(),
+            0,
+            "MemoryBudget leaked {} bytes after close() while a Wal handle lived",
+            budget.used()
+        );
+        drop(wal);
+
+        // Reopening under the same bounded budget must succeed cleanly with the 20 durable rows.
+        let reopened = Database::open(
+            e.clone(),
+            Config {
+                budget: budget.clone(),
+                max_frames: 256,
+                ..config()
+            },
+        )
+        .await
+        .unwrap();
+        let table = reopened.table(TableId::new(1), &schema()).await.unwrap();
+        assert!(rows(&table).await.len() >= 20);
+        drop(table);
+        reopened.close().await.unwrap();
+        assert_eq!(budget.used(), 0);
+    });
+}
+
+#[test]
+fn pool_close_retains_frame_reservations_while_table_handle_lives() {
+    run(|e| async move {
+        let budget = MemoryBudget::root("pool_close", Limit::Bytes(32 << 20));
+        create(e.clone(), Geometry::new(1 << 20).unwrap(), &budget)
+            .await
+            .unwrap();
+        let db = Database::open(
+            e.clone(),
+            Config {
+                budget: budget.clone(),
+                max_frames: 128,
+                ..config()
+            },
+        )
+        .await
+        .unwrap();
+        let table = db.create_table(schema()).await.unwrap();
+        insert(&table, &row(1, "held", None)).await.unwrap();
+
+        // A concurrent client task still holding a `Table` clone after `db.close()` completes
+        // receives `ADMIN_SHUTDOWN`, yet `Pool::close` never clears `state.frames` or `state.memory`.
+        db.close().await.unwrap();
+        let used_after_close = budget.used();
+        drop(table);
+        assert_eq!(
+            used_after_close, 0,
+            "Pool::close retained {used_after_close} B of frames/reservations after db.close() finished"
+        );
+    });
+}
diff --git a/crates/storage/src/verify/tests.rs b/crates/storage/src/verify/tests.rs
index 454da73..390bd0a 100644
--- a/crates/storage/src/verify/tests.rs
+++ b/crates/storage/src/verify/tests.rs
@@ -535,3 +535,52 @@ fn an_empty_index_with_live_rows_is_rejected() {
         assert_eq!(error, fault(index_root, problem));
     });
 }
+
+#[test]
+fn single_checksum_error_scans_all_file_slots_and_detects_tail_misdirect() {
+    run(|e| async move {
+        let (id, end) = closed(&e).await;
+        let codec = PageCodec::new(id);
+        let tail_slot = 2047_u64;
+
+        // Grow `pages/main.db` sparsely to 2,048 slots (32 MiB logical length).
+        let file = e.disk().open(PAGE_FILE).await.unwrap();
+        e.disk()
+            .set_len(file, (tail_slot + 1) * PAGE_SIZE as u64)
+            .await
+            .unwrap();
+        e.disk().close(file).await.unwrap();
+
+        // 1. A page sealed for the very last slot (`tail_slot`) but misplaced into slot 1
+        //    must be identified by `sealed_for` as written for `tail_slot`.
+        let intact_space = read(&e, 1).await;
+        let mut misdirected = intact_space.clone();
+        codec.seal(Slot::new(tail_slot).unwrap(), &mut misdirected);
+        write(&e, 1, &misdirected).await;
+        let err = verify(&e, id, end).await.unwrap_err();
+        assert!(
+            err.to_string()
+                .contains(&format!("it was written for slot {tail_slot}")),
+            "expected misdirected tail slot {tail_slot}, got: {err}"
+        );
+
+        // 2. Flipping 1 bit in slot 1 forces `Reader::read` -> `sealed_for` to run `tail_slot`
+        //    full-page (16 KiB) CRC32C passes before reporting a checksum mismatch.
+        let mut rotten = intact_space.clone();
+        rotten[512] ^= 0x01;
+        write(&e, 1, &rotten).await;
+        let err = verify(&e, id, end).await.unwrap_err();
+        assert!(err.to_string().contains("checksum mismatch"), "{err}");
+
+        // Restore slot 1 and shrink back to `next_slot` so intact verification succeeds.
+        let (_, next_slot) = counters(Page::from_bytes(&intact_space).unwrap()).unwrap();
+        write(&e, 1, &intact_space).await;
+        let file = e.disk().open(PAGE_FILE).await.unwrap();
+        e.disk()
+            .set_len(file, next_slot * PAGE_SIZE as u64)
+            .await
+            .unwrap();
+        e.disk().close(file).await.unwrap();
+        assert_eq!(verify(&e, id, end).await.unwrap().tables.rows, 3000);
+    });
+}
diff --git a/testing/bench/engine/src/lib.rs b/testing/bench/engine/src/lib.rs
index 76ddc6c..749f9e4 100644
--- a/testing/bench/engine/src/lib.rs
+++ b/testing/bench/engine/src/lib.rs
@@ -503,4 +503,39 @@ mod tests {
         let report = env.block_on(run(env.clone(), options("empty d").unwrap()));
         assert!(report.unwrap().unwrap().contains("open_seconds: "));
     }
+
+    #[test]
+    fn commit_and_empty_report_success_without_doing_their_work() {
+        // 1. `empty` is meant to measure the memory of an empty database (P1-D13 / P1-A23),
+        //    yet succeeds with zero memory fields whenever `/proc/self/status` is unavailable.
+        let sim = SimEnv::new(1, SimConfig::default());
+        let empty_report = sim
+            .block_on(run(sim.clone(), options("empty d_empty").unwrap()))
+            .unwrap()
+            .unwrap();
+
+        // 2. `commit` computes `end = start + seconds` before spawning client tasks; if
+        //    scheduling/startup takes >= `seconds` before a client task is polled, the loop
+        //    executes 0 iterations and `commit` still returns `Ok` with `commits: 0`.
+        let delayed = SimEnv::new(
+            1,
+            SimConfig {
+                max_step_ns: 2_000_000_000,
+                ..SimConfig::default()
+            },
+        );
+        let commit_report = delayed
+            .block_on(run(
+                delayed.clone(),
+                options("commit d_commit --clients 1 --seconds 1").unwrap(),
+            ))
+            .unwrap()
+            .unwrap();
+
+        assert!(
+            !commit_report.contains("\ncommits: 0\n") && empty_report.contains("rss_kib:"),
+            "benchmark commands reported Ok without doing their work:\n\
+             --- commit ---\n{commit_report}--- empty ---\n{empty_report}"
+        );
+    }
 }
````

## Disposition

Three of the reviewer's five tests failed on `phase1-close` (`d707737`) as reported; the fourth failed because
broad review B1 had already bounded the search it exercised; the fifth passed, as reported. The fixes are in
`054194d`; P1-A22 states the decisions under "Broad review B2", after an EGM review (design, inventive catalyst,
zoom-out, codebase details), and P1-D13 now says that the empty-engine target is resident memory.

| Finding | Outcome | Commit |
| --- | --- | --- |
| F1 the pool starves the log of the shared budget | Fixed: the log reserves its buffers and the most its credit can grant when it opens. Beyond the report, after the design review: the replay of the opening reserves the largest group when it starts, since redo lets the pool grow and a bounded database could not restart. | `054194d` |
| F2 memory beyond the budget | `Pool::close` gives the pages' memory back once no permit is left, and a closed pool gives no cached pin (fixed). The per-table bitmap was removed in broad review B1. `check-config` reads at most 64 KiB (fixed). Documented: `verify`'s map of page IDs, the overlay's zero blocks, SimDisk keeping removed files. | `054194d` |
| F3 the benchmarks | Fixed: `commit` makes at least one commit per client and fails on none; `empty` fails where the process memory cannot be read; checked keys; lookups on a cold pool with confirmed reads and a count of the pool's misses; a bounded budget. Deferred: Criterion benches beyond pure functions (the gate measures through `columnite-bench`); the server is a Phase 0 stub by plan. | `054194d` |
| F4 superlinear paths | Documented with their bounds: `sealed_for` after a checksum failure (offline, damage only; an exact solve by CRC linearity is a Phase 3 item), the system root's O(r²) check (r ≤ about 2,000), the look-ahead on crafted segments (time only), `Kept` (bytes ≤ log buffer). | — |
| F5 allocations and repeated checks per operation | Documented: groups are sized for the worst case on purpose (review 3B: appending never reallocates); the CPU costs per operation are Phase 3 work. | — |
| F6 timers and unclosed handles | Documented: dropped timers wait for their deadline; `close` is part of the contract. | — |

The reviewer's tests are kept (`8034b9c`), adapted: the bench test runs inside the test module and accepts that
`empty` fails outside Linux; the budget test probes with the frames of the bounded opening and lets it open; the
`verify` test misplaces the mapping's root, below the next slot. An earlier reviewer's test of a strict budget
(broad review B1) gets 16 MiB, since the opening now reserves the log's credit and the replay of a group.
