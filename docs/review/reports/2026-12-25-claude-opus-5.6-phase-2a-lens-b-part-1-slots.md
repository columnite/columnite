# Follow-up review: P2-A14 slots fix (`f8a9977..ba06f89`), Lens B part 1

## 1. Verdict: `reject`

The fix closes the reported hole: a free page mapped to a page in use, or to a slot not given out yet. One case of the same defect remains. **If the mapping gives two free pages the same slot, and that slot has no intact page, one allocation takes both.** The database then acknowledges a commit, and after a crash it refuses to open at all (`XX001`). Three tests fail on the unchanged code.

It needs two crafted places: a mapping entry and the bytes of a free slot. I class it as blocking because Q11 allows every byte to be crafted, and "a page with two owners" is on the blocking list. If you hold that two independent faults are out of scope, as P2-A14 argues for another case, this becomes a high-severity follow-up. The fix is one line.

## 2. Findings

### F1 (blocking): two free pages with one slot are both taken by one allocation
**Where:** `crates/buffer/src/pool/mapping.rs:661-678` (the loop in `allocate`), and `seems_free` at `:457-485`.

**Cause**
- `seems_free` looks for another owner of the slot in two places: the bytes in the file (`WrongPage`) and the frames in memory (`is_other`).
- `allocate` checks all candidates first and only pins them with `reuse` afterwards. A failed load leaves no frame in the table (`pool.rs`, `read`: `state.table.remove`).
- So when candidate B is checked, candidate A of the same allocation is not visible, and both pass.
- `take` refuses duplicate IDs ("Nothing twice, or one frame would be two pages"), but nobody compares slots.

**Scenario (tested)**
1. Free pages A and B are both mapped to slot s, under a valid checksum. The bytes of s are torn.
2. The database opens. `create_table` with indexes takes both pages in one allocation (`storage/src/database.rs:524`). `distrusted` stays 0.
3. An insert is acknowledged.

**Results**
- *Crash before a checkpoint:* redo sees two pages claim one slot (`pool.rs:1543`). The opening fails with `XX001 the WAL record at 1122440 cannot be applied to page 2`. This makes every table unavailable, not just the new one.
- *Checkpoint:* two writes to one slot are in flight at once, and the simulated disk panics. From the code, on a real disk the last write would win and the other page would then read as `WrongPage`. I did not run that.

**Reach:** any allocation of two or more pages. That covers new tables with indexes, and root splits of existing trees (`btree/src/tree.rs:485`). Pages taken one at a time are safe, because the second check sees the frame (test 2).

**Suggested fix** (tried, then reverted; all five new tests pass with it), before `if !is_free`:
```rust
let is_free = is_free && !found[..n].iter().any(|f| f.1 == slot);
```

### F2 (low): one transient read error while freeing leaves a dropped tree unfreed until restart
**Where:** `mapping.rs:616`, `crates/storage/src/transaction/dead.rs:293-303`.

- `give_back` now passes `PoolError::Io` on. Before this diff the page counted as free.
- `free_whole` retries only `DISK_FULL` and `OUT_OF_MEMORY`. Anything else goes into `dead.damaged`, and those trees "stay until the next opening".
- So one failed read of the page that would become a list page keeps the rest of that tree's space until a restart. P2-A14 says an I/O error "says nothing about the page, and the next allocation asks again"; that holds for `allocate`, not here.
- Reads of the tree itself already behaved this way, so this widens an existing weakness.
- **Evidence:** test 3 shows that `give_back` returns `Io` and that the same call succeeds once the fault is gone. The step into `damaged` is a code trace only.
- **Fix:** retry after `RETRY` on `IO_ERROR` while the pool runs, perhaps a limited number of times.

### F3 (low): a permanently unreadable free page switches reuse off
**Where:** `mapping.rs:666-678`.

- If the sector of the page at the end of the list never reads again, every allocation that reaches it goes to the end of the file. The file grows although free pages exist, and on a full disk the client gets `53100`.
- Before this diff the page was overwritten, which often repairs such a sector.
- The design accepts this for a suspicious owner, but describes the I/O case as temporary.
- **Evidence:** code trace.
- **Fix:** document it, or skip that page. `Database::space` counts these cases together with real suspicion, so an operator cannot tell them apart.

