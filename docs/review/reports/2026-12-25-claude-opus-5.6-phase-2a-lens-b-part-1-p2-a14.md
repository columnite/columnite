# Follow-up review of `08f207e..f8a9977` (P2-A14 and F2): lens B, part 1

## 1. Verdict: `reject`

The fix works for the case it was written for: a right mapping and a list that names a page whose owner is in use.

`Permit::seems_free` has a hole for crafted files. It takes "this page cannot be read" as "this page is free", even when the read says that **the slot holds an intact page of another ID**. The allocation then overwrites that page. A committed row is lost with no error at the time, and after a crash with an open transaction the next opening is refused with `XX001`. That is "a page with two owners" from the blocking list, applied to a slot. Three tests of mine fail or failed on the unchanged code because of it.

For weighing this:
- It needs a crafted or damaged **mapping leaf** with a right checksum, not only a damaged list.
- By my reading the hole is older than this diff: the old code reused the page without looking at it. I did not run the old code.
- P2-A14 now looks at the page, gets the proof that the slot is in use, and discards it.

## 2. Findings

### F1 (blocking): an allocation overwrites an intact page if the mapping gives a free page that page's slot

**Location:** `crates/buffer/src/pool/mapping.rs:451-467`, the arm `Err(PoolError::Page { .. } | …) => return Ok(true)`. It is used by `allocate` (`:639-651`) and `give_back` (`:595-600`).

**Scenario A: the slot of a live page**
1. The list is right and names free page 4. The mapping entry of page 4 has the slot of page 3, which holds rows of table 1.
2. The database opens, and table 1 is read without a fault.
3. Another client runs `create_table`. `load(4, slot 7)` fails with `PageError::WrongPage { found: 3 }`, so `seems_free` returns `true`.
4. Page 4 is started from empty and written to slot 7.
5. Creation, checkpoint and close all return `Ok`, and `distrusted` is 0.
6. After the next opening, table 1 gives `XX001 … slot holds page 4, expected page 3`. The committed row is gone.

If a transaction had changed that page and the server is killed, recovery needs page 3 and **`Database::open` itself is refused** with `XX001`.

**Scenario B: a slot that is not given out yet**
1. The entry of a free page names the space page's next slot. The read finds zeros, or lies past the end, so the page is "free" and used there.
2. `extend` later gives the same slot to another page. Its guard `highest` (`:683`) looks only at the last page ID.
3. The first table's page is overwritten, again with every call returning `Ok` and `distrusted` 0.

**Why the code should know better:** redo already has this rule. `Pool::free_for` (`pool.rs:1610-1645`) refuses a slot that "holds no page of another ID … Slots are never given out twice, so a page that the slot holds intact is this one". A free page keeps its ID and slot, so `WrongPage` is never a false suspicion.

The design says of an unreadable page in use that "its rows could not be read before either" ("What stays open"). That is false here: page 3 was readable under its own ID.

**Evidence:** tests T1, T2 and T3 below.

**Suggested fix:** `seems_free` should return `Ok(false)` in three cases:
1. the load fails with `PageError::WrongPage`;
2. `slot` is at or above the space page's next slot;
3. another page in memory has that slot. Without this, a live page that was not written yet still looks like `NeverWritten`.

I tried them step by step:

| Conditions | Result |
|---|---|
| 1 | T1 and T2 pass |
| 1 + 2 | T3 still fails: the simulated disk reports two overlapping writes of one slot |
| 1 + 2 + 3 | T1–T4 and all pool tests pass (83 of 83) |

My version of condition 3 scans `state.table`, which is O(frames) per listed page. A real fix should use something cheaper, such as a set of slots in memory. The allocation then goes on at the end of the file, as P2-A14 intends.

### F2 (minor, by trace only): one bad ID of another kind still blocks every allocation, also after a restart

**Location:** `mapping.rs:505-517` and `:532-534`.

An ID on the list that is out of range, there twice, or not mapped gives `Err(Mapping)` from `take`, before `seems_free` is asked. Every later allocation meets the same tail of the list and gets `XX001`. P2-A14 rejected refusing with `XX001` for exactly this reason ("one bad ID at the end of the list would block every allocation, also after a restart").

It is disclosed ("a list page that is damaged itself still refuses"), and nothing is overwritten.

