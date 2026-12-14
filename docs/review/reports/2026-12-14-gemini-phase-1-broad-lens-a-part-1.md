# Phase 1 broad review, lens A, part 1 (the running engine), commit 55edbfc

- **Reviewer:** Gemini 4 Carbon, high effort, run by the maintainer (`agy`)
- **Author model:** Claude Opus 5.5
- **Brief:** [milestone.md](../phase-1/milestone.md), lens A, part 1
- **Verdict:** reject. All findings were checked; what was done with each is under
  [Disposition](#disposition).

The report follows as pasted from the terminal, which wrapped its lines, with the `git diff` of the
reviewer's tests that it printed. Spaces at line ends were removed.

````text
  Phase 1 Milestone Review — Lens A, Part 1 (Durability and Correctness of the Running Engine)
    1. Verdict
    reject
    Two blocking defects were found under the brief's blocking criteria (docs/review/phase-1/milestone.md:124-132):

    1. Unconfirmed unique-violation refusal in Table::update (Blocking — Q1b): Table::update shadows the target row's page_lsn with the conflicting index leaf's page_lsn (crates/storage/src/table.rs:706-725), returning a final Err(TableError::Unique) (SQLSTATE 23505)
    before the WAL group that produced the target row's state is durable. After a crash, that undurable group vanishes and the refused update has no conflict (or its target row does not exist).
    2. Simulator oracle blind spot for Table::update refusals (Blocking — Q7a): World::update and World::durably_conflicts (testing/sim/src/table.rs:488-506, testing/sim/src/table.rs:630-641) evaluate unique conflicts against a candidate row built from undurable in-
    memory state (self.now) and skip validation entirely when found != old. Tightening that oracle check alone causes table --from 0 --seeds 1000 to fail on 3 seeds (210, 740, 747).
    ──────
    2. Findings
    Finding 1 — Table::update returns Err(TableError::Unique) before the target row's WAL group is durable

    • Severity: Blocking (answers yes to Q1b, docs/review/phase-1/milestone.md:52-53, 125).
    • Location: crates/storage/src/table.rs:706-725, crates/storage/src/table.rs:814-817.
    • Scenario:
        1. A table has (col0: Text, col1: Int4) with a composite unique index on (col0, col1) spanning at least two index leaves: r_low = ("k00…", 1) on the left leaf and r_high = ("k11…", 2) on the right leaf, both durable at Lsn(1159168).
        2. Writer A calls table.update(r_low, &[(1, Int4(2))]), logging r_low = ("k00…", 2) at Lsn(1160944) (touching only the hot page and left leaf) and releasing Table::turns before WAL flush completes.
        3. Writer B calls table.update(r_low, &[(0, Text("k11…"))]). self.find reads old = ("k00…", 2) with lsn = Lsn(1160944) (crates/storage/src/table.rs:706), builds new = ("k11…", 2), and calls self.conflict on the right index leaf, which returns Some(lsn) with
        the right leaf's already-durable page_lsn <= Lsn(1159168).
        4. && let Some(lsn) = self.conflict(...) (crates/storage/src/table.rs:721) shadows find's lsn. self.refuse(index, lsn) (crates/storage/src/table.rs:724) returns Err(TableError::Unique { index: 0 }) immediately while wal.durable() == Lsn(1159168) < Lsn(1160944).
        (The same happens on a single-column unique index when updating an unconfirmed inserted row against a durable row on another leaf.)
        5. Power fails before Lsn(1160944) is flushed. After Database::open, r_low is ("k00…", 1), and retrying update(r_low, col0 = "k11…") succeeds (("k11…", 1) != ("k11…", 2)). The caller received a non-Unconfirmed unique refusal caused by a vanished write.
    • Evidence: Adversarial test database::tests::update_refusal_waits_for_target_row_durability (crates/storage/src/database/tests.rs:1553-1626) fails on the unchanged code (exit code 101).
    • Suggested fix: Do not shadow find's lsn; wait for lsn.max(conflict):
      if before != after
          && let Some(conflict) = self.conflict(&permit, index, &new, &after).await?
      {
          drop((pin, permit, turn));
          return self.refuse(index, lsn.max(conflict)).await;
      }
    Finding 2 — table and storage scenario oracle accepts undurable Table::update unique refusals
    • Severity: Blocking (a durability bug class the Phase 1 gate claims to cover that no scenario can see, docs/review/phase-1/milestone.md:132).
    • Location: testing/sim/src/table.rs:488-506, testing/sim/src/table.rs:630-641.
    • Scenario:
        1. When table.update returns Err(TableError::Unique { index }) and another task updated id while waiting for Table::turns (found != old), testing/sim/src/table.rs:639 matches _ => Ok(()) and skips checking durability altogether.
        2. Even when found == old (Task A recorded its group in self.now and self.since at testing/sim/src/table.rs:721-722 and is awaiting table.confirm at line 723 when Task B starts), testing/sim/src/table.rs:635-637 pre-computes let new = updated(&found) from the
        undurable found in self.now and passes &new to durably_conflicts. durably_conflicts (testing/sim/src/table.rs:498-505) replays only durable changes since[..d], yet tests self.conflicts(index, Some(id), &new, rows.iter()) without recomputing updated(rows.
        get(&id)?) on the durable rows snapshot.
    • Evidence: Test table::tests::checker_rejects_undurable_update_unique_refusal (testing/sim/src/table.rs:1408-1523) fails on the unchanged checker (exit code 101). Temporarily fixing this check in World::update immediately caused cargo run -q -p columnite-sim --
    profile sim -- table --from 0 --seeds 1000 to fail on seeds 210, 740, and 747; additionally applying Finding 1's fix made all 1,000 seeds pass.
    • Suggested fix: For Err(TableError::Unique { index }) in World::update (regardless of found == old), require that for at least one durable snapshot rows at step j in before.min(d)..=d (c.end <= wal.durable()), rows.get(&id) exists as old_row, new_row =
    updated(old_row) changes index index's key, and self.conflicts(index, Some(id), &new_row, rows.iter()) holds.
    Finding 3 — Simulator scenarios never exercise multi-table concurrency, 16-index bounds, or close with waiting writers
    • Severity: Major (follow-up gap in simulation evidence for Q2, Q3, Q7).
    • Location: testing/sim/src/table.rs:255, testing/sim/src/table.rs:775-778, testing/sim/src/table.rs:943-951, testing/sim/src/wal.rs:1052-1055.
    • Scenario: table and storage create only one table per database with 0..4 indexes (env.below(5)), and await every worker task before calling db.close(). Because Table::turns (crates/storage/src/table.rs:660, 704, 771) serializes all writers of a single table
    before Pool::permit, Permit::allocate, or Wal::credit, no simulator scenario exercises concurrent table writers contending across tables, the 16-index / 34-image / 43-pin ceiling, or Database::close while writers wait.
    • Evidence: Code inspection of testing/sim/src/table.rs and directed coverage in multi_table_checkpoint_split_move_full_disk_and_close_while_writers_wait.
    • Suggested fix: Have testing/sim/src/table.rs open 2–3 tables (occasionally with MAX_INDEXES = 16) and in a fraction of rounds call db.close() before joining worker tasks.
    Finding 4 — Database::create_table can return Err(TableError::TooManyTables) from an undurable SYSTEM_ROOT after a cancelled create_table
    • Severity: Minor (requires caller future cancellation at wait_durable).
    • Location: crates/storage/src/database.rs:142-159, crates/storage/src/database.rs:180.
    • Scenario: If a caller drops a Database::create_table future while it awaits wal.wait_durable(end) at line 180 (releasing self.turns), SYSTEM_ROOT in memory holds the undurable new table; an immediate subsequent create_table sees !fits at line 158 and returns
    Err(TableError::TooManyTables) without awaiting wal.wait_durable(page.page_lsn()).
    • Evidence: Code trace of crates/storage/src/database.rs:142-186.
    • Suggested fix: Capture page.page_lsn() when reading SYSTEM_ROOT at line 147 and wait_durable(lsn) before returning Err(TableError::TooManyTables).

    Finding 5 — SimDisk does not model ENOSPC on preallocated writes or online BitRot before a crash
    • Severity: Minor (fault-model gap vs real CoW/thin-provisioned disks in Q7b).
    • Location: crates/sys/src/sim/disk.rs:1162-1168, crates/sys/src/sim/disk.rs:1337-1348.
    • Scenario: Once SimDisk::allocate extends current_len, check_space charges 0 for write_at within current_len, so overwriting preallocated WAL segments, page slots, or existing manifest copies never triggers SysError::NoSpace (unlike Btrfs/ZFS/dm-thin noted at
    crates/storage/src/manifests.rs:369-370). Also, BitRot is injected only inside crash(), never on evicted pages read back before a crash. (Code trace shows Pool::write, Wal::flush, and Checkpointer::advance still stop cleanly if write_at returns NoSpace.)
    • Suggested fix: Optionally inject NoSpace on overwrite when capacity is reached in CoW mode, and allow rare BitRot on cold unpinned sectors during a round.
    ──────
    3. Answers

    • Q1a: no — Pool::write synchronously copies the frame, reads its page_lsn, and awaits wal.wait_durable(lsn) (returning early on error) before write_all, while LogBuffer::place and LogBuffer::cut flush whole atomic groups before advancing durable
    (crates/buffer/src/pool.rs:813-838, crates/wal/src/buffer.rs:298-367).
    • Q1b: yes — Table::update shadows find's target-row lsn with conflict's index-leaf lsn and calls refuse(index, lsn), returning Err(TableError::Unique) before the target row's WAL group is durable (crates/storage/src/table.rs:706-725, crates/storage/src/table.
    rs:814-817).
    • Q1c: no — failed page writes, fsyncs, non-NoSpace allocations, WAL flushes, segment operations, and manifest updates stop both Pool and Wal before serving further reads or writes, while failed reads and pre-commit NoSpace allocations mutate no page in memory
    (crates/buffer/src/pool.rs:249-258, crates/buffer/src/pool.rs:516-528, crates/buffer/src/pool.rs:878-926, crates/buffer/src/pool.rs:994-1007, crates/wal/src/writer.rs:533-590, crates/storage/src/store/checkpointer.rs:240-255).
    • Q2a: yes — every operation acquires one upfront Permit sized for its worst-case simultaneous pins (max 43 = 2 + 2*16 + 9 in Table::commit/Tree::split, deduplicating duplicate leaf pins in add) and unconditionally credits IMAGE (16,320 B) per existing page,
    bounding the largest 34-page moving update + MAX_PADDING at ~611 KiB <= MIN_LOG_BUFFER (1 MiB) regardless of await order (crates/storage/src/database.rs:26, crates/storage/src/table.rs:44-59, crates/storage/src/table.rs:945-974, crates/storage/src/table.rs:1030-
    1039, crates/btree/src/tree.rs:30, crates/btree/src/tree.rs:459-478, crates/buffer/src/pool.rs:580-584, crates/buffer/src/pool/mapping.rs:76-100).
    • Q2b: no — writers of different tables hold independent Table::turns and acquire global resources in strict forward order (Pool::permit -> frames_wanted -> Allocation turn -> Wal::credit -> synchronous write_group with zero awaits while holding credit),
    sum(permitted) <= frames.len() guarantees unpinned frames that background writers flush without permits/credit, full-disk credit fails instead of blocking, and flush_before writes even pinned dirty pages < redo (crates/buffer/src/pool.rs:442-460,
    crates/buffer/src/pool.rs:540-565, crates/buffer/src/pool/mapping.rs:225-280, crates/wal/src/credit.rs:212-258).
    • Q3a: no — write_group and begin_checkpoint borrow Pool::state synchronously on one thread, every group placed before begin_checkpoint records start < redo in frame.dirty (or frame.later when frame.writing is true, promoted to frame.dirty on write completion),
    and flush_before(redo) blocks Fsync until no dirty entry < redo remains (crates/buffer/src/pool.rs:377-385, crates/buffer/src/pool.rs:416-426, crates/buffer/src/pool.rs:703-734, crates/buffer/src/pool.rs:880-888).
    • Q3b: no — checkpoint writeback uses Pool::write, which awaits wal.wait_durable(page_lsn) before writing any slot, and Checkpointer::advance awaits durable wal.checkpoint before updating manifests (crates/buffer/src/pool.rs:827-837, crates/wal/src/writer.rs:350-
    351, crates/storage/src/store/checkpointer.rs:232-240).
    • Q3c: no — Manifests::update verifies/repairs the current manifest copy before overwriting the alternate copy and sets keep = last.redo (the older copy's redo LSN), while Wal::remove_below clamps removal strictly below locate(keep.min(durable)).0.min(ready()),
    preserving the newest segment and all segments either manifest copy needs; on mid-checkpoint DiskFull, checkpoint records draw from the 144 KiB RESERVE (failing retryably without manifest mutation if exhausted, or stopping Wal/Pool if manifest I/O fails), and
    Store::close stops checkpointer, runs last(), closes Pool (waking waiters with PoolError::Closed) before closing Wal (flushing already-placed groups and refusing waiting credit with WalError::Closed) (crates/storage/src/manifests.rs:401-411, crates/wal/src/writer.
    rs:365-377, crates/wal/src/writer.rs:465-494, crates/wal/src/credit.rs:23, crates/storage/src/store/checkpointer.rs:240-255, crates/storage/src/store/checkpointer.rs:381-387, crates/storage/src/store.rs:269-284).
    • Q7a: yes — World::update and durably_conflicts evaluate Table::update unique refusals against undurable in-memory row values and skip checks when found != old (hiding Finding 1 across 10M+ seeds), and no scenario runs multiple tables, 16 indexes, or
    Database::close with waiting writers (testing/sim/src/table.rs:255, testing/sim/src/table.rs:488-506, testing/sim/src/table.rs:630-641, testing/sim/src/table.rs:943-951).
    • Q7b: no — SimDisk models 4 KiB sectors with 512 B tears, crash vs kill, directory syncs, errseq fsync failures, short/slow I/O, capacity DiskFull, lost/dropped/misdirected writes, and crash-time bit rot, but unlike real CoW/thin-provisioned disks and Linux
    O_DIRECT filesystems it never fails overwrites of preallocated ranges with NoSpace, injects BitRot only at crash(), and tracks fsync failure state per inode rather than per open file descriptor (crates/sys/src/sim/disk.rs:1162-1168, crates/sys/src/sim/disk.
    rs:1240-1348, crates/sys/src/uring/disk.rs:1-120).
    • Q7c: no — crates/server is still a Phase 0 CLI stub, while storage and table run the full production Database/Table/Store/Pool/Wal/Manifests stack over SimEnv (with panic = "unwind" in profile.sim), whereas tree, pages, wal, and manifest bypass Database/Store
    and drive individual sub-crates through scenario harnesses and fault-wrapper Envs (crates/server/src/lib.rs:3-6, Cargo.toml:80-93, testing/sim/src/table.rs:903, testing/sim/src/wal.rs:1178-1186, testing/sim/src/manifest.rs:837-845).
    ──────
    4. Tests

    1. database::tests::update_refusal_waits_for_target_row_durability

    • What it tries: Durably inserts 12 rows across two leaves of a composite unique index (col0, col1), performs an unconfirmed Table::update on r_low's col1 (1 -> 2), immediately calls Table::update on r_low's col0 to match r_high on the untouched right leaf
    (receiving Err(TableError::Unique { index: 0 })), crashes (e.crash()), reopens, retries the refused update, and asserts durable_at_refusal >= unconfirmed_lsn.
    • Mutation: None — fails on the unchanged code (proving Finding 1). Temporarily changing crates/storage/src/table.rs:724 to self.refuse(index, lsn.max(conflict)).await made it pass (exit code 0), after which the production change was reverted.
    • Output on unchanged code (cargo test -p columnite-storage database::tests::update_refusal_waits_for_target_row_durability, exit code 101):
      thread 'database::tests::update_refusal_waits_for_target_row_durability' (4409913) panicked at crates/storage/src/database/tests.rs:1620:5:
      Table::update returned Unique refusal at durable=Lsn(1159168) before target row LSN Lsn(1160944) was durable; after crash, the refused update succeeded with Ok(Some(RowId(1)))
      note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace


      failures:
          database::tests::update_refusal_waits_for_target_row_durability

      test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 113 filtered out; finished in 0.06s


    2. table::tests::checker_rejects_undurable_update_unique_refusal
    • What it tries: Feeds the undurable Table::update unique refusal from the scenario above directly into testing/sim/src/table.rs's World::check_unique / World::durably_conflicts oracle while wal.durable() < u1.lsn(), asserting that the oracle rejects it.
    • Mutation: None — fails on the unchanged code (proving Finding 2).
    • Output on unchanged code (cargo test -p columnite-sim table::tests::checker_rejects_undurable_update_unique_refusal, exit code 101):
      thread 'table::tests::checker_rejects_undurable_update_unique_refusal' (4410590) panicked at testing/sim/src/table.rs:1518:9:
      World::check_unique / durably_conflicts accepted a Unique refusal on Table::update whose target row change was still undurable
      note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace


      failures:
          table::tests::checker_rejects_undurable_update_unique_refusal

      test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 65 filtered out; finished in 0.03s
    3. database::tests::multi_table_checkpoint_split_move_full_disk_and_close_while_writers_wait
    • What it tries: Runs two concurrent writers on two 16-index tables under MIN_LOG_BUFFER and tight pool capacity (MAX_PINS + 4), forcing permit contention, dirty-frame eviction, B+tree splits, and 34-page moving updates while racing checkpoints, temporary DiskFull,
    Database::close with active waiting writers (SQLSTATE 57P01), and a 100% torn-write crash after checkpoint followed by checked(&db) and verify.
    • Output on unchanged code (cargo test -p columnite-storage database::tests::multi_table_checkpoint_split_move_full_disk_and_close_while_writers_wait, exit code 0):
      running 1 test
      test database::tests::multi_table_checkpoint_split_move_full_disk_and_close_while_writers_wait ... ok

      test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 113 filtered out; finished in 0.13s
    • One-line mutation (reverted after run): In crates/buffer/src/pool.rs:679, changed image: !fresh && lsn <= state.image_from, to image: false, (omitting post-checkpoint full page images).
    • Output with mutation (exit code 101):
      thread 'database::tests::multi_table_checkpoint_split_move_full_disk_and_close_while_writers_wait' (4412285) panicked at crates/storage/src/database/tests.rs:1749:68:
      called `Result::unwrap()` on an `Err` value: Store(Pages(Redo(Lsn(1882632), Some(PageId(3)))))
      note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace


      failures:
          database::tests::multi_table_checkpoint_split_move_full_disk_and_close_while_writers_wait

      test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 113 filtered out; finished in 0.10s

    • Additional Q7 deliberate-bug runs (all reverted): Skipping wal.wait_durable(lsn) in crates/buffer/src/pool.rs:827 failed table --from 0 --seeds 100 (2 failed, e.g. seed=4: AheadOfLog, exit code 1); reporting cut_end() instead of durable() in
    crates/wal/src/writer.rs:716 failed 100/100 seeds (exit code 1); Linux uring tests passed via COLUMNITE_TARGET_VOLUME=columnite-target-review-broad-a1 sh docker/test.sh cargo nextest run -p columnite-sys (170 passed, exit code 0).
    Test git diff
      diff --git a/crates/storage/src/database/tests.rs b/crates/storage/src/database/tests.rs
      index ce23c2a..851a4cb 100644
      --- a/crates/storage/src/database/tests.rs
      +++ b/crates/storage/src/database/tests.rs
      @@ -1549,3 +1549,246 @@ fn worst_case_move_concurrent_unique_and_crash_after_add_page() {
           })
           .unwrap();
       }
      +
      +#[test]
      +fn update_refusal_waits_for_target_row_durability() {
      +    let e = SimEnv::new(17, SimConfig::default());
      +    let s = Schema {
      +        version: 1,
      +        columns: vec![column(DataType::Text, false), column(DataType::Int4, false)],
      +        indexes: vec![index(&[(0, false), (1, false)], true)],
      +    };
      +    let key_of = |i: usize| format!("k{i:02}-{}", "x".repeat(1600));
      +    let high_key = key_of(11);
      +
      +    let (r_low, unconfirmed_lsn, durable_at_refusal) = e
      +        .block_on({
      +            let e = e.clone();
      +            let s = s.clone();
      +            let high_key = high_key.clone();
      +            async move {
      +                let db = start(&e).await;
      +                let table = db.create_table(s).await.unwrap();
      +                let mut first_id = FIRST_ROW;
      +                for i in 0..12 {
      +                    let col1 = if i == 11 { 2 } else { 1 };
      +                    let r = vec![Datum::Text(key_of(i).into()), Datum::Int4(col1)];
      +                    let id = insert(&table, &r).await.unwrap();
      +                    if i == 0 {
      +                        first_id = id;
      +                    }
      +                }
      +                // Update r_low from ("k00-...", 1) to ("k00-...", 2) without confirming:
      +                // only the left index leaf and the hot page are dirtied; the right index
      +                // leaf holding ("k11-...", 2) still has its already-durable page_lsn.
      +                let unconfirmed = table
      +                    .update(first_id, &[(1, Datum::Int4(2))])
      +                    .await
      +                    .unwrap();
      +                assert_eq!(*unconfirmed.peek(), Some(first_id));
      +                assert!(db.store().wal().durable() < unconfirmed.lsn());
      +
      +                // Updating r_low's col0 to "k11-..." sees old = ("k00-...", 2) at
      +                // unconfirmed.lsn() and conflicts with ("k11-...", 2) on the right leaf.
      +                let refused = table
      +                    .update(first_id, &[(0, Datum::Text(high_key.into()))])
      +                    .await;
      +                assert_eq!(refused, Err(TableError::Unique { index: 0 }));
      +                let durable = db.store().wal().durable();
      +                (first_id, unconfirmed.lsn(), durable)
      +            }
      +        })
      +        .unwrap();
      +
      +    // Crash immediately after the caller received Err(TableError::Unique).
      +    e.crash();
      +
      +    let after_crash = e
      +        .block_on({
      +            let e = e.clone();
      +            async move {
      +                let db = Database::open(e.clone(), config()).await.unwrap();
      +                let reopened = db.table(TableId::new(1), &s).await.unwrap();
      +                let retried = update(&reopened, r_low, &[(0, Datum::Text(high_key.into()))]).await;
      +                drop(reopened);
      +                db.close().await.unwrap();
      +                retried
      +            }
      +        })
      +        .unwrap();
      +
      +    assert!(
      +        durable_at_refusal >= unconfirmed_lsn,
      +        "Table::update returned Unique refusal at durable={durable_at_refusal:?} \
      +         before target row LSN {unconfirmed_lsn:?} was durable; after crash, the \
      +         refused update succeeded with {after_crash:?}"
      +    );
      +}
      +
      +#[test]
      +fn multi_table_checkpoint_split_move_full_disk_and_close_while_writers_wait() {
      +    use columnite_sys::sim::DiskFaults;
      +    use std::time::Duration;
      +
      +    let e = SimEnv::new(23, SimConfig::default());
      +    let mut cols = vec![column(DataType::Text, false), column(DataType::Text, false)];
      +    cols.extend(std::iter::repeat_n(column(DataType::Int2, false), 16));
      +    let idx: Vec<_> = (0..16)
      +        .map(|i| index(&[(0, i % 2 == 1), (2 + i, false)], true))
      +        .collect();
      +    let wide_schema = Schema {
      +        version: 1,
      +        columns: cols,
      +        indexes: idx,
      +    };
      +    let make_row = |prefix: char, tag: i16, pad: usize| {
      +        let key_str = format!("{prefix}{tag:03}{}", "m".repeat(1200));
      +        let mut r = vec![
      +            Datum::Text(key_str.into()),
      +            Datum::Text("p".repeat(pad).into()),
      +        ];
      +        r.extend((0..16).map(|i| Datum::Int2(tag * 50 + i)));
      +        r
      +    };
      +
      +    let cluster_id = e
      +        .block_on({
      +            let e = e.clone();
      +            let wide_schema = wide_schema.clone();
      +            async move {
      +                let mut c = config();
      +                // Tight frame budget: two 43-pin writers must contend on permits and evict dirty pages.
      +                c.max_frames = MAX_PINS + 4;
      +                create(e.clone(), c.geometry, &c.budget).await.unwrap();
      +                let db = Database::open(e.clone(), c).await.unwrap();
      +                let t1 = db.create_table(wide_schema.clone()).await.unwrap();
      +                let t2 = db.create_table(wide_schema).await.unwrap();
      +
      +                // Concurrent writers on two 16-index tables causing splits and moving updates,
      +                // racing explicit checkpoints and a temporary full disk.
      +                let w1 = {
      +                    let t = t1.clone();
      +                    e.spawn(async move {
      +                        let mut ids = Vec::new();
      +                        for tag in 1..=10_i16 {
      +                            if let Ok(id) = insert(&t, &make_row('a', tag, 1400)).await {
      +                                ids.push(id);
      +                            }
      +                        }
      +                        for id in ids {
      +                            let big = [(1, Datum::Text("g".repeat(2048).into()))];
      +                            let _ = update(&t, id, &big).await;
      +                        }
      +                    })
      +                };
      +                let w2 = {
      +                    let t = t2.clone();
      +                    e.spawn(async move {
      +                        let mut ids = Vec::new();
      +                        for tag in 1..=10_i16 {
      +                            if let Ok(id) = insert(&t, &make_row('b', tag, 1400)).await {
      +                                ids.push(id);
      +                            }
      +                        }
      +                        for id in ids {
      +                            let big = [(1, Datum::Text("h".repeat(2048).into()))];
      +                            let _ = update(&t, id, &big).await;
      +                        }
      +                    })
      +                };
      +
      +                e.sleep(Duration::from_micros(200)).await;
      +                db.checkpoint().await.unwrap();
      +
      +                // Cap disk capacity mid-run so writers or checkpoint hit NoSpace, then lift it.
      +                let used = e.sim_disk().used();
      +                e.sim_disk().set_faults(DiskFaults {
      +                    capacity: Some(used),
      +                    ..DiskFaults::default()
      +                });
      +                let _ = db.checkpoint().await;
      +                e.sleep(Duration::from_micros(500)).await;
      +                e.sim_disk().set_faults(DiskFaults::default());
      +
      +                w1.await;
      +                w2.await;
      +                db.checkpoint().await.unwrap();
      +                let summary = checked(&db).await.unwrap();
      +                assert_eq!(summary.tables, 2);
      +                assert!(summary.rows > 0);
      +
      +                // Spawn writers on both tables and run `db.close()` while they are in flight/waiting.
      +                let mut waiters = Vec::new();
      +                for (prefix, t) in [('c', t1), ('d', t2)] {
      +                    for tag in 1..=4_i16 {
      +                        let t = t.clone();
      +                        waiters.push(e.spawn(async move {
      +                            insert(&t, &make_row(prefix, tag, 1000)).await
      +                        }));
      +                    }
      +                }
      +                let cluster_id = db.store().log().cluster_id;
      +                db.close().await.unwrap();
      +                for h in waiters {
      +                    if let Err(err) = h.await {
      +                        assert_eq!(err.sqlstate(), SqlState::ADMIN_SHUTDOWN, "{err:?}");
      +                    }
      +                }
      +                cluster_id
      +            }
      +        })
      +        .unwrap();
      +
      +    // Round 2: reopen, run concurrent moving updates + checkpoint under 100% torn writes,
      +    // and crash mid-flight before page writeback is fsynced, so recovery relies on full page images.
      +    let acked_t1 = e
      +        .block_on({
      +            let e = e.clone();
      +            let wide_schema = wide_schema.clone();
      +            async move {
      +                let db = Database::open(e.clone(), config()).await.unwrap();
      +                let t1 = db.table(TableId::new(1), &wide_schema).await.unwrap();
      +                let t2 = db.table(TableId::new(2), &wide_schema).await.unwrap();
      +                db.checkpoint().await.unwrap();
      +
      +                e.sim_disk().set_faults(DiskFaults {
      +                    torn_ppm: 1_000_000,
      +                    ..DiskFaults::default()
      +                });
      +                let id_a = insert(&t1, &make_row('e', 1, 1500)).await.unwrap();
      +                let moved_a = update(&t1, id_a, &[(1, Datum::Text("z".repeat(2048).into()))])
      +                    .await
      +                    .unwrap()
      +                    .unwrap();
      +                // Trigger background writeback of post-checkpoint pages without fsyncing main.db,
      +                // while concurrent unconfirmed writes dirty t2.
      +                let _ = t2.insert(&make_row('f', 1, 1500)).await.unwrap();
      +                e.sleep(Duration::from_millis(5)).await;
      +                moved_a
      +            }
      +        })
      +        .unwrap();
      +
      +    e.crash();
      +    e.sim_disk().set_faults(DiskFaults::default());
      +
      +    // Round 3: reopen after torn-write crash and verify acknowledged moving update and structure.
      +    e.block_on({
      +        let e = e.clone();
      +        async move {
      +            let db = Database::open(e.clone(), config()).await.unwrap();
      +            let summary = checked(&db).await.unwrap();
      +            assert_eq!(summary.tables, 2);
      +            let t1 = db.table(TableId::new(1), &wide_schema).await.unwrap();
      +            let row_a = get(&t1, acked_t1).await.unwrap();
      +            assert_eq!(row_a[1], Datum::Text("z".repeat(2048).into()));
      +            drop(t1);
      +            db.checkpoint().await.unwrap();
      +            let end = db.store().wal().insert_position();
      +            db.close().await.unwrap();
      +            let report = crate::verify::verify(&e, cluster_id, end).await.unwrap();
      +            assert_eq!(report.tables.rows, summary.rows);
      +        }
      +    })
      +    .unwrap();
      +}
      diff --git a/testing/sim/src/table.rs b/testing/sim/src/table.rs
      index 2875353..e8f7347 100644
      --- a/testing/sim/src/table.rs
      +++ b/testing/sim/src/table.rs
      @@ -1404,4 +1404,121 @@ mod tests {
               })
               .unwrap();
           }
      +
      +    #[test]
      +    fn checker_rejects_undurable_update_unique_refusal() {
      +        use columnite_hot::page::Column;
      +
      +        let env = SimEnv::new(29, SimConfig::default());
      +        let geometry = Geometry::new(1 << 20).unwrap();
      +        let composite_schema = Schema {
      +            version: 1,
      +            columns: vec![
      +                Column {
      +                    data_type: DataType::Text,
      +                    nullable: false,
      +                },
      +                Column {
      +                    data_type: DataType::Int4,
      +                    nullable: false,
      +                },
      +            ],
      +            indexes: vec![IndexSchema {
      +                columns: vec![(0, false), (1, false)],
      +                unique: true,
      +            }],
      +        };
      +        let world = Rc::new(World {
      +            env: env.clone(),
      +            config: Config {
      +                geometry,
      +                log_buffer: MIN_LOG_BUFFER,
      +                budget: MemoryBudget::root("table-oracle-test", Limit::Unlimited),
      +                max_frames: MAX_PINS + 8,
      +                grow_by: 16 * PAGE_SIZE as u64,
      +                apply: |_, _| false,
      +                checkpoints: crate::checkpoints(&env),
      +            },
      +            schema: composite_schema,
      +            now: RefCell::default(),
      +            base: RefCell::default(),
      +            since: RefCell::default(),
      +            acked: Cell::new(Lsn::ZERO),
      +            opened: Cell::new(0),
      +            crashed: Cell::new(0),
      +            highest: Cell::new(RowId::ZERO),
      +            kept: Cell::new(RowId::ZERO),
      +            silent: false,
      +            corrupt: Cell::new(false),
      +            coverage: Cell::default(),
      +        });
      +
      +        let key_of = |i: usize| format!("k{i:02}-{}", "x".repeat(1600));
      +        let checker_verdict = env
      +            .block_on({
      +                let (env, world) = (env.clone(), Rc::clone(&world));
      +                async move {
      +                    create(env.clone(), geometry, &world.config.budget)
      +                        .await
      +                        .unwrap();
      +                    let db = Database::open(env.clone(), world.config.clone())
      +                        .await
      +                        .unwrap();
      +                    let wal = db.store().wal().clone();
      +                    let table = world.compare(&db).await.ok().unwrap();
      +                    let mut r_low = FIRST_ROW;
      +                    for i in 0..12 {
      +                        let col1 = if i == 11 { 2 } else { 1 };
      +                        let r = vec![Datum::Text(key_of(i).into()), Datum::Int4(col1)];
      +                        let ans = table.insert(&r).await.unwrap();
      +                        let id = *ans.peek();
      +                        if i == 0 {
      +                            r_low = id;
      +                        }
      +                        world.new_id(id).ok().unwrap();
      +                        world
      +                            .changed(&table, &ans, vec![(id, Some(r))])
      +                            .await
      +                            .ok()
      +                            .unwrap();
      +                    }
      +
      +                    // Task A updates r_low's col1 to 2 and places it in World (before confirm finishes).
      +                    let u1 = table
      +                        .update(r_low, &[(1, Datum::Int4(2))])
      +                        .await
      +                        .unwrap();
      +                    assert!(wal.durable() < u1.lsn());
      +                    let undurable_row = vec![Datum::Text(key_of(0).into()), Datum::Int4(2)];
      +                    let done = Change {
      +                        end: u1.lsn(),
      +                        rows: vec![(r_low, Some(undurable_row.clone()))],
      +                    };
      +                    change(&mut world.now.borrow_mut(), &done);
      +                    world.since.borrow_mut().push(done);
      +
      +                    // Task B begins while u1 is still undurable, updates r_low's col0 to key_of(11),
      +                    // and gets an immediate Err(TableError::Unique { index: 0 }) while wal.durable() < u1.lsn().
      +                    let before = world.since.borrow().len();
      +                    let candidate = vec![Datum::Text(key_of(11).into()), Datum::Int4(2)];
      +                    let was = world.conflicted(Some(r_low), &candidate);
      +                    let res = table
      +                        .update(r_low, &[(0, Datum::Text(key_of(11).into()))])
      +                        .await;
      +                    assert_eq!(res, Err(TableError::Unique { index: 0 }));
      +                    let durable = wal.durable();
      +                    assert!(durable < u1.lsn());
      +
      +                    // Feed the exact refusal check executed by `World::update` (`table.rs:635-637`).
      +                    world.check_unique(Some(r_low), &candidate, Some((0, durable)), before, &was)
      +                }
      +            })
      +            .unwrap();
      +
      +        assert!(
      +            checker_verdict.is_err(),
      +            "World::check_unique / durably_conflicts accepted a Unique refusal on Table::update \
      +             whose target row change was still undurable"
      +        );
      +    }
       }
    ──────
    5. Limits

    • Physical power-loss / CoW hardware behavior: While columnite-sys's uring backend passed all 170 tests inside Linux Docker (nextest), I could not test physical NVMe/SSD power-cut behavior or real Btrfs/XFS ENOSPC-on-overwrite faults because Docker runs atop the
    host's virtualized Linux filesystem without block-level hardware fault injection (dm-flakey / power relay).
    • 10M-seed campaign: I ran 1,000-seed --profile sim campaigns locally rather than 10,000,000 seeds; 1,000 seeds were sufficient to reproduce 3 failing seeds once Finding 2's oracle blind spot was checked.
    • Scope boundary: Questions 4–6 (recovery opening, redo across formats, columnitectl check parity) and Questions 8–13 belong to the other three review sessions and were examined only where Q1–Q3 and Q7 touched them.
    • Rule 1 confirmation: Confirmed. Before and while writing this report, I read only the code, docs/review/phase-1/milestone.md, and the design/ADR/format documents it names. I did not read docs/review/reports/, docs/review/audits/, commit messages, or commit diffs
    (git log, git show). Production code is unmodified and nothing was committed.

  ─────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────
