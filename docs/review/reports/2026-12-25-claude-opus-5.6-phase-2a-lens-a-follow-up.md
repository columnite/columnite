# Follow-up review, lens A (parts 1 and 2): `0e9ec20..2966195`

## 1. Verdict: `approve with findings`

I found no defect in the engine code of the diff. The three adversarial tests I wrote pass on the unchanged code, and each fails under at least one mutation. There is one real gap in the simulator (F1) and three small follow-ups.

## 2. Findings

### F1 (medium, Q15). The simulator never fills an index from a page with more than 32 live rows, so it cannot see an error in the new portioned filling

- **Location:** `crates/storage/src/table/index.rs:201-203`, the branch `if rows.len() == PORTION { return Some((rows, Some(id(slot)), page)); }`. The filling in the scenarios is at `testing/sim/src/table/tables.rs:423-431` and `testing/sim/src/catalog.rs:702-712`.
- **Scenario:** I changed `id(slot)` to `id(slot + 1)`. Every portion boundary then loses one row from the new index, which is the blocking class "an index that lacks a row that its reader should find".
- **Evidence:**
  - With that defect: `table: 5000 seeds from 0, 0 failed` and `catalog: 5000 seeds from 0, 0 failed`.
  - With `panic!("REACHED")` in place of the `return`, the same 10,000 seeds also gave 0 failures. The branch is never executed.
- **Why it does not block:** nine of the author's own tests in `table::index::tests` fail with the mutation, for example `an_index_over_many_rows` and `a_crash_at_any_time`. Mine fails too. What is missing is the combination of portions with random concurrency, faults and crashes. If you read the brief's Q15 clause strictly ("a class … that the simulator claims to cover and cannot see"), you may rate this higher. I read the claim in the header of `table.rs` as being about the main table, whose indexes exist from the start.
- **Fix:** let some seeds build an index on a table with well over 32 small rows on one page. Add a coverage counter (portions that ended inside a page) and assert on it.

### F2 (low, Q15). No scenario calls `Transaction::release` or uses an old savepoint handle

- **Location:** `testing/sim/src/table/clients.rs:157,172,570` and `testing/sim/src/catalog.rs:456,479` only call `savepoint` and `rollback_to`.
- **Consequence:** the new compressed stack (`keep_savepoints`, `crates/storage/src/transaction.rs:1214`, and `find`, `:1500`) is checked after a release only by directed tests: `old_savepoints_do_not_name_other_states`, and now mine with crashes.
- **Fix:** add a release step to the client in `table`.

### F3 (low, Q15). A coverage threshold was lowered

- **Location:** `testing/sim/src/table.rs`, `sum.partly > 20` became `> 10`. The comment says the old value was reached "by chance".
- **Consequence:** partial freeing of trees is now reached in few seeds, with a weaker guard.
- **Fix:** make the scenario produce that case on purpose.

### F4 (informational). A released savepoint handle can work again

- **Location:** `crates/storage/src/transaction.rs:1500-1505`.
- **Behaviour:** `find` accepts an old handle if depth and last serial number fit. I traced that this is safe for data: serial numbers are never reused and the undo list is a stack, so the same last serial means the same prefix. It is documented at `Savepoint`.
- **Consequence:** SQL savepoint names in 2B must not rely on `NoSavepoint` to detect a released savepoint.

## 3. Answers (only for what the diff changes)

- **Q1: yes** — Row visibility is not changed. Freeing locks at commit takes only `Locked` entries (`transaction.rs:1556-1566`, asserted in `versions.rs:760-774`), and `Locked` changes no row when versions are read (`versions.rs`, `Change::reverse`). My lock test reads all 300 old rows through an old snapshot after that step.
- **Q2: yes** — The commit path up to the record is unchanged. The new block runs after `txn.commit` and only when `done.ts` is `None` (`transaction.rs:1556`). `Committed::end` still carries what was seen (`manager.rs`, `Txn::commit`).
- **Q3: yes** —
  - `waited_for` rises only when the edge is set and falls only in `Drop` of the same `Wait` (`manager.rs:809, 830`). An early return in `release` (`:340`) therefore cannot skip a waiter.
  - `Registered` removes its waker on every exit, including a dropped future (`transaction.rs:576`).
  - An evicted transaction still answers `Evicted`, because `rollback_to` looks for the eviction before the savepoint (`:1472`).
