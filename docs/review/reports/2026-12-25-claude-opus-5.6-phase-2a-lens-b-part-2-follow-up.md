# Follow-up review, milestone 2A, lens B part 2 (performance and resources): `0e9ec20..6a80ee2`

## 1. Verdict: `approve with findings`

I found no defect in the brief's "blocking" class. Two of my tests fail on the unchanged code:
- **F1** is an accounting gap. It contradicts a claim of P2-A13, but it is bounded.
- **F2** is needless reallocation that the new shrink rule has made redundant.

## 2. Findings

### F1 (medium-low): memory of a partly freed undo list is not charged
**Location:** `crates/storage/src/transaction.rs:750` (`free_lock`), `:809` (`free_version`), `:1578` (`items: items.into_iter()`).

P2-A13 says lists shrink as soon as less than half is used, "since that is what the charges pay for". That holds for the undo list of a live transaction (`undone`), version chains, savepoints and the queue of ended transactions. It does not hold for the list of a transaction that has committed.

- `Ended.items` is a `vec::IntoIter`. It keeps its whole buffer until the last item is gone.
- Each freed item returns its full charge at once, including the part that pays for its place in the list.
- `commit` also hands over the buffer with its spare capacity.

**Evidence:** `b2g_a_partly_freed_list_is_charged`, with 2,080 inserts and 32 items left. The list buffer is 327,680 bytes, but only 17,248 bytes are charged in the whole database.

**Scenario:** a transaction that fills most of `Config::versions` commits. While its last part is being freed, other transactions are granted the bytes that its buffer still occupies. The task yields every 256 items (`free_some`). It also pauses in `can_note` while the queue of stale keys is full.

**Bound (my arithmetic):**
- An item is 80 bytes, and capacity can be twice the length. So the excess is at most 160 of at least 528 bytes per entry, about 30% of `versions`.
- Only the front list of each of the two queues can be partly freed.
- It is transient, so it is not "memory without a bound".

**Suggested fix:** when less than half of the buffer is left, collect the rest into a new, exact list. Alternatively, keep the list's share of the charge until the list is dropped, as is done for `BASE`. Either way, add the buffer to `check_room`; it cannot see this today.

### F2 (low): every `ROLLBACK TO` resizes the whole undo list twice
**Location:** `crates/storage/src/transaction.rs:1037` (`arrive`: `shrink_to_fit`).

`arrive` cuts the list to its exact length, also when it only goes back to a savepoint. The next change then doubles it again. So a client that repeats "savepoint, one change, rollback to" beside N older changes causes two reallocations of an O(N) buffer per round. Each is in one step without a pause.

The line is older than this diff, but `undone` now applies `smaller` after each item. For a savepoint goal the call is therefore no longer needed.

**Evidence:** `b2g_a_short_rollback_leaves_the_list_alone` counts 199 resizes in 100 rounds, at 1,000, 100,000 and 1,000,000 rows. With the line removed there are 0, and the test passes.

**Cost here:** small. A round takes 4–10 µs with the line and 3–6 µs without it, and does not grow with N. I believe the macOS allocator resizes large blocks in place. I did not measure Linux. An allocator that copies would move about 80 MB per resize at 1,000,000 rows.

**Suggested fix:** call `shrink_to_fit` only if `goal.ends`.

### F3 (low, partly documented): one torn free page costs a disk read for every later allocation
**Location:** `crates/buffer/src/pool/mapping.rs:437` (`proven`), `:660` (fallback in `allocate`).

A free page with damaged bytes never becomes a cached page. So each allocation that meets it reads it again, while it holds the turn of everybody who allocates, and then goes to the end of the file.

**Evidence:** `b2g_a_torn_free_page_costs_one_read_each_time`. Eight allocations need reads `[1,1,1,1,1,1,1,1]` with a torn page, and `[1,0,0,0,0,0,0,0]` without.

The design says that the list is looked at each time, and that the pages before the damaged one stay unused. It does not name the repeated read, or that a load then pays one serialized read per allocation until a repair exists (Phase 3).

