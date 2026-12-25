# Follow-up review B1F: lens B part 1 (Q11, Q12, Q13), diff `0e9ec20..08f207e`

## 1. Verdict: `reject`

The fix for a free list that names a page in use covers two cases: pages the operation has pinned, and tree roots. One more case still **aborts the server**: a page whose old rows an open transaction may have to restore. A variant **stops the database, and the next opening is refused with `XX001`**. Both need a crafted (or lost-write) list page with valid checksums. The brief lists "a panic that … a crafted file can cause" as blocking.

P2-A10 accepts that such a page is given out again, but names only one effect: "the rows on it are lost" (`docs/design/06-phase-2-decisions.md:1783`). If the maintainer decides that this limit also covers an abort and a refused opening, F1 is no longer blocking. The design does not say so today.

I found no defect in the other fixes.

## 2. Findings

### F1 (blocking, Q11): a free list that names a page with undoable changes aborts the server, or makes the database unopenable

**Location**
- `crates/storage/src/table.rs:1024-1029` (`add_page`) takes the page.
- `crates/buffer/src/pool.rs:931` (the new check) compares only with pages pinned in the same group.
- `crates/storage/src/table/within.rs:836` is the assertion that panics.

**Scenario**
1. The last ID on the first list page is a page of rows, P, of table 1.
2. A transaction deletes the 8 rows of P. `Versions::holds` now keeps 16,000 bytes for P.
3. A later insert fills the last page and calls `add_page`, which gets P. Nobody has P pinned, so the new check passes and P is initialised as an empty page.
4. The insert is logged. Then `assert!(held <= room)` fails: `undo needs 16000 bytes of 14080`. The release profile has `panic = "abort"`.

**Variant with 7 deleted rows**
- The assertion holds, but the rollback cannot restore the rows.
- `Core::is_final` (`transaction.rs:1009`) stops the database for everybody.
- If the log was durable, the next `Database::open` fails with `Redo(Lsn(1216592), Some(PageId(3)))`, `XX001`. Undo of that transaction would meet the same page at each later opening (inferred; I opened once).

From reading the code, not tested: if P belongs to *another* table, the assertion does not see it, since holds are per table. The rollback in that other table would still fail in the same way.

**Evidence:** two tests that fail on the unchanged code, in the `dev` and `sim` profiles.

**Suggested fix**
- *Smallest:* in `add_page`, before the credit, refuse with `TableError::Damaged(page)` if `t.versions.borrow().in_use(page)`. I tried this line; both tests pass with it. I then reverted it. It does not cover pages of other tables, or index splits.
- *Better:* read the page when it is reused (`Permit::reuse`, `pool/mapping.rs:426`) and look at the owner in its header.
  - Only `free_step` gives pages back (`transaction/dead.rs`), always those of dropped trees, and IDs of tables and indexes are not used again.
  - So a page whose owner is still live on the system root is in use, and can be refused with `XX001` before anything is logged.
  - This questions the claim that the engine "cannot know without reading all trees". It would also stop the silent loss of rows, for one extra read per reused page. I have not built it.

### F2 (low, Q11): a crafted log panics an opening in builds with debug assertions

**Location:** `crates/storage/src/store/analysis.rs:182,198,213`; `crates/txn/src/manager.rs:227`.

**Scenario:** a transaction has changes 1, 2 and 3. A first compensation is right. The second goes back to a record *before* change 1, but not to 0. The rule for two compensations in a row is only `t.prev < seen.last.prev`. The new count check passes, since the count is 1 and the position is not 0. `finish` hands out `undo < first`, and `Manager::recovered` hits `debug_assert!(first <= undo …)`.

Without debug assertions, `undo.rs:158` refuses it with `XX001`, so released servers are not affected. The assertion is older than the diff; the new check is where this should have been caught.

**Fix:** in `finish`, return `PoolError::Redo(seen.undo, None)` if `seen.undo < first`. Tried: the test passes. Reverted.

### F3 (low, test gap): `review_b1_undo_must_go_backwards` does not test the guard it was written for

With `&& t.prev < at` removed (`store/undo.rs:166`), the test still passes. The new count (`undo.rs:103`) also ends the loop, so there are two guards and no hole. But nobody would notice the loss of the first one. Fix: test `reversal` directly, or say that the count is the bound.

## 3. Answers (only for what the diff changes)