**Suggested fix:** treat these like a distrusted page: leave the list, count it, and use the end of the file. Otherwise, say in the design why they differ.

### F3 (minor, by trace only): a transient read error counts as "free"

**Location:** `mapping.rs:457-458`, `PoolError::Io`.

If the list names a page in use and one read of it fails for a moment, the page is overwritten although a second read could succeed. This needs two faults. The design's reason ("could not be read before either") does not hold for a transient error.

**Suggested fix:** for `Io`, take the pages from the end of the file. That costs space, not data. The existing test `an_unreadable_page_is_used_again` expects the present behaviour and would have to change.

## 3. Answers (only for the files of the diff)

**Q11: no.** A crafted mapping entry silently changes other data and can make the next opening fail (F1, `mapping.rs:457-459`). These parts held:
- A listed page whose owner is in use, in memory or not, is left alone (`mapping.rs:464-466`, `:639-651`; T4).
- `give_back` refuses to make a list page of a page in use (`:597`).
- Crafted system roots cannot name an index twice or share a root (`system.rs`, `System::read`), so ending one owner cannot unprotect another tree.
- A bad tree cannot reach the "given back twice" assertion: `right_end` refuses duplicates first (`btree/src/tree.rs:688-694`).
- An undo position before the first change is refused with `XX001` (`store/analysis.rs:225-228`). Without that filter, `txn/src/manager.rs:227` panics.
- The undo loop ends, because each step must go back (`store/undo.rs`, `t.prev < at`, and `at < first`).

**Q12: yes,** for what the diff changes.
- The set of owners is bounded by the entries of the system root, so a client cannot make it grow without limit.
- Owners begin in the step that logs `ADD` (`database.rs`, `try_create_table` and `new_tree`) and end in the step of the handing over (`dead.rs`, `bury`), with no await between. A dropped future or an eviction therefore leaves no difference; the author's `an_index_being_filled_goes_with_its_table` covers this and passes.
- New cost to others: up to `count` (at most 64) page reads while one task holds the turn to allocate (`mapping.rs:639`). With a bad ID at the tail this repeats for each allocation. The design names both.
- The new message and counter tell a client nothing of other data.

**Q13: yes,** for what the diff changes.
- Damage is `XX001`, and a full disk during the fallback is `53100` (`pool/error.rs`, `sqlstate`).
- `InUse`, which would be an internal error, becomes `Mapping`, so `XX001` (`mapping.rs:460`).
- After a distrusted allocation the planned steps and extra pins are cleared (`mapping.rs:645-649`), so the list is unchanged.
- F1 is a *missing* error, and I count it under Q11.

## 4. Tests

All are in `crates/storage/src/database/tests.rs`. Command: `cargo nextest run -p columnite-storage --no-capture --no-fail-fast -E 'test(review_a14)'`.

**T1 `review_a14_a_free_page_in_the_slot_of_rows`** (F1, scenario A). **Fails on the unchanged code:**
```
other Ok(()), checkpoint Ok(()), distrusted Ok(0)
close Ok(())
the table: XX001 page 3 in slot 7 of pages/main.db: slot holds page 4, expected page 3
test result: FAILED. 0 passed; 1 failed        exit 100
```
With condition 1: `distrusted Ok(1)`, `test result: ok. 1 passed`, exit 0.

**T2 `review_a14_a_free_page_in_the_slot_of_open_changes`** (the same, killed with a transaction open). **Fails on the unchanged code:**
```
other Ok(()), checkpoint Ok(()), distrusted Ok(0)
the opening: XX001 page 3 in slot 7 of pages/main.db: slot holds page 4, expected page 3
test result: FAILED. 0 passed; 1 failed        exit 100
```
With condition 1: `test result: ok. 1 passed`, exit 0.

**T3 `review_a14_a_free_page_in_a_slot_of_later`** (F1, scenario B). **Fails on the unchanged code:**
```
checkpoint Ok(())
distrusted 0
close Ok(())
the table: XX001 page 2 in slot 10 of pages/main.db: slot holds page 6, expected page 2
test result: FAILED. 0 passed; 1 failed        exit 100
```
With conditions 1 + 2 + 3: `distrusted 11`, PASS, exit 0.