**Suggested fix:** remember in `State` the ID and slot that were not intact. Go straight to `extend` while that ID is still among the pages that would be taken.

### Notes (no action needed)
- After a short autocommit, `drop_first` shrinks an empty `ended` queue to capacity 0. By reading, each such commit then allocates and frees one small buffer. This is constant, not growth.
- With at least one waiter, the end of a transaction still looks at every active one (`crates/txn/src/manager.rs:339`). The design says so, and names O(T²) for T waiters on one row.

## 3. Answers (question 14, changed files only)

**Q14a, cost of the hot paths is bounded: yes, for what I traced**
- *End of a transaction:* it looks at no other one unless somebody waits (`manager.rs:339`). `only_an_end_that_somebody_waits_for_looks_at_the_others` covers this, and I made it fail by mutation. 10,000 rounds of insert, update and read took 74 ms beside 0 idle transactions and 75 ms beside 4,096, with 2,412,544 log bytes in both.
- *Savepoints:* `savepoint` only touches the last entry (`transaction.rs:1434`). `find` is a binary search (`:1500`).
- *Allocation:* at most one read per reused page (`mapping.rs:437`). The new check for a page twice in a group compares at most 64 new pages, and those of the mapping, with the pins of one operation (`pool.rs:973`).
- *Filling an index:* the page is looked up again every 32 rows (`table/index.rs:201`). 300,000 rows took 303–323 ms, against 296–312 ms when a whole page is decoded at once: about 2–3%, close to noise.

**Q14b, a step without a pause that grows with the work: yes, one**
- It is F2 (`transaction.rs:1037`).
- A commit with only locks frees at most 256 in its own step. Each is the newest entry of its row.
- `smaller` leaves half as much again as room (`versions.rs:50`), so shrinking is amortized. I found no pattern that copies on each change.
- Decoding while an index is filled is now limited to 32 rows.

**Q14c, all memory that grows is counted against the budget: no**
- The reason is F1.
- What I traced as paid for: savepoints and undo items (`ENTRY`, `versions.rs:39`), a transaction's queue place and writer (`BASE`, `transaction.rs:239`), and undo in recovery (`analysis.rs:240`, `undo.rs:71`).
- `BASE` does not leak at a commit: a commit has a timestamp exactly if its undo position is not 0. So a based transaction either is queued or returns `BASE` at once.
- Wakers of cancelled rollbacks are removed on drop (`transaction.rs:573`).
- The set of owners has at most 1,016 entries by the design. I did not check that limit in the code.
- Open transactions and held statements are still not counted. That is a known limit left to 2B.

**The measurements**
- *P2-A7 (filling):* **yes** for the changed part, as above.
- *P2-A11 (runs):* **yes**. The new assertion in `UndoSpace::step` is O(1), and nothing else on that path costs more.
- *P2-A12 (early writes):* **unsure**. The diff does not change that code. Allocations now read a page where they only took a frame before, and I did not measure that together with writers under pressure.
- *P2-A14's figure (1.17 times as long):* **unsure**, not reproduced. It needs `uring` in Docker.

## 4. Tests

All ran with `cargo nextest run --cargo-profile sim -p <crate> -E 'test(...)'`.

