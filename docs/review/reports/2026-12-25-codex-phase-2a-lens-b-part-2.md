# Columnite 2A review · Lens B, part 2

## Verdict

**reject**. One client can exhaust process memory with savepoints alone. Two resource checks failed on unchanged code. Undo reservation met P2-A11.

Paths below start at `crates/storage/src/` unless prefixed with a crate name such as `txn/` for `crates/txn/src/`. `bench/` means `testing/bench/engine/src/` and `sim/` means `testing/sim/src/`.

## Findings

1. **Blocking — Savepoints bypass the memory limit.** `transaction.rs:397,1325-1333,1347,1367,1383-1388`. A read-only client can append pairs after a state check. Neither the database reservation (`transaction.rs:444-449`) nor the grants (`transaction/room.rs:105-116`) track this vector. In `review_savepoint_budget`, 2,097,152 calls allocated 33,554,432 bytes under a **16,777,216-byte root limit**. Releasing the first left zero elements and all capacity. Budget usage stayed at 6,348,840 and version usage at zero. Locating the newest point scans the whole stack synchronously. Reserve capacity before growth, return 53200 on refusal, release excess storage on truncation and use binary search on increasing IDs.

2. **Blocking at the engine API — Open transactions and retained snapshots have no admission bound.** `transaction.rs:478-499,1234-1254`, `txn/manager.rs:226-245,555-565,281-285,586-592`. Retain empty transaction handles, or keep successive READ COMMITTED statements while a peer repeatedly writes and commits. The manager allocates active records and two timestamp maps. Unprotecting removes global protection but leaves per-transaction keys until statement drop or transaction end. Even a reader can grow this state without a version grant. Charge handles and distinct timestamps, and limit outstanding statements.

3. **High — Lock-only commits exceed the version reservation.** `versions.rs:39-47,127-135,615-637`, `transaction.rs:1874-1888,1437-1452`. In `review_lock_burst`, 4,097 transactions lock the same cached row successively in one poll. Each one-item list allocates four slots and transfers its buffer into the queue. Lists 1,311,040 + queue 524,288 + live entries ≥294,984 = **≥2,130,312 bytes**, above both 2,032,112 charged and 2,097,152 configured. This excludes shared writers, chain slack and allocator overhead. The author's estimate substitutes two item slots per entry (`versions/tests.rs:564-569`). Charge actual list and queue growth, or store singletons inline and account for retained writers.

4. **High — Commit and lock cleanup scale quadratically in bursts.** `txn/manager.rs:323-343,651-655,675,694`. Even an empty commit visits every other active transaction to discover waiters. Draining T transactions costs T(T−1)/2 checks with none waiting. The hot workload below adds 122,880,000 visits before teardown. Separately, the lock queue consumes oldest first and searches each chain from newest (`transaction.rs:733-756`, `versions.rs:752-758`). For the burst above this takes 8,394,753 comparisons. A 256-iteration quota (`transaction.rs:58,755`) still permits long individual searches. Index waiters by owner, unlink ended locks directly, and cap work per poll.

5. **High — Recovery drops its reservation before undo.** `store/analysis.rs:110-119,187-208`, `store.rs:187,220-245`, `store/undo.rs:57-68,112`. Crash with 10,000 unfinished writers. Returned triples alone need 240,000 bytes (`store/analysis.rs:28-34`). The analysis reservation dies with `self`, redo can grow the pool, then undo collects another vector and registers every writer before reserving scratch space. Each end scans the remaining writers. Carry a resized reservation through undo, include manager and log state and skip waiter discovery during exclusive recovery.

6. **Medium — Index building and catalog enumeration have large unreserved steps.** With one non-null boolean, 8,120 rows fit in one page (`hot/page.rs:123-126,145-156,170-194`, `buffer/page.rs:46`). `table/index.rs:125-149,189-205` materializes all rows before chunking by 32. On arm64 the outer vector alone needs ≥259,840 bytes. `catalog/catalog.rs:155-181,729-739` similarly gathers every visible column before regrouping synchronously. Ten 256-column tables require 81,920 bytes just for row pairs. Both paths exceed M6’s 64 KiB threshold. Reserve scratch and decode bounded portions.

## Q14 cost trace

