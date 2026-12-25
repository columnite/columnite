# Follow-up review of P2-A14, `ba06f89..7c95310`: Lens B, part 1 (Q11, Q12, Q13)

## 1. Verdict: `reject`

The fix is right for two free pages of one slot in **one** allocation. The same damaged mapping still gives one slot to two pages when they are taken by **two** allocations and the first page is written and evicted while the second one reads the slot. A page whose log is already durable is then overwritten, and `distrusted` stays 0. The brief lists "a page with two owners" as blocking.

The preconditions are narrow: a damaged or crafted mapping, a slot with no intact page, and a race. The faulty check is in `seems_free`. The diff calls that function but does not change it, so the hole is older than this diff. The design text this diff changes claims the case is covered ("is that of another page in memory or of this allocation").

## 2. Findings

### F1 (blocking, Q11): the slot check looks at memory only *after* the read, so a write and an eviction in between hide the other page

**Location:** `crates/buffer/src/pool/mapping.rs:461-476` (`seems_free`). The page is then used at `mapping.rs:701`. `give_back` relies on the same check at `mapping.rs:616`.

**Scenario:**

1. The mapping gives free pages 3 and 4 the same slot, and that slot is torn.
2. Allocation 1 takes page 4. It is in use, dirty in memory, and its log is durable.
3. Allocation 2 wants page 3, which is not in memory, so `load` reads the slot and gets the old torn bytes.
4. Page 4 is written by a checkpoint and evicted.
5. Allocation 2 goes on. The read failed with `PoolError::Page`, and the scan at lines 472-475 finds no frame with that slot. It returns "free", although the file now holds page 4 intact in that slot.
6. Page 3 is created there and written over page 4.

After that, page 4 reads as `WrongPage { expected: 4, found: 3 }`.

**Evidence, two tests that fail on the unchanged code:**

- `review_race_a_slot_is_written_after_it_was_read`: page 4 is lost and `distrusted` is 0. The client of allocation 2 does not poll for a while. The design already counts that as legal (P2-A14: "its client does not poll").
- `review_race_a_slot_is_read_while_it_is_written`: everybody is polled normally, and I/O comes in parts. The engine reads a slot whose write is in flight. The simulator stops with "overlapping in-flight disk operations … the engine must order them" (`crates/sys/src/sim/disk.rs:236`).
- My inference, not tested: on a real disk such a read can return a mix of old and new bytes and finish after the write. Then step 5 needs no client that stops polling.

**Suggested fix:** look for another frame with this slot *before* the read as well as after it. I tried this temporarily, as a guard before the `None => match self.load(…)` arm, and both tests passed.

- *Why it should be enough:* the turn to allocate is held, so no other page can be created meanwhile. A page that is not in memory and whose slot is torn cannot be loaded either.
- *Cost:* a scan of all frames for every reused page that is not in memory, no longer only in the rare case. A map from slot to frame avoids that.
- *Alternative:* after a failed read and an empty scan, read the slot once more. That finds page 4 in the scenario above, but does not remove the overlapping I/O.

### F2 (minor, documentation): what `distrusted` counts

`crates/storage/src/database.rs:64-66` says it counts allocations that "found a page in use on the list". It also counts damage of the mapping: one slot for two pages, or a slot not given out yet. An operator would look for the fault in the wrong structure. Suggested: name both causes.

### No defect found in the rest of the diff

- **Comparison within one allocation** (`mapping.rs:668`): it runs before the exception for the first list page, so it covers that page too. New pages from the end cannot collide, because slots at or above `end` are refused (`mapping.rs:458`).
- **`unread` against `distrusted`** (`mapping.rs:673-687`): the flag cannot carry over to another page, because the loop breaks at the first page that is not taken. Steps and extra pins are dropped in both cases (`mapping.rs:689`).
- **Simulator:** the check for `distrusted > 0` no longer has exceptions for I/O errors and crashes. It gave no false alarm (section 4).

## 3. Answers (only for the files of the diff)