- **Q4: yes** — Savepoint goals come from `Point::length`, and `keep_savepoints` keeps the stack at or below the goal (`:1214`). `savepoint` still ends the run. The base charge stays through a partial undo and is returned once at the end (`arrive`). My tests checked the accounting after every step, and the rows after crashes.
- **Q5: yes** — The new assertion in `UndoSpace::step` (`writer.rs:951-954`) cannot fire from `credit_undo`: it passes `run_len(size)` and `run_need(size)`, and `run_need` is `charge(run_len(size))` (`change.rs:127-129`). `commit` goes through `ask`, not `step`.
- **Q6: yes** —
  - The count rule (`analysis.rs:198-199`) agrees with honest logs. The exemption for transactions whose start is not read is needed: without it, honest logs are refused (mutation M6).
  - The check in undo (`undo.rs:103`) runs before that run is written.
  - `t.prev < at` (`undo.rs:166`) makes undo terminate.
  - Memory is reserved before the pool starts. The reader's part is given back and taken again without an await (`undo.rs:71`).
  - The known gap (a skip in a savepoint rollback, followed by a commit) is documented, and the simulator sees it.
- **Q7: yes** — Unique checks are not changed. `fill` probes each key under the table lock, and `call.check()` follows each probe (`index.rs:134-140`). My filling test uses a unique index.
- **Q8: yes** — Portions continue at the first slot not looked at (`index.rs:201-203`), and the table lock keeps the page stable between them. `can_add` runs before anything is logged (`database.rs:524, 703`) and shares `added` with the apply function, so the two cannot disagree. The upper limit of the IDs matches `Owner` (`system.rs:269, 355`).
- **Q9: yes for an undamaged list, no for a damaged one** — A new page that is also pinned by the same operation, or listed twice, is refused before the group begins (`pool.rs:931`). A damaged list that names any other used page still gives it a second owner. The design says so (P2-A10, "After broad review B1"), and the file check finds it.
- **Q10: yes** — The diff touches only `write_group` in the pool. Its new check returns before `wal.begin` and before any buffer is taken.
- **Q15: no** — See F1 and F2. The new parts are otherwise well covered: three built-in defects were caught in most seeds (section 4).

## 4. Tests

The tests are in the checkout, uncommitted. No code under review is changed; all mutations were reverted.

**Baseline:** `cargo nextest run -p columnite-storage -p columnite-txn -p columnite-buffer -p columnite-wal`, before my tests: `643 tests run: 643 passed (1 slow), 1 skipped`.

**Simulator, unchanged code:** `table` and `catalog`, `--from 700000 --seeds 6000`: 0 failed, exit 0 each.

**My tests, unchanged code:**
```
PASS [0.636s] transaction::runs::review_af_commits_of_locks_around_the_portion
PASS [2.995s] table::index::tests::review_af_portions_of_a_filling_end_anywhere
PASS [5.960s] transaction::runs::review_af_honest_logs_are_not_refused
Summary [5.960s] 3 tests run: 3 passed, 310 skipped        exit 0
```

**What each test tries**
- `review_af_honest_logs_are_not_refused`: 60 seeds, three interleaved transactions with inserts, locks, savepoints, releases, rollbacks, commits and checkpoints. Then up to 8 openings per seed die at varying I/Os. No opening may report `XX001`, and exactly the committed rows must be there. One run had 179 openings die.
- `review_af_commits_of_locks_around_the_portion`: commits with 1, 255, 256 and 257 locks over chains that an old snapshot needs, with one undone change and a waiter.
- `review_af_portions_of_a_filling_end_anywhere`: a unique index on 1 to 700 rows, around 32, 64 and 96, with four patterns of deleted rows from the same transaction. The index is compared with the rows.

**Mutations against my tests** (each run ended with exit 100, `1 test run: 0 passed, 1 failed`)