Per successful attempt, H counts pages in a tree descent including right hops, R rows with versions, V chain entries examined including locks, D table history, U undo items, I live indexes (≤16), T active transactions and S distinct snapshot times. Cache misses can add three mapping reads per page (`buffer/pool/mapping.rs:255-282`, `buffer/mapping.rs:44`). Splits restart descent (`btree/tree.rs:450-464`). Insert/update request 11+2I pins, at most 43 (`table.rs:55-69`, `system.rs:25`). Waits and moves can repeat attempts.

|Path|Pages, CPU, allocations and copies|
|---|---|
|Point read|H+1, one pin, no WAL. Floor copies key and target (`btree/tree.rs:827-839`). Schema check then row vector plus owned variable values. O(log R + D + V) plus values copied while reversing changes. No undo-list walk (`table/within.rs:112-135`, `table.rs:719-753`, `hot/page.rs:404-420`, `versions.rs:107-119,424-434,489-503`).|
|Insert|Last page, plus allocation, mapping and row-tree leaf on overflow. Key column, value and encoded buffers per index, up to I leaf descents. O(log R) chain lookup (`versions.rs:618`) and amortized constant undo append. Holds scan writers on that page. A conflicting DDL can force O(U) backward search (`table/within.rs:295-328`, `table.rs:131-149,937-952,1022-1034`, `versions.rs:808-836`, `table/whole.rs:82`, `transaction.rs:1832-1835`).|
|Update|H+1 per target, O(log R + V) judgment, quadratic duplicate-column check. Clone row, encode both keys per index, retain old changed values and keys. In-place writes touch changed indexes only. Moving adds placement, delete plus insert and all indexes (`table/within.rs:354-372,395-458,631-656`).|
|Commit|No data pin or undo traversal. Move list, amortized constant queue append. Zero log for read/lock only, otherwise 48 bytes, group and two position vectors. O(T) plus waiter copies and O(s log(S+1)) for s own snapshot times (`transaction.rs:1416-1453`, `txn/manager.rs:28,586-592,645-676`, `wal/buffer.rs:62-65,338-339`).|

Both writes also test row fit. The binary search constructs a per-column layout vector up to 14 times (`table.rs:167-169`, `hot/page.rs:145-157,178-189`). For wide updates, validation of compact plus update copies a 16 KiB page (`hot/page.rs:884-893`). List growth can copy O(U) items or an entire version chain in one append (`transaction.rs:1779`, `versions.rs:632`).

With one transaction the active scan disappears. Begin and snapshot registration cost O(log(T+1)) and O(log(S+1)) respectively. Autocommit includes the scan even for `get` (`table.rs:761-765,796-798`). Waiting can traverse T edges (`txn/manager.rs:828-837`). Under pressure `transaction.rs:651-673` sums retained lists synchronously. Index visibility can search U items (`versions.rs:543-545`, `transaction.rs:1570-1572`). Each stale unique candidate adds a ceiling search, row lookup and lock-prefix search without forced yield (`table/within.rs:685-713`). Index creation scans all retained versions before filling (`table/index.rs:97`, `versions.rs:291-300`).

A transactional row record costs 56 + body bytes rounded up to eight, plus 16,320 for a required image (`buffer/change.rs:13-18`). Long updates add a separate 40-byte compact record carrying any image. A new secondary entry adds 56 + key length rounded up to eight plus possible image (`btree/node.rs:440-461`, `table.rs:473-475`). Splits, allocation groups and padding are additional. Validation clones the body, then encoding, group append and placement copy bytes (`table.rs:429-432`, `table/within.rs:743-805`, `buffer/pool.rs:942,2157-2175`, `wal/record.rs:19-25,134-140`, `wal/buffer.rs:360`). Undo reserves record sizes plus 20,432 per run (`transaction.rs:290-307,1735-1744`, `buffer/change.rs:106-129`, `wal/credit.rs:45-46`, `wal/buffer.rs:21-26`). Undo yields after ≥256 items, finishing a run first (`transaction.rs:951-955,1036-1050`). The 53,200-byte maximum fits the database’s 1 MiB minimum (`database.rs:27,165`, `transaction/runs.rs:31`).

## Answers

Q1: unsure — Statements capture snapshot and undo position. I did not exhaust move and wait interleavings (`transaction.rs:1234-1254`, `table/within.rs:632-658`).

Q2: unsure — Reads track commit dependencies and confirmation waits, but I did not audit every return path (`txn/manager.rs:555-561,596-601`, `table.rs:670-673`).

Q3: unsure — Detection follows transaction edges. I did not establish progress for all grant and permit waits (`txn/manager.rs:828-837`, `transaction.rs:1684-1702`).

