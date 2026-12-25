# Review: milestone 2A, lens B part 1 (security and errors, Q11–Q13)

Checkout `/Volumes/WD-Blue/Projects/columnite/columnite-review-b1`, HEAD `0e9ec20`. Only test files are changed there, uncommitted.

## 1. Verdict: **reject**

Four defects in the brief's blocking classes, each shown by a test that fails on the unchanged code:
- two panics from a crafted page file
- one recovery that never ends, from a crafted log
- one client memory use without a bound

A fifth finding (F5, silent loss of another table's rows) needs a decision by the author.

## 2. Findings

### F1. Blocking: a free list that names a pinned page stops the server
- **Location:** `crates/buffer/src/pool/mapping.rs:474` (`is_free`) and `:426` (`reuse`). The panic is at `crates/buffer/src/pool.rs:479`, reached from `:930`.
- **Scenario:** A free-list page with a valid checksum names the root of a table's row tree.
  - `take` checks only that an ID is in `2..end` and not repeated.
  - The first insert into that table pins the root as `leaf`, then allocates (`crates/storage/src/table.rs:1023-1024`). `reuse` returns the same frame.
  - `write_group` takes the frame's buffer twice and panics with "a page is used twice in one operation".
  - Release has `panic = "abort"`, so the server dies, and again on each retry of that insert.
- **Evidence:** `review_b1_free_list_that_names_a_pinned_page_must_not_panic` fails in the dev and `sim` profiles.
- **Fix:** Refuse with `PoolError::Mapping` if the page is pinned by anybody else. `write_group` should also return an error, not panic, on a duplicate frame. My trial of the first part made the test pass and broke no other test of the crate. Check first whether a legitimate stale pin of a free page can exist.

### F2. Blocking: `next_index = u32::MAX` on the system root stops the server
- **Location:** `crates/storage/src/system.rs:407`; accepted at `:268`.
- **Scenario:** `System::read` has only a lower limit for the counters. `(system.next_index..).zip(indexes)` advances the range before it looks at `indexes`, so it overflows even for a table without indexes. `overflow-checks` is on in release. `CREATE TABLE` without an index then panics.
- **By trace only:** redo of an `ADD` record goes through the same `add`, so a crafted log or page could cause this at every opening.
- **Evidence:** `review_b1_highest_next_index_must_not_panic` panics with "attempt to add with overflow" in both profiles.
- **Fix:** Refuse counters above the range of `Owner` in `System::read`. Put `indexes` first in the `zip`, and use `checked_add` for the two additions below it (`table.get() + 1`, `next_index + len`).

### F3. Blocking: a crafted log makes recovery undo for ever
- **Location:** `crates/storage/src/store/undo.rs:149-169` (`reversal`); `crates/storage/src/store/analysis.rs:170`.
- **Scenario:**
  - For two consecutive compensations, analysis checks only `t.prev < seen.last.prev`. So `prev` may point into the *body* of another record.
  - If those bytes are a record with a valid checksum for that position, `RecordReader::read` accepts it. The scanner's rule that `prev` lies below the record was never applied to it, and `reversal` does not check it.
  - With `prev` equal to its own position, `undo_position` never falls.
- **Effect:** In release the opening writes compensations without end. The test cut it off after 20,000 further disk operations. By trace, only a full disk or a device error would stop it. With debug assertions it panics at `crates/txn/src/manager.rs:541`.
- **Evidence:** `review_b1_undo_must_go_backwards`.
- **Fix:** Refuse `fields.prev >= at` in `reversal` (→ `PoolError::Redo`). Tried: the test then gets `XX001`. Better still, analysis should also check that an undo position is the start of a record it has seen.

### F4. Blocking class: savepoints take memory that nobody counts or limits
- **Location:** `crates/storage/src/transaction.rs:1330` (list at `:397`).
- **Scenario:** Each `savepoint()` pushes 16 bytes to a `Vec`. There is no limit, no charge to `versions`, and no reservation in the budget. One client that only sends `SAVEPOINT` grows the server until the OS kills it. Eviction cannot see it, since nothing is charged.
- **Evidence:** `review_b1_savepoints_must_not_take_memory_without_a_bound`: 8,000,000 savepoints were accepted, 134,217,728 bytes were held, 0 were counted. Growth is slow per command (16 bytes), but I found no limit in the code, and none named in the design passages on savepoints that I searched.
- **Fix:** Charge them to the transaction like `Locked` entries (`53200` when full), or set a maximum number.

### F5. High, author to decide: a free list that names another table's page loses that table's rows silently
- **Location:** `crates/buffer/src/pool/mapping.rs:474`.
- **Scenario:** The list names a page of rows of table 1. `CREATE TABLE` succeeds and makes that page the root of the new table. Table 1 then answers `XX001`, and its rows are gone.
- **Relation to the design:** `docs/design/06-phase-2-decisions.md:1639` accepts a gap where *giving back* believes IDs of pages not in memory. It does not name this one, where *allocation* overwrites a used page that the list names. The brief's class "a page with two owners" fits. I rank it below F1–F4 because the design accepts a close relative.
- **Evidence:** `review_b1_free_list_must_not_give_away_the_rows_of_another_table`.
- **Fix:** A page's own bytes do not say whether it is free. Either mark pages when they are given back, or compare the list with the trees once at opening after damage, or state the limit in the design. The F1 fix does **not** close this (tried: the test still fails).

### F6. Low, by trace only
- `crates/buffer/src/pool.rs:1694`: `released` is searched linearly for each released ID, so redo of a crafted group is quadratic. It is bounded by the group.
- `try_create_table` (`crates/storage/src/database.rs:521-531`) does not try its `ADD` record before it is logged, while `new_tree` (`:698-703`) and `log_whole` (`crates/storage/src/table/whole.rs:211-221`) do. Any refusal by `system::apply` is therefore a panic. Example: a free list naming a page that is already a root on the system root.

## 3. Answers

- Q1–Q10, Q14, Q15: unsure — outside my lens; not traced for these questions.
- **Q11: no** — crafted pages panic the server (`mapping.rs:474`, `system.rs:407`), a crafted log makes recovery endless (`undo.rs:149-169`), and a crafted list overwrites another table (`mapping.rs:474`). I read the manifest, record, scanner, hot-page, `check` and `verify` code and found no such defect there.
- **Q12: no** — savepoints grow without a bound (`transaction.rs:1330`). I found no error that shows a client another's data: `23505` carries only the index (`table.rs:298`), and `72000` and `40001` wait for the commit they reveal (`transaction.rs:1549-1551`, `table.rs:770-781`). One idle transaction holding most of `versions` is a limit the design names.
- **Q13: yes for the codes and for transaction state, as far as traced; no for crafted files**, where F1–F3 give no error at all.
  - Codes: 40001 `table.rs:300`; 40P01 `manager.rs:63`; 23505 `table.rs:298`; 53100 `transaction.rs:151` and `wal/src/error.rs:97`; 53200 `transaction.rs:153`; 72000 `transaction.rs:152`; XX001 `table.rs:290`.
  - State: a dropped `Call` fails the transaction (`transaction.rs:1897-1903`), later statements get `25P02` (`:148`, `:1144-1159`), and `rollback_to` reopens it (`:1360-1381`). My test covers this for `23505` only; the other codes are by trace.

## 4. Tests

Command: `cargo nextest run -p columnite-storage review_b1 --no-fail-fast`. Also run with `--cargo-profile sim`, which has release optimisation, overflow checks, and unwinds.

| Test | Unchanged code | Change that turns the result |
|---|---|---|
| `…free_list_that_names_a_pinned_page_must_not_panic` | FAIL: `pool.rs:479:21: a page is used twice in one operation` | In `reuse`, refuse if `frames[pin.frame].pins > 1` → PASS |
| `…highest_next_index_must_not_panic` | FAIL: `range.rs:438:1: attempt to add with overflow` | `indexes.iter().zip(system.next_index..)` → PASS |
| `…undo_must_go_backwards` | dev FAIL: `manager.rs:541:9: assertion failed: prev < self.shared.undo.get()`; sim FAIL: `after 20085 operations of the disk, left: 58030, right: XX001` | `t.prev < at &&` in the filter at `undo.rs:149` → PASS |
| `…savepoints_must_not_take_memory_without_a_bound` | FAIL: `one client has 134217728 bytes of savepoints, of which 0 are counted` | Refuse above 1,000 savepoints → PASS |
| `…free_list_must_not_give_away_the_rows_of_another_table` | FAIL: `create table: Ok("accepted"), the row of the other table: Err(Damaged(PageId(3)))` | No code fix tried closes it. Control: without the edit of the list page → PASS |
| `…a_unique_violation_leaves_what_a_savepoint_had` | PASS | Mutation `savepoints[at].1 - 1` at `transaction.rs:1368` → FAIL: `left: [Int4(4)], right: [Int4(1), Int4(4)]`, exit 100; reverted → PASS |

A first mutation of the last test (`.1 + 1`) did **not** make it fail. I believe that is because undo reverses the whole run after the savepoint anyway; I did not confirm it.

**Final run, whole crate, code under review restored:**
```
Summary [  28.241s] 291 tests run: 286 passed, 5 failed, 0 skipped
FAIL database::tests::review_b1_free_list_must_not_give_away_the_rows_of_another_table
FAIL database::tests::review_b1_free_list_that_names_a_pinned_page_must_not_panic
FAIL database::tests::review_b1_highest_next_index_must_not_panic
FAIL store::tests::review_b1_undo_must_go_backwards
FAIL transaction::tests::review_b1_savepoints_must_not_take_memory_without_a_bound
error: test run failed          (exit 100)
```
**With the four trial fixes together:** `291 tests run: 290 passed, 1 failed` (exit 100; the one is F5). All fixes and mutations are reverted; `git status` shows only the three test files.

### Test diff
```diff
diff --git a/crates/storage/src/database/tests.rs b/crates/storage/src/database/tests.rs
index 3539d6a..667a5fd 100644
--- a/crates/storage/src/database/tests.rs
+++ b/crates/storage/src/database/tests.rs
@@ -3312,3 +3312,173 @@ fn a_dropped_table_is_forgotten() {
         db.close().await.unwrap();
     });
 }
+
+/// Two tables, of which only the first one stays, with one row or none. The
+/// pages of the second one are on the list of free pages. Then the last ID on
+/// the first list page, which the next allocation takes, is `target`.
+async fn setup_with_a_used_page_on_the_list(
+    e: &SimEnv,
+    with_row: bool,
+    target: impl AsyncFnOnce(&Database<SimEnv>) -> PageId,
+) {
+    let plain = Schema {
+        indexes: vec![],
+        ..schema()
+    };
+    let db = start(e).await;
+    let kept = db.create_table(plain.clone()).await.unwrap();
+    if with_row {
+        insert(&kept, &row(1, "kept", None)).await.unwrap();
+    }
+    let dropped = db.create_table(schema()).await.unwrap();
+    insert(&dropped, &row(1, "gone", None)).await.unwrap();
+    db.drop_table(&dropped).await.unwrap();
+    drop(dropped);
+    e.sleep(std::time::Duration::from_secs(5)).await;
+    let target = target(&db).await;
+    db.checkpoint().await.unwrap();
+    let cluster_id = db.store().log().cluster_id;
+    drop(kept);
+    db.close().await.unwrap();
+    tamper_page_where(
+        e,
+        cluster_id,
+        |_, b| b[4] == 8,
+        |b| {
+            let last = (48..PAGE_SIZE - 8)
+                .step_by(8)
+                .take_while(|&at| b[at..at + 8] != [0; 8])
+                .last()
+                .expect("an empty list");
+            b[last..last + 8].copy_from_slice(&target.get().to_le_bytes());
+        },
+    )
+    .await;
+}
+
+/// Question 11: the free list names the root of a table's tree of rows. The
+/// first row of that table needs a page while the same root is pinned.
+#[test]
+fn review_b1_free_list_that_names_a_pinned_page_must_not_panic() {
+    run(|e| async move {
+        let root = async |db: &Database<SimEnv>| db.tables().await.unwrap()[0].rows;
+        setup_with_a_used_page_on_the_list(&e, false, root).await;
+        let db = Database::open(e.clone(), config()).await.unwrap();
+        let plain = Schema {
+            indexes: vec![],
+            ..schema()
+        };
+        let table = db.reopen(TableId::new(1), &plain).await.unwrap();
+        let error = insert(&table, &row(1, "one", None)).await.unwrap_err();
+        assert_eq!(error.sqlstate(), SqlState::DATA_CORRUPTED, "{error}");
+    });
+}
+
+/// Question 11: the free list names a page of rows of another table. A new
+/// table must not take it silently.
+#[test]
+fn review_b1_free_list_must_not_give_away_the_rows_of_another_table() {
+    run(|e| async move {
+        let page = async |db: &Database<SimEnv>| {
+            let owner = Owner::table(TableId::new(1)).unwrap().raw();
+            let permit = db.store().pool().permit(1).await.unwrap();
+            for id in (2..64).map(PageId::new) {
+                let pin = permit.page(id).await.unwrap();
+                let is_it = |p: columnite_buffer::access::Page<'_>| {
+                    p.page_type() == Some(columnite_buffer::page::PageType::HotRow)
+                        && p.owner() == owner
+                };
+                if pin.read(is_it).unwrap() {
+                    return id;
+                }
+            }
+            panic!("no page of rows");
+        };
+        setup_with_a_used_page_on_the_list(&e, true, page).await;
+        let db = Database::open(e.clone(), config()).await.unwrap();
+        let plain = Schema {
+            indexes: vec![],
+            ..schema()
+        };
+        let other = db.create_table(plain.clone()).await;
+        let answer = match db.reopen(TableId::new(1), &plain).await {
+            Ok(kept) => kept.get(FIRST_ROW).await.map(|_| ()),
+            Err(error) => Err(error),
+        };
+        assert!(
+            answer.is_ok(),
+            "create table: {:?}, the row of the other table: {answer:?}",
+            other.map(|_| "accepted"),
+        );
+    });
+}
+
+/// Question 11: the system root says that the next index has the highest
+/// number there is. A table without an index does not need one.
+#[test]
+fn review_b1_highest_next_index_must_not_panic() {
+    run(|e| async move {
+        let db = start(&e).await;
+        db.checkpoint().await.unwrap();
+        let cluster_id = db.store().log().cluster_id;
+        db.close().await.unwrap();
+        tamper_page_where(
+            &e,
+            cluster_id,
+            |_, b| b[4] == 7,
+            |b| b[36..40].copy_from_slice(&u32::MAX.to_le_bytes()),
+        )
+        .await;
+        let error = match Database::open(e.clone(), config()).await {
+            Err(error) => error.sqlstate(),
+            Ok(db) => {
+                let plain = Schema {
+                    indexes: vec![],
+                    ..schema()
+                };
+                match db.create_table(plain).await {
+                    Err(error) => error.sqlstate(),
+                    Ok(_) => return,
+                }
+            }
+        };
+        assert_eq!(error, SqlState::DATA_CORRUPTED);
+    });
+}
+
+/// Question 13: a unique violation fails the transaction, what follows gets
+/// `25P02`, and a savepoint brings it back with what was before.
+#[test]
+fn review_b1_a_unique_violation_leaves_what_a_savepoint_had() {
+    run(|e| async move {
+        let db = start(&e).await;
+        let table = db.create_table(schema()).await.unwrap();
+        let mut t = db.begin(Level::ReadCommitted);
+        table.insert_in(&mut t, &row(1, "one", None)).await.unwrap();
+        let savepoint = t.savepoint().unwrap();
+        table.insert_in(&mut t, &row(2, "two", None)).await.unwrap();
+        let error = table.insert_in(&mut t, &row(1, "x", None)).await;
+        let error = error.unwrap_err().sqlstate();
+        assert_eq!(error, SqlState::UNIQUE_VIOLATION);
+        assert!(t.has_failed());
+        let error = table.insert_in(&mut t, &row(3, "x", None)).await;
+        assert_eq!(error.unwrap_err().sqlstate().as_str(), "25P02");
+        t.rollback_to(savepoint).await.unwrap();
+        table
+            .insert_in(&mut t, &row(4, "four", None))
+            .await
+            .unwrap();
+        t.commit().await.unwrap();
+        let found: Vec<_> = rows(&table)
+            .await
+            .into_iter()
+            .map(|r| r.1[0].clone())
+            .collect();
+        assert_eq!(found, [Datum::Int4(1), Datum::Int4(4)]);
+        // The key of the row that was undone is free again.
+        insert(&table, &row(2, "again", None)).await.unwrap();
+        checked(&db).await.unwrap();
+        drop(table);
+        db.close().await.unwrap();
+    });
+}
diff --git a/crates/storage/src/store/tests.rs b/crates/storage/src/store/tests.rs
index 96954ec..0f9d307 100644
--- a/crates/storage/src/store/tests.rs
+++ b/crates/storage/src/store/tests.rs
@@ -2228,3 +2228,80 @@ fn a_checkpoint_follows_undo() {
     })
     .unwrap();
 }
+
+/// Question 11: the log has a compensation whose `prev` leads into the body
+/// of another record, where something lies that has the checksum of a record
+/// at this place and whose own `prev` is itself. No scan has seen it. The
+/// opening has to refuse it, not to undo it for ever.
+#[test]
+fn review_b1_undo_must_go_backwards() {
+    use columnite_wal::record::{RecordHeader, Seed, TxnFields, stamp};
+
+    let env = SimEnv::new(1, SimConfig::default());
+    let c = || Config {
+        checkpoints: Checkpoints::OFF,
+        ..transaction_config()
+    };
+    let e = env.clone();
+    env.block_on(async move {
+        create(e.clone(), c().geometry, &c().budget).await.unwrap();
+        let store = Store::open(e, c()).await.unwrap();
+        allocate(&store).await.unwrap();
+        let txn = begin(&store);
+        change_in(&store, &txn, 1).await.unwrap();
+
+        // A change without a transaction, with the false record in its body.
+        let fields = txn.0.forward().unwrap();
+        let pool = store.pool();
+        let permit = pool.permit(1).await.unwrap();
+        let pin = permit.page(PageId::new(1)).await.unwrap();
+        let credit = pool.credit(1024, 1).await.unwrap();
+        let start = store.wal().insert_position();
+        // Header and page prefix, then cell, new and old value.
+        let at = Lsn::new(start.get() + 24 + 16 + 24);
+        let header = RecordHeader {
+            rm: 3,
+            kind: 2,
+            group_end: true,
+            page_images: false,
+            space: 0,
+            txn: Some(TxnFields { prev: at, ..fields }),
+        };
+        let change = [0_u64, 1, 0].map(u64::to_le_bytes).concat();
+        let mut record = Vec::new();
+        let body = raw_page_body(1, 3, 0, None, &change);
+        header.append_to(&body, &mut record).unwrap();
+        stamp(Seed::new(&store.log()), &mut record, at, 0, at);
+        let body = [[5_u64, 0, 0].map(u64::to_le_bytes).concat(), record].concat();
+        let done = pool.with_write(&[&pin], credit, |w| {
+            w.change(0, 3, 2, &body);
+            Ok::<_, ()>(())
+        });
+        done.unwrap().unwrap();
+        drop((pin, permit));
+
+        let second = change_in(&store, &txn, 2).await.unwrap();
+        assert!(second > at);
+        change_in(&store, &txn, 3).await.unwrap();
+        undo_cell(&store, &txn, second, 0, 2).await;
+        undo_cell(&store, &txn, at, 0, 1).await;
+        let end = store.wal().last_group_end();
+        store.wal().wait_durable(end).await.unwrap();
+    })
+    .unwrap();
+    env.crash();
+    // An opening of this log needs some 100.
+    let limit = 20_000;
+    env.sim_disk().set_faults(DiskFaults {
+        crash_after_io: Some(env.sim_disk().io_count() + limit),
+        ..DiskFaults::default()
+    });
+    let e = env.clone();
+    let error = env.block_on(async move { Store::open(e, c()).await.err().map(|e| e.sqlstate()) });
+    assert_eq!(
+        error,
+        Ok(Some(SqlState::DATA_CORRUPTED)),
+        "after {} operations of the disk",
+        env.sim_disk().io_count()
+    );
+}
diff --git a/crates/storage/src/transaction/tests.rs b/crates/storage/src/transaction/tests.rs
index 71ce16e..70670fb 100644
--- a/crates/storage/src/transaction/tests.rs
+++ b/crates/storage/src/transaction/tests.rs
@@ -1156,3 +1156,21 @@ fn a_change_that_does_not_fit_any_more_stops_the_database() {
         assert_eq!(error.sqlstate(), SqlState::DATA_CORRUPTED);
     });
 }
+
+/// Question 12: what savepoints need is refused at some point, or at least
+/// counted in the memory budget.
+#[test]
+fn review_b1_savepoints_must_not_take_memory_without_a_bound() {
+    run(|w| async move {
+        const NUMBER: usize = 8_000_000;
+        let before = w.budget.used();
+        let mut t = w.db.begin(Level::ReadCommitted);
+        let refused = (0..NUMBER).any(|_| t.savepoint().is_err());
+        let list = t.core.savepoints.borrow().capacity() * size_of::<(Savepoint, usize)>();
+        let counted = w.budget.used() - before;
+        assert!(
+            refused || counted >= list,
+            "one client has {list} bytes of savepoints, of which {counted} are counted"
+        );
+    });
+}
```

## 5. Limits

- F3 is shown at the store level with the test's own cell changes, not with real row records. The code in `undo.rs` and `analysis.rs` is the same. The comment "needs some 100" in that test is an estimate I did not measure.
- For F2, the path through redo of a crafted log is by trace, not by test.
- Not run: `cargo xtask ci`, clippy on my tests, the simulator scenarios, and `columnitectl check` on the crafted files. So I did not confirm that `check` finds the damage of F1 and F5.
- Not read, or only in part: `crates/storage/src/store/checkpointer.rs`, `crates/storage/src/manifests.rs`, most of the log writer. I could not determine whether a very large but accepted `next_slot` makes the page file grow by a huge amount.
- Not measured: growth from many open sessions, statements or snapshots of one client. A limit on sessions belongs to a later milestone.
- **Rule 1:** I followed it. I did not open `docs/review/reports/`, `docs/review/audits/`, `git log` or `git show`, and I read no other checkout. One caveat: my environment's automatic context showed the subject lines of five recent commits of the *main* checkout. One of them is about bounding what clients can grow beside versions, which touches the topic of F4. I had not asked for them and did not open them. F4 rests on the trace and test above.
