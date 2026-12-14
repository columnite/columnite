# Phase 1 broad review, lens A, part 2 (opening, redo, checking, simulator), commit 55edbfc

- **Reviewer:** Gemini 4 Carbon, high effort, run by the maintainer (`agy`)
- **Author model:** Claude Opus 5.5
- **Brief:** [milestone.md](../phase-1/milestone.md), lens A, part 2
- **Verdict:** reject. All findings were checked; what was done with each is under
  [Disposition](#disposition).

The report follows as pasted from the terminal, which wrapped its lines; the links to files were shortened to
repository paths, and the `git diff` of the reviewer's tests, which the report printed, follows it as the
reviewer left it in the checkout. Spaces at line ends were removed.

````text
 Phase 1 Code Review — Lens A, Part 2 (Opening, Redo, Checking, Simulator)

  1. Verdict
  reject
  Four blocking defects were confirmed with failing tests on the unchanged code across Questions 5, 6, and 7:
  1. Q5 & Q6 (Blocking): Redo accepts RM_HOT and RM_BTREE records (and Base::Image RM_SYSTEM::ADD records) on foreign reserved pages and slots—such as mapping::SPACE (Slot(1)) and mapping::node (Slot(2))—overwriting the Space or Mapping page with a foreign page type;
  Database::open, table reads, and Database::checkpoint then succeed and flush the corruption to disk while columnitectl check (storage::verify) rejects the database with XX001. In addition, store::redo silently skips non-empty RM_LOG KIND_CHECKPOINT bodies.
  2. Q6 (Blocking): columnitectl check (storage::check and HotPage) reports status: ok (exit 0) on tables with 0-column HotRow pages or inconsistent (schema_version, columns) across HotRow pages of the same table, which the server refuses under every possible Schema
  (TableError::Schema / XX001).
  3. Q6 (Blocking): columnitectl check echoes the manifest's m.log.geometry into store::Config instead of enforcing the server's fixed 64 MiB Geometry::DEFAULT, reporting status: ok (exit 0) on non-64 MiB databases that the server refuses to open (0A000).
  4. Q7 (Blocking): StateCheck::Skip in oracle::expect and table::World::explain persists across subsequent fault-free openings after any misdirected/dropped/lost write on pages/main.db and excuses arbitrary Trouble::Wrong invariant violations (fabricated non-prefix
  rows, duplicate unique keys, reused RowIds), leaving P1-D12's "misdirected write: never returned as data" claim and multi-table / columnitectl check defects unseen across all simulator scenarios.
  ──────
  2. Findings
  Finding 1 (Blocking — Q5, Q6): Redo accepts foreign RM records on Space/Mapping/System pages and reserved slots, and silently skips non-empty KIND_CHECKPOINT bodies
  • Locations:
      • crates/buffer/src/pool.rs:1113-1121, 1164-1196
      • crates/hot/src/page.rs:818-858
      • crates/btree/src/node.rs:561-610
      • crates/storage/src/system.rs:117-153
      • crates/storage/src/store.rs:288-302
  • Severity: Blocking (brief lines 129–130: "a record in 5 that is silently skipped or accepted on a foreign page"; Q6 server/check verdict divergence).
  • Concrete scenario:
      1. During recovery, the pool starts empty (crates/buffer/src/pool.rs:1035-1039). When a WAL record after R carries Base::Empty or Base::Image, Pool::redo calls permit.create(id, slot) (crates/buffer/src/pool.rs:1119) without reading slot from pages/main.db.
      2. Neither hot::plan_init (crates/hot/src/page.rs:822-837) nor btree::node::rebuild (crates/btree/src/node.rs:579-609) validates page.page_id() when page_type().is_none(). Thus (RM_HOT, INIT, Base::Empty) or (RM_BTREE, REBUILD, Base::Empty) targeting
      (mapping::SPACE, Slot(1)), (mapping::node(3, 0), Slot(2)), mapping::node(1|2, _), SYSTEM_ROOT (PageId(1)), or PageId(0) is accepted. Likewise, with Base::Image, Pool::redo_in checks only PageHeader::read_from and found.page_id() == id (crates/buffer/src/pool.
      rs:1180-1184), and System::read omits page.page_id() == SYSTEM_ROOT (crates/storage/src/system.rs:117-123), so Base::Image records of RM_HOT, RM_BTREE, or RM_SYSTEM::ADD stamped with SPACE or a mapping node ID—or targeting reserved Slot(1)/Slot(2) for any
      PageId—are accepted and overwrite those slots.
      3. After (RM_HOT, INIT, Base::Empty) on (SPACE, Slot(1)), Database::open succeeds (Database::prepare only reads SYSTEM_ROOT via mapping Slot(2)), table reads/scans succeed, and Database::checkpoint flushes the HotRow page permanently over Slot(1), whereas
      storage::verify / columnitectl check fails with XX001.
      4. Separately, docs/format/wal.md:94,104 and crates/wal/src/record.rs:45 require KIND_CHECKPOINT (RM_LOG, kind 2) to have an empty body in format 1 and delegate body checking to recovery, but store::redo skips every RM_LOG record unchecked
      (crates/storage/src/store.rs:296).
  • Evidence: Test database::tests::redo_rejects_foreign_rm_on_space_page_and_nonempty_checkpoint_record fails on unchanged code (nonempty_checkpoint_accepted=true, foreign_hot_on_space_accepted=true (served_rows=1, verify_corrupt=true)).
  • Suggested fix:
      • In Pool::redo_in (crates/buffer/src/pool.rs:1160-1192), enforce (id, slot) domain Partitioning before apply: id == SPACE iff slot == space_slot() and h.rm == RM_MAPPING; id == mapping::node(ROOT_LEVEL, 0) iff slot == root_slot() and h.rm == RM_MAPPING;
      parse_node(id).is_some() iff h.rm == RM_MAPPING and slot >= FIRST_SLOT; otherwise require (1..mapping::END).contains(&id.get()), slot >= FIRST_SLOT, and h.rm != RM_MAPPING.
      • Require (2..mapping::END).contains(&id.get()) in hot::plan_init/HotPage::open and btree::node::rebuild/Node::open, and page.page_id() == SYSTEM_ROOT in System::read.
      • In store::redo (crates/storage/src/store.rs:296), reject record.is_checkpoint() && !record.body().is_empty() with PoolError::Redo(record.start(), None).

  Finding 2 (Blocking — Q6): columnitectl check reports ok on 0-column and mixed-schema HotRow tables that the server refuses
  • Locations:
      • crates/hot/src/page.rs:204-216, 470-555
      • crates/storage/src/check.rs:113-134
      • crates/storage/src/table.rs:86-88, 410-416, 478-486
  • Severity: Blocking (brief line 130: "a database in 6 that check calls ok and the server refuses").
  • Concrete scenario:
      1. docs/format/hot.md:55, hot::plan_init (crates/hot/src/page.rs:835), and Schema::check (crates/storage/src/table.rs:87) require 1..=MAX_COLUMNS columns. Yet HotPage::open (crates/hot/src/page.rs:204) checks this.columns <= MAX_COLUMNS (permitting 0) and
      HotPage::problem (crates/hot/src/page.rs:470-555) checks self.capacity == 0 without checking self.columns == 0. columnitectl check exits 0 (status: ok), while Database::table refuses every Schema (TableError::Schema).
      2. Every HotRow page self-describes its schema_version (crates/hot/src/page.rs:228) and column directory (crates/hot/src/page.rs:256). In Phase 1 a table has a single immutable schema (Table::find_end checks the last page at crates/storage/src/table.rs:410-416;
      Table::read checks all other pages at crates/storage/src/table.rs:478-486, returning TableError::Damaged / XX001 on mismatch). storage::check::check (crates/storage/src/check.rs:113-134) validates each HotRow page in isolation without checking that all HotRow
      pages of a table agree on (schema_version, columns). No catalog is needed for intra-table consistency. If Page 1 has schema_version = 2 (or [Int4]) and the last page has schema_version = 1 (or [Int8]), columnitectl check exits 0 (status: ok), whereas the
      server cannot scan the table under any Schema (TableError::Schema or XX001).
  • Evidence: Test check::tests::check_rejects_zero_column_and_mixed_schema_hot_pages_that_server_refuses fails on unchanged code (columnitectl check exits 0 on both cases).
  • Suggested fix: Require (1..=MAX_COLUMNS).contains(&this.columns) in HotPage::open (crates/hot/src/page.rs:204), and in storage::check::check_table (crates/storage/src/check.rs:113-134) record the first HotRow page's (schema_version, columns) and return
  Stopped::Fault if any subsequent HotRow page of the same table differs.

  Finding 3 (Blocking — Q6): columnitectl check bypasses the server's 64 MiB WAL segment-size requirement
  • Locations:
      • tools/columnitectl/src/check.rs:78-86
      • crates/storage/src/manifests.rs:546-549
      • testing/bench/engine/src/lib.rs:169
  • Severity: Blocking (brief line 130).
  • Concrete scenario: Real databases fix WAL segment size at 64 MiB (Geometry::DEFAULT; docs/design/05-phase-1-decisions.md:459-460, docs/format/manifest.md:92), and Manifests::open rejects any other size with ManifestError::SegmentSize (0A000,
  crates/storage/src/manifests.rs:546-549). However, columnitectl::check::check_with pre-reads m from disk and passes geometry: m.log.geometry into store::Config (tools/columnitectl/src/check.rs:82), neutralizing current.log.geometry != geometry. Any non-64 MiB
  database (e.g., 1 MiB) passes columnitectl check with status: ok (exit 0) while the server refuses to open it (0A000).
  • Evidence: Test check::tests::check_rejects_non_default_wal_segment_size_that_server_refuses fails on unchanged code.
  • Suggested fix: Pass geometry: Geometry::DEFAULT in production columnitectl::check::check (tools/columnitectl/src/check.rs:64,82), exposing a #[cfg(test)] check_with_geometry helper for fast 1 MiB unit tests.

  Finding 4 (Blocking — Q7): Simulator oracle StateCheck::Skip and scenario coverage leave claimed bug classes unseen
  • Locations:
      • testing/sim/src/oracle.rs:279-288
      • testing/sim/src/table.rs:378-381, 774-778, 817-821, 880-893, 947-970, 995
      • crates/sys/src/sim/disk.rs:816-848, 858-878
  • Severity: Blocking (brief line 132: "for 7, a bug class that the gate claims to cover and that no scenario can see").
  • Concrete scenario:
      1. storage is the only scenario among the six that enables misdirected_write_ppm (testing/sim/src/table.rs:889). Whenever MisdirectedWrite, LostWrite, or DroppedWrite hits pages/main.db, oracle::expect permanently elevates state to StateCheck::Skip—even after
      later successful openings (since is not checked at testing/sim/src/oracle.rs:279-282)—and World::explain (testing/sim/src/table.rs:378-381) converts every Trouble::Wrong(_) into Ok(()). Thus if an overwritten destination slot of a misdirected page write fails
      checksum/slot detection and returns garbage rows, duplicate unique keys, reused RowIds, or broken trees (violating P1-D12: "misdirected write: detected (XX001) or repaired by redo; never returned as data"), storage excuses it as Ok(()).
      2. No scenario in testing/sim ever creates more than one table (testing/sim/src/table.rs:775-778 uses db.tables().first()), runs columnitectl::check or OverlayEnv, runs storage::verify on a crashed directory or against the post-open Lsn (testing/sim/src/table.
      rs:947-960 runs verify only in fault-free final rounds after db.checkpoint(), sampling wal.insert_position() post-checkpoint), injects cross-file misdirected writes in storage (misdirect_within at crates/sys/src/sim/disk.rs:858 is intra-file only), or injects
      BitRot outside SimDisk::crash() (crates/sys/src/sim/disk.rs:816-848).
  • Evidence: Test table::tests::explain_rejects_invariant_violations_after_misdirected_page_write fails on unchanged code.
  • Suggested fix: Separate overwritten-target detection from stale-source tolerance in SimDisk/table: track sectors overwritten by misdirection separately from un-updated source sectors so World::explain never excuses structural/uniqueness/RowId/corrupt-value
  violations on overwritten slots; add a multi-table workload to table/storage, invoke verify against post-open insert_position() before checkpoint(), and arm SimDisk::misdirect_write across files in storage.

  Finding 5 (Non-blocking — Q6): Additional columnitectl check vs server divergences on directory entries, mixed manifest errors, and lazy AheadOfLog checks
  • Locations:
      • tools/columnitectl/src/check/overlay.rs:120-158
      • tools/columnitectl/src/check.rs:124-149, 163
      • crates/storage/src/manifests.rs:416-443, 517-525
      • crates/buffer/src/pool.rs:976-990
  • Severity: Non-blocking follow-up (reverse direction or exit-code classification mismatch).
  • Concrete scenario:
      1. OverlayEnv::new eagerly symlink_metadata-checks and opens every file in "", "wal", and "pages" (tools/columnitectl/src/check/overlay.rs:120-158), failing with exit 1 (CheckError::Unable) if an unrelated symlink, FIFO/socket, or unreadable (0000) scratch
      file sits in the root directory, whereas Database::open ignores unknown names in "" and "wal" (crates/storage/src/manifests.rs:416-443, crates/wal/src/files.rs:135-152) and opens normally.
      2. If MANIFEST.a has a refused XX001 error (e.g., CopyError::PageSize(8192)) and MANIFEST.b has CopyError::UnknownFormat(2) (0A000), Manifests::open checks .a first and refuses with XX001 (crates/storage/src/manifests.rs:517-525), whereas check::manifest()
      pushes .a to damaged and aborts on .b with exit 1 (Unable) instead of exit 3 (tools/columnitectl/src/check.rs:135-140).
      3. check compares every slot's page_lsn against post-open wal.insert_position() (tools/columnitectl/src/check.rs:99,163, exit 3), whereas Pool::read checks page_lsn <= wal.insert_position() lazily when a page is loaded (crates/buffer/src/pool.rs:978); if
      writes advance the server's log past a corrupt untouched page's future page_lsn before that page is first read, the server later serves it without error (noted as deferred to Phase 3 in docs/design/05-phase-1-decisions.md:1751-1753).
  • Evidence: Code trace across the cited locations.
  • Suggested fix: Restrict OverlayEnv::new file opens to names the engine accesses (or defer opening to Overlay::open), mirror Manifests::open copy-refusal precedence in check::manifest(), and freeze open_end in Pool for pages not written since opening.
  ──────
  3. Answers
  • Q4: yes — within Phase 1's documented scope (excluding silent loss of the entire final WAL batch or post-fsync page-file lost writes), UringRuntime holds an flock-locked directory fd inside the io_uring ring until kernel I/O drains (crates/sys/src/uring/mod.
  rs:310,643-711), Manifests::open syncs directories, validates/repairs both copies with rewrite+fsync+read-back (crates/storage/src/manifests.rs:324-344,546-662), Opening::start verifies anchor (R,M,C), runs 8-byte look-ahead, rewrites [max(durable,M),E) to defeat
  Linux errseq, and fsyncs a nonced OPEN record verified on pass 2 (crates/wal/src/open.rs:222-286,371-458; crates/wal/src/scan.rs:353-358,426-438), Pool::start redoes from image_from=anchor.redo marking frames dirty (crates/buffer/src/pool.rs:1044,1177-1196), and
  Database::prepare idempotently creates/verifies SYSTEM_ROOT durably (crates/storage/src/database.rs:83-108).
  • Q5: no (deterministic: yes; never a silent skip: no; foreign-page acceptance possible: yes [blocking]) — apply functions are pure over (Change, PageMut), but store::redo silently skips non-empty RM_LOG KIND_CHECKPOINT bodies (crates/storage/src/store.rs:296) and
  Pool::redo + hot::plan_init / btree::node::rebuild / System::read accept RM_HOT, RM_BTREE, and Base::Image RM_SYSTEM records on SPACE (Slot(1)), Mapping pages (Slot(2)), SYSTEM_ROOT, and PageId(0) (crates/buffer/src/pool.rs:1119,1164-1192; crates/hot/src/page.
  rs:818-858; crates/btree/src/node.rs:561-610; crates/storage/src/system.rs:117-153).
  • Q6: no (exact match: no; states exist where check reports ok and server refuses, and the reverse: yes [blocking]) — check reports status: ok (exit 0) on 0-column and mixed-schema HotRow tables (crates/hot/src/page.rs:204,470; crates/storage/src/check.rs:113-134)
  and on non-64 MiB WAL geometries (tools/columnitectl/src/check.rs:82), while the server opens and checkpoints a WAL with RM_HOT::INIT on (SPACE, Slot(1)) that check flags as damaged (crates/buffer/src/pool.rs:1119) and opens directories with unrelated symlinks
  that OverlayEnv::new refuses (tools/columnitectl/src/check/overlay.rs:120-158).
  • Q7: no (oracle leaves claimed bug classes unseen: yes [blocking]; simulated faults cover all P1-D12 real-disk claims: no; scenarios run exact server stack/config: no) — StateCheck::Skip persists after any page-file misdirected/lost/dropped write and
  World::explain excuses arbitrary Trouble::Wrong data/uniqueness violations (testing/sim/src/oracle.rs:279-282; testing/sim/src/table.rs:378-381), no scenario creates >1 table, runs columnitectl check/OverlayEnv, injects cross-file misdirection in storage, or
  injects BitRot outside crash() (testing/sim/src/table.rs:775-778,880-893,953-960; crates/sys/src/sim/disk.rs:816-878), and scenarios run SimEnv with 128 KiB–1 MiB segments (tree/pages/wal/manifest also bypass Database; testing/sim/src/table.rs:995;
  testing/sim/src/pages.rs:43,49).
  ──────
  4. Tests
  All commands were run from /Volumes/WD-Blue/Projects/columnite-p1-broad-a2. We also ran cargo run -q -p columnite-sim --profile sim -- storage --from 0 --seeds 10000 (storage: 10000 seeds from 0, 0 failed, exit code 0) and COLUMNITE_TARGET_VOLUME=columnite-target-
  review-broad-a2 sh docker/test.sh cargo nextest run -p columnite-sys -E 'test(uring)' (71 passed, exit code 0).

  1. check::tests::check_rejects_zero_column_and_mixed_schema_hot_pages_that_server_refuses (tools/columnitectl/src/check/tests.rs:973-1065)
  • What it tries: Builds (a) a multi-page table whose first HotRow page is resealed with schema_version = 2 while later pages remain schema_version = 1, and (b) a table whose HotRow page is resealed with columns = 0; proves Database on OverlayEnv refuses both under
  all schemas (TableError::Schema / XX001), then runs columnitectl check.
  • Mutation: None needed — fails on unchanged code (Finding 2).
  • Run output (cargo test -p columnitectl --lib check_rejects_zero_column_and_mixed_schema_hot_pages_that_server_refuses, exit code 101):
      left: (ExitCode(unix_exit_status(0)), ExitCode(unix_exit_status(0)))
     right: (ExitCode(unix_exit_status(3)), ExitCode(unix_exit_status(3)))
    test check::tests::check_rejects_zero_column_and_mixed_schema_hot_pages_that_server_refuses ... FAILED
    test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 49 filtered out; finished in 2.94s
  2. check::tests::check_rejects_non_default_wal_segment_size_that_server_refuses (tools/columnitectl/src/check/tests.rs:1067-1093)
  • What it tries: Verifies that Database::open with the server's fixed Geometry::DEFAULT (64 MiB) refuses a 1 MiB-segment directory with 0A000, then runs columnitectl check on the same directory.
  • Mutation: None needed — fails on unchanged code (Finding 3).
  • Run output (cargo test -p columnitectl --lib check_rejects_non_default_wal_segment_size_that_server_refuses, exit code 101):
      left: ExitCode(unix_exit_status(0))
     right: ExitCode(unix_exit_status(0))
    test check::tests::check_rejects_non_default_wal_segment_size_that_server_refuses ... FAILED
    test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 49 filtered out; finished in 2.87s
  3. database::tests::redo_rejects_foreign_rm_on_space_page_and_nonempty_checkpoint_record (crates/storage/src/database/tests.rs:1606-1697)
  • What it tries: Appends valid CRC-chained post-checkpoint WAL records: (1) RM_LOG KIND_CHECKPOINT with an 8-byte non-empty body, and (2) RM_HOT::INIT (Base::Empty) targeting (mapping::SPACE, Slot(1)); verifies whether Database::open rejects both with XX001, and
  checks whether Database::open, table scans, and Database::checkpoint succeed while storage::verify rejects the resulting file with XX001.
  • Mutation: None needed — fails on unchanged code (Finding 1).
  • Run output (cargo test -p columnite-storage --lib redo_rejects_foreign_rm_on_space_page_and_nonempty_checkpoint_record, exit code 101):
    thread 'database::tests::redo_rejects_foreign_rm_on_space_page_and_nonempty_checkpoint_record' panicked at crates/storage/src/database/tests.rs:1692:5:
    redo accepted forbidden records: nonempty_checkpoint_accepted=true, foreign_hot_on_space_accepted=true (served_rows=1, verify_corrupt=true)
    test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 113 filtered out; finished in 0.09s
  4. database::tests::crash_and_kill_at_every_io_of_recovery_preserves_acknowledged_rows (crates/storage/src/database/tests.rs:1765-1877)
  • What it tries: Runs inserts, checkpoint, moving updates, in-place update, delete, an fsync-failed unconfirmed batch (errseq page-cache state) + kill(), and corrupts MANIFEST.a; then interrupts Database::open at every I/O 1..=20 with both crash() and kill(),
  reopens cleanly, and verifies all acknowledged rows, monotonic RowIds, storage::check, and storage::verify.
  • Unchanged code run (cargo test -p columnite-storage --lib crash_and_kill_at_every_io_of_recovery_preserves_acknowledged_rows, exit code 0):
    test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 113 filtered out; finished in 2.37s
  • One-line mutation (reverted after run): In crates/wal/src/open.rs:375, changed rewrite(disk, &kept, segments, &mut io).await?; to if false { rewrite(disk, &kept, segments, &mut io).await?; }.
  • Mutated run output (exit code 101):
    thread 'database::tests::crash_and_kill_at_every_io_of_recovery_preserves_acknowledged_rows' panicked at crates/storage/src/database/tests.rs:1821:25:
    failed to open after interrupted recovery at I/O 19/20 (recovery_kill=false, first_open=false): the WAL is damaged at or after LSN 1331200: the record at LSN 1335296 shows that it was durable beyond that
    test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 113 filtered out; finished in 0.92s
  5. table::tests::explain_rejects_invariant_violations_after_misdirected_page_write (testing/sim/src/table.rs:1408-1451)
  • What it tries: Injects one misdirected write on pages/main.db followed by a crash and a successful opening (opened = 1), then checks whether World::explain rejects a duplicate-unique-key / corrupted-data violation (Trouble::Wrong) in a subsequent fault-free
  round (may_fail = false).
  • Mutation: None needed — fails on unchanged code (Finding 4).
  • Run output (cargo test -p columnite-sim --lib explain_rejects_invariant_violations_after_misdirected_page_write, exit code 101):
    thread 'table::tests::explain_rejects_invariant_violations_after_misdirected_page_write' panicked at testing/sim/src/table.rs:1447:9:
    World::explain excused duplicate unique key / corrupted data returned as Ok in a fault-free round: Ok(())
    test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 65 filtered out; finished in 0.01s
  ──────
  5. Limits
  • Physical power-loss / delayed block-device hardware behavior: While uring tests (71/71 in Docker Linux nextest, including io-wq SIGKILL lock retention) and deterministic SimDisk recovery sweeps were executed, physical NVMe/SSD power-cut behavior (controller
  write-cache lying, real dm-delay/dm-flakey block devices across XFS/ext4/btrfs mounts) could not be tested in a container without privileged kernel block-device mapper modules.
  • 10-million-seed gate & fuzz durations: We ran 10,000 seeds of storage locally (0 failures in 33s) rather than the full 10-million-seed cloud gate run, and did not run cargo +nightly fuzz campaigns (out of scope of Lens A part 2 vs Lens B part 1).
  • Catalog-dependent index key semantics in columnitectl check: Because Phase 1 stores no catalog or index expressions on disk, columnitectl check cannot verify whether secondary index key bytes match decoded HotRow column values (docs/design/05-phase-1-decisions.
  md:1690-1691); whether Phase 2 closes that gap could not be checked here.
  • Rule 1 confirmation: Confirmed. Before and while writing these findings, I read only the code, the brief (docs/review/phase-1/milestone.md), the prompt (docs/review/s4-review-prompt.md), and the design/format documents named by the brief (docs/design/02-
  architecture-and-rules.md, docs/design/03-phase-plan.md, docs/design/05-phase-1-decisions.md, docs/format/*.md). I did not read docs/review/reports/, docs/review/audits/, commit messages, or git history (git log, git show). Production code is unmodified and
  nothing was committed.
  Full Test git diff
diff --git a/crates/storage/src/database/tests.rs b/crates/storage/src/database/tests.rs
index ce23c2a..578b000 100644
--- a/crates/storage/src/database/tests.rs
+++ b/crates/storage/src/database/tests.rs
@@ -1549,3 +1549,328 @@ fn worst_case_move_concurrent_unique_and_crash_after_add_page() {
     })
     .unwrap();
 }
+
+async fn setup_with_appended_wal(
+    env: &SimEnv,
+    record_header: columnite_wal::record::RecordHeader,
+    record_body: Vec<u8>,
+) {
+    use columnite_sys::Disk;
+    use columnite_sys::buf::AlignedBuf;
+    use columnite_wal::record::{Seed, stamp};
+    use columnite_wal::segment::file_name;
+
+    let db = start(env).await;
+    let table = db.create_table(schema()).await.unwrap();
+    insert(&table, &row(1, "durable", Some(1.5))).await.unwrap();
+    db.checkpoint().await.unwrap();
+    drop(table);
+    db.close().await.unwrap();
+
+    let disk = env.disk();
+    let mut manifests = Vec::new();
+    for name in ["MANIFEST.a", "MANIFEST.b"] {
+        let mf = disk.open(name).await.unwrap();
+        let (n, mbuf) = disk.read_at(mf, 0, AlignedBuf::zeroed(4096)).await;
+        assert_eq!(n.unwrap(), 4096);
+        disk.close(mf).await.unwrap();
+        manifests.push(crate::manifest::Manifest::decode(&mbuf).unwrap());
+    }
+    let manifest = manifests.into_iter().max_by_key(|m| m.sequence).unwrap();
+    let (seg_no, offset) = manifest.log.geometry.locate(manifest.anchor.end);
+
+    let mut raw_rec = Vec::new();
+    record_header.append_to(&record_body, &mut raw_rec).unwrap();
+    stamp(
+        Seed::new(&manifest.log),
+        &mut raw_rec,
+        manifest.anchor.end,
+        manifest.anchor.crc,
+        manifest.anchor.end,
+    );
+
+    let wal_path = format!("wal/{}", file_name(seg_no));
+    let wf = disk.open(&wal_path).await.unwrap();
+    let seg_len = usize::try_from(disk.len(wf).await.unwrap()).unwrap();
+    let (rn, mut seg) = disk.read_at(wf, 0, AlignedBuf::zeroed(seg_len)).await;
+    assert_eq!(rn.unwrap(), seg_len);
+    // Replace the post-checkpoint block padding filler with our crafted record
+    // and zero the rest of the segment tail so WAL scan ends cleanly after it.
+    seg[offset..].fill(0);
+    seg[offset..offset + raw_rec.len()].copy_from_slice(&raw_rec);
+    let (wn, _) = disk.write_at(wf, 0, seg).await;
+    assert_eq!(wn.unwrap(), seg_len);
+    disk.fsync(wf).await.unwrap();
+    disk.close(wf).await.unwrap();
+}
+
+#[test]
+fn redo_rejects_foreign_rm_on_space_page_and_nonempty_checkpoint_record() {
+    use columnite_buffer::mapping::{SPACE, space_slot};
+    use columnite_hot::page::{INIT as HOT_INIT, RM_HOT, init_body};
+    use columnite_wal::record::RecordHeader;
+
+    // 1. Non-empty `KIND_CHECKPOINT` (`RM_LOG`, kind 2) body: `docs/format/wal.md:104`
+    //    requires an empty body in format 1, and `wal::record::KIND_CHECKPOINT`
+    //    delegates body validation to recovery, but `store::redo` silently skips `RM_LOG`.
+    let ckpt_env = SimEnv::new(41, SimConfig::default());
+    let ckpt = ckpt_env.clone();
+    let ckpt_accepted = ckpt_env
+        .block_on(async move {
+            setup_with_appended_wal(
+                &ckpt,
+                RecordHeader::CHECKPOINT,
+                vec![0xDE, 0xAD, 0xBE, 0xEF, 1, 2, 3, 4],
+            )
+            .await;
+            match Database::open(ckpt, config()).await {
+                Ok(db) => {
+                    let _ = db.close().await;
+                    true
+                }
+                Err(e) => {
+                    assert_eq!(e.sqlstate(), SqlState::DATA_CORRUPTED);
+                    false
+                }
+            }
+        })
+        .unwrap();
+
+    // 2. Foreign RM record (`RM_HOT::INIT` with `Base::Empty`) targeting `(SPACE, Slot(1))`:
+    //    `Pool::redo` and `hot::plan_init` accept `(SPACE, Slot(1))`, turning the database's
+    //    Space page into a `HotRow` page; `Database::open`, read queries, and even
+    //    `db.checkpoint()` succeed (flushing `HotRow` permanently over `Slot(1)`), while
+    //    `verify` (`columnitectl check`) and any subsequent allocation fail with `XX001`.
+    let foreign_env = SimEnv::new(42, SimConfig::default());
+    let foreign = foreign_env.clone();
+    let (foreign_accepted, served_rows, verify_corrupt) = foreign_env
+        .block_on(async move {
+            let hot_init = init_body(
+                Owner::table(TableId::new(1)).unwrap(),
+                1,
+                FIRST_ROW,
+                16,
+                &[column(DataType::Int8, false)],
+            );
+            // Prefix: page_id (SPACE) | slot (1) | flags (1 = Base::Empty)
+            let mut page_body = SPACE.get().to_le_bytes().to_vec();
+            page_body.extend_from_slice(&u32::try_from(space_slot().get()).unwrap().to_le_bytes());
+            page_body.extend_from_slice(&1u32.to_le_bytes());
+            page_body.extend_from_slice(&hot_init);
+            let hdr = RecordHeader {
+                rm: RM_HOT,
+                kind: HOT_INIT,
+                group_end: true,
+                page_images: false,
+                space: 0,
+                txn: None,
+            };
+            setup_with_appended_wal(&foreign, hdr, page_body).await;
+            match Database::open(foreign.clone(), config()).await {
+                Ok(db) => {
+                    let cluster_id = db.store().log().cluster_id;
+                    let t = db.table(TableId::new(1), &schema()).await.unwrap();
+                    let count = rows(&t).await.len();
+                    drop(t);
+                    db.checkpoint().await.unwrap();
+                    let end = db.store().wal().insert_position();
+                    db.close().await.unwrap();
+                    let verify_err = crate::verify::verify(&foreign, cluster_id, end)
+                        .await
+                        .err()
+                        .is_some_and(|e| e.sqlstate() == SqlState::DATA_CORRUPTED);
+                    (true, count, verify_err)
+                }
+                Err(e) => {
+                    assert_eq!(e.sqlstate(), SqlState::DATA_CORRUPTED);
+                    (false, 0, false)
+                }
+            }
+        })
+        .unwrap();
+
+    assert!(
+        !ckpt_accepted && !foreign_accepted,
+        "redo accepted forbidden records: nonempty_checkpoint_accepted={ckpt_accepted}, \
+         foreign_hot_on_space_accepted={foreign_accepted} \
+         (served_rows={served_rows}, verify_corrupt={verify_corrupt})"
+    );
+}
+
+fn build_killed_state() -> (SimEnv, Vec<(RowId, Row)>, Row, [u8; 16]) {
+    use columnite_sys::sim::DiskFaults;
+
+    let sim_cfg = SimConfig {
+        max_io_latency_ns: 200_000,
+        ..SimConfig::default()
+    };
+    let env = SimEnv::new(77, sim_cfg);
+    let sim = env.clone();
+    let (expected, extra_row, cluster_id) = env
+        .block_on(async move {
+            let db = start(&sim).await;
+            let cluster_id = db.store().log().cluster_id;
+            let table = db.create_table(schema()).await.unwrap();
+            for n in 1..=8 {
+                insert(&table, &row(n, "init", Some(f64::from(n))))
+                    .await
+                    .unwrap();
+            }
+            db.checkpoint().await.unwrap();
+
+            for n in 9..=16 {
+                insert(&table, &row(n, "after", Some(f64::from(n))))
+                    .await
+                    .unwrap();
+            }
+            let big = "m".repeat(1900);
+            for n in 1..=6 {
+                update(
+                    &table,
+                    RowId::new(n),
+                    &[(1, Datum::Text(big.as_str().into()))],
+                )
+                .await
+                .unwrap()
+                .unwrap();
+            }
+            update(&table, RowId::new(10), &[(1, Datum::Text("edited".into()))])
+                .await
+                .unwrap();
+            let del = table.delete(RowId::new(11)).await.unwrap();
+            assert!(table.confirm(del).await.unwrap());
+            let acked = rows(&table).await;
+
+            // Arm 100% fsync failure and append one unconfirmed row so its WAL write
+            // lands in the OS page cache (`current`) while `fsync` fails (`durable`
+            // lacks/tears it and `pending` is drained, Linux errseq semantics).
+            sim.sim_disk().set_faults(DiskFaults {
+                fsync_error_ppm: 1_000_000,
+                ..DiskFaults::default()
+            });
+            let extra = row(999, "unconfirmed-page-cache", Some(999.0));
+            if let Ok(unconfirmed) = table.insert(&extra).await {
+                let _ = table.confirm(unconfirmed).await;
+            }
+            (acked, extra, cluster_id)
+        })
+        .unwrap();
+    env.kill();
+    env.sim_disk().set_faults(DiskFaults::default());
+    // Also corrupt one manifest copy so recovery must repair it before WAL redo.
+    assert!(env.sim_disk().corrupt("MANIFEST.a", 120, 3));
+    (env, expected, extra_row, cluster_id)
+}
+
+#[test]
+fn crash_and_kill_at_every_io_of_recovery_preserves_acknowledged_rows() {
+    use columnite_sys::sim::DiskFaults;
+
+    // Measure how many I/Os a full recovery + prepare takes on this killed state.
+    let total_recovery_ios = {
+        let (env, _, _, _) = build_killed_state();
+        let before = env.sim_disk().io_count();
+        let sim = env.clone();
+        env.block_on(async move {
+            let db = Database::open(sim, config()).await.unwrap();
+            db.close().await.unwrap();
+        })
+        .unwrap();
+        env.sim_disk().io_count() - before
+    };
+    assert!(
+        total_recovery_ios >= 10,
+        "too few recovery I/Os: {total_recovery_ios}"
+    );
+
+    // Interrupt `Database::open` at EVERY I/O `k` in `1..=total_recovery_ios` with both
+    // power loss (`crash`) and process death (`kill`), then recover cleanly and verify.
+    for recovery_kill in [false, true] {
+        for k in 1..=total_recovery_ios {
+            let (env, acked, extra_row, cluster_id) = build_killed_state();
+            let base_io = env.sim_disk().io_count();
+            env.sim_disk().set_faults(DiskFaults {
+                crash_after_io: Some(base_io + k),
+                torn_ppm: 1_000_000,
+                strict_dir_sync: true,
+                ..DiskFaults::default()
+            });
+            let e1 = env.clone();
+            let first_open = env
+                .block_on(async move {
+                    match Database::open(e1, config()).await {
+                        Ok(db) => {
+                            let _ = db.close().await;
+                            true
+                        }
+                        Err(_) => false,
+                    }
+                })
+                .unwrap();
+            if recovery_kill {
+                env.kill();
+            } else {
+                env.crash();
+            }
+            env.sim_disk().set_faults(DiskFaults::default());
+
+            let e2 = env.clone();
+            let (recovered, open_end) = env
+                .block_on(async move {
+                    let db = Database::open(e2, config()).await.unwrap_or_else(|err| {
+                        panic!(
+                            "failed to open after interrupted recovery at I/O {k}/{total_recovery_ios} \
+                             (recovery_kill={recovery_kill}, first_open={first_open}): {err}"
+                        )
+                    });
+                    let open_end = db.store().wal().insert_position();
+                    let summary = checked(&db).await.unwrap();
+                    let table = db.table(TableId::new(1), &schema()).await.unwrap();
+                    let found = rows(&table).await;
+                    assert_eq!(summary.rows, found.len() as u64);
+
+                    let max_seen = found.iter().map(|(id, _)| *id).max().unwrap();
+                    let fresh = insert(&table, &row(2000, "post-recovery", None))
+                        .await
+                        .unwrap();
+                    assert!(fresh > max_seen, "reused RowId {fresh} <= {max_seen}");
+
+                    db.checkpoint().await.unwrap();
+                    let verify_end = db.store().wal().insert_position();
+                    drop(table);
+                    db.close().await.unwrap();
+                    (found, open_end.max(verify_end))
+                })
+                .unwrap();
+
+            if recovered.len() == acked.len() {
+                assert_eq!(recovered, acked, "k={k} kill={recovery_kill}");
+            } else {
+                assert_eq!(
+                    recovered.len(),
+                    acked.len() + 1,
+                    "k={k} kill={recovery_kill}"
+                );
+                assert_eq!(
+                    &recovered[..acked.len()],
+                    &acked[..],
+                    "k={k} kill={recovery_kill}"
+                );
+                assert_eq!(
+                    recovered.last().unwrap().1,
+                    extra_row,
+                    "k={k} kill={recovery_kill}"
+                );
+            }
+
+            let e3 = env.clone();
+            env.block_on(async move {
+                let report = crate::verify::verify(&e3, cluster_id, open_end)
+                    .await
+                    .unwrap();
+                assert_eq!(report.tables.rows, (recovered.len() + 1) as u64);
+            })
+            .unwrap();
+        }
+    }
+}
diff --git a/testing/sim/src/table.rs b/testing/sim/src/table.rs
index 2875353..dab9eab 100644
--- a/testing/sim/src/table.rs
+++ b/testing/sim/src/table.rs
@@ -1404,4 +1404,49 @@ mod tests {
         })
         .unwrap();
     }
+
+    #[test]
+    fn explain_rejects_invariant_violations_after_misdirected_page_write() {
+        let world = test_world(11);
+        // Inject one misdirected write on `pages/main.db` in an earlier round, followed
+        // by a crash and a successful opening (`opened = 1`).
+        world.env.sim_disk().set_faults(DiskFaults {
+            misdirected_write_ppm: 1_000_000,
+            ..DiskFaults::default()
+        });
+        let e = world.env.clone();
+        world
+            .env
+            .block_on(async move {
+                use columnite_sys::Disk;
+                use columnite_sys::buf::AlignedBuf;
+                let f = e.disk().open(PAGE_FILE).await.unwrap();
+                while e.sim_disk().injected().is_empty() {
+                    let (res, _) = e
+                        .disk()
+                        .write_at(f, (2 * PAGE_SIZE) as u64, AlignedBuf::zeroed(SECTOR))
+                        .await;
+                    res.unwrap();
+                }
+                e.disk().close(f).await.unwrap();
+            })
+            .unwrap();
+        world.env.crash();
+        world.env.sim_disk().set_faults(DiskFaults::default());
+        let faults_len = world.env.sim_disk().injected().len();
+        assert_eq!(faults_len, 1);
+        world.crashed.set(faults_len);
+        world.opened.set(faults_len);
+
+        // Even in a subsequent fault-free round (`may_fail = false`), `StateCheck::Skip`
+        // persists across `opened` and excuses non-corruption violations (`Trouble::Wrong`),
+        // including duplicate unique keys, reused RowIds, and fabricated data returned as `Ok`
+        // (contrary to P1-D12: misdirected writes are "detected (XX001) or repaired by redo;
+        // never returned as data").
+        let res = world.explain(Trouble::Wrong("index 0 has a key twice".into()), false);
+        assert!(
+            res.is_err(),
+            "World::explain excused duplicate unique key / corrupted data returned as Ok in a fault-free round: {res:?}"
+        );
+    }
 }
diff --git a/tools/columnitectl/src/check/tests.rs b/tools/columnitectl/src/check/tests.rs
index 704452d..b6f9192 100644
--- a/tools/columnitectl/src/check/tests.rs
+++ b/tools/columnitectl/src/check/tests.rs
@@ -898,3 +898,197 @@ fn overlay_refuses_rename_over_existing_directory() {
         })
         .unwrap();
 }
+
+fn copy_sim_to_dir(env: &SimEnv) -> Directory {
+    let directory = Directory::new();
+    let (sim, root) = (env.clone(), directory.0.clone());
+    env.block_on(async move {
+        let disk = sim.disk();
+        for part in ["", "wal", "pages"] {
+            for name in disk.list(part).await.unwrap() {
+                let path = [part, &name].join("/");
+                let path = path.trim_start_matches('/');
+                if matches!(path, "wal" | "pages") {
+                    std::fs::create_dir(root.join(path)).unwrap();
+                    continue;
+                }
+                let file = disk.open(path).await.unwrap();
+                let len = usize::try_from(disk.len(file).await.unwrap()).unwrap();
+                let (mut io, mut bytes) = (AlignedBuf::zeroed(1 << 16), Vec::new());
+                read_all(disk, file, 0, len, &mut io, &mut bytes)
+                    .await
+                    .unwrap();
+                std::fs::write(root.join(path), bytes).unwrap();
+            }
+        }
+    })
+    .unwrap();
+    directory
+}
+
+fn zero_column_hot_directory() -> Directory {
+    use columnite_base::id::Slot;
+    use columnite_storage::table::FIRST_ROW;
+
+    let env = SimEnv::new(19, SimConfig::default());
+    let sim = env.clone();
+    env.block_on(async move {
+        let cfg = config();
+        create(sim.clone(), cfg.geometry, &cfg.budget)
+            .await
+            .unwrap();
+        let db = Database::open(sim, cfg).await.unwrap();
+        let one = Schema {
+            version: 1,
+            columns: vec![Column {
+                data_type: DataType::Int8,
+                nullable: false,
+            }],
+            indexes: vec![],
+        };
+        let table = db.create_table(one).await.unwrap();
+        let ins = table.insert(&[Datum::Int8(7)]).await.unwrap();
+        table.confirm(ins).await.unwrap();
+        let del = table.delete(FIRST_ROW).await.unwrap();
+        table.confirm(del).await.unwrap();
+        db.checkpoint().await.unwrap();
+        db.close().await.unwrap();
+    })
+    .unwrap();
+    let dir = copy_sim_to_dir(&env);
+    let m0 = Manifest::decode(&std::fs::read(dir.0.join(FILES[0])).unwrap()).unwrap();
+    let codec0 = PageCodec::new(m0.log.cluster_id);
+    dir.edit(PAGE_FILE, |bytes| {
+        for (raw_slot, page) in (0u64..).zip(bytes.chunks_mut(PAGE_SIZE)).skip(3) {
+            if page[4] == 5 {
+                page[28..30].copy_from_slice(&0u16.to_le_bytes());
+                page[30..32].copy_from_slice(&16_320u16.to_le_bytes());
+                page[44..46].copy_from_slice(&1u16.to_le_bytes());
+                page[46..48].copy_from_slice(&0u16.to_le_bytes());
+                page[48..16_320].fill(0);
+                codec0.seal(Slot::new(raw_slot).unwrap(), page);
+            }
+        }
+    });
+    dir
+}
+
+#[test]
+fn check_rejects_zero_column_and_mixed_schema_hot_pages_that_server_refuses() {
+    use columnite_base::error::{SqlError, SqlState};
+    use columnite_base::id::{Slot, TableId};
+    use columnite_storage::table::{FIRST_ROW, TableError};
+
+    // Case 1: Mixed `schema_version` across two `HotRow` pages of the same table.
+    let mixed = database(false);
+    let manifest = Manifest::decode(&std::fs::read(mixed.0.join(FILES[0])).unwrap()).unwrap();
+    let codec = PageCodec::new(manifest.log.cluster_id);
+    let mut tampered = false;
+    mixed.edit(PAGE_FILE, |bytes| {
+        for (raw_slot, page) in (0u64..).zip(bytes.chunks_mut(PAGE_SIZE)).skip(3) {
+            if page[4] == 5 && page[32..40] == 1u64.to_le_bytes() {
+                page[40..44].copy_from_slice(&2u32.to_le_bytes());
+                codec.seal(Slot::new(raw_slot).unwrap(), page);
+                tampered = true;
+                break;
+            }
+        }
+    });
+    assert!(tampered, "expected first HotRow page");
+
+    let overlay = OverlayEnv::new(&mixed.0, 1 << 30).unwrap();
+    let ov_env = overlay.clone();
+    overlay
+        .run(async move {
+            let db = Database::open(ov_env, config()).await.unwrap();
+            let v1 = Schema {
+                version: 1,
+                columns: vec![Column {
+                    data_type: DataType::Int8,
+                    nullable: false,
+                }],
+                indexes: vec![IndexSchema {
+                    columns: vec![(0, false)],
+                    unique: true,
+                }],
+            };
+            let v2 = Schema {
+                version: 2,
+                ..v1.clone()
+            };
+            assert_eq!(
+                db.table(TableId::new(1), &v2).await.err(),
+                Some(TableError::Schema)
+            );
+            let table = db.table(TableId::new(1), &v1).await.unwrap();
+            let scan_err = table.scan(FIRST_ROW).await.err().unwrap();
+            assert_eq!(scan_err.sqlstate(), SqlState::DATA_CORRUPTED);
+            drop(table);
+            db.close().await.unwrap();
+        })
+        .unwrap();
+    let (mixed_out, mixed_code) = mixed.check();
+
+    // Case 2: A `HotRow` page with `columns == 0` (`hot.md:55` requires >= 1 column).
+    let zero_cols = zero_column_hot_directory();
+    let overlay0 = OverlayEnv::new(&zero_cols.0, 1 << 30).unwrap();
+    let ov0 = overlay0.clone();
+    overlay0
+        .run(async move {
+            let db = Database::open(ov0, config()).await.unwrap();
+            for cols in [
+                vec![],
+                vec![Column {
+                    data_type: DataType::Int8,
+                    nullable: false,
+                }],
+            ] {
+                let candidate = Schema {
+                    version: 1,
+                    columns: cols,
+                    indexes: vec![],
+                };
+                assert_eq!(
+                    db.table(TableId::new(1), &candidate).await.err(),
+                    Some(TableError::Schema)
+                );
+            }
+            db.close().await.unwrap();
+        })
+        .unwrap();
+    let (zero_out, zero_code) = zero_cols.check();
+
+    assert_eq!(
+        (mixed_code, zero_code),
+        (ExitCode::from(3), ExitCode::from(3)),
+        "columnitectl check reported ok on tables the server refuses:\nmixed:\n{mixed_out}\nzero_cols:\n{zero_out}"
+    );
+}
+
+#[test]
+fn check_rejects_non_default_wal_segment_size_that_server_refuses() {
+    use columnite_base::error::{SqlError, SqlState};
+
+    // Real server deployments fix `Geometry::DEFAULT` (64 MiB; P1-A15, `manifest.md:92`),
+    // so opening a 1 MiB-segment directory with the server's geometry fails with `0A000`.
+    let dir = database(false);
+    let overlay = OverlayEnv::new(&dir.0, 1 << 30).unwrap();
+    let o = overlay.clone();
+    overlay
+        .run(async move {
+            let server_cfg = Config {
+                geometry: Geometry::DEFAULT,
+                ..config()
+            };
+            let err = Database::open(o, server_cfg).await.err().unwrap();
+            assert_eq!(err.sqlstate(), SqlState::FEATURE_NOT_SUPPORTED);
+        })
+        .unwrap();
+
+    let (out, code) = dir.check();
+    assert_ne!(
+        code,
+        ExitCode::SUCCESS,
+        "columnitectl check reported status: ok on a 1 MiB segment database that the server refuses with 0A000:\n{out}"
+    );
+}
````

## Disposition

Four of the reviewer's five tests failed on `55edbfc` as reported; on `phase1-close` after broad review B1, part
of finding 1 was already fixed (a page of rows created from empty at the space page's slot is refused by the
window rule of B1). The fixes are in `8250c78`; P1-A22 states the rules under "Broad review A2", after an
EGM review (design, inventive catalyst, zoom-out, codebase details).

| Finding | Outcome | Commit |
| --- | --- | --- |
| 1 records on pages outside their domain; a checkpoint record with a body | Fixed: redo keeps the space page and the mapping's pages to the mapping's records, each at its own slot, and every other page to the others; a page type belongs to its IDs, checked on reads, images and every record that gives a page its type; a checkpoint record with a body is refused. Beyond the report, after the design review: at the end of redo every slot that redo used is compared with the mapping. | `8250c78` |
| 2 check says ok on pages of rows with 0 columns and on tables of mixed schemas | Fixed as suggested: 1 to 256 columns, and the pages of a table must agree on schema version and columns. | `8250c78` |
| 3 check accepts any segment size | Fixed: it requires the server's 64 MiB; tests set their size. | `8250c78` |
| 4 the oracle excuses wrong answers after a misdirected write in the page file | Fixed in part. The source of a misdirected write is a lost write, out of scope (P1-A7), so its excuse stays; its target is now checked on its own by the new stray write (a write lands where meant and a copy lands elsewhere in the page file), judged exactly, and a refusal is excused only if it names a slot the copy hit. Not done: several tables in the workload (a static second table is not exact, see P1-A22; a Phase 2 item), verify as check does it in the simulator, strays into the WAL. | `8250c78` |
| 5 check against server: overlay, manifest order, lazy `page_lsn` | Manifest order fixed (the verdicts differed: 1 against 3). The overlay stays: exit 1 for an unrelated FIFO is honest, and opening lazily needs the names kept as the server lists them. The lazy `page_lsn` comparison stays in Phase 3. | `8250c78` |

The reviewer's tests are kept (`f824b34`), adapted: configurations name the check hook; the segment-size test
checks with the server's geometry; tables the server refuses may now be refused as damaged; and the oracle test
injects a stray write, the target half of a misdirected write, since its source half is out of scope.