- **Q11: no** — a damaged mapping can still make an allocation overwrite another page silently (`mapping.rs:461-476`, F1). The case within one allocation is closed (`mapping.rs:668`).
- **Q12: yes** for this diff — an unreadable free page costs others file space, not an error (`mapping.rs:671-675`), and the design says so. The new count holds no data of others (`crates/buffer/src/pool.rs:714`). F1 needs damaged files, so a client alone cannot cause it.
- **Q13: yes** for this diff, except as a consequence of F1.
  - An I/O error on a listed page is absorbed and counted apart (`mapping.rs:671-687`).
  - In `give_back` it goes to the caller (`mapping.rs:616`), which marks the tree as damaged until the next opening (`crates/storage/src/transaction/dead.rs:303`). The amended design says that.
  - After F1, the client that reads the lost page gets a `WrongPage` error (`XX001`), but the allocation that caused it reported success.

## 4. Tests

**Baseline**, `cargo nextest run -p columnite-buffer -p columnite-storage`, unchanged code: `476 tests run: 476 passed (1 slow), 0 skipped`. I piped this run through `tail`, so I did not record its own exit code.

**My tests**, `cargo nextest run -p columnite-buffer --no-fail-fast review_race`:

| Code | Result |
|---|---|
| Unchanged | `2 tests run: 0 passed, 2 failed, 149 skipped`, exit 100 |
| With the guard before the read (F1) | `2 tests run: 2 passed, 149 skipped`, exit 0 |

Last lines on the unchanged code:

```
assertion `left == right` failed: page 4 was overwritten
  left: (Err(Page { id: PageId(4), slot: Slot(5), error: WrongPage { expected: PageId(4), found: PageId(3) } }), 0)
 right: (Ok(4), 1)

panicked at crates/sys/src/sim/disk.rs:236:13:
overlapping in-flight disk operations on sectors 20..21 and 20..21: the engine must order them
```

These tests already fail on the code under review, so the change that flips them is the guard, not a mutation.

**Mutations against the author's tests.** Filter: `review_race review_slots an_unreadable_page`, 8 tests. My two tests fail in both rows, as they do without a mutation.

| Mutation in `mapping.rs` | Author's tests that fail | Run |
|---|---|---|
| Line 668: the comparison of slots is always false | `review_slots_two_free_pages_at_once` ("2 pages in memory that belong to one slot"), `review_slots_a_table_on_one_slot_twice_and_a_crash`, `…_and_a_checkpoint` | 3 passed, 5 failed, exit 100 |
| Line 673: `is_read = true` | `an_unreadable_page_blocks_nothing` (left `(1, 0)`, right `(0, 1)`) | 5 passed, 3 failed, exit 100 |

`review_slots_two_free_pages_one_by_one` and `review_slots_an_io_error_ends_a_release` pass under both mutations. They guard other code than these two lines, so I do not cite them as evidence for the fix.

**Simulator:**

| Scenario | Unchanged code | With `is_read = true` |
|---|---|---|
| `pages` | 10000 seeds, 0 failed, exit 0 | 3000 seeds, 5 failed, exit 1 |
| `table` | 3000 seeds, 0 failed, exit 0 | 500 seeds, 4 failed, exit 1 |
| `catalog` | 2000 seeds, 0 failed, exit 0 | 500 seeds, 2 failed, exit 1 |

The failures I looked at say "a free page seems to be in use". So the stricter check in the simulator does see a wrong count.

**Source:**