| Test | Tries | Unchanged code | Mutation |
| --- | --- | --- | --- |
| `b2g_a_partly_freed_list_is_charged` | F1 | **FAILS**, exit 100: `327680 bytes of a list, 17248 charged` | none needed |
| `b2g_a_short_rollback_leaves_the_list_alone` | F2 | **FAILS**, exit 100: `resized [199, 199, 199] in 100` | with `transaction.rs:1037` removed it passes, exit 0: `resized=0` three times |
| `b2g_a_torn_free_page_costs_one_read_each_time` | F3, and that a good page is read once | passes, exit 0 | `proven` does not load: fails, exit 100, `left: [0, 0, 0, 0, 0, 0, 0, 0] right: [1, 0, 0, 0, 0, 0, 0, 0]` |
| `only_an_end_that_somebody_waits_for_looks_at_the_others` (the author's) | end of a transaction | passes | `if false` instead of `waited_for == 0`: fails, exit 100, `left: (0, 204) right: (0, 0)` |
| `b2g_fill_time` | a measurement without an assertion; it cannot fail and proves nothing by itself | 303–323 ms | whole page at once: 296–312 ms |

**Regression runs**
- `columnite-storage`, `-buffer`, `-txn` and `-wal`: 677 run, 675 passed, 1 skipped. The 2 failures are my tests for F1 and F2.
- Simulator, 300 seeds each of `table`, `catalog` and `lists`: 0 failed, exit 0.

All mutations are reverted. The tests are left uncommitted in the checkout of the review. As they stand, the tests for F1 and F2 make `cargo xtask ci` fail.

```diff
diff --git a/crates/buffer/src/pool/tests.rs b/crates/buffer/src/pool/tests.rs
--- a/crates/buffer/src/pool/tests.rs
+++ b/crates/buffer/src/pool/tests.rs
@@ -4650,3 +4650,47 @@ fn review4_a_page_wanted_from_two_slots_is_an_error() {
         close(pool, wal).await;
     });
 }
+
+/// Follow-up B2g (Q14): what an allocation costs while the last page on the list
+/// is torn. Every one reads it again, and only one that is torn.
+#[test]
+fn b2g_a_torn_free_page_costs_one_read_each_time() {
+    for torn in [false, true] {
+        run(1, move |e| async move {
+            let (pool, wal) = start(&e, 60, unlimited()).await;
+            grow(&pool, 40).await.unwrap();
+            let free: Vec<_> = (2..=31).collect();
+            give_back(&pool, &free).await;
+            forget_all(&pool).await;
+            if torn {
+                let last = *free_pages(&pool).await.last().unwrap();
+                tear(&e, &pool, last).await;
+            }
+            // The space page, the mapping and the list come into memory.
+            grow(&pool, 1).await.unwrap();
+            // The log is written, so what follows are reads.
+            wal.wait_durable(wal.insert_position()).await.unwrap();
+            e.sleep(Duration::from_millis(50)).await;
+            let mut reads = Vec::new();
+            for _ in 0..8 {
+                let permit = pool.permit(1 + ALLOCATION_PINS).await.unwrap();
+                let before = e.sim_disk().io_count();
+                let new = permit.allocate(1).await.unwrap();
+                reads.push(e.sim_disk().io_count() - before);
+                drop(new);
+            }
+            println!(
+                "torn={torn} reads={reads:?} distrusted={}",
+                pool.distrusted()
+            );
+            let wanted = if torn {
+                [1; 8]
+            } else {
+                [1, 0, 0, 0, 0, 0, 0, 0]
+            };
+            assert_eq!(reads, wanted);
+            assert_eq!(pool.distrusted(), if torn { 9 } else { 0 });
+            close(pool, wal).await;
+        });
+    }
+}
diff --git a/crates/storage/src/transaction/runs.rs b/crates/storage/src/transaction/runs.rs
--- a/crates/storage/src/transaction/runs.rs
+++ b/crates/storage/src/transaction/runs.rs
@@ -1475,3 +1475,97 @@ fn review_af_commits_of_locks_around_the_portion() {
         });
     }
 }
+
+/// Follow-up B2g (Q14): what a list takes that is partly freed is charged.
+#[test]
+fn b2g_a_partly_freed_list_is_charged() {
+    run(|e| async move {
+        let db = start(&e).await;
+        let table = db.create_table(schema(1, 0)).await.unwrap();
+        db.quiet().await;
+        let all = db.transactions();
+        let mut t = db.begin(RC);
+        insert(&mut t, &table, 8 * 256 + 32, 1).await;
+        let list = t.core.items.borrow().capacity() * ITEM;
+        let full = t.core.charged.get();
+        t.commit().await.unwrap();
+        // What the task does in 8 portions, with others in between.
+        while all.0.ended.borrow()[0].items.len() > 32 {
+            assert!(all.free_some());
+        }
+        let left = all.0.ended.borrow()[0].items.len();
+        let used = db.version_counts().used;
+        println!("list={list} charge={full}->{used} left={left}");
+        db.quiet().await;
+        db.close().await.unwrap();
+        assert!(used >= list, "{list} bytes of a list, {used} charged");
+    });
+}
+
+/// Follow-up B2g (Q14): going back over one change does not move the changes
+/// before the savepoint.
+#[test]
+fn b2g_a_short_rollback_leaves_the_list_alone() {
+    run(|e| async move {
+        let mut c = config();
+        c.versions = 768 << 20;
+        create(e.clone(), c.geometry, &c.budget).await.unwrap();
+        let db = Database::open(e, c).await.unwrap();
+        let table = db.create_table(schema(1, 0)).await.unwrap();
+        let mut moved = Vec::new();
+        for rows in [1000, 100_000, 1_000_000] {
+            if cfg!(debug_assertions) && rows > 1000 {
+                break;
+            }
+            let mut t = db.begin(RC);
+            insert(&mut t, &table, rows, 1).await;
+            let (mut resized, mut before) = (0, t.core.items.borrow().capacity());
+            let start = std::time::Instant::now();
+            for n in 0..100 {
+                let point = t.savepoint().unwrap();
+                table.insert_in(&mut t, &row(n, 1, 1)).await.unwrap();
+                let grown = t.core.items.borrow().capacity();
+                t.rollback_to(point).await.unwrap();
+                t.release(point).unwrap();
+                let now = t.core.items.borrow().capacity();
+                resized += usize::from(grown != before) + usize::from(now != grown);
+                before = now;
+            }
+            let each = start.elapsed() / 100;
+            println!("rows={rows} resized={resized} item={ITEM} each={each:?}");
+            moved.push(resized);
+            t.rollback().await.unwrap();
+        }
+        db.close().await.unwrap();
+        assert!(moved.iter().all(|&n| n <= 4), "resized {moved:?} in 100");
+    });
+}
+
+/// Follow-up B2g (Q14): what decoding an index's rows in portions costs.
+#[test]
+fn b2g_fill_time() {
+    run(|e| async move {
+        let mut c = config();
+        c.versions = 768 << 20;
+        create(e.clone(), c.geometry, &c.budget).await.unwrap();
+        let db = Database::open(e, c).await.unwrap();
+        let table = db.create_table(schema(1, 0)).await.unwrap();
+        let mut t = db.begin(RC);
+        let rows = if cfg!(debug_assertions) {
+            5_000
+        } else {
+            300_000
+        };
+        insert(&mut t, &table, rows, 8).await;
+        t.commit().await.unwrap();
+        for _ in 0..3 {
+            let mut t = db.begin(RC);
+            let start = std::time::Instant::now();
+            let new = review_index(0);
+            db.create_index_in(&mut t, &table, new).await.unwrap();
+            println!("filled {rows} in {:?}", start.elapsed());
+            t.rollback().await.unwrap();
+        }
+        db.close().await.unwrap();
+    });
+}
```

## 5. Limits

- **Platform:** all times are from macOS with the simulated disk. I ran neither Docker nor `uring`, nor `columnite-bench`, which needs Linux.
- **No before/after comparison:** I did not build `0e9ec20`. The comparisons are against one-line mutations of the current code.
- **F1:** the test calls the freeing step itself. I did not build a full scenario in which other clients fill the budget meanwhile; the 30% is arithmetic.
- **Memory:** I compared capacities with charges. I did not count allocator bytes or resident memory. For recovery I only read the sums, and ran the author's test with 10,000 unfinished transactions as part of the suite.
- **Not run:** `cargo xtask ci`, the coverage gate, and the scenarios other than `table`, `catalog` and `lists`.
- **Other questions:** I did not re-answer 1 to 13 and 15, which belong to other lenses.
- **Rule 1:** followed. I did not open `docs/review/reports/`, `docs/review/audits/`, commit messages, or any other checkout, and left the first two out of the diffs I read. Two things reached me anyway. My session context listed five commit titles, among them "Record that finding F2 of review A1 is fixed". The permitted diff of `docs/design/06-phase-2-decisions.md` summarizes earlier reviews.
