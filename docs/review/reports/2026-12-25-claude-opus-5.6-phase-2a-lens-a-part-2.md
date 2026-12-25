# Milestone 2A, Lens A part 2: undo, recovery and reuse

## 1. Verdict: `reject`

There is one blocking defect. An intact page of the free list that names a page in use stops the server with a panic, where `XX001` should come. The brief's class is "a panic that a client or a crafted file can cause". One of the brief's own commands finds it on the unchanged code: `storage`, seed 5111.

On a disk that does not lie I found **no** defect in undo, its log space, recovery or page reuse. That is after 4,000 seeds of my random test, 15,000 openings cut off on a full disk, and 10,000 seeds of each of the 8 scenarios.

## 2. Findings

### F1 (blocking): a stale or crafted free list aborts the server in `create_table`

**Location**
- `crates/storage/src/database.rs`, `try_create_table`: the closure of `pool.with_new_in` logs `ADD` without a check.
- `crates/storage/src/system.rs`, `add`: refuses a root that is already on the page (`roots.insert(tree.root)`).
- `crates/buffer/src/pool.rs:2175`: the refusal is an `assert!`, and `panic = "abort"` is set (`Cargo.toml:81`).

**Scenario**
1. `Permit::take` (`crates/buffer/src/pool/mapping.rs:451`) checks only that IDs from the list are in range and not repeated (`is_free`, line 474).
2. If the space page or a list page is an older, correctly sealed version, or was crafted, it can hand out the root of a live table.
3. `create_table` then builds an `ADD` with a root that is already there, and `Writer::record` panics.

The group is never placed, so the file does not change. By that reading (not run), each later `CREATE TABLE` that gets the same page aborts the server again.

**Evidence**
- `cargo run -q -p columnite-sim --profile sim -- storage --from 0 --seeds 10000` gives `10000 seeds from 0, 1 failed`: `FAIL storage seed=5111 rounds=2: panicked: change 4/2 does not fit to PageId(1)`. It reproduces with `--from 5111 --seeds 1 --rounds 2`. The last round before the panic had misdirected writes switched on. I did not identify the single write that did it.
- My directed test `review_a_free_page_that_is_a_root` fails on the unchanged code with the same message.

**Suggested fix**
- Do in `try_create_table` what `new_tree` does in part ("A record that does not fit would stop the server"): before the first record, try `system::apply(ADD)` on a copy of page 1, and return `TableError::Damaged(SYSTEM_ROOT)` if it refuses.
- I tried exactly this. Both the directed test and seed 5111 then pass. I reverted it.
- `new_tree` needs the same check. It looks only at `roots.dropped`, not at a root that is there twice (code reading, not run).

**Related, not blocking, by code reading only:** if the list names a page in use that is not a root, nothing in `take` or `reuse` notices, and the page is started again from empty. `page.md` and P1-A7 leave lost writes of pages to Phase 3. For crafted files this belongs to Q11 (Lens B).

### F2 (follow-up, Q15): no scenario notices that undo reserves too little

**Location:** `crates/buffer/src/change.rs:128`, `run_need`.

**Scenario:** I changed `undo_need(run_len(size))` to `undo_need(size)`, so no run reserves its 16,320-byte image. That is the central promise of P2-A11.

**Evidence**

| Check | Result with the defect |
| --- | --- |
| `table`, `catalog`, `lists`, 3,000 seeds each | 0 failed |
| existing storage tests | 2 fail: `a_run_pays_once`, `recovery_needs_no_more_than_was_reserved` |
| my `review_cut_runs_on_a_full_disk` | fails with a full disk while undo is owed |

P2-A11 ("Done when") says of the simulator: "what a run writes ≤ what it had reserved, asserted at each run". I found no such assertion:
- `testing/sim/src` does not contain the word "reserved".
- `WalCredit::part` (`crates/wal/src/writer.rs`) compares with `max_bytes`, which includes the image, and not with the reservation.

**Suggested fix:** in `UndoSpace::step`, assert for transactions that recovery did not find that `reserved >= charge(max_bytes)`. Add a scenario whose full disk is filled by the transactions themselves, with a checkpoint before the undo.