- **Q11: no** — F1: `table.rs:1024` with `within.rs:836` panics, and the variant stops the database. Parts that hold:
  - A new page that is pinned by the operation is refused before the log group begins (`pool.rs:931`).
  - A new page that is a root is refused before anything is logged (`database.rs:524,703`, `system.rs:415`).
  - The next IDs have an upper limit, and the last index ID works across an opening (`system.rs:269,355`).
  - A compensation that skips to the start is refused (`analysis.rs:198`).
  - Undo ends for any log (`undo.rs:103,166`).
- **Q12: yes, for the changed code, within the limits the design names** —
  - Savepoints without a change take no memory; each further entry has an item that pays (`transaction.rs:1434`).
  - A cancelled wait leaves no waker (`transaction.rs:830`).
  - The base charge is asked for with the first charge (`transaction.rs:1189`) and returned with the list or the lock-only commit (`transaction.rs:775,1556`).
  - The end of a transaction looks at others only if somebody waits (`manager.rs:340`).
  - Filling an index decodes at most 32 rows at a time (`table/index.rs:201`).
  - Open transactions and held statements are still unbounded. P2-A13 names that as a known limit until 2B.
  - Information in errors: the diff adds no error that carries data of others.
- **Q13: yes, except for F1** —
  - `PoolError::Mapping` is `XX001` (`pool/error.rs:129`).
  - An evicted transaction gets `53100` from `rollback_to`, not "no such savepoint" (`transaction.rs:1472,146`).
  - Too little memory for unfinished transactions is `53200`, before the pool starts (`analysis.rs:238`).
  - Used-up IDs give `TooManyTables`, and the next opening accepts the page.
  - In F1, the state after the error is not the one the design names.

## 4. Tests

**Baseline** before my tests: `cargo nextest run -p columnite-storage -p columnite-txn -p columnite-buffer -p columnite-wal`: 646 passed, 1 skipped.

**Mine**

| Test | What it tries | Unchanged code | One-line change |
| --- | --- | --- | --- |
| `review_b1f_a_free_page_that_undo_needs_must_not_panic` | F1 with 8 rows | **FAIL** (dev and sim) | passes with the `in_use` check |
| `review_b1f_a_free_page_that_undo_needs_must_not_stop_all` | F1 with 7 rows, then an opening | **FAIL** (dev and sim) | passes with the `in_use` check |
| `review_b1f_undo_before_the_first_change` | F2 | **FAIL** (dev), passes in sim | passes with the check in `finish` |
| `review_b1f_the_last_index_id` | next index ID is 2^31 − 1 | pass | `this.next_index..=MAX_NEXT` → `..MAX_NEXT`: FAIL |

Last lines on the unchanged code (dev), exit 100:

```
panicked at crates/txn/src/manager.rs:227:9: assertion failed: first <= undo && id.get() < self.next()
panicked at crates/storage/src/table/within.rs:836:13: undo needs 16000 bytes of 14080
panicked at crates/storage/src/database/tests.rs:3554:5: assertion `left == right` failed
  left: (Err(Store(Pages(Log(Stopped { operation: "undo", file: "pages/main.db", cause: InvalidInput("a change that does not fit to its page") })))), Err(Store(Pages(Redo(Lsn(1216592), Some(PageId(3)))))))
 right: (Ok(()), Ok(()))
Summary 4 tests run: 1 passed, 3 failed, 313 skipped
```

The same command with `--cargo-profile sim`: 2 passed, 2 failed (both F1), exit 100.

`review_b1f_the_last_index_id` with its mutation, exit 100:

```
left: Err(Damaged(PageId(1)))   right: Ok(IndexId(2147483647))
Summary 1 test run: 0 passed, 1 failed, 316 skipped
```

**The author's tests, each with a mutation**

| Mutation | Test | Result |
| --- | --- | --- |
| duplicate check in `write_group` off | `review_b1_free_list_that_names_a_pinned_page_must_not_panic` | FAIL (`pool.rs:479`) |
| `can_add` off in `create_table` | `review_a_free_page_that_is_a_root` | FAIL (`pool.rs:2183`) |
| `Registered::drop` removes nothing | `b2_cancelled_savepoint_retries` | FAIL |
| eviction not looked at in `rollback_to` | `b2_cancelled_savepoint_retries` | FAIL |
| count check in `follow` off | `broken_chains_are_refused`, `review_second_compensation_cannot_skip_an_insert` | FAIL, both |
| `t.prev < at` removed | `review_b1_undo_must_go_backwards` | **still passes** (F3) |

Each failing run ended with exit 100, the passing one with 0. I reverted every mutation.