| # | Change | Test | Failure |
| --- | --- | --- | --- |
| M1 | `analysis.rs`: `before.saturating_sub(1)` → `before` | honest logs | `seed 0: the WAL record at 1090840 cannot be applied`, XX001 |
| M4 | `undo.rs`: `left.saturating_sub(run.len() as u64)` → `left.saturating_sub(1)` | honest logs | the same, at 1090840 |
| M6 | `analysis.rs`: `(first.is_none() \|\| fits)` → `fits` | honest logs | the same, at 1188160 |
| M2 | `transaction.rs`: no `end_base()` in `commit` | locks | `check_versions`: `0 and 170400 bytes of versions, but Room { … ended: 276352 … }` |
| M5 | `manager.rs`: `waited_for.get() == 0` → `!= 0` in `release` | locks | `Err` value: `Deadlock` (nobody wakes the waiter) |
| M3 | `index.rs`: `id(slot)` → `id(slot + 1)` | filling | `assertion left == right failed: index 1`, the index has 32 entries for 33 rows |

**Mutations against the simulator** (300 seeds each, seeds that failed)

| Change | `table` | `catalog` |
| --- | --- | --- |
| M5 (waiters not woken) | 285 | 299 |
| M2 (base charge kept) | 282 | 299 |
| a compensation sometimes logs `prev` = 0 (`undo.rs`) | 247 (the first ones by `chains`) | 136 |
| M3 (rows lost at a portion) | **0** (also 0 of 5000) | **0** (also 0 of 5000) |

**Test diff**