**T4 `review_a14_a_page_in_use_that_is_given_back`.** A page of rows with open deletes is given back, as a damaged dropped tree would do. Others grow, the transaction rolls back, then the table is dropped, so its page is given back a second time.
- Unchanged code: `distrusted 6`, `ok. 1 passed`, exit 0.
- Mutation in `seems_free`: `Ok(kind != Some(PageType::FreeList) || is_used)`, so the owner no longer counts. The rollback fails:
```
called `Result::unwrap()` on an `Err` value: Store(Pages(Redo(Lsn(1194152), Some(PageId(3)))))
test result: FAILED. 0 passed; 1 failed        exit 100
```

**Author's test that I cite, `review_b1f_undo_before_the_first_change`.**
- Unchanged: passes, exit 0.
- Mutation in `analysis.rs`: `.filter(|&first| first <= seen.undo)` removed:
```
panicked at crates/txn/src/manager.rs:227:9: assertion failed: first <= undo && id.get() < self.next()
test result: FAILED. 0 passed; 1 failed        exit 100
```

**Wider runs, code unchanged**
- `cargo nextest run -p columnite-storage -p columnite-buffer`: 471 run, 468 passed, 3 failed. The three are T1, T2 and T3.
- Simulator, `--from 50000 --seeds 1500`: `table` 0 failed, `catalog` 0 failed, both exit 0. They do not reach F1.

All mutations and trial fixes are reverted. Nothing is committed. The tests are still in the working tree of `/Volumes/WD-Blue/Projects/columnite/columnite-review-a14` as the only change. The same diff is in `/private/tmp/claude-501/s/865007354209/scratchpad/review_a14_tests.diff`.