### F4 (note): the simulator's check on false suspicion is weaker
- In `testing/sim/src/pages.rs`, `disk.io_errors() == 0` appears to be a total for the whole run, so after the first I/O error a false suspicion is no longer reported.
- `hidden` compares a counter shared by all clients across an await, so another client's suspicion can also excuse this one.
- `table.rs` and `catalog.rs` skip the check once an I/O error has occurred since their baseline.
- **Fix:** count I/O refusals separately from "looks used", and require the second to be 0 always.
- **Evidence:** reading only.

## 3. Answers (changed files only)

- **Q11: no** — two free pages in one torn slot are both taken, and the next opening is refused (`mapping.rs:661-678`, `pool.rs:1543`; F1). These parts hold:
  - A slot at or past the counter is refused (`mapping.rs:458`).
  - An intact page of another ID is refused, and `verify` checks the ID before the LSN is compared, so `AheadOfLog` cannot hide it (`page.rs:464`; `pool.rs`, `read`).
  - An unwritten page in memory is seen (`mapping.rs:473-480`; mutation M1).
  - The first list page skips `seems_free`, but `list_page` has already read it through its slot and checked its ID and type.
- **Q12: unsure** — I found no new way for a client with intact files to harm others.
  - The scan of all frames (`mapping.rs:473-480`) runs without a pause, up to 64 times per allocation, but only for free pages whose slots are not intact. I did not measure it with a large pool.
  - F2 and F3 cost space after I/O errors.
  - The errors in this diff carry page IDs, slots and positions, no row data (`pool/error.rs`, `Display`).
- **Q13: no** — the SQLSTATEs are right: `Mapping` is `XX001`, `Io` is `58030`, `Full` is `53100` (`pool/error.rs`, `sqlstate`). A refused allocation drops its plan and logs nothing (`mapping.rs:672-677`). But a transient `Io` in `give_back` is treated as damage of the tree (`dead.rs:303`; F2).

## 4. Tests

Command: `cargo nextest run --no-fail-fast -p columnite-buffer -p columnite-storage review_slots`

| # | Test | Tries | Unchanged code | Mutation |
|---|---|---|---|---|
| 1 | `pool::tests::review_slots_two_free_pages_at_once` | F1 in the pool | **FAIL** | fails already |
| 2 | `pool::tests::review_slots_two_free_pages_one_by_one` | same damage, two allocations | pass | M1: FAIL |
| 3 | `pool::tests::review_slots_an_io_error_ends_a_release` | `Io` from `give_back`, then a retry | pass | M2: FAIL |
| 4 | `database::tests::review_slots_a_table_on_one_slot_twice_and_a_crash` | F1, then a crash | **FAIL** | fails already |
| 5 | `database::tests::review_slots_a_table_on_one_slot_twice_and_a_checkpoint` | F1, then a checkpoint | **FAIL** | fails already |

- **M1:** `frame.slot == slot && frame.id != id && false`
- **M2:** `PoolError::Io { .. }` added to the `Page | AheadOfLog` arm of `seems_free`

**Unchanged, exit 100**
```
2 pages in memory that belong to one slot
overlapping in-flight disk operations on sectors 36..40 and 36..40: the engine must order them
the opening: XX001 the WAL record at 1122440 cannot be applied to page 2
Summary [0.077s] 5 tests run: 2 passed, 3 failed, 471 skipped
```
**M1, exit 100**
```
FAIL (3/5) columnite-buffer pool::tests::review_slots_two_free_pages_one_by_one
Summary [0.085s] 5 tests run: 1 passed, 4 failed, 471 skipped
```
**M2** (run with the wider filter `review_`; I did not capture its exit code)
```
FAIL ( 1/40) columnite-buffer pool::tests::review_slots_an_io_error_ends_a_release
Summary [61.444s] 40 tests run: 36 passed (1 slow), 4 failed, 436 skipped
error: test run failed
```
**Suggested fix for F1, exit 0**
```
Summary [0.086s] 5 tests run: 5 passed, 471 skipped
```

With the filter `review_` on the unchanged code, only tests 1, 4 and 5 fail of 40. M1 also makes the author's `review_a14_a_free_page_in_a_slot_of_later` fail, so that test is effective.

After the M2 run I relaxed one assertion in the helper of tests 1 and 2 from `twice == 1` to `twice <= 1`, because with the fix neither page is taken. The other three results above are from after that change.

All mutations and the trial fix are reverted. Only the two test files are modified in the checkout, uncommitted:
- `/Volumes/WD-Blue/Projects/columnite/columnite-review-slots/crates/buffer/src/pool/tests.rs`
- `/Volumes/WD-Blue/Projects/columnite/columnite-review-slots/crates/storage/src/database/tests.rs`