````

## Disposition

Both blocking findings were confirmed: the reviewer's tests of them failed on `phase1-close` as reported.
Fixes in `a19ae1b`; P1-A22 states the rules under "Broad review A1".

| Finding | Outcome | Commit |
| --- | --- | --- |
| F1 an update refused for a unique key waits only for the conflicting entry, not for the row it read | Fixed as suggested: it waits for the greater of the two positions. A unit test of our own fails without the wait. | `a19ae1b` |
| F2 the checker accepts such a refusal | Fixed: an update's refusal must conflict in a durable state of the row it read, as the update would change it, in the states between the start of the operation and the durable end; also when another task changed the row meanwhile. With the wait undone, 12 of 2,000 seeds fail; with it, none. | `a19ae1b` |
| F3 no scenario runs several tables, 16 indexes, or `close` while writers wait | Not changed in the simulation: the checker models one table, and turning it into several is a change of its own. The reviewer's test, kept, covers two tables of 16 indexes, a full disk, checkpoints and `close` with waiting writers; P1-A22 lists the gap. | |
| F4 `create_table` reports `TooManyTables` from a system root that is not durable | Fixed: before the refusal it waits until the page is durable as it was read. A test gives up one creation in its wait and fails without the fix. | `a19ae1b` |
| F5 the simulated disk never refuses an overwrite when full, and rots bits only at a crash | Not changed: a full disk refuses new blocks, which is what the formats meet on the filesystems of ADR 0018; copy-on-write filesystems are named as a gap in P1-A22. | |

The reviewer's tests are kept (`b4e2f4c`). Changes: the checker's test now shows that the check accepts the
refusal after the wait and refuses it at the durable end from before the wait; the two long tests are allowed
their length.
