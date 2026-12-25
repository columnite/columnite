# Follow-up review of P2-A14, `7c95310..7932b82`, Lens B part 1 (Q11, Q12, Q13)

## 1. Verdict: `approve with findings`

I found no new blocking defect in the diff. The proof rule holds in my trace and in my tests, with one exception.

One test fails on the unchanged code (F1). A crafted data directory still makes a page in use, already logged, get overwritten silently. This is exactly exception (c), which the design now names (`docs/design/06-phase-2-decisions.md:2145`). The brief puts known limits out of scope, so I did not count it as blocking. **If the accepting party does not accept (c) as a known limit, F1 is blocking** ("a page with two owners"), and the verdict is `reject`.

## 2. Findings

### F1. "Intact in its slot" stops being proof once the end of the file gives that slot out
**Severity:** high in effect. It needs a crafted file and is a disclosed limit, so it is not blocking.

**Location:** `crates/buffer/src/pool/mapping.rs:438` (`slot.get() >= end`), `:701` (`extend` checks only the last page), `:780` (`fresh` never looks at the slot).

**Scenario:**
1. Free page 3 has a mapping entry that names the next slot not yet given out. The file holds an intact page 3 there.
2. The first allocation refuses page 3 because its slot is ≥ `end`. It counts `distrusted` and goes to the end of the file. That gives **the same slot** to new page 5, which so far exists only in memory.
3. The next allocation finds the slot < `end`, reads the intact page 3 from the file, and takes it.
4. Pages 3 and 5 are now both in memory with one slot. After a flush, page 5 is gone: `WrongPage { expected: 5, found: 3 }`.

**Evidence:** `review4_the_slot_of_a_free_page_is_given_out` fails on the unchanged code.

**Why it matters here:**
- The refusal in step 2 has already detected the damage. The same call then sets up the overwrite.
- The author's `a_free_page_past_the_last_slot_is_left_alone` stops one allocation too early to show it. Its comment says "The end of the file gives that slot out later".
- `columnitectl check` does find this state beforehand: "its slot has not been given out yet", in `mapped` of `crates/storage/src/verify.rs`.

**Suggested fix (not tried), either of:**
- When a listed page names a slot ≥ `end`, return `PoolError::Mapping` (`XX001`) instead of falling back. The mapping then contradicts the counters, which has no innocent reason. The design already treats an ID that was not given out this way. This closes the shown path only when the free page is met before the slot is given out.
- For full cover, read the slot before `fresh` uses it and refuse if it holds an intact page of another ID, as redo does in `free_for`. This costs one read per new page. It could be limited to a pool whose `distrusted` is above 0.

At the least, extend the author's test by one allocation, so that the limit is pinned down.

### F2. The `pages` scenario stops looking for false suspicion after any silent fault
**Severity:** low (evidence, not engine).

**Location:** `testing/sim/src/pages.rs:424-427`; similar in `testing/sim/src/table.rs:1447`.

- `injected()` returns every fault since the start of the run. One `LostWrite`, `StrayWrite`, `BitRot` etc. on the page file therefore accepts every later `distrusted`, for any page. The fault is not matched to the slot of the refused page.
- A wrong refusal that shows only after such a fault would pass. `table` without silent faults and `catalog` (`catalog.rs:905`) still check strictly, so the "always intact" claim is covered for runs without silent damage.
- **Fix:** compare the fault's sectors (`sector`, `sectors`, `landed`) with the slot of the refused page.

### F3. One damaged free page has a lasting cost that `check` does not report
**Severity:** low, disclosed.

- A torn page at the end of the list keeps the pages before it unused, also after an opening (`mapping.rs:652-670`).
- A torn page that would become a list page makes `give_back` refuse (`mapping.rs:601`). `free_whole` then marks the whole tree damaged until the next opening (`crates/storage/src/transaction/dead.rs`).
- `verify.rs` does not read free pages, so the operator sees only the `distrusted` counter.
- **Fix:** let `check` read free pages and report damaged ones as a warning.

### Observation, unchanged by this diff
A torn *list page* still refuses every allocation with `XX001`. The design says so (line 2047). My pin test hit this at first, when I tore the list page by mistake.

## 3. Answers (changed files only)