```diff
diff --git a/crates/buffer/src/pool/tests.rs b/crates/buffer/src/pool/tests.rs
index 07414b5..bbc723a 100644
--- a/crates/buffer/src/pool/tests.rs
+++ b/crates/buffer/src/pool/tests.rs
@@ -4277,3 +4277,71 @@ fn a_page_is_not_twice_in_a_group() {
         close(pool, wal).await;
     });
 }
+
+/// Second follow-up of P2-A14, lens B1 (Q11): the mapping gives two free pages
+/// one slot, and that slot is torn. Asks for them `at_once` or one by one.
+async fn two_free_pages_in_one_slot(e: SimEnv, at_once: bool) {
+    let (pool, wal) = start(&e, 20, unlimited()).await;
+    grow(&pool, 5).await.unwrap();
+    give_back(&pool, &[2, 3, 4]).await;
+    pool.flush_before(pool.begin_checkpoint()).await.unwrap();
+    forget(&pool, 3);
+    forget(&pool, 4);
+    let leaf = PageId::new(1 << 63 | 1 << 56);
+    let slot = {
+        let permit = pool.permit(1).await.unwrap();
+        permit.mapped(PageId::new(3)).await.unwrap().unwrap()
+    };
+    let entry = pool.with(|state| state.page(state.table[&leaf]).u64_at(32 + 16 * 3));
+    poke(&pool, leaf.get(), 32 + 16 * 4, entry);
+    let file = e.disk().open(FILE).await.unwrap();
+    let buf = AlignedBuf::from_slice(&vec![7; PAGE_SIZE]);
+    let (done, _) = e.disk().write_at(file, slot_offset(slot), buf).await;
+    done.unwrap();
+    if at_once {
+        grow(&pool, 2).await.unwrap();
+    } else {
+        grow(&pool, 1).await.unwrap();
+        grow(&pool, 1).await.unwrap();
+    }
+    let twice = pool.with(|state| {
+        let frames = state.table.values().map(|&at| &state.frames[at]);
+        frames.filter(|f| f.slot == slot).count()
+    });
+    assert!(twice <= 1, "{twice} pages in memory that belong to one slot");
+    assert_eq!(pool.distrusted(), 1);
+    close(pool, wal).await;
+}
+
+#[test]
+fn review_slots_two_free_pages_at_once() {
+    run(1, |e| two_free_pages_in_one_slot(e, true));
+}
+
+#[test]
+fn review_slots_two_free_pages_one_by_one() {
+    run(1, |e| two_free_pages_in_one_slot(e, false));
+}
+
+/// An I/O error while a page becomes a list page is handed to the freeing of
+/// trees, which treats it as damage of the tree.
+#[test]
+fn review_slots_an_io_error_ends_a_release() {
+    run(1, |e| async move {
+        let (pool, wal) = start(&e, 20, unlimited()).await;
+        grow(&pool, 4).await.unwrap();
+        pool.flush_before(pool.begin_checkpoint()).await.unwrap();
+        forget(&pool, 3);
+        e.sim_disk().set_faults(DiskFaults {
+            io_error_ppm: 1_000_000,
+            ..DiskFaults::default()
+        });
+        let permit = pool.permit(RELEASE_PINS).await.unwrap();
+        let refused = permit.give_back(&[PageId::new(3)]).await.err();
+        e.sim_disk().set_faults(DiskFaults::default());
+        assert!(matches!(refused, Some(PoolError::Io { .. })), "{refused:?}");
+        assert!(permit.give_back(&[PageId::new(3)]).await.is_ok());
+        drop(permit);
+        close(pool, wal).await;
+    });
+}
diff --git a/crates/storage/src/database/tests.rs b/crates/storage/src/database/tests.rs
index ffc4513..6697f19 100644
--- a/crates/storage/src/database/tests.rs
+++ b/crates/storage/src/database/tests.rs
@@ -3916,3 +3916,88 @@ fn review_a14_a_free_page_in_a_slot_of_later() {
         db.close().await.unwrap();
     });
 }
+
+/// Second follow-up review of P2-A14, lens B1 (Q11): the mapping gives two free
+/// pages one slot, whose bytes are torn. A new table with an index takes both
+/// in one allocation.
+async fn a_table_on_two_free_pages_in_one_slot(e: SimEnv, checkpoint: bool) {
+    let db = start(&e).await;
+    let dropped = db.create_table(schema()).await.unwrap();
+    db.drop_table(&dropped).await.unwrap();
+    drop(dropped);
+    db.quiet().await;
+    let permit = db.store().pool().permit(1).await.unwrap();
+    let free = permit.free_pages().await.unwrap();
+    drop(permit);
+    println!("free {free:?}, trees {}", 1 + schema().indexes.len());
+    let [.., a, b] = free[..] else {
+        panic!("{free:?}")
+    };
+    db.checkpoint().await.unwrap();
+    let cluster_id = db.store().log().cluster_id;
+    db.close().await.unwrap();
+    let leaf = PageId::new(1 << 63 | 1 << 56);
+    let mut slot = 0;
+    tamper_page_where(
+        &e,
+        cluster_id,
+        |h, _| h.page_id == leaf,
+        |bytes| {
+            let at = |id: PageId| 32 + 16 * usize::try_from(id.get()).unwrap();
+            let entry: [u8; 4] = bytes[at(a)..at(a) + 4].try_into().unwrap();
+            slot = u32::from_le_bytes(entry).into();
+            bytes[at(b)..at(b) + 4].copy_from_slice(&entry);
+        },
+    )
+    .await;
+    {
+        use columnite_buffer::page::slot_offset;
+        use columnite_sys::buf::AlignedBuf;
+        use columnite_sys::{Disk, Env};
+        let disk = e.disk();
+        let file = disk.open("pages/main.db").await.unwrap();
+        let at = slot_offset(columnite_base::id::Slot::new(slot).unwrap());
+        let torn = AlignedBuf::from_slice(&vec![7; PAGE_SIZE]);
+        disk.write_at(file, at, torn).await.0.unwrap();
+        disk.fsync(file).await.unwrap();
+        disk.close(file).await.unwrap();
+    }
+    let db = Database::open(e, config()).await.unwrap();
+    let table = db.create_table(schema()).await.unwrap();
+    println!("table {:?}", table.id());
+    insert(&table, &row(1, "kept", None)).await.unwrap();
+    println!("distrusted {}", db.space().await.unwrap().distrusted);
+    if checkpoint {
+        println!("checkpoint {:?}", db.checkpoint().await);
+    }
+    // The server is killed; the insert was acknowledged.
+    std::mem::forget((table, db));
+}
+
+fn an_acknowledged_row_on_two_free_pages(checkpoint: bool) {
+    let env = SimEnv::new(1, SimConfig::default());
+    let work = a_table_on_two_free_pages_in_one_slot(env.clone(), checkpoint);
+    env.block_on(work).unwrap();
+    env.crash();
+    let e = env.clone();
+    env.block_on(async move {
+        let opened = Database::open(e, config()).await;
+        let db = opened.unwrap_or_else(|e| panic!("the opening: {} {e}", e.sqlstate()));
+        let table = db.reopen(TableId::new(2), &schema()).await;
+        let table = table.unwrap_or_else(|e| panic!("the table: {} {e}", e.sqlstate()));
+        assert_eq!(get(&table, FIRST_ROW).await, Some(row(1, "kept", None)));
+        drop(table);
+        db.close().await.unwrap();
+    })
+    .unwrap();
+}
+
+#[test]
+fn review_slots_a_table_on_one_slot_twice_and_a_crash() {
+    an_acknowledged_row_on_two_free_pages(false);
+}
+
+#[test]
+fn review_slots_a_table_on_one_slot_twice_and_a_checkpoint() {
+    an_acknowledged_row_on_two_free_pages(true);
+}
```

## 5. Limits

- **Not run:** `cargo xtask ci`, the simulator scenarios, Linux with `uring`. I ran only tests matching `review_` in the buffer and storage crates.
- **F1:** I found no route to it from a single fault. From reading the code, a free page that was written and checkpointed stays intact in the file, so the torn slot needs its own cause. I did not prove this for a log that lost its durable end (P2-A8).
- **Not tested:** `columnitectl check` on this damage. `storage/src/verify.rs:162-169` has a check for a slot used twice, so it should report it.
- **Rule 1:** I opened nothing in `docs/review/reports/` or `docs/review/audits/` and ran no `git log` or `git show`. I read the allowed diff with those folders excluded. Three things reached me anyway: the file name of one report in the diff's `--stat`, five recent commit subjects in my session's start context, and the author's summary of the earlier review in the P2-A14 section of the design document, which is in scope.