### F3 (follow-up, Q15): freeing a tree without waiting for permits is almost invisible to the scenarios

**Location:** `crates/storage/src/transaction/dead.rs:252`, `pool.passed(number)`.

**Evidence:** with the wait removed, `table` fails in 2 of 10,000 seeds (2595 and 5397), `catalog` in 0 of 10,000, `lists` in 0 of 3,000. Four directed tests in `dead/tests.rs` do catch it, among them `uses_under_way_are_waited_for`. The design partly admits this. A normal CI run of a few hundred seeds would not see a regression.

**Suggested fix:** let readers in `table` hold a permit over several waits while another client drops the table and creates a new one.

## 3. Answers

- **Q4: yes.**
  - Undo goes by the marks and stops at savepoints, because `savepoint` ends the run (`transaction.rs:1325`, `undo_some` 1011–1051).
  - Page, log, version, hold and stale keys change in one step for each item (`reverse` 1058–1098, `undone` 1102–1131).
  - Table and index states come back through `Versions::undone` (`versions.rs:663`).
  - Keys of dropped indexes are handled by `new_keys` (`versions.rs:329`).
  - `review_all_forms_of_undo` compared rows, every index, the list of tables, version memory and page ownership over 4,000 seeds, with 178,819 rollbacks to savepoints.
- **Q5: yes, the space is enough; no, I found no way to make `step` panic.**
  - The first item pays `run_need`, later ones `item_len` (`transaction.rs:1735`).
  - `undo_need` and `changed` (1757) compute the same runs. The call holds `&mut Transaction` between them, and `call.check()` follows the wait (`within.rs:766–771`).
  - The assertion in `UndoSpace::step` counts `held + taken`, so a commit that waits does not trip it.
  - I suspected that recovery's request for a whole image, for a run that was cut, could exceed the reserve. It did not: 15,000 openings cut off (600 seeds × 25, three ranges of crash points), and up to 36 openings in a row on 20 seeds.
- **Q6: yes for crashes; the P2-A8 part rests on a code trace and the `wal` scenario only.**
  - `undo_from` is taken in the same step as the redo LSN (`store/checkpointer.rs:240–244`).
  - Broken chains are refused by `follow` (`store/analysis.rs`).
  - The next timestamp covers every ID, commit and checkpoint seen (`accept`, same file).
  - A lost end is told from damage by claims of later records (`wal/src/scan.rs`, `look_ahead` and `finish`). `wal` and `manifest` pass 10,000 seeds each.
- **Q9: no on a disk that does not lie; yes with a stale or crafted free list (F1).**
  - A tree is handed over only when its `Dropped` entry is freed or its `Created` entry is undone (`versions.rs:663`, `694`), then all older permits are awaited (`dead.rs:244–255`).
  - Redo lets a page start from empty again only if its group released it, and once (`pool.rs:1447`, `1640`, `1694–1697`).
  - `verify` found each page used once or free after every seed of my random test.
- **Q15 (for 4, 5, 6, 9): unsure.** Defects of undo, redo of reused pages, snapshots and `undo_from` are seen well (table below). Reservations for undo (F2) and waiting for permits (F3) are not. I did not measure which code no scenario reaches.

## 4. Tests

All mutations were reverted. Both tests that pass ran with `--cargo-profile sim`.

**`review_cut_runs_on_a_full_disk`** (`transaction/runs.rs`)
- One transaction fills a log that is really full, with a checkpoint before the end so that undo needs images again. Then 25 openings die during recovery, and the last one must restore all 15,000 rows.
- Unchanged: `200 cut, full []`, `test result: ok. 1 passed`, exit 0.
- Mutation `run_need` without the image: `full [(4, 25, "no space left on the device for another WAL segment"), (6, 25, …), (7, 25, …)]`, FAILED, exit 100.

