# Review of milestone 2A: Lens A, part 1 (Q1, 2, 3, 7, 8, 10, and 15 for these)

## 1. Verdict

**approve with findings**

I found no defect in the engine, by trace or by test. All three findings concern the evidence (Q15). F1 falls into the brief's blocking class for Q15: the simulator claims to check that indexes are complete, but it does not see one defect that loses an index entry. The code is correct there, and the fourth test below closes the gap.

## 2. Findings

### F1. Nothing in the repository protects the second check of the index cleaner
- **Severity:** blocking by the letter of Q15. The engine itself is correct.
- **Location:** `crates/storage/src/table/clean.rs:131` (second `is_needed` in `remove_entry`). The claim is in `testing/sim/src/table.rs:14`, point 3.
- **Scenario:** The cleaner finds an entry stale, then waits for the leaf. Meanwhile an update gives the row its old key back and keeps the existing entry. Without the second check, the cleaner erases an entry that is needed, and index readers silently miss a committed row.
- **Evidence:** I replaced the second check by `if false`.
  - All 440 existing tests of `columnite-storage`, `-txn` and `-buffer` pass.
  - The simulator passes: `table` with 10,000 seeds; `catalog`, `lists` and `pages` with 3,000 each; `storage` with 1,500.
  - With a temporary print, `table` (3,000 seeds) reached the window once in 1,009,890 removals, and the mutant passes those seeds too.
  - My fourth test fails on the mutant with `index 1 is wrong`.
- **Probable cause (not proven):** the tables of the scenario are too small for index leaves to be evicted.
- **Fix:** keep the fourth test. Also give some `table` seeds enough rows to evict index leaves, and count the times that the second check says "needed", with a minimum in the coverage test.

### F2. The simulator does not judge whether a wait or a deadlock was justified
- **Severity:** medium. Directed tests cover all three mutants below.
- **Location:** `testing/sim/src/table.rs:1389`, `table/clients.rs:434`, `catalog.rs:893`, `lists.rs` (`From<TableError> for Stop`). Each accepts any `40P01`.
- **Evidence:** these defects pass `table`, `catalog`, `lists`, `pages` (3,000 seeds each) and `storage` (1,500):

| Defect | Place | Existing tests that fail |
| --- | --- | --- |
| No wake after a rollback to a savepoint, so waiters stay until the owner ends (also 10,000 `table` seeds) | `transaction.rs:1000` | 2 |
| The oldest in a circle goes, not the youngest | `manager.rs:832` | 6 |
| Whoever waits for somebody who also waits gets a false deadlock | `manager.rs:835` | 29 |

- **Why:** owners in the scenarios always end soon, so a lost wake only looks like a longer wait.
- **Fix:** keep a wait-for graph in the model. Accept `40P01` only for a circle, and check that the youngest went. Let some owners stay open after `rollback_to` until their waiters have gone on.

### F3. The simulator checks what an error rests on only for some errors
- **Severity:** low.
- **Location:** `testing/sim/src/table/clients.rs:417-425` checks `depends_on` for `Unique`. `tables.rs:512-519` and the `TooOld` branches do not check it for `NoTable`, `NoIndex`, `Serialization` and `TooOld`.
- **Evidence:** I removed `met_commits` at one place at a time. The simulator passes each time, with the seeds of F2.
  - `whole.rs:94`: 1 directed test fails.
  - `index.rs:289`: 1 directed test fails.
  - `transaction.rs:1551`: 2 directed tests fail.
  - `within.rs:616` and `:692`: **no test fails.** By my reading both are redundant for the result, because later calls or the caller's own later commit cover them. I did not prove it.
- **Fix:** after every error, compare `depends_on` with the last commit in the model, as for `Unique`. Remove the two redundant calls, or test them.

## 3. Answers