**Simulator**, seeds 700000 to 701499 of `table`, `catalog`, `storage` and `lists`: 0 failed, exit 0. They do not reach F1, which needs a list page that is intact but wrong.

**Test source.** The tests are uncommitted in the checkout: `/Volumes/WD-Blue/Projects/columnite/columnite-review-b1f/crates/storage/src/database/tests.rs` and `.../crates/storage/src/store/tests.rs`. `git status` shows no other change. Diff:

```diff
diff --git a/crates/storage/src/database/tests.rs b/crates/storage/src/database/tests.rs
index 1e49d23..cbe0305 100644
--- a/crates/storage/src/database/tests.rs
+++ b/crates/storage/src/database/tests.rs
@@ -3475,3 +3475,134 @@ fn review_b1_a_unique_violation_leaves_what_a_savepoint_had() {
         db.close().await.unwrap();
     });
 }
+
+/// Follow-up review B1F (Q11): the free list names a page of rows of the same
+/// table, which nobody has pinned. An open transaction has deleted its rows, so
+/// it still holds their bytes, when an insert gets the page as a new one.
+async fn insert_into_a_page_that_undo_needs(e: SimEnv, deleted: u64) {
+    let plain = || Schema {
+        indexes: vec![],
+        ..schema()
+    };
+    let long = "x".repeat(2000);
+    let db = start(&e).await;
+    let table = db.create_table(plain()).await.unwrap();
+    for n in 1..20 {
+        insert(&table, &row(n, &long, None)).await.unwrap();
+    }
+    let dropped = db.create_table(schema()).await.unwrap();
+    db.drop_table(&dropped).await.unwrap();
+    drop(dropped);
+    e.sleep(std::time::Duration::from_secs(5)).await;
+    let target = {
+        let owner = Owner::table(TableId::new(1)).unwrap().raw();
+        let permit = db.store().pool().permit(1).await.unwrap();
+        let mut found = None;
+        for id in (2..64).map(PageId::new) {
+            let Ok(pin) = permit.page(id).await else {
+                break;
+            };
+            let has_first = |page: columnite_buffer::access::Page<'_>| {
+                let first = |hot: hot::HotPage<'_>| hot.base() == FIRST_ROW;
+                page.owner() == owner && hot::HotPage::open(page).is_some_and(first)
+            };
+            if pin.read(has_first).unwrap() {
+                found = Some(id);
+            }
+        }
+        found.expect("no page of rows")
+    };
+    db.checkpoint().await.unwrap();
+    let cluster_id = db.store().log().cluster_id;
+    drop(table);
+    db.close().await.unwrap();
+    tamper_page_where(
+        &e,
+        cluster_id,
+        |_, b| b[4] == 8,
+        |b| {
+            // The last one on the first list page goes first.
+            let count = usize::from(u16::from_le_bytes([b[28], b[29]]));
+            let at = 48 + 8 * (count - 1);
+            b[at..at + 8].copy_from_slice(&target.get().to_le_bytes());
+        },
+    )
+    .await;
+    let db = Database::open(e.clone(), config()).await.unwrap();
+    let table = db.reopen(TableId::new(1), &plain()).await.unwrap();
+    let mut t = db.begin(Level::ReadCommitted);
+    let statement = t.statement().unwrap();
+    for id in 1..=deleted {
+        let done = table.delete_in(&mut t, &statement, id.into()).await;
+        done.unwrap();
+    }
+    for n in 100..120 {
+        let done = table.insert_in(&mut t, &row(n, &long, None)).await;
+        if let Err(error) = done {
+            assert_eq!(error.sqlstate(), SqlState::DATA_CORRUPTED, "{error}");
+            break;
+        }
+    }
+    // The server must go on for others, and the next opening too.
+    let wal = db.store().wal();
+    wal.wait_durable(wal.last_group_end()).await.unwrap();
+    let _ = t.rollback().await;
+    let other = db.create_table(plain()).await.map(|_| ());
+    drop((statement, table));
+    let _ = db.close().await;
+    let again = Database::open(e.clone(), config()).await.map(|_| ());
+    assert_eq!((other, again), (Ok(()), Ok(())));
+}
+
+#[test]
+fn review_b1f_a_free_page_that_undo_needs_must_not_panic() {
+    run(|e| insert_into_a_page_that_undo_needs(e, 8));
+}
+
+/// The same with a little less to hold, so that only the rollback notices.
+#[test]
+fn review_b1f_a_free_page_that_undo_needs_must_not_stop_all() {
+    run(|e| insert_into_a_page_that_undo_needs(e, 7));
+}
+
+/// Follow-up review B1F (Q11, Q13): all index IDs but one are given out. What
+/// needs more is refused, and nothing gets onto the system root that the next
+/// opening would refuse.
+#[test]
+fn review_b1f_the_last_index_id() {
+    run(|e| async move {
+        let db = start(&e).await;
+        db.checkpoint().await.unwrap();
+        let cluster_id = db.store().log().cluster_id;
+        db.close().await.unwrap();
+        let next = (1_u32 << 31) - 1;
+        tamper_page_where(
+            &e,
+            cluster_id,
+            |_, b| b[4] == 7,
+            |b| b[36..40].copy_from_slice(&next.to_le_bytes()),
+        )
+        .await;
+        let plain = Schema {
+            indexes: vec![],
+            ..schema()
+        };
+        let db = Database::open(e.clone(), config()).await.unwrap();
+        let refused = db.create_table(schema()).await.map(|_| ());
+        assert_eq!(refused, Err(TableError::TooManyTables));
+        let table = db.create_table(plain.clone()).await.unwrap();
+        insert(&table, &row(1, "one", None)).await.unwrap();
+        let on = || index(&[(0, false)], true);
+        assert_eq!(db.create_index(&table, on()).await, Ok(IndexId::new(next)));
+        let refused = db.create_index(&table, on()).await;
+        assert_eq!(refused, Err(TableError::TooManyTables));
+        drop(table);
+        db.checkpoint().await.unwrap();
+        db.close().await.unwrap();
+        let db = Database::open(e.clone(), config()).await.unwrap();
+        // The next one is 2^31 now: all are given out, which is no damage.
+        assert_eq!(db.tables().await.unwrap().len(), 1);
+        db.create_table(plain).await.unwrap();
+        db.close().await.unwrap();
+    });
+}
diff --git a/crates/storage/src/store/tests.rs b/crates/storage/src/store/tests.rs
index fb3ac26..f5bf076 100644
--- a/crates/storage/src/store/tests.rs
+++ b/crates/storage/src/store/tests.rs
@@ -2340,3 +2340,37 @@ fn review_b1_undo_must_go_backwards() {
         env.sim_disk().io_count()
     );
 }
+
+/// Follow-up review B1F (Q11): the second of two compensations goes back to
+/// before the first change of its transaction, not to 0. The number of changes
+/// fits then. The opening has to refuse that, not to panic.
+#[test]
+fn review_b1f_undo_before_the_first_change() {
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
+        let other = begin(&store);
+        let before = change_in(&store, &other, 1).await.unwrap();
+        commit(&store, other).await;
+        let txn = begin(&store);
+        change_in(&store, &txn, 2).await.unwrap();
+        let second = change_in(&store, &txn, 3).await.unwrap();
+        change_in(&store, &txn, 4).await.unwrap();
+        undo_cell(&store, &txn, second, 0, 3).await;
+        undo_cell(&store, &txn, before, 0, 2).await;
+        let end = store.wal().last_group_end();
+        store.wal().wait_durable(end).await.unwrap();
+    })
+    .unwrap();
+    env.crash();
+    let e = env.clone();
+    let error = env.block_on(async move { Store::open(e, c()).await.err().map(|e| e.sqlstate()) });
+    assert_eq!(error, Ok(Some(SqlState::DATA_CORRUPTED)));
+}
```

## 5. Limits

- Not run: `cargo xtask ci`, the Linux `uring` backend, the coverage gate, and a true `panic = "abort"` build. The abort is inferred from the release profile in `Cargo.toml` and the panic in the `sim` profile, which has the same optimisations but unwinds.
- Not tested: F1 with a page of another table, or through an index split.
- The memory charges (`BASE`, `ENTRY`, `UNFINISHED`) were checked by reading and with the author's tests, not measured with an allocator.
- `columnitectl check` was not run on a crafted file. The diff changes it only through `System::read`.
- The diff is large; I traced the changed functions, not every caller.

**Rule 1:** followed. I did not open `docs/review/reports/`, `docs/review/audits/`, commit messages or `git log`/`git show`. I read the allowed diff for code, tests, `docs/design`, `docs/format`, ADR 0021 and `testing/sim`, and left out its `docs/review` part, of which I saw only the file names in the `--stat` output. The design notes and test comments in the diff mention results of earlier reviews. Five recent commit titles were in my session context from the start; I did not use them.