Q4: unsure — Runs reverse from the tail and pop entries. Mixed DDL rollback was untested (`transaction.rs:1011-1049,1102-1124`).

Q5: unsure — Normal reservation passed. I did not prove the assertion across disk exhaustion and partial compensation (`wal/writer.rs:944-960`).

Q6: unsure — Checkpoints capture undo start before flushing. Repeated recovery cuts and lost-tail classification remain unverified (`store/checkpointer.rs:239-258`, `wal/scan.rs:472-505`).

Q7: unsure — Probes recheck candidate rows and cleanup rechecks versions. I did not exhaust competing undo orders (`table/within.rs:687-709`, `table/clean.rs:125-139`).

Q8: unsure — Fill precedes switch-on. I did not verify catalog agreement across crashes (`database.rs:662-672`, `table/index.rs:225-230`).

Q9: unsure — Reclamation waits for earlier permits. I did not verify every ID reuse in redo (`transaction/dead.rs:245-261`, `buffer/pool.rs:1427-1457`).

Q10: unsure — Copies wait for WAL and flush work has priority. I did not rule out every sleep cycle (`buffer/pool.rs:524-564,1118-1142`).

Q11: unsure — Slot bounds depend on file length and bitsets resize by index. I did not establish safety for crafted files (`verify.rs:228-238,374-378`, `check.rs:58-62`).

Q12: no — One client can retain uncharged memory indefinitely. Error disclosure remains untested (`transaction.rs:1330,1347`).

Q13: unsure — Version refusal maps to out-of-memory, while savepoints bypass that check. Other post-error states remain unverified (`transaction.rs:153,629-634,1325-1333`).

Q14: no — Memory accounting is incomplete and synchronous work grows with transactions, locks, versions and tables (`transaction.rs:1330`, `txn/manager.rs:335-339`, `versions.rs:291-300,752-758`, `catalog/catalog.rs:174-181`).

Q15: unsure — The table oracle recomputes charges under an unlimited root. It cannot observe capacity undercharging this way. I did not map coverage of Q1–10 (`sim/table.rs:1406,1514-1515`, `database.rs:286-290`, `versions.rs:791-799`).

## Tests and measurements

Ran `cargo nextest run -p columnite-storage --cargo-profile sim --no-capture --no-fail-fast transaction::runs::review_` on macOS arm64. Narrowed the filter for individual mutations, reverting each before the next. Both baseline overruns increased under mutation.

|Test|Exercise and one-line mutation|Unchanged → mutant|
|---|---|---|
|`review_savepoint_budget`|Push then release. At `transaction.rs:1330` replace push with `.extend([(savepoint, length); 2])`|32 → 64 MiB retained|
|`review_lock_burst`|Count live allocations before cleanup. Append `items.reserve_exact(8);` to `transaction.rs:1874`|2,130,312 → 3,441,352 minimum bytes|
|`review_million`|One transaction, Int4 and 50 characters, no index, 768 MiB versions. Divide MAX_RUN by eight at `transaction.rs:292`|7,273 runs, 268,601,936 bytes → 32,727 runs, 788,678,064 bytes|
|`review_hot_one`, `review_hot_many`|10,000 autocommit insert/update/get triplets, final durability wait, zero or 4,096 idle transactions. Change ≤ to < at `txn/manager.rs:406`|Both wrote 2,412,544 WAL bytes → both read 0 instead of 1|

Median nextest time rose from 59 to 417 ms over three restored runs. The mutation checks visibility. The Int4 insert and update records alone need 64 and 80 bytes, plus two 48-byte commits per triplet (`hot/page.rs:674-686,708-717,783-789`). P2-A11 charged 496,000,000 version bytes separately from undo space.

### P2-A7 and P2-A12

Linux arm64 Docker, io_uring, release, single runs. Fresh `columnite-bench load DIR --rows N`, then `columnite-bench index DIR --pool-mib M`. Mutant sets `buffer/pool.rs:53` MAX_RESERVE to zero in a disposable build.

|Rows / pool MiB / order|Seconds|WAL MiB|Misses|Writes / early|
|---|---:|---:|---:|---:|
|2M / 1024 / rising|2.529|161|3,091|0 / 0|
|2M / 1024 / random|3.792|175|0|0 / 0|
|2M / 16 / rising|2.666|160|3,097|3,064 / 3,064|
|2M / 16 / random|196.615|966|809,553|887,867 / 886,992|
|1M / 8 / random|96.834|476|411,398|446,716 / 446,716|
|1M / 8 / random, mutant|275.572|1,572|2,209,116|402,059 / 0|