- **Q1: yes.** Visibility is `ts <= snapshot` plus own changes before the statement (`manager.rs`, `Snapshot::sees`; `versions.rs:151`). `judge` (`versions.rs:443`) and `meet` (`within.rs:624`) give Changed/Moved/Gone at READ COMMITTED and `40001` at REPEATABLE READ (`:644`). `<` for `<=` fails 2,994 of 3,000 `table` seeds; no `40001` fails 2,780.
- **Q2: yes.** Timestamp and commit record are placed in one step (`Txn::commit`, `manager.rs:629` ff.). Snapshots and refusals note the last commit (`met_commits`, `manager.rs:596`), and a commit without a record returns `depends_on`. A snapshot that does not note it fails 100 of 100 `table` seeds.
- **Q3: yes.** Each transaction waits for one other, so a new wait closes at most one circle, broken in that step (`manager.rs:798, 828`). Nobody waits for a transaction with the turn, a permit or granted memory (`within.rs:607`, `whole.rs:154`). A partial undo wakes the waiters (`transaction.rs:1000`). Tests 1 and 2.
- **Q7: yes.** `probe` waits for any active changer of a row with the key, stale entries included (`within.rs:673-710`). The cleaner decides in the step in which it erases (`clean.rs:131`). Tests 1, 3 and 4. Ignoring active changers fails 1,332 of 3,000 `table` seeds.
- **Q8: yes.** The table lock is a version of row 0. DDL waits for all users (`whole.rs:134`, `versions.rs:580`), and new users wait for it. Usable indexes follow from the snapshot and own changes (`versions.rs:520`). Tests 2 and 3.
- **Q10: yes.** Early writes take only pages whose log is durable (`pool.rs:504-566`), and every write waits for its log anyway (`pool.rs:1133`). What a flush needs goes first. Omitting that wait fails all five scenarios run. I did not mutate the early rule itself.
- **Q15 (for these): no.** See F1 to F3. The simulator does catch wrong visibility, lost `40001`, ignored key owners, pages ahead of the log, snapshots that note no commit, locks credited to the wrong statement, and a DROP that does not wait for users.

## 4. Tests

All are in `crates/storage/src/table/index/tests.rs`. They pass on unchanged code. The whole crate with them: `289 tests run: 289 passed, 0 skipped`, exit 0.

**1. `review_a_unique_key_across_savepoints_and_cleaning`**: an insert waits for a key whose owner deletes or moves the row, goes back to a savepoint and stays open, then commits or rolls back. An old reader keeps a stale entry.
- Mutation: remove `self.txn.released();` (`transaction.rs:1000`).
- Unchanged: `1 test run: 1 passed`, exit 0
- Mutated: `panicked at …tests.rs:1294:25: the wait goes on after the rollback to the savepoint`, exit 100

**2. `review_a_circle_through_rows_and_the_table`**: three transactions in a circle through two rows and the table lock, closed by the oldest.
- Mutation: `at.order > youngest.order` → `<` (`manager.rs:832`).
- Unchanged: `1 passed`, exit 0
- Mutated: `panicked at …tests.rs:1357:13: a must wait`, exit 100

**3. `review_an_index_goes_while_its_key_is_waited_for`**: a unique index is dropped while an insert waits for a key in it, in both orders, with commit and rollback.
- Mutation: `Versions::user` always gives `None` (`.filter(|_| false)`, `versions.rs:580` ff.).
- Unchanged: `1 passed`, exit 0
- Mutated: `panicked at …tests.rs:122:9: it ends`, exit 100

**4. `review_a_key_comes_back_during_the_removal`**: see F1. Takes about 6 s.
- Mutation: second `if self.is_needed(…)` → `if false` (`clean.rs:131`).
- Unchanged: `1 passed`, exit 0
- Mutated: `panicked at …tests.rs:194:9: index 1 is wrong`, exit 100

Simulator on unchanged code, seeds from 700000, 1,500 each for `table`, `catalog`, `lists`, `storage`, `pages` and `tree`: 0 failed, exit 0.