```diff
diff --git a/crates/buffer/src/pool/tests.rs b/crates/buffer/src/pool/tests.rs
index f25833b..6172e5b 100644
--- a/crates/buffer/src/pool/tests.rs
+++ b/crates/buffer/src/pool/tests.rs
@@ -4348,3 +4348,94 @@ fn review_slots_an_io_error_ends_a_release() {
         close(pool, wal).await;
     });
 }
+
+/// Third follow-up of P2-A14, lens B1 (Q11): two free pages of one torn slot,
+/// taken by two allocations. The first one is written and leaves memory while
+/// the second one reads the slot. Returns what a reader of the first one gets.
+async fn a_slot_written_while_it_is_read(e: SimEnv, short: bool) -> (Result<u64, PoolError>, u64) {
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
+    // Page 4 is in use from here on, and holds a 4.
+    assert_eq!(grow(&pool, 1).await, Ok(4));
+    let end = wal.insert_position();
+    wal.wait_durable(end).await.unwrap();
+    if short {
+        // Everybody is polled as soon as possible; reads come in parts.
+        e.sim_disk().set_faults(DiskFaults {
+            short_io_ppm: 1_000_000,
+            ..DiskFaults::default()
+        });
+        let other = pool.clone();
+        let second = e.spawn(async move { grow(&other, 1).await });
+        pool.flush_before(pool.begin_checkpoint()).await.unwrap();
+        let is_idle = pool.with(|state| {
+            let frame = &state.frames[state.table[&PageId::new(4)]];
+            frame.pins == 0 && frame.dirty.is_none() && !frame.writing
+        });
+        if is_idle {
+            forget(&pool, 4);
+        }
+        second.await.unwrap();
+        e.sim_disk().set_faults(DiskFaults::default());
+    } else {
+        // The client of the second one does not poll for a while.
+        let mut second = Box::pin(grow(&pool, 1));
+        let mut done = false;
+        while !done && pool.with(|state| state.reads) == 0 {
+            done = poll_fn(|cx| Poll::Ready(second.as_mut().poll(cx).is_ready())).await;
+            e.sleep(Duration::from_nanos(1)).await;
+        }
+        while pool.with(|state| state.reads) > 0 {
+            e.sleep(Duration::from_micros(1)).await;
+        }
+        pool.flush_before(pool.begin_checkpoint()).await.unwrap();
+        forget(&pool, 4);
+        if !done {
+            second.await.unwrap();
+        }
+    }
+    pool.flush_before(pool.begin_checkpoint()).await.unwrap();
+    let found = (mapped(&pool, 4).await, pool.distrusted());
+    close(pool, wal).await;
+    found
+}
+
+#[test]
+fn review_race_a_slot_is_written_after_it_was_read() {
+    run(1, |e| async move {
+        let found = a_slot_written_while_it_is_read(e, false).await;
+        assert_eq!(found, (Ok(4), 1), "page 4 was overwritten");
+    });
+}
+
+#[test]
+fn review_race_a_slot_is_read_while_it_is_written() {
+    let lost = std::rc::Rc::new(Cell::new((0, None)));
+    for seed in 0..300 {
+        let lost = lost.clone();
+        run(seed, move |e| async move {
+            let (value, _) = a_slot_written_while_it_is_read(e, true).await;
+            if value != Ok(4) {
+                let (n, first) = lost.take();
+                lost.set((n + 1, first.or(Some((seed, value)))));
+            }
+        });
+    }
+    let (n, first) = lost.take();
+    assert_eq!(n, 0, "page 4 was overwritten in {n} of 300 seeds, first {first:?}");
+}
```

The same diff is in a scratch file (path left out), but that copy is not durable. I ran no `cargo fmt` or clippy on it.

## 5. Limits

- F1 is shown at the level of the pool, not through `Database` with an acknowledged SQL row. `forget`, the author's helper, stands in for an eviction under memory pressure.
- The overlap is shown in the simulator only. I did not run Linux with `uring`, so I have not measured how wide the window is on a real disk.
- I did not run `cargo xtask ci` or the coverage gate. I did not test `columnitectl check` on such a mapping, or recovery after F1.
- **Rule 1 was followed.** I read the brief, the code, the P2-A14 part of the design (with the end of the section before it) and the allowed diff without `docs/review/`. I did not open reports, audits, `git log` or `git show`. The session's starting context listed the subjects of five recent commits; I did not use them.
- All changes to the code and the tests are reverted. The checkout is clean at `7c95310`, and nothing was committed.