At 8 MiB, early writing cut misses 81% while adding 11% writes. Eviction grants two writes capped at min(frames/8,1024) (`buffer/pool.rs:429-445,538-561`). Random runs second on a warmed pool and uses Int8 versus UUID. Counters exclude subsequent drop and final flush, and writes count starts (`bench/lib.rs:143-147,345-374`, `buffer/pool.rs:556,1992`). Compare like orders across configurations. Instrument padding and page types before attributing savings.

### Run tails

```text
Unchanged Docker sequence (exit 0)
open_seconds: 0.090
close_seconds: 0.045

Mutant benchmark (exit 0), positive random_early_writes check (exit 1)
open_seconds: 0.438
close_seconds: 0.054

Restored (exit 100)
Summary [   2.119s] 5 tests run: 3 passed, 2 failed, 285 skipped
FAIL [   0.015s] (3/5) columnite-storage transaction::runs::review_lock_burst
FAIL [   0.014s] (5/5) columnite-storage transaction::runs::review_savepoint_budget
error: test run failed

Savepoint mutant (exit 100)
Summary [   0.022s] 1 test run: 0 passed, 1 failed, 289 skipped
FAIL [   0.021s] (1/1) columnite-storage transaction::runs::review_savepoint_budget
error: test run failed

Lock mutant (exit 100)
Summary [   0.022s] 1 test run: 0 passed, 1 failed, 289 skipped
FAIL [   0.021s] (1/1) columnite-storage transaction::runs::review_lock_burst
error: test run failed

Million mutant (exit 100)
Summary [   1.625s] 1 test run: 0 passed, 1 failed, 289 skipped
FAIL [   1.625s] (1/1) columnite-storage transaction::runs::review_million
error: test run failed

Visibility mutant (exit 100)
Summary [   0.046s] 2 tests run: 0 passed, 2 failed, 288 skipped
FAIL [   0.037s] (1/2) columnite-storage transaction::runs::review_hot_many
FAIL [   0.008s] (2/2) columnite-storage transaction::runs::review_hot_one
error: test run failed

Hot repeat 2 (exit 0)
Summary [   0.471s] 2 tests run: 2 passed, 288 skipped

Hot repeat 3 (exit 0)
Summary [   0.476s] 2 tests run: 2 passed, 288 skipped

Default profile, unchanged (exit 100)
Summary [   0.188s] 2 tests run: 0 passed, 2 failed, 288 skipped
FAIL [   0.109s] (1/2) columnite-storage transaction::runs::review_lock_burst
FAIL [   0.079s] (2/2) columnite-storage transaction::runs::review_savepoint_budget
error: test run failed
```

## Limits

I followed rule 1. Before writing findings I read only code, the brief and named design documents, with no reports, audits, history or diffs. All source files are restored. The patch applies cleanly. No fixes or commits.

Capacity measurements exclude allocator overhead. Host timings include teardown. Concurrent compilation can affect Docker timings. The early-write control covers 1M only. I did not reconstruct historical builds, run the full CI or crash matrix, or rely on an unrelated test blocked by sandbox permissions.

## Test diff