- **Q11: no.** Crafted bytes can still cause a silent change of other data by the disclosed path F1 (`mapping.rs:438`, `:701`, `:780`). Otherwise the fixes hold:
  - *Proof:* a listed page is pinned only if it is in memory from the mapped slot (`:441-446`) or passes the read there (`:448`).
  - *It lasts:* the pin goes into `pages` and stays until the group. No listed page is passed to `create` any more; only `fresh` does that.
  - *The three earlier cases:* another page in the slot, two free pages in one torn slot, and a slot written during the read all end in `None`.
  - *Panic:* the "in two slots" assertion is now an error (`crates/buffer/src/pool.rs:1981-1982`).
  - *Bounds:* the new loop runs at most `MAX_NEW` times, with at most one page read each.
- **Q12: yes, for this diff.** Others lose no more than the design says.
  - A dropped allocation gives back turn, pins and frames at every await that I polled. `pages` is declared after `mapped`, so new frames vanish before the turn ends (`mapping.rs:644`).
  - The pins now held during `extend` stay within the permit, also with new mapping pages on two levels.
  - The turn is held during the proof reads, as before.
  - The errors name page IDs and slots, never row data.
- **Q13: yes, for this diff.**
  - `PoolError::Mapping` is `XX001` (`crates/buffer/src/pool/error.rs:129-130`).
  - An I/O error on a free page counts as `unread` and does not end the allocation (`mapping.rs:652-670`). Other errors go up through `pin?`.
  - After a refusal, steps, pins and IDs are reset together (`:666-672`), so the list stays as it was.

## 4. Tests

All are in `crates/buffer/src/pool/tests.rs`. Command: `cargo nextest run -p columnite-buffer --no-fail-fast review4`. Each mutation was reverted.

| Test | What it tries | Unchanged code | Change, and result |
|---|---|---|---|
| `review4_the_slot_of_a_free_page_is_given_out` | F1 | **FAIL**: `left: (Ok(3), 2, Err(Page { id: PageId(5), slot: Slot(9), error: WrongPage {..} }))`, `right: (Ok(6), 1, Ok(5))` | Control in the *test*: zeros instead of the crafted page → PASS. So the intact page causes the failure. |
| `review4_proof_keeps_to_the_pins_of_the_permit` | 64 pages, cold pool of exactly 70 frames, 60 from the list, new mapping pages on two levels, torn page at three places or none | PASS | Remove `mapped.steps.clear();` → FAIL: `left: 0, right: 60` |
| `review4_a_dropped_proof_leaves_nothing` | Drops the allocation after every number of polls, with and without a torn page | PASS | Same mutation → FAIL: `left: [], right: [2, 3, 4, 5]` |
| `review4_a_page_wanted_from_two_slots_is_an_error` | Loads a page from another slot while it is being read | PASS | Put the old `assert!` back in `occupy` → FAIL: panicked at `pool.rs:1981:13: two slots` |

Last lines of the runs:
- Unchanged code: `4 tests run: 3 passed, 1 failed, 153 skipped`, exit 100.
- `steps.clear()` removed: `1 passed, 3 failed`, exit 100. The F1 test then fails for another reason, a panic in `Writer::record`.
- `assert!` restored: `2 passed, 2 failed`, exit 100.
- Control: `4 passed`, exit 0.

**A mutation that survived:** removing `mapped.pins.truncate(1);` fails none of my four tests. I ran it against those only, not the whole crate. From the code, it only keeps an extra pin, so I do not count it as a defect.

**Other runs:**
- `columnite-buffer` as committed: 153 passed. With my tests: 156 passed, 1 failed (F1).
- `columnite-storage`: 327 passed, exit 0.
- Simulator, `--from 50000 --seeds 1500`, each of `pages`, `table`, `storage`, `lists`, `catalog`, `tree`: 0 failed, exit 0. The checkout held my added unit tests during these runs, with no change to engine code.

The checkout is clean again. The patch is at a scratch file (path left out), and `git apply --check` accepts it. Full source:

```diff
--- a/crates/buffer/src/pool/tests.rs
+++ b/crates/buffer/src/pool/tests.rs
@@ -4521,3 +4521,173 @@ fn a_free_page_in_memory_from_another_slot_is_left_alone() {
         });
     }
 }
+
+/// Writes everything and empties the pool, as a long time would.
+async fn forget_all(pool: &Pool<SimEnv>) {
+    pool.flush_before(pool.begin_checkpoint()).await.unwrap();
+    let ids: Vec<_> = pool.with(|state| state.table.keys().map(|id| id.get()).collect());
+    for id in ids {
+        forget(pool, id);
+    }
+}
+
+/// Overwrites the slot of a page in the file.
+async fn tear(e: &SimEnv, pool: &Pool<SimEnv>, id: u64) {
+    let permit = pool.permit(1).await.unwrap();
+    let slot = permit.mapped(PageId::new(id)).await.unwrap().unwrap();
+    drop(permit);
+    let file = e.disk().open(FILE).await.unwrap();
+    let buf = AlignedBuf::from_slice(&vec![7; PAGE_SIZE]);
+    let (done, _) = e.disk().write_at(file, slot_offset(slot), buf).await;
+    done.unwrap();
+}
+
+/// Fourth follow-up, B1 (Q11, Q12): free pages are pinned while the end of the
+/// file is mapped. The largest allocation with nothing in memory, a pool of
+/// just its pins, new mapping pages on two levels, and a torn page that is met
+/// first, in the middle, last, or never.
+#[test]
+fn review4_proof_keeps_to_the_pins_of_the_permit() {
+    use crate::mapping::FANOUT;
+    let first = FANOUT * FANOUT - 62;
+    for torn in [None, Some(1), Some(30), Some(59)] {
+        run(1, move |e| async move {
+            let frames = MAX_NEW + ALLOCATION_PINS;
+            let (pool, wal) = start_at(&e, frames, unlimited(), first).await;
+            assert_eq!(grow(&pool, 62).await, Ok(first));
+            let free: Vec<_> = (first..first + 60).collect();
+            give_back(&pool, &free).await;
+            forget_all(&pool).await;
+            if let Some(torn) = torn {
+                tear(&e, &pool, first + torn).await;
+                forget_all(&pool).await;
+            }
+            grow(&pool, MAX_NEW).await.unwrap();
+            assert_eq!(pool.distrusted(), u64::from(torn.is_some()));
+            let left = free_pages(&pool).await.len();
+            assert_eq!(left, if torn.is_some() { 60 } else { 0 });
+            for id in [first + 60, first + 61] {
+                assert_eq!(mapped(&pool, id).await, Ok(id));
+            }
+            close(pool, wal).await;
+        });
+    }
+}
+
+/// Fourth follow-up, B1 (Q12): a client goes away at any await of an allocation
+/// that proves pages, meets a torn one and falls back. Nothing stays behind.
+#[test]
+fn review4_a_dropped_proof_leaves_nothing() {
+    for torn in [false, true] {
+        let mut polls = 0;
+        let ended = std::rc::Rc::new(std::cell::Cell::new(false));
+        while !ended.get() {
+            let over = ended.clone();
+            run(1, move |e| async move {
+                let (pool, wal) = start(&e, 16, unlimited()).await;
+                grow(&pool, 8).await.unwrap();
+                give_back(&pool, &[2, 3, 4, 5]).await;
+                forget_all(&pool).await;
+                if torn {
+                    tear(&e, &pool, 3).await;
+                    forget_all(&pool).await;
+                }
+                let permit = pool.permit(6 + ALLOCATION_PINS).await.unwrap();
+                {
+                    let mut new = Box::pin(permit.allocate(6));
+                    for _ in 0..polls {
+                        if poll_fn(|cx| Poll::Ready(new.as_mut().poll(cx).is_ready())).await {
+                            over.set(true);
+                            break;
+                        }
+                        e.sleep(Duration::from_millis(1)).await;
+                    }
+                }
+                drop(permit);
+                let all = pool.permit(16).await.unwrap();
+                pool.with(|state| {
+                    assert!(!state.allocating, "{polls}: the turn is lost");
+                    let frames = || state.table.values().map(|&at| &state.frames[at]);
+                    assert!(frames().all(|f| f.contents != Contents::Fresh), "{polls}");
+                });
+                drop(all);
+                assert_eq!(free_pages(&pool).await, [2, 3, 4, 5], "{polls}");
+                grow(&pool, 6).await.unwrap();
+                let left: &[u64] = if torn { &[2, 3, 4, 5] } else { &[] };
+                assert_eq!(free_pages(&pool).await, left, "{polls}");
+                for id in 6..9 {
+                    assert_eq!(mapped(&pool, id).await, Ok(id), "{polls}");
+                }
+                close(pool, wal).await;
+            });
+            polls += 1;
+        }
+        assert!(polls > 5, "{polls} polls reach no read");
+    }
+}
+
+/// Fourth follow-up, B1 (Q11): an entry changes while the page is being read.
+/// This was an assertion, which ends the server.
+#[test]
+fn review4_a_page_wanted_from_two_slots_is_an_error() {
+    run(1, |e| async move {
+        let (pool, wal) = start(&e, 20, unlimited()).await;
+        grow(&pool, 4).await.unwrap();
+        let permit = pool.permit(2).await.unwrap();
+        let slot = permit.mapped(PageId::new(3)).await.unwrap().unwrap();
+        let other = permit.mapped(PageId::new(4)).await.unwrap().unwrap();
+        pool.flush_before(pool.begin_checkpoint()).await.unwrap();
+        forget(&pool, 3);
+        let mut read = Box::pin(permit.load(PageId::new(3), slot));
+        assert!(poll_fn(|cx| Poll::Ready(read.as_mut().poll(cx).is_pending())).await);
+        let refused = permit.load(PageId::new(3), other).await.err();
+        assert_eq!(refused, Some(PoolError::Mapping(PageId::new(3))));
+        let state = refused.unwrap().sqlstate();
+        assert_eq!(state, SqlState::DATA_CORRUPTED);
+        drop(read.await.unwrap());
+        drop(permit);
+        assert_eq!(mapped(&pool, 3).await, Ok(3));
+        close(pool, wal).await;
+    });
+}
+
+/// Fourth follow-up, B1 (Q11, exception (c) of P2-A14): goes on where
+/// `a_free_page_past_the_last_slot_is_left_alone` ends. The end of the file gives
+/// out the slot that the free page names, and then the page is "intact there".
+#[test]
+fn review4_the_slot_of_a_free_page_is_given_out() {
+    run(1, |e| async move {
+        let (pool, wal) = start(&e, 20, unlimited()).await;
+        grow(&pool, 4).await.unwrap();
+        give_back(&pool, &[2, 3]).await;
+        pool.flush_before(pool.begin_checkpoint()).await.unwrap();
+        let (leaf, at) = (1 << 63 | 1 << 56, 32 + 16 * 3);
+        let next = pool.permit(1).await.unwrap().counters().await.unwrap().1;
+        let (entry, mut page) = pool.with(|state| {
+            let frame = &state.frames[state.table[&PageId::new(3)]];
+            let leaf = state.page(state.table[&PageId::new(leaf)]);
+            (leaf.u64_at(at), frame.buf.as_ref().unwrap().to_vec())
+        });
+        forget(&pool, 3);
+        let slot = Slot::new(next).unwrap();
+        poke(&pool, leaf, at, (entry >> 32 << 32) + next);
+        PageCodec::new([3; 16]).seal(slot, &mut page);
+        let file = e.disk().open(FILE).await.unwrap();
+        let buf = AlignedBuf::from_slice(&page);
+        let (done, _) = e.disk().write_at(file, slot_offset(slot), buf).await;
+        done.unwrap();
+        // Page 5 gets the slot, and is in memory only.
+        assert_eq!(grow(&pool, 1).await, Ok(5));
+        assert_eq!(pool.distrusted(), 1);
+        let got = grow(&pool, 1).await;
+        let owners = pool.with(|state| {
+            let frames = state.table.values().map(|&at| &state.frames[at]);
+            frames.filter(|f| f.slot == slot).map(|f| f.id.get()).collect::<Vec<_>>()
+        });
+        pool.flush_before(pool.begin_checkpoint()).await.unwrap();
+        forget(&pool, 5);
+        let read = mapped(&pool, 5).await;
+        assert_eq!((got, owners.len(), read), (Ok(6), 1, Ok(5)), "{owners:?}");
+        close(pool, wal).await;
+    });
+}
```

## 5. Limits

- F1 is shown at the level of the pool, by changing the mapping in memory. I did not craft a whole data directory and open it through `Database`.
- A read that overlaps a write of the same slot was not run, because the simulated disk forbids it. That a mix fails the checksum is a trace only.
- "A free page of an undamaged database is always intact" rests on the code trace and on 1,500 seeds per scenario. I have no proof of it.
- Not run: the Linux `uring` backend, `cargo xtask ci`, coverage, `fmt` and `clippy`. My tests may need `cargo fmt`.
- Q11 to Q13 are answered only for the changed files and the functions they touch.

**Rule 1:** followed. I did not open `docs/review/reports/` or `docs/review/audits/`; I excluded them from the diff and saw only their file names in `--stat`. I ran no `git log` or `git show`. The session's start context showed me the subject lines of the last five commits without my asking. The design amendment in the diff summarises earlier follow-up reviews, and I read that as part of the allowed diff.