```diff
diff --git a/crates/storage/src/table/index/tests.rs b/crates/storage/src/table/index/tests.rs
index a2fc991..141a0f7 100644
--- a/crates/storage/src/table/index/tests.rs
+++ b/crates/storage/src/table/index/tests.rs
@@ -1253,3 +1253,236 @@ fn a_dropped_index_refuses_nothing() {
         assert_eq!(see(&table, &mut old).await, (vec![1, 2, 3, 4, 5], vec![1]));
     });
 }
+
+/// Review 2A (Q3, Q7): a unique key while its owner deletes the row, moves the
+/// key away or only goes back, with old readers and stale entries around.
+#[test]
+fn review_a_unique_key_across_savepoints_and_cleaning() {
+    for moves in [false, true] {
+        for commits in [false, true] {
+            run(move |e, db, table| async move {
+                db.create_index(&table, on(0, true)).await.unwrap();
+                fill_with(&db, &table, 5, 10).await;
+                let mut old = db.begin(RR);
+                assert_eq!(see(&table, &mut old).await.0, [1, 2, 3, 4, 5]);
+                let give = async |a: &mut Transaction<SimEnv>| {
+                    let statement = a.statement().unwrap();
+                    let done = if moves {
+                        let change = key(9);
+                        table.update_in(a, &statement, 1.into(), &change).await
+                    } else {
+                        table.delete_in(a, &statement, 1.into()).await
+                    };
+                    done.unwrap();
+                };
+                let mut a = db.begin(RC);
+                // An own change before the savepoint keeps `a` a writer.
+                table.insert_in(&mut a, &row(50, None, 1)).await.unwrap();
+                let point = a.savepoint().unwrap();
+                give(&mut a).await;
+                let wanted = row(1, Some(77), 1);
+                {
+                    // The key may come back, so nobody may have it, and nobody
+                    // may be refused.
+                    let mut b = db.begin(RC);
+                    let mut insert = pin!(table.insert_in(&mut b, &wanted));
+                    waits(&e, insert.as_mut()).await;
+                    a.rollback_to(point).await.unwrap();
+                    // `a` stays open: its undo alone has to end the wait.
+                    e.sleep(Duration::from_millis(50)).await;
+                    let Poll::Ready(done) = once(insert.as_mut()).await else {
+                        panic!("the wait goes on after the rollback to the savepoint");
+                    };
+                    assert_eq!(done, Err(TableError::Unique { index: 1.into() }));
+                }
+                give(&mut a).await;
+                let mut b = db.begin(RC);
+                {
+                    let mut insert = pin!(table.insert_in(&mut b, &wanted));
+                    waits(&e, insert.as_mut()).await;
+                    if commits {
+                        a.commit().await.unwrap();
+                        insert.await.unwrap();
+                    } else {
+                        a.rollback().await.unwrap();
+                        let done = insert.await;
+                        assert_eq!(done, Err(TableError::Unique { index: 1.into() }));
+                    }
+                }
+                // The reader still finds the first row by its stale entry.
+                assert_eq!(see(&table, &mut old).await, (vec![1, 2, 3, 4, 5], vec![1]));
+                b.rollback().await.unwrap();
+                if commits {
+                    // The undone row has left no key, the old version neither.
+                    let _ = table.insert(&wanted).await.unwrap();
+                }
+                let again = table.insert(&wanted).await.map(|_| ());
+                assert_eq!(again, Err(TableError::Unique { index: 1.into() }));
+                assert_eq!(see(&table, &mut old).await, (vec![1, 2, 3, 4, 5], vec![1]));
+            });
+        }
+    }
+}
+
+/// Review 2A (Q3): a circle through the locks of two rows and that of the whole
+/// table. Only the youngest goes, whoever closes it.
+#[test]
+fn review_a_circle_through_rows_and_the_table() {
+    run(|e, db, table| async move {
+        db.create_index(&table, on(0, true)).await.unwrap();
+        db.create_index(&table, on(1, false)).await.unwrap();
+        fill_with(&db, &table, 3, 10).await;
+        let (mut a, mut b, mut c) = (db.begin(RC), db.begin(RC), db.begin(RC));
+        let of_a = a.statement().unwrap();
+        let eleven = [(1, Datum::Int4(11))];
+        table
+            .update_in(&mut a, &of_a, 1.into(), &eleven)
+            .await
+            .unwrap();
+        let of_c = c.statement().unwrap();
+        table.lock_in(&mut c, &of_c, 2.into()).await.unwrap();
+        let of_b = b.statement().unwrap();
+        let ten = [(1, Datum::Int4(10))];
+        table
+            .update_in(&mut b, &of_b, 3.into(), &ten)
+            .await
+            .unwrap();
+        {
+            // c waits for a, which is a user, b for c's row, and a for b's.
+            let mut drops = Box::pin(db.drop_index_in(&mut c, &table, 2.into()));
+            waits(&e, drops.as_mut()).await;
+            let mut second = Box::pin(table.update_in(&mut b, &of_b, 2.into(), &ten));
+            let mut first = pin!(table.update_in(&mut a, &of_a, 3.into(), &eleven));
+            assert!(once(second.as_mut()).await.is_pending(), "b must wait");
+            assert!(once(first.as_mut()).await.is_pending(), "a must wait");
+            let Poll::Ready(done) = once(drops.as_mut()).await else {
+                panic!("the youngest does not go");
+            };
+            let error = done.unwrap_err();
+            assert_eq!(error.sqlstate(), SqlState::DEADLOCK_DETECTED);
+            drop(drops);
+            assert!(c.has_failed());
+            // It has given its locks up, so the others go on by themselves.
+            e.sleep(Duration::from_millis(50)).await;
+            let Poll::Ready(done) = once(second.as_mut()).await else {
+                panic!("b waits for one that has failed");
+            };
+            done.unwrap();
+            drop(second);
+            assert!(once(first.as_mut()).await.is_pending(), "b has the row");
+            b.commit().await.unwrap();
+            let done = first.await.unwrap();
+            assert!(
+                matches!(done, crate::table::Outcome::Changed { .. }),
+                "{done:?}"
+            );
+        }
+        c.rollback().await.unwrap();
+        a.commit().await.unwrap();
+    });
+}
+
+/// Review 2A (Q7, Q8): the index on which an insert waits is dropped, or
+/// stays, while the insert waits for the owner of its key.
+#[test]
+fn review_an_index_goes_while_its_key_is_waited_for() {
+    for commits in [false, true] {
+        for drop_first in [false, true] {
+            run(move |e, db, table| async move {
+                db.create_index(&table, on(0, true)).await.unwrap();
+                let mut a = db.begin(RC);
+                table.insert_in(&mut a, &row(1, None, 1)).await.unwrap();
+                let (mut b, mut c) = (db.begin(RC), db.begin(RC));
+                let wanted = row(1, Some(2), 1);
+                let inserts = async {
+                    let done = table.insert_in(&mut b, &wanted).await;
+                    if done.is_ok() {
+                        b.commit().await.unwrap();
+                    } else {
+                        b.rollback().await.unwrap();
+                    }
+                    done.map(|_| ())
+                };
+                let drops = async {
+                    db.drop_index_in(&mut c, &table, 1.into()).await.unwrap();
+                    c.commit().await.unwrap();
+                };
+                let (mut inserts, mut drops) = (pin!(inserts), pin!(drops));
+                if drop_first {
+                    waits(&e, drops.as_mut()).await;
+                    waits(&e, inserts.as_mut()).await;
+                } else {
+                    waits(&e, inserts.as_mut()).await;
+                    waits(&e, drops.as_mut()).await;
+                }
+                if commits {
+                    a.commit().await.unwrap();
+                } else {
+                    a.rollback().await.unwrap();
+                }
+                let (mut inserted, mut dropped) = (None, false);
+                for _ in 0..200 {
+                    if inserted.is_none()
+                        && let Poll::Ready(done) = once(inserts.as_mut()).await
+                    {
+                        inserted = Some((done, dropped));
+                    }
+                    if !dropped && once(drops.as_mut()).await.is_ready() {
+                        dropped = true;
+                    }
+                    e.sleep(Duration::from_micros(200)).await;
+                }
+                assert!(dropped, "the drop never ends");
+                let (done, after) = inserted.expect("the insert never ends");
+                println!("commits {commits}, drop first {drop_first}: {done:?}, after {after}");
+                if after || !commits {
+                    assert_eq!(done, Ok(()));
+                }
+                let rows = usize::from(commits) + usize::from(done.is_ok());
+                let (keys, usable) = see(&table, &mut db.begin(RC)).await;
+                assert_eq!((keys.len(), usable), (rows, vec![]));
+                // The rows decide whether a new one can be unique.
+                let new = db.create_index(&table, on(0, true)).await.map(|_| ());
+                assert_eq!(new.is_ok(), rows == 1, "{new:?}");
+            });
+        }
+    }
+}
+
+/// Review 2A (Q7, Q15): a key comes back while its old entry is being removed.
+/// Both wait for the leaf, the change first, so it comes between the first
+/// look of the removal at the row and its last step.
+#[test]
+fn review_a_key_comes_back_during_the_removal() {
+    run(|e, db, table| async move {
+        db.create_index(&table, on(1, false)).await.unwrap();
+        fill_with(&db, &table, 3000, 10).await;
+        // Read to push the leaves of the index out.
+        let other = db.create_table(schema()).await.unwrap();
+        for _ in 0..4 {
+            fill_with(&db, &other, 900, 1000).await;
+        }
+        let set = |n: i32| [(1, Datum::Int4(n))];
+        for delay in 0..200 {
+            let id = RowId::new(1 + delay);
+            let there = 1000 + i32::try_from(delay).unwrap();
+            let _ = table.update(id, &set(there)).await.unwrap();
+            // The entry is needed as long as this one can read the version.
+            let mut old = db.begin(RR);
+            drop(old.statement().unwrap());
+            let _ = table.update(id, &set(-there)).await.unwrap();
+            db.quiet().await;
+            let mut from = Some(FIRST_ROW);
+            while let Some(first) = from {
+                from = other.scan(first).await.unwrap().peek().next;
+            }
+            let back = table.clone();
+            let back = e.spawn(async move {
+                let _ = back.update(id, &set(there)).await.unwrap();
+            });
+            e.sleep(Duration::from_micros(delay)).await;
+            drop(old);
+            back.await;
+        }
+    });
+}
```

## 5. Limits

- **Rule 1:** followed. I opened no reports, audits, commit messages or diffs of commits. My environment showed me the titles of the last five commits automatically.
- **Not run:** `cargo xtask ci`, coverage, clippy, the `uring` backend in Docker, and the `wal` and `manifest` scenarios. I wrote no buffer test for Q10; that answer rests on the trace, the existing tests and one mutation.
- **Read only in part:** `wal/src/writer.rs`, `hot/src/page.rs`, `system.rs`, and the simulator's `catalog.rs`. I did not read its `pages.rs`.
- **Limits of the mutation runs:** "the simulator does not see it" holds for the seed counts given, not in general. With visibility `<`, the `catalog` run did not end within 280 s, so I count it as neither caught nor missed.
- **State of the worktree:** nothing is committed and all mutations are reverted. The only change is the test file above, `/Volumes/WD-Blue/Projects/columnite/columnite-db/.claude/worktrees/agent-a61f8c7b7da9eab5a/crates/storage/src/table/index/tests.rs`.
- **Left over:** a build directory at `/private/tmp/claude-501/s/865007354209/scratchpad/target`. Auto mode refused my `pkill` of that `catalog` run. I did not retry, and a later process list no longer showed it.