```diff
diff --git a/crates/storage/src/transaction/runs.rs b/crates/storage/src/transaction/runs.rs
index da62514..86fa212 100644
--- a/crates/storage/src/transaction/runs.rs
+++ b/crates/storage/src/transaction/runs.rs
@@ -467,3 +467,141 @@ fn many_locks_end_a_run() {
         db.close().await.unwrap();
     });
 }
+
+#[test]
+fn review_savepoint_budget() {
+    run(|e| async move {
+        const LIMIT: usize = 16 << 20;
+        let mut c = config();
+        c.versions = 128 << 10;
+        let budget = MemoryBudget::root("review", Limit::Bytes(LIMIT));
+        c.budget = budget.clone();
+        create(e.clone(), c.geometry, &budget).await.unwrap();
+        let db = Database::open(e, c).await.unwrap();
+        let mut t = db.begin(RC);
+        let before = budget.used();
+        let first = t.savepoint().unwrap();
+        for _ in 1..1 << 21 {
+            if t.savepoint().is_err() {
+                break;
+            }
+        }
+        let count = t.core.savepoints.borrow().len();
+        let bytes = |t: &Transaction<SimEnv>| {
+            t.core.savepoints.borrow().capacity() * size_of::<(Savepoint, usize)>()
+        };
+        let peak = bytes(&t);
+        if !t.has_failed() {
+            t.release(first).unwrap();
+            assert!(t.core.savepoints.borrow().is_empty());
+        }
+        println!(
+            "count={count} peak={peak} retained={} budget={before}->{} versions={}",
+            bytes(&t),
+            budget.used(),
+            db.version_counts().used
+        );
+        assert!(peak <= LIMIT, "{peak} > {LIMIT}");
+        t.rollback().await.unwrap();
+        db.close().await.unwrap();
+    });
+}
+
+#[test]
+fn review_million() {
+    run(|e| async move {
+        let mut c = config();
+        c.versions = 768 << 20;
+        create(e.clone(), c.geometry, &c.budget).await.unwrap();
+        let db = Database::open(e, c).await.unwrap();
+        let table = db.create_table(schema(1, 0)).await.unwrap();
+        let mut t = db.begin(RC);
+        insert(&mut t, &table, 1_000_000, 50).await;
+        let bytes = reserved(&t);
+        println!(
+            "runs={} reserved={bytes} charged={}",
+            runs(&t).len(),
+            t.core.charged.get()
+        );
+        assert!(bytes < 300_000_000, "{bytes}");
+        t.commit().await.unwrap();
+        db.quiet().await;
+        db.close().await.unwrap();
+    });
+}
+
+#[test]
+fn review_lock_burst() {
+    run(|e| async move {
+        let mut c = config();
+        c.versions = 2 << 20;
+        create(e.clone(), c.geometry, &c.budget).await.unwrap();
+        let db = Database::open(e.clone(), c).await.unwrap();
+        let table = db.create_table(schema(0, 0)).await.unwrap();
+        let id = *table.insert(&row(1, 0, 0)).await.unwrap().peek();
+        db.quiet().await;
+        let start = e.steps();
+        let mut lists = 0;
+        for _ in 0..4097 {
+            let mut t = db.begin(RC);
+            let s = t.statement().unwrap();
+            table.lock_in(&mut t, &s, id).await.unwrap();
+            lists += t.core.items.borrow().capacity() * ITEM;
+            t.commit().await.unwrap();
+        }
+        let (n, queue) = {
+            let q = db.transactions().0.locks.borrow();
+            (q.len(), q.capacity() * size_of::<Ended>())
+        };
+        let entries =
+            n * (size_of::<Writer>() + 2 * size_of::<usize>() + size_of::<versions::Change>());
+        let charge = db.version_counts().used;
+        println!(
+            "polls={} locks={n} lists={lists} queue={queue} entries>={entries} charged={charge}",
+            e.steps() - start
+        );
+        // Without a pause the queue still owns every Vec via into_iter().
+        assert_eq!(n, 4097, "burst interrupted");
+        assert!(
+            lists + queue + entries <= charge,
+            "{} > {charge}",
+            lists + queue + entries
+        );
+        db.quiet().await;
+        db.close().await.unwrap();
+    });
+}
+
+fn hot(idle: usize) {
+    run(move |e| async move {
+        let db = start(&e).await;
+        let table = db.create_table(schema(0, 0)).await.unwrap();
+        let others: Vec<_> = (0..idle).map(|_| db.begin(RC)).collect();
+        let wal = db.store().wal();
+        let start = wal.insert_position().get();
+        let mut last = Lsn::ZERO;
+        for i in 0..10_000 {
+            let id = *table.insert(&[Datum::Int4(i)]).await.unwrap().peek();
+            let value = Datum::Int4(i + 1);
+            let update = table.update(id, &[(0, value.clone())]).await.unwrap();
+            assert_eq!(*update.peek(), Some(id));
+            let read = table.get(id).await.unwrap();
+            assert_eq!(read.peek().as_deref(), Some([value].as_slice()));
+            last = read.lsn();
+        }
+        wal.wait_durable(last).await.unwrap();
+        println!("idle={idle} log={}", wal.insert_position().get() - start);
+        drop(others);
+        db.close().await.unwrap();
+    });
+}
+
+#[test]
+fn review_hot_one() {
+    hot(0);
+}
+
+#[test]
+fn review_hot_many() {
+    hot(4096);
+}
```