```diff
diff --git a/crates/storage/src/table/index/tests.rs b/crates/storage/src/table/index/tests.rs
index 8bf479c..cbb8f19 100644
--- a/crates/storage/src/table/index/tests.rs
+++ b/crates/storage/src/table/index/tests.rs
@@ -1487,3 +1487,39 @@ fn review_a_key_comes_back_during_the_removal() {
         }
     });
 }
+
+/// Follow-up review AF (Q8): an index is filled 32 rows at a time. Rows and
+/// gaps end just at, before and after such a portion, on the last page and on
+/// others, committed or of the same transaction. `exact` compares.
+#[test]
+fn review_af_portions_of_a_filling_end_anywhere() {
+    for rows in [1, 31, 32, 33, 63, 64, 65, 96, 97, 700] {
+        for gaps in 0..4 {
+            run(move |_, db, table| async move {
+                fill_with(&db, &table, rows, 40).await;
+                let mut t = db.begin(RC);
+                for n in 1..=rows {
+                    let gone = match gaps {
+                        0 => false,
+                        1 => n % 2 == 0,
+                        // All after the first portion, or all of it.
+                        2 => n > 32,
+                        _ => n <= 32,
+                    };
+                    if gone {
+                        let s = t.statement().unwrap();
+                        let id = u64::try_from(n).unwrap().into();
+                        table.delete_in(&mut t, &s, id).await.unwrap();
+                    }
+                }
+                table.insert_in(&mut t, &row(9999, None, 1)).await.unwrap();
+                db.create_index_in(&mut t, &table, on(0, true))
+                    .await
+                    .unwrap();
+                let (keys, usable) = see(&table, &mut t).await;
+                assert_eq!((keys.last(), usable), (Some(&9999), vec![1]));
+                t.commit().await.unwrap();
+            });
+        }
+    }
+}
diff --git a/crates/storage/src/transaction/runs.rs b/crates/storage/src/transaction/runs.rs
index 89774cc..ec1adc0 100644
--- a/crates/storage/src/transaction/runs.rs
+++ b/crates/storage/src/transaction/runs.rs
@@ -1293,3 +1293,186 @@ fn b2_partly_drained_queue() {
         );
     });
 }
+
+/// Follow-up review AF (Q4, Q6): honest logs of transactions that go back to
+/// savepoints, are cut by checkpoints and undone by openings that die at any
+/// I/O. The count of changes (P2-A13) must refuse none of them, and exactly
+/// what was acknowledged is there.
+#[test]
+#[allow(clippy::too_many_lines, clippy::type_complexity)]
+fn review_af_honest_logs_are_not_refused() {
+    let (mut cut, mut undone) = (0, 0);
+    for seed in 0..60 {
+        let env = SimEnv::new(seed, SimConfig::default());
+        let e = env.clone();
+        let wanted = env
+            .block_on(async move {
+                let db = start(&e).await;
+                let table = db.create_table(schema(1, 0)).await.unwrap();
+                let below = |n: u64| usize::try_from(e.below(n)).unwrap();
+                let mut kept = Vec::new();
+                let mut open: Vec<(Transaction<SimEnv>, Vec<(Savepoint, usize)>, Vec<RowId>)> =
+                    (0..3).map(|_| (db.begin(RC), vec![], vec![])).collect();
+                for n in 0..220 {
+                    let at = below(3);
+                    let (t, points, rows) = &mut open[at];
+                    match below(12) {
+                        0..=3 => {
+                            let new = row(n, 1, 10 + 100 * below(8));
+                            rows.push(table.insert_in(t, &new).await.unwrap());
+                        }
+                        4 if !rows.is_empty() => {
+                            // Also one that moves.
+                            let s = t.statement().unwrap();
+                            let id = rows[below(rows.len() as u64)];
+                            table.lock_in(t, &s, id).await.unwrap();
+                        }
+                        5 | 6 => points.push((t.savepoint().unwrap(), rows.len())),
+                        7 | 8 if !points.is_empty() => {
+                            let to = below(points.len() as u64);
+                            t.rollback_to(points[to].0).await.unwrap();
+                            rows.truncate(points[to].1);
+                            points.truncate(to + 1);
+                        }
+                        9 if !points.is_empty() => {
+                            let to = below(points.len() as u64);
+                            t.release(points[to].0).unwrap();
+                            points.truncate(to);
+                        }
+                        10 if below(3) == 0 => db.checkpoint().await.unwrap(),
+                        11 if below(4) == 0 => {
+                            let new = (db.begin(RC), vec![], vec![]);
+                            let (t, _, rows) = std::mem::replace(&mut open[at], new);
+                            if below(2) == 0 {
+                                t.commit().await.unwrap();
+                                kept.extend(rows);
+                            } else {
+                                t.rollback().await.unwrap();
+                            }
+                        }
+                        _ => {}
+                    }
+                    db.check_versions().unwrap();
+                }
+                let wal = db.store().wal().clone();
+                wal.wait_durable(wal.last_group_end()).await.unwrap();
+                std::mem::forget((open, table, db));
+                kept.sort_unstable();
+                kept
+            })
+            .unwrap();
+        for opening in 0.. {
+            env.crash();
+            let e = env.clone();
+            let crash =
+                (opening < 8).then(|| e.sim_disk().io_count() + 8 + (seed + 7 * opening) % 40);
+            e.sim_disk().set_faults(DiskFaults {
+                crash_after_io: crash,
+                ..DiskFaults::default()
+            });
+            let found = env.block_on(async move {
+                let db = match Database::open(e.clone(), config()).await {
+                    Ok(db) => db,
+                    Err(error) => {
+                        assert!(crash.is_some(), "seed {seed}: {error}");
+                        let state = error.sqlstate();
+                        assert_ne!(state, SqlState::DATA_CORRUPTED, "seed {seed}: {error}");
+                        return None;
+                    }
+                };
+                e.sim_disk().set_faults(DiskFaults::default());
+                let runs = db.store().undone_runs();
+                let table = db.table(1.into(), &schema(1, 0), &[]).await.unwrap();
+                let (mut ids, mut from) = (Vec::new(), Some(FIRST_ROW));
+                while let Some(first) = from {
+                    let part = table.scan(first).await.unwrap();
+                    ids.extend(part.peek().rows.iter().map(|(id, _)| *id));
+                    from = part.peek().next;
+                }
+                db.close().await.unwrap();
+                Some((runs, ids))
+            });
+            match found.unwrap() {
+                Some((runs, ids)) => {
+                    undone += runs;
+                    assert_eq!(ids, wanted, "seed {seed}");
+                    break;
+                }
+                None => cut += 1,
+            }
+        }
+    }
+    println!("{cut} openings died, {undone} runs undone by those that did not");
+    assert!(cut > 60 && undone > 60, "{cut} {undone}");
+}
+
+/// Follow-up review AF (Q3, Q4): a commit with nothing but locks takes them
+/// out of the chains in its own step, up to 256. The chains have older
+/// versions that a snapshot needs, each row is asked for twice, and a
+/// change was undone. Somebody waits for a row.
+#[test]
+fn review_af_commits_of_locks_around_the_portion() {
+    for locks in [1, PORTION - 1, PORTION, PORTION + 1] {
+        run(move |e| async move {
+            let db = start(&e).await;
+            let table = db.create_table(schema(0, 0)).await.unwrap();
+            let mut t = db.begin(RC);
+            for n in 0..300 {
+                let _ = table.insert_in(&mut t, &row(n, 0, 0)).await.unwrap();
+            }
+            t.commit().await.unwrap();
+            let mut old = db.begin(RR);
+            let before = old.statement().unwrap();
+            for id in 1..=300 {
+                let _ = table
+                    .update(id.into(), &[(0, Datum::Int4(-1))])
+                    .await
+                    .unwrap();
+            }
+            let mut t = db.begin(RC);
+            for _ in 0..2 {
+                let s = t.statement().unwrap();
+                for id in 1..=locks as u64 {
+                    table.lock_in(&mut t, &s, id.into()).await.unwrap();
+                }
+            }
+            let point = t.savepoint().unwrap();
+            let s = t.statement().unwrap();
+            let two = [(0, Datum::Int4(2))];
+            table.update_in(&mut t, &s, 1.into(), &two).await.unwrap();
+            drop(s);
+            t.rollback_to(point).await.unwrap();
+            let items = t.length();
+            assert_eq!(items, locks);
+            db.check_versions().unwrap();
+            let mut other = db.begin(RC);
+            let s = other.statement().unwrap();
+            {
+                let mut wait = std::pin::pin!(table.update_in(&mut other, &s, 1.into(), &two));
+                let mut cx = Context::from_waker(Waker::noop());
+                for _ in 0..20 {
+                    assert!(wait.as_mut().poll(&mut cx).is_pending());
+                    e.sleep(Duration::from_micros(100)).await;
+                }
+                t.commit().await.unwrap();
+                assert_eq!(db.transactions().has_locks(), items > PORTION);
+                db.check_versions().unwrap();
+                wait.await.unwrap();
+            }
+            drop(s);
+            db.check_versions().unwrap();
+            for id in 1..=300 {
+                let seen = table.get_in(&before, id.into()).await.unwrap();
+                assert_eq!(seen, Some(row(i32::try_from(id).unwrap() - 1, 0, 0)));
+            }
+            other.commit().await.unwrap();
+            drop(before);
+            old.rollback().await.unwrap();
+            db.quiet().await;
+            db.check_versions().unwrap();
+            assert_eq!(db.version_counts().used, 0);
+            println!("{locks} rows, {items} items");
+            db.close().await.unwrap();
+        });
+    }
+}
```

(The comment "Also one that moves" in the lock arm of the first test is wrong: that arm only locks.)

## 5. Limits

- I did not run `cargo xtask ci`, the coverage gate, Docker or the `uring` backend, nor the scenarios `lists`, `storage`, `pages`, `wal`, `manifest` and `tree`.
- `review_af_honest_logs_are_not_refused` has no updates, moved rows, indexes or DDL. For those I rely on the `table` and `catalog` scenarios. It kills openings at 8 to 47 I/Os after their start, not at every I/O.
- I wrote no test of my own for the checks on crafted files (`can_add`, a doubled page, the limit of IDs, `prev < at`). I read them and ran the author's tests, but did not mutate them.
- My answers cover the diff and the functions it touches, not all of milestone 2A.
- **Rule 1:** I followed it. I did not open `docs/review/reports/` or `docs/review/audits/`, and did not run `git log` or `git show`. The only diff I read was `0e9ec20..2966195`, without those two directories. My session showed me the subject lines of the last five commits before I began, and the design document and test names in the allowed diff mention findings of earlier reviews (B1, B2, A2).
- **Rule 4:** nothing was fixed or committed.