**`review_all_forms_of_undo`** (`transaction/runs.rs`)
- A random transaction with moves, repeated changes, create and drop of tables and indexes, and savepoints, beside another open one. A crash at any I/O, then up to four openings that die too.
- Unchanged: `540 runs undone, 97 cut, 629 pages reused, 2638 back`, ok, exit 0. With `REVIEW_SEEDS=4000`: `38966 runs undone, 7032 cut`, ok, exit 0.
- The number "pages reused" counts moments at which free pages were there, not pages. That redo of reused pages is covered is shown by the `released` mutation.

**`review_a_free_page_that_is_a_root`** (`transaction/dead/tests.rs`)
- **Fails on the unchanged code:** `panicked at crates/buffer/src/pool.rs:2175:9: change 4/2 does not fit to PageId(1)`, FAILED, exit 100.
- With the trial fix of F1 it passes.

**Mutations** (scenarios: failed seeds of 3,000 unless noted)

| Mutation | cut_runs | all_forms | table | catalog |
| --- | --- | --- | --- | --- |
| `versions.rs`: undo of `Dropped` leaves it dropped | pass | **fail**: `seed 3: index 2 of 4` | 2322 | 2739 |
| `store/undo.rs`: recovery leaves out one item of runs > 4 | **fail**: `the WAL record at 2695168 cannot be applied` | **fail**: `seed 0: table 3` | 71 | 289 |
| `pool.rs:1697`: `released` not noted | pass | **fail**: `cannot be applied to page 26` | 1707 | 1821 |
| `checkpointer.rs`: `undo_from = redo` | **fail**: row still has -1 | **fail** | 1176 | not read |
| `manager.rs`: horizon ignores snapshots | pass | pass | 2988 | 3000 |
| `dead.rs:252`: no wait for permits | pass | pass | 2 of 10,000 | 0 of 10,000 |
| `change.rs:128`: no image reserved | pass (first version); **fail** (final version) | pass | 0 | 0 |

- The first version of `cut_runs` was too weak for the last mutation, so I strengthened it. The other rows of that column are from the first version.
- **Unchanged code:** all 279 other storage tests that existed or were added elsewhere are not affected; the suite passed at the start, 285 of 285. At 10,000 seeds, `table`, `catalog`, `lists`, `pages`, `wal`, `manifest` and `tree` had 0 failures, `storage` had 1 (F1).

**Where they are:** uncommitted in the worktree `/Volumes/WD-Blue/Projects/columnite/columnite-db/.claude/worktrees/agent-afb9aa8278f92ec44`. The same diff is in `/private/tmp/claude-501/s/865007354209/scratchpad/tests.diff`.