```diff
diff --git a/crates/storage/src/database/tests.rs b/crates/storage/src/database/tests.rs
index 353303d..ed4adea 100644
--- a/crates/storage/src/database/tests.rs
+++ b/crates/storage/src/database/tests.rs
@@ -3683,3 +3683,236 @@ fn owners_begin_and_end() {
         db.close().await.unwrap();
     });
 }
+
+/// Follow-up review of P2-A14, lens B1 (Q11): the list is right, but the
+/// mapping gives its last page the slot of a page of rows of the first table.
+/// That slot holds an intact page of another ID, which redo refuses to
+/// overwrite (`Pool::free_for`). An allocation must not overwrite it either.
+async fn a_free_page_in_the_slot_of_rows(e: SimEnv, open: bool) {
+    let plain = || Schema {
+        indexes: vec![],
+        ..schema()
+    };
+    let db = start(&e).await;
+    let kept = db.create_table(plain()).await.unwrap();
+    insert(&kept, &row(1, "kept", None)).await.unwrap();
+    let dropped = db.create_table(schema()).await.unwrap();
+    insert(&dropped, &row(1, "gone", None)).await.unwrap();
+    db.drop_table(&dropped).await.unwrap();
+    drop(dropped);
+    db.quiet().await;
+    let used = page_of_rows(&db).await;
+    let permit = db.store().pool().permit(1).await.unwrap();
+    let free = *permit.free_pages().await.unwrap().last().unwrap();
+    drop(permit);
+    db.checkpoint().await.unwrap();
+    let cluster_id = db.store().log().cluster_id;
+    drop(kept);
+    db.close().await.unwrap();
+    let leaf = PageId::new(1 << 63 | 1 << 56);
+    tamper_page_where(
+        &e,
+        cluster_id,
+        |h, _| h.page_id == leaf,
+        |b| {
+            let at = |id: PageId| 32 + 16 * usize::try_from(id.get()).unwrap();
+            let slot = b[at(used)..at(used) + 4].to_vec();
+            b[at(free)..at(free) + 4].copy_from_slice(&slot);
+        },
+    )
+    .await;
+
+    let db = Database::open(e.clone(), config()).await.unwrap();
+    let first = db.reopen(TableId::new(1), &plain()).await.unwrap();
+    assert_eq!(get(&first, FIRST_ROW).await, Some(row(1, "kept", None)));
+    let mut t = db.begin(Level::ReadCommitted);
+    if open {
+        let statement = t.statement().unwrap();
+        let done = first.delete_in(&mut t, &statement, FIRST_ROW).await;
+        done.unwrap();
+        // The simulated disk refuses two writes of one slot at a time.
+        db.checkpoint().await.unwrap();
+    }
+    // Somebody else, who never touches the first table.
+    let other = db.create_table(plain()).await.map(|_| ());
+    let checkpoint = db.checkpoint().await.map(|_| ());
+    let distrusted = db.space().await.map(|s| s.distrusted);
+    println!("other {other:?}, checkpoint {checkpoint:?}, distrusted {distrusted:?}");
+    if open {
+        // The server is killed with the transaction open.
+        std::mem::forget((t, first, db));
+        return;
+    }
+    drop((t, first));
+    println!("close {:?}", db.close().await);
+}
+
+/// What the next opening finds.
+async fn the_row_is_kept(e: SimEnv) {
+    let plain = Schema {
+        indexes: vec![],
+        ..schema()
+    };
+    let opened = Database::open(e, config()).await;
+    let db = opened.unwrap_or_else(|e| panic!("the opening: {} {e}", e.sqlstate()));
+    let first = db.reopen(TableId::new(1), &plain).await;
+    let first = first.unwrap_or_else(|e| panic!("the table: {} {e}", e.sqlstate()));
+    assert_eq!(get(&first, FIRST_ROW).await, Some(row(1, "kept", None)));
+    drop(first);
+    db.close().await.unwrap();
+}
+
+#[test]
+fn review_a14_a_free_page_in_the_slot_of_rows() {
+    run(|e| async move {
+        a_free_page_in_the_slot_of_rows(e.clone(), false).await;
+        the_row_is_kept(e).await;
+    });
+}
+
+#[test]
+fn review_a14_a_free_page_in_the_slot_of_open_changes() {
+    let env = SimEnv::new(1, SimConfig::default());
+    let work = a_free_page_in_the_slot_of_rows(env.clone(), true);
+    env.block_on(work).unwrap();
+    env.crash();
+    env.block_on(the_row_is_kept(env.clone())).unwrap();
+}
+
+/// Follow-up review of P2-A14, lens B1 (Q11, Q12): a damaged dropped tree gives
+/// back a page of rows that an open transaction has changed. Others grow, the
+/// transaction rolls back, and then the table is dropped, so that the page is
+/// given back a second time.
+#[test]
+fn review_a14_a_page_in_use_that_is_given_back() {
+    run(|e| async move {
+        let plain = || Schema {
+            indexes: vec![],
+            ..schema()
+        };
+        let long = "x".repeat(2000);
+        let db = start(&e).await;
+        let table = db.create_table(plain()).await.unwrap();
+        for n in 1..20 {
+            insert(&table, &row(n, &long, None)).await.unwrap();
+        }
+        let gone = db.create_table(schema()).await.unwrap();
+        db.drop_table(&gone).await.unwrap();
+        drop(gone);
+        db.quiet().await;
+        let used = page_of_rows(&db).await;
+        let mut t = db.begin(Level::ReadCommitted);
+        let statement = t.statement().unwrap();
+        for id in 1..=8 {
+            let done = table.delete_in(&mut t, &statement, id.into()).await;
+            done.unwrap();
+        }
+        let pool = db.store().pool();
+        {
+            let permit = pool.permit(columnite_buffer::pool::RELEASE_PINS).await;
+            let release = permit.unwrap();
+            let release = release.give_back(&[used]).await.unwrap();
+            let credit = pool.credit_release(0, 0, &release).await.unwrap();
+            let done = pool.with_release(&[], release, credit, |_| Ok::<_, ()>(()));
+            done.unwrap().unwrap();
+        }
+        let other = db.create_table(schema()).await.unwrap();
+        for n in 0..40 {
+            insert(&other, &row(n, &long[..500], None)).await.unwrap();
+        }
+        for n in 100..110 {
+            let done = table.insert_in(&mut t, &row(n, &long, None)).await;
+            done.unwrap();
+        }
+        drop(statement);
+        t.rollback().await.unwrap();
+        db.quiet().await;
+        for n in 1..20 {
+            let seen = get(&table, RowId::new(n)).await;
+            let n = i32::try_from(n).unwrap();
+            assert_eq!(seen, Some(row(n, &long, None)), "{n}");
+        }
+        let distrusted = db.space().await.unwrap().distrusted;
+        println!("distrusted {distrusted}");
+        assert!(distrusted > 2);
+        assert_eq!(db.check_owners().await, Ok(None));
+        db.drop_table(&table).await.unwrap();
+        drop(table);
+        db.quiet().await;
+        let last = db.create_table(schema()).await.unwrap();
+        for n in 0..40 {
+            insert(&last, &row(n, &long[..500], None)).await.unwrap();
+        }
+        for n in 0..40 {
+            for table in [&other, &last] {
+                let seen = get(table, RowId::new(u64::try_from(n).unwrap() + 1)).await;
+                assert_eq!(seen, Some(row(n, &long[..500], None)));
+            }
+        }
+        drop((other, last));
+        db.checkpoint().await.unwrap();
+        db.close().await.unwrap();
+        Database::open(e, config())
+            .await
+            .unwrap()
+            .close()
+            .await
+            .unwrap();
+    });
+}
+
+/// Follow-up review of P2-A14, lens B1 (Q11): the mapping gives a free page the
+/// first slot that is not given out yet. The end of the file gives it to
+/// another page later.
+#[test]
+fn review_a14_a_free_page_in_a_slot_of_later() {
+    run(|e| async move {
+        let plain = || Schema {
+            indexes: vec![],
+            ..schema()
+        };
+        let long = "x".repeat(2000);
+        let db = start(&e).await;
+        let dropped = db.create_table(schema()).await.unwrap();
+        db.drop_table(&dropped).await.unwrap();
+        drop(dropped);
+        db.quiet().await;
+        let permit = db.store().pool().permit(1).await.unwrap();
+        let free = *permit.free_pages().await.unwrap().last().unwrap();
+        let (_, slot) = permit.counters().await.unwrap();
+        drop(permit);
+        db.checkpoint().await.unwrap();
+        let cluster_id = db.store().log().cluster_id;
+        db.close().await.unwrap();
+        let leaf = PageId::new(1 << 63 | 1 << 56);
+        tamper_page_where(
+            &e,
+            cluster_id,
+            |h, _| h.page_id == leaf,
+            |b| {
+                let at = 32 + 16 * usize::try_from(free.get()).unwrap();
+                b[at..at + 4].copy_from_slice(&u32::try_from(slot).unwrap().to_le_bytes());
+            },
+        )
+        .await;
+        let db = Database::open(e.clone(), config()).await.unwrap();
+        let one = db.create_table(plain()).await.unwrap();
+        let first = one.id();
+        insert(&one, &row(1, "kept", None)).await.unwrap();
+        db.checkpoint().await.unwrap();
+        let two = db.create_table(plain()).await.unwrap();
+        for n in 0..60 {
+            insert(&two, &row(n, &long, None)).await.unwrap();
+        }
+        println!("checkpoint {:?}", db.checkpoint().await);
+        println!("distrusted {}", db.space().await.unwrap().distrusted);
+        drop((one, two));
+        println!("close {:?}", db.close().await);
+        let db = Database::open(e, config()).await.unwrap();
+        let one = db.reopen(first, &plain()).await;
+        let one = one.unwrap_or_else(|e| panic!("the table: {} {e}", e.sqlstate()));
+        assert_eq!(get(&one, FIRST_ROW).await, Some(row(1, "kept", None)));
+        drop(one);
+        db.close().await.unwrap();
+    });
+}
```

## 5. Limits

- F2 and F3 are traces, not tests.
- T4 gives the page back through the pool's API. I did not craft the bytes of a dropped tree.
- I did not check whether `columnitectl check` finds two mapping entries with one slot **before** the damage. It is worth a test beside the fix.
- I did not run `cargo xtask ci`, the coverage gate, clippy, the Linux `uring` backend, or the scenarios other than `table` and `catalog`. I did not repeat the measurements in the design.
- The case of a disk that loses the durable end of the log (P2-A8) is only read, not tested.
- Rule 1: I read the code, the brief, the scoped diff and its design section, plus the first five lines of `docs/review/s4-review-prompt.md`. I excluded `docs/review/reports/` and `docs/review/audits/` from the diff and read neither. I saw file names there in `--stat`, and the five newest commit titles were in my starting context. I ran no `git log` or `git show`.