```diff
diff --git a/crates/storage/src/transaction/dead/tests.rs b/crates/storage/src/transaction/dead/tests.rs
index 74dc42d..4f51539 100644
--- a/crates/storage/src/transaction/dead/tests.rs
+++ b/crates/storage/src/transaction/dead/tests.rs
@@ -690,3 +690,41 @@ fn five_thousand_tables() {
         close(&e, db).await;
     });
 }
+
+/// Review 2A, lens A2: an intact page of the list of free pages that names a
+/// page in use, as a lost write of the space page or of a list page leaves
+/// it (`storage` seed 5111) or somebody has made it. The next creation has to
+/// be refused as damage, like any other page that contradicts the system
+/// root, and must not stop the server.
+#[test]
+fn review_a_free_page_that_is_a_root() {
+    run(|e| async move {
+        let db = start(&e).await;
+        let table = db.create_table(schema()).await.unwrap();
+        fill(&db, &table, 20).await;
+        let other = db.create_table(schema()).await.unwrap();
+        fill(&db, &other, 60).await;
+        db.drop_table(&other).await.unwrap();
+        db.quiet().await;
+        let root = db.tables().await.unwrap()[0].rows;
+        let list = {
+            let permit = db.store().pool().permit(2).await.unwrap();
+            permit.free_pages().await.unwrap()[0]
+        };
+        let id = db.store().log().cluster_id;
+        drop((table, other));
+        db.close().await.unwrap();
+        damage(&e, list, |slot, page| {
+            // The last one goes first.
+            let count = usize::from(u16::from_le_bytes([page[28], page[29]]));
+            let at = 48 + 8 * (count - 1);
+            assert_ne!(page[at..at + 8], [0; 8]);
+            page[at..at + 8].copy_from_slice(&root.get().to_le_bytes());
+            PageCodec::new(id).seal(slot, page);
+        })
+        .await;
+        let db = Database::open(e.clone(), config()).await.unwrap();
+        let created = db.create_table(schema()).await;
+        assert!(created.is_err());
+    });
+}
diff --git a/crates/storage/src/transaction/runs.rs b/crates/storage/src/transaction/runs.rs
index da62514..099548c 100644
--- a/crates/storage/src/transaction/runs.rs
+++ b/crates/storage/src/transaction/runs.rs
@@ -7,6 +7,7 @@ use std::future::Future;
 use columnite_base::memory::{Limit, MemoryBudget};
 use columnite_buffer::change::IMAGE;
 use columnite_hot::page::Column;
+use columnite_sys::rng::Rng;
 use columnite_sys::sim::{DiskFaults, SimConfig, SimEnv};
 use columnite_types::DataType;
 use columnite_wal::segment::Geometry;
@@ -467,3 +468,428 @@ fn many_locks_end_a_run() {
         db.close().await.unwrap();
     });
 }
+
+/// Review 2A, lens A2: a log that is really full (not only reserved) of one
+/// transaction with long runs, and 25 openings, for which the reserve is
+/// made, that die at varying places, so that runs are cut in the middle.
+#[test]
+fn review_cut_runs_on_a_full_disk() {
+    let (mut cuts, mut full) = (0, Vec::new());
+    let seeds = std::env::var("REVIEW_SEEDS").map_or(8, |n| n.parse().unwrap());
+    let set = |name, or| std::env::var(name).map_or(or, |n| n.parse().unwrap());
+    // Operations of an opening before it dies.
+    let (from, range) = (set("REVIEW_FROM", 80_u64), set("REVIEW_IO", 60_u64));
+    let openings = set("REVIEW_OPENINGS", 25_u64);
+    for seed in 0..seeds {
+        let env = SimEnv::new(seed, SimConfig::default());
+        let e = env.clone();
+        let (capacity, paid) = env
+            .block_on(async move {
+                let c = config();
+                create(e.clone(), c.geometry, &c.budget).await.unwrap();
+                let db = Database::open(e.clone(), c).await.unwrap();
+                let table = db.create_table(schema(1, 0)).await.unwrap();
+                let mut load = db.begin(RC);
+                insert(&mut load, &table, ROWS, 100).await;
+                load.commit().await.unwrap();
+                db.checkpoint().await.unwrap();
+                db.checkpoint().await.unwrap();
+                let capacity = e.sim_disk().used() + (3 << 20);
+                e.sim_disk().set_faults(DiskFaults {
+                    capacity: Some(capacity),
+                    ..DiskFaults::default()
+                });
+                let probe = db.store().wal().undo_space(None);
+                let mut t = db.begin(RC);
+                let mut imaged = false;
+                // Each page is one run. After the checkpoint each needs an
+                // image again, for its undo.
+                'full: loop {
+                    for id in 1..=u64::try_from(ROWS).unwrap() {
+                        if !imaged && probe.credit(500, 400_000).await.is_err() {
+                            db.store().checkpoint().await.unwrap();
+                            imaged = true;
+                        }
+                        // A change that is refused would roll it back.
+                        if probe.credit(500, 30_000).await.is_err() {
+                            break 'full;
+                        }
+                        let s = t.statement().unwrap();
+                        let new = [(0, Datum::Int4(-1))];
+                        table
+                            .update_in(&mut t, &s, RowId::new(id), &new)
+                            .await
+                            .unwrap();
+                    }
+                }
+                // They take what ordinary requests may still have.
+                for _ in 0..60 {
+                    let _ = db.store().checkpoint().await;
+                }
+                let paid = runs(&t).len() as u64;
+                let wal = db.store().wal().clone();
+                wal.wait_durable(wal.insert_position()).await.unwrap();
+                std::mem::forget((t, probe, db));
+                (capacity, paid)
+            })
+            .unwrap();
+        let mut left = Vec::new();
+        for opening in 0..=openings {
+            if (opening + seed) % 3 == 0 {
+                env.kill();
+            } else {
+                env.crash();
+            }
+            let e = env.clone();
+            let last = opening == openings;
+            let crash = (!last).then(|| e.sim_disk().io_count() + from + e.next_u64() % range);
+            e.sim_disk().set_faults(DiskFaults {
+                capacity: Some(capacity),
+                crash_after_io: crash,
+                ..DiskFaults::default()
+            });
+            let done = env
+                .block_on(async move {
+                    let db = match Database::open(e.clone(), config()).await {
+                        Ok(db) => db,
+                        Err(error) => return Err((error.is_disk_full(), error.to_string())),
+                    };
+                    let runs = db.store().undone_runs();
+                    if last {
+                        let table = db.table(1.into(), &schema(1, 0), &[]).await.unwrap();
+                        let (mut from, mut n) = (Some(FIRST_ROW), 0);
+                        while let Some(first) = from {
+                            let part = table.scan(first).await.unwrap();
+                            for (_, found) in &part.peek().rows {
+                                assert_eq!(*found, row(n, 1, 100));
+                                n += 1;
+                            }
+                            from = part.peek().next;
+                        }
+                        assert_eq!(n, ROWS);
+                        db.close().await.unwrap();
+                    } else {
+                        std::mem::forget(db);
+                    }
+                    Ok(runs)
+                })
+                .unwrap();
+            match done {
+                Ok(runs) => left.push((opening, runs)),
+                Err((true, error)) => full.push((seed, opening, error)),
+                Err((false, error)) => {
+                    assert!(!last, "seed {seed}: {error}");
+                    cuts += 1;
+                }
+            }
+        }
+        println!("seed {seed}: {paid} runs paid, undone by {left:?}");
+    }
+    println!("{cuts} cut, full {full:?}");
+    assert!(full.is_empty(), "{full:?}");
+    assert!(cuts > 50, "{cuts}");
+}
+
+/// Of the table: more than the log has room for.
+const ROWS: i32 = 15_000;
+
+type Model = std::collections::BTreeMap<u32, ReviewTable>;
+
+/// A table as the model has it: its rows, and its indexes by their IDs, each
+/// with its column.
+#[derive(Clone, Debug, Default, PartialEq)]
+struct ReviewTable {
+    rows: std::collections::BTreeMap<u64, Vec<Datum<'static>>>,
+    indexes: std::collections::BTreeMap<u32, usize>,
+}
+
+fn review_index(column: usize) -> IndexSchema {
+    IndexSchema {
+        columns: vec![(column, false)],
+        unique: false,
+    }
+}
+
+/// Compares a table with the model, by its rows and by each index.
+async fn review_same(db: &Db, id: u32, model: &ReviewTable, what: &str) {
+    let ids: Vec<IndexId> = model.indexes.keys().map(|&id| id.into()).collect();
+    let schema = Schema {
+        indexes: model.indexes.values().map(|&c| review_index(c)).collect(),
+        ..schema(1, 0)
+    };
+    let table = db.table(id.into(), &schema, &ids).await.unwrap();
+    let mut t = db.begin(RC);
+    let s = t.statement().unwrap();
+    let (mut found, mut from) = (std::collections::BTreeMap::new(), Some(FIRST_ROW));
+    while let Some(first) = from {
+        let part = table.scan_in(&s, first).await.unwrap();
+        found.extend(part.rows.into_iter().map(|(id, row)| (id.get(), row)));
+        from = part.next;
+    }
+    assert_eq!(found, model.rows, "{what}: table {id}");
+    for index in ids {
+        let (mut by_index, mut from) = (std::collections::BTreeMap::new(), Some(Vec::new()));
+        while let Some(first) = from {
+            let part = table.scan_index_in(&s, index, &first, None).await.unwrap();
+            by_index.extend(part.rows.into_iter().map(|(id, row)| (id.get(), row)));
+            from = part.next;
+        }
+        assert_eq!(by_index, model.rows, "{what}: index {index} of {id}");
+    }
+    drop(s);
+    t.rollback().await.unwrap();
+}
+
+/// Review 2A, lens A2: one client does everything in one transaction: rows
+/// that change and move several times, indexes and tables that come and go,
+/// savepoints. Another one stays open. At any I/O the machine dies, and up to
+/// four openings too. Then everything is compared with the last commit, and
+/// each page of the file has one owner or is free.
+#[test]
+fn review_all_forms_of_undo() {
+    let (mut undone, mut cut, mut reused, mut backs) = (0, 0, 0, 0);
+    let seeds = std::env::var("REVIEW_SEEDS").map_or(60, |n| n.parse().unwrap());
+    for seed in 0..seeds {
+        let env = SimEnv::new(seed, SimConfig::default());
+        let state = Rc::new(RefCell::new((Model::new(), None::<Model>)));
+        let counts = Rc::new(Cell::new((0, 0)));
+        let (e, s, c) = (env.clone(), Rc::clone(&state), Rc::clone(&counts));
+        let ran = env.block_on(async move {
+            let db = start(&e).await;
+            let after = 50 + e.next_u64() % 1500;
+            e.sim_disk().set_faults(DiskFaults {
+                crash_after_io: Some(e.sim_disk().io_count() + after),
+                ..DiskFaults::default()
+            });
+            let _ = review_work(&e, &db, &s, &c).await;
+            std::mem::forget(db);
+        });
+        ran.unwrap();
+        backs += counts.get().0;
+        reused += counts.get().1;
+        let rounds = seed % 5;
+        for round in 0..=rounds {
+            if (seed / 5 + round) % 2 == 0 {
+                env.crash();
+            } else {
+                env.kill();
+            }
+            let e = env.clone();
+            let last = round == rounds;
+            let crash = (!last).then(|| e.sim_disk().io_count() + 10 + e.next_u64() % 80);
+            e.sim_disk().set_faults(DiskFaults {
+                crash_after_io: crash,
+                ..DiskFaults::default()
+            });
+            let state = Rc::clone(&state);
+            let runs = env.block_on(async move {
+                let db = match Database::open(e.clone(), config()).await {
+                    Ok(db) => db,
+                    Err(error) => {
+                        assert!(!last, "seed {seed}: {error}");
+                        return None;
+                    }
+                };
+                let runs = db.store().undone_runs();
+                if !last {
+                    // Trees are given back until the next death.
+                    e.sleep(Duration::from_millis(e.next_u64() % 20)).await;
+                    std::mem::forget(db);
+                    return Some(runs);
+                }
+                let (before, committing) = state.borrow().clone();
+                let there = db.tables().await.unwrap();
+                let there: Vec<_> = there
+                    .iter()
+                    .map(|r| {
+                        let indexes = r.indexes.iter().filter(|i| !i.dropped);
+                        (r.table.get(), indexes.map(|i| i.id.get()).collect())
+                    })
+                    .collect();
+                let names = |model: &Model| -> Vec<(u32, Vec<u32>)> {
+                    let ids = |t: &ReviewTable| t.indexes.keys().copied().collect();
+                    model.iter().map(|(&id, t)| (id, ids(t))).collect()
+                };
+                // A commit under way may be there or not, as a whole. The
+                // mark in table 1 tells it.
+                let mut model = before;
+                if let Some(new) = committing {
+                    let mark = db.table(1.into(), &schema(1, 0), &[]).await.unwrap();
+                    let row = mark.get(FIRST_ROW).await.unwrap().peek().clone();
+                    if row.as_ref() == new[&1].rows.get(&1) {
+                        model = new;
+                    }
+                }
+                assert_eq!(there, names(&model), "seed {seed}");
+                for (&id, table) in &model {
+                    review_same(&db, id, table, &format!("seed {seed}")).await;
+                }
+                db.quiet().await;
+                db.check_versions().unwrap();
+                let space = db.space().await.unwrap();
+                assert_eq!((space.dead_trees, space.damaged_trees), (0, 0));
+                db.checkpoint().await.unwrap();
+                let id = db.store().log().cluster_id;
+                db.close().await.unwrap();
+                let end = columnite_base::id::Lsn::new(u64::MAX);
+                let report = crate::verify::verify(&e, id, end).await;
+                let report = report.unwrap_or_else(|error| panic!("seed {seed}: {error}"));
+                let rows: usize = model.values().map(|t| t.rows.len()).sum();
+                assert_eq!(report.tables.rows, rows as u64, "seed {seed}");
+                Some(runs)
+            });
+            match runs.unwrap() {
+                Some(runs) => undone += runs,
+                None => cut += 1,
+            }
+        }
+    }
+    println!("{undone} runs undone, {cut} cut, {reused} pages reused, {backs} back");
+    assert!(undone > seeds && cut > 0 && reused > 0 && backs > 0);
+}
+
+/// Works until the machine dies or there is nothing left to do.
+async fn review_work(
+    e: &SimEnv,
+    db: &Db,
+    state: &RefCell<(Model, Option<Model>)>,
+    counts: &Cell<(u64, u64)>,
+) -> Result<(), TableError> {
+    let mark = db.create_table(schema(1, 0)).await?;
+    let other = db.create_table(schema(1, 0)).await?;
+    let first = mark.insert(&row(0, 1, 1)).await?;
+    let first = mark.confirm(first).await?;
+    let mut model = Model::new();
+    model.entry(1).or_default().rows.insert(1, row(0, 1, 1));
+    model.entry(2).or_default();
+    state.borrow_mut().0 = model.clone();
+    // It pins the log, and its undo comes besides.
+    let mut open = db.begin(RC);
+    other.insert_in(&mut open, &row(7, 1, 7)).await?;
+    let mut tables = std::collections::BTreeMap::new();
+    let mut commits = 0;
+    let pick = |n: usize| usize::try_from(e.next_u64()).unwrap() % n;
+    loop {
+        let before = (model.clone(), tables.clone());
+        let mut t = db.begin(RC);
+        let mut points = Vec::new();
+        for _ in 0..5 + pick(60) {
+            let ids: Vec<u32> = model.keys().copied().filter(|&id| id > 2).collect();
+            let what = pick(100);
+            if ids.is_empty() || what < 4 && ids.len() < 5 {
+                let table = db.create_table_in(&mut t, schema(1, 0)).await?;
+                model.insert(table.id().get(), ReviewTable::default());
+                tables.insert(table.id().get(), table);
+                continue;
+            }
+            let id = ids[pick(ids.len())];
+            let table: T = Clone::clone(&tables[&id]);
+            let now = model.get_mut(&id).unwrap();
+            let rows: Vec<u64> = now.rows.keys().copied().collect();
+            match what {
+                4..=6 => {
+                    db.drop_table_in(&mut t, &table).await?;
+                    model.remove(&id);
+                }
+                7..=12 if now.indexes.len() < 3 => {
+                    let column = pick(2);
+                    let new = db.create_index_in(&mut t, &table, review_index(column));
+                    now.indexes.insert(new.await?.get(), column);
+                }
+                13..=16 if !now.indexes.is_empty() => {
+                    let at = pick(now.indexes.len());
+                    let index = *now.indexes.keys().nth(at).unwrap();
+                    db.drop_index_in(&mut t, &table, index.into()).await?;
+                    now.indexes.remove(&index);
+                }
+                17..=24 => points.push((t.savepoint()?, model.clone(), tables.clone())),
+                25..=32 if !points.is_empty() => {
+                    points.truncate(1 + pick(points.len()));
+                    let (point, old, handles) = points.last().unwrap().clone();
+                    t.rollback_to(point).await?;
+                    (model, tables) = (old, handles);
+                    counts.set((counts.get().0 + 1, counts.get().1));
+                }
+                33..=34 => {
+                    db.checkpoint().await?;
+                }
+                35 => {
+                    other.insert_in(&mut open, &row(8, 1, 8)).await?;
+                }
+                36..=60 if !rows.is_empty() => {
+                    let old = rows[pick(rows.len())];
+                    let new = row(i32::try_from(pick(9)).unwrap(), 1, pick(1500));
+                    let s = t.statement()?;
+                    let values = all(new.clone());
+                    let done = table.update_in(&mut t, &s, RowId::new(old), &values);
+                    let crate::table::within::Outcome::Done(moved) = done.await? else {
+                        panic!("the row is there");
+                    };
+                    now.rows.remove(&old);
+                    now.rows.insert(moved.get(), new);
+                }
+                61..=70 if !rows.is_empty() => {
+                    let old = rows[pick(rows.len())];
+                    let s = t.statement()?;
+                    table.delete_in(&mut t, &s, RowId::new(old)).await?;
+                    now.rows.remove(&old);
+                }
+                _ => {
+                    for _ in 0..1 + pick(12) {
+                        let new = row(i32::try_from(pick(9)).unwrap(), 1, pick(700));
+                        let id = table.insert_in(&mut t, &new).await?;
+                        now.rows.insert(id.get(), new);
+                    }
+                }
+            }
+        }
+        if pick(3) > 0 {
+            commits += 1;
+            let s = t.statement()?;
+            let new = [(0, Datum::Int4(commits))];
+            mark.update_in(&mut t, &s, first, &new).await?;
+            drop(s);
+            model
+                .get_mut(&1)
+                .unwrap()
+                .rows
+                .insert(1, row(commits, 1, 1));
+            state.borrow_mut().1 = Some(model.clone());
+            let end = t.commit().await?.end;
+            let durable = db.store().wal().wait_durable(end).await;
+            durable.map_err(PoolError::Log)?;
+            *state.borrow_mut() = (model.clone(), None);
+        } else {
+            t.rollback().await?;
+            (model, tables) = before;
+        }
+        // What nobody sees any more is given back sometimes, before the next
+        // tables come.
+        if pick(2) == 0 {
+            let free = db.space().await?.free;
+            db.quiet().await;
+            if free > db.space().await?.free || free > 0 {
+                counts.set((counts.get().0, counts.get().1 + 1));
+            }
+        }
+        for (&id, table) in &model {
+            // Also while it runs, on the pages that are in memory.
+            if pick(4) == 0 {
+                let mut t = db.begin(RC);
+                let s = t.statement()?;
+                let handle = tables.get(&id).cloned();
+                let Some(handle) = handle else { continue };
+                let (mut n, mut from) = (0, Some(FIRST_ROW));
+                while let Some(first) = from {
+                    let part = handle.scan_in(&s, first).await?;
+                    for (id, found) in &part.rows {
+                        assert_eq!(table.rows.get(&id.get()), Some(found));
+                        n += 1;
+                    }
+                    from = part.next;
+                }
+                assert_eq!(n, table.rows.len());
+            }
+        }
+    }
+}
```

## 5. Limits

- **Rule 1 was followed.** I read no reports, audits, commit messages or history before writing this. `git diff` was used only on my own changes. The session's setup text listed five commit titles; I did not follow them up.
- **State of the tree:** the code under review is unchanged and nothing was committed. Only the two test files above differ.
- **Not read:** `crates/catalog/src`, `manifest.rs`, `manifests.rs`, `check.rs`, most of `verify.rs`, `wal/src/record.rs` and `buffer.rs`, and most of the simulator. For the manifest I rely on the code that uses it and on the `manifest` scenario.
- **Not run:** `cargo xtask ci`, the coverage gate, and Linux with `uring`.
- **My random test** has one busy client beside one open transaction, no unique index, and stops quietly at the first error of the working phase. Concurrent rollbacks are covered only by the author's scenarios.
- **Openings cut off beyond 36 in a row** on a full disk were not tried. The design allows for 25.
- **In the `sim` profile** the existing test `store::tests::redo_does_not_catch_a_broken_log_over_a_later_page` failed while the `run_need` mutation was in place. In the default profile it passed with the same mutation. I did not run it in `sim` on the unchanged code, so I cannot say whether the profile alone is the reason.
