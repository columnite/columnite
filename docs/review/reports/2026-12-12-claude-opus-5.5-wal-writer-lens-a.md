# S4 review of the WAL files, opening and writer: lens A (durability and correctness)

- **Reviewed commit:** `7c7cb51`, in its own worktree, started with the prompt and nothing else

## 1. Verdict: `approve with findings`

I found no acknowledged group that was lost, and no foreign bytes taken for the log. Two of my four tests fail on the unchanged code:

- One shows a hang of the segment task when `remove_below` gets an LSN that no manifest permits.
- One shows an off-by-one in the checker.

**Judgement call on F2 (Q12).** F2 is a real hole in a rule the checker claims to enforce. I rate it non-blocking because about two thirds of the seeds inject no silent faults and never use that rule. Every durability mutant I tried that the scenario reaches is still caught. If you read the blocking clause for Q12 literally, fix F2 before accepting; it is a one-character change.

## 2. Findings

### F1 (medium): `remove_below` can delete every segment and then hang the worker
**Location:** `crates/wal/src/writer.rs:326-328`, with `:76-82`, `:99-101`, `:464-470`.

- **Cause:** the LSN is clamped to `durable()`, with the comment "Never the segments that are being written". When a batch ends exactly at a segment's end and the next segment does not exist yet, `locate(durable)` names that missing segment.
- **Scenario:** segment 1 exists and `durable` is the start of segment 2. This happens right after an opening whose open record filled the last block. `remove_below(Lsn::MAX)` sets `remove_to = 2`.
- **Effect:**
  - Segment 1 is removed and the map is empty, so `oldest()` returns 0 and `wants_removal()` stays true.
  - `poll_segment_work` then returns `Remove([])` for ever. `remove_segments` does no I/O for an empty list, so the loop never yields.
  - By trace, if the loop did end, the next creation would be `ready() + 1 = 1` instead of 2.
- **Evidence:** `review_a_removal_when_the_next_segment_does_not_exist` never ends.
- **Why not blocking:** a correct caller passes K, the older redo LSN. A checkpoint record always lies at or after K, so K's segment exists. The author's own test passes `u64::MAX` (`writer.rs:1046`), so the clamp is treated as part of the interface.
- **Fix:** `let number = state.geometry.locate(lsn).0.min(state.ready());`. With it, all `columnite-wal` tests pass, including mine, and 20,000 seeds pass.

### F2 (medium): the checker accepts damage next to a fault as explained by it
**Location:** `testing/sim/src/wal.rs:489`.

- **Cause:** `from as u64 <= first + sectors` should be `<`. A fault on sectors 5 and 6 also "explains" damage in sector 7. Batches are adjacent, so this is the first block of the next batch.
- **Effect:** in seeds with silent faults, unexplained damage there passes `judge`. If no later record proves the loss, `check` (`:599-600`) lowers its demand, and an acknowledged group may be missing without a report.
- **Related, by trace only:** faults are never retired (`:490-495`). An old fault on a sector that was correctly rewritten later still explains new damage there.
- **Evidence:** `review_a_a_fault_does_not_explain_its_neighbour` fails.
- **Fix:** use `<`. With it, all 31 simulator tests pass, and 60,000 seeds pass without a false alarm.

### F3 (medium): the scenario never checks that segments from K to R are kept
**Location:** `testing/sim/src/wal.rs:509-579`; the code concerned is `open.rs:355`.

- **Cause:** `World::open` only uses the newest anchor. Nothing checks that the log still opens from the older manifest copy, which is the only reason K exists.
- **Evidence:** I changed `open.rs:355` to ignore `keep`, so an opening deletes K..R. The scenario reports **0 failures in 100,000 seeds**. The unit test `segments_below_the_older_checkpoint_are_removed` and my `review_a_the_log_cut_off_at_every_io` catch it.
- **Why not blocking:** the checker's header does not claim this check.
- **Fix:** keep both anchors in `Model`, sometimes open from the older one, or at least assert that every segment from K's on exists after each opening.

### F4 (low): the scenario barely reaches two opening rules

| Mutant | Scenario result | Caught by |
| --- | --- | --- |
| No `sync_dir` in `clean` (`files.rs`) | 0 of 20,000 seeds; 4 of 100,000 | only `nothing_acknowledged_or_found_is_lost` (seed 212) |
| Constant nonce in the open record (`open.rs:418`) | 0 of 20,000 seeds | only `every_open_record_is_different` |

`Bug::SkipSyncDir` skips all directory syncs, so it does not prove that the one in `clean` is tested.

**Fix:** add a bug that skips only the first `sync_dir` of an opening, and a targeted kill between a rename and its sync.

### F5 (low, by trace only): opening can write back bytes it did not verify
**Location:** `open.rs:128-130`, `:143-153`, `:328-343`.

`Kept` is documented as "verified bytes", but it starts at the block of max(claim, M). If M lies in the same block as R, the bytes before R in that block are written back without any record check. They belong to the part of the log that only the older manifest copy needs. A transient read error there would become permanent. I have no test for this.

**Fix:** correct the comment, or verify from the block's start when K < R.

### F6 (low): a checker tolerance that is not documented
`testing/sim/src/wal.rs:541` accepts `Corrupt` for any damage, including the case where the specification wants a silent cut (last durable batch, no proof). An opening that refuses too much after a silent fault would not be noticed. Count these cases or reject them.

## 3. Answers

- **Q1: yes** — `write_batch` writes all pieces, then fsyncs every touched segment (`open.rs:79-95`). Only then does `complete` move `durable` (`writer.rs:446-451`, `buffer.rs:307`). Short writes resume at a whole block (`files.rs:66-77`). A segment enters the map only after fsync, rename and directory sync (`files.rs:141, 147-150`; `writer.rs:485-486`). Reused names are synced by `clean`.
- **Q2: no** — the first error is kept (`writer.rs:152-154`). `file()` refuses before each write and fsync (`:409-414`; `open.rs:81, 93`). A batch that finishes after a stop is not published (`writer.rs:449-453`), and the flusher ends (`:426-428`).
- **Q3: yes** — names are synced in `clean`. Blocks from the highest claim or M to E are rewritten and every segment read is fsynced (`open.rs:328-351, 378-399`). The open record gets its own fsync (`:419-422`). 1,798 runs with two nested cuts at each I/O passed.
- **Q4: no** — before `finish` succeeds (`open.rs:347`) only `.tmp` files are removed, as specified. Segments go after the rewrite, and only below min(K, R) (`:355-358`). For the running log see F1, which needs an LSN above K.
- **Q5: yes** — missing segments: `open.rs:318-322`, `scan.rs:208, 347`. Headers and lengths: `files.rs` `read_segment`, `scan.rs:211`. Chain, anchor and claims: `scan.rs:244-264, 324-364`. No crash, kill or I/O error in 100,000 seeds left a log that was refused.
- **Q6: yes** — the second read is anchored at the open record's end and the last checksum (`open.rs:244-251`), which chains over everything before it. Reaching the end runs `finish` (`:469-471`). The caller must read to `None`, as documented.
- **Q7: no** — `.wal` names appear only after the fsync. One task creates one segment at a time. `.tmp` files are removed at opening. A crash can leave gaps only below K, and those segments are ignored and removed again (`scan.rs:128`; `open.rs:356`).
- **Q8: yes, not my lens** — disk operations run in spawned tasks (`writer.rs:544-547`). Dropped waiters clean up (`:608-652`). Files are closed on failure (`open.rs:219-222`; `files.rs` `create_segment`). `start`, `close` and `replay` must be awaited to the end, as documented.
- **Q9: first part yes for permitted LSNs (F1 otherwise); second part no** — `update` wakes every list (`writer.rs:110-149`). `close` awaits both tasks before closing files (`:396-404`). If a `close` future is dropped, which the docs forbid, a second `close` waits for ever (`:383-394`).
- **Q10: unsure** — by trace, one failed creation sets `full` and only a newer request or a removal clears it (`credit.rs:201-224, 323-331`). The scenario with up to 24 openings on a full disk passes. I did not check the reserve arithmetic independently.
- **Q11: unsure** — reservations exist at `open.rs:307-339, 252-256, 485` and `writer.rs:120-124`. However, `Vec` growth in `LogBuffer` can hold more capacity than the bytes counted (`buffer.rs:256, 309, 338`). I did not measure it.
- **Q12: yes, it can miss violations** — see F2, F3, F4 and F6. Lowering `durable` after a failed opening (`wal.rs:535-538`) looks sound: it applies only where a silent loss was already allowed, and keeps all groups before the damage.
- **Q13: yes, not my lens** — panics at `writer.rs:251, 294, 313, 418, 598`, `credit.rs:294` and `buffer.rs:115, 245, 302` are broken invariants or documented caller errors (C4). SQLSTATEs at `error.rs:92-104` look right.

## 4. Tests

**Baseline on unchanged code:** `cargo test -p columnite-wal -p columnite-sim` passed (121 and 30 unit tests). `wal --from 0 --seeds 100000`: 0 failed.

| Test | What it tries | Unchanged code | One-line change that flips it |
| --- | --- | --- | --- |
| `review_a_openings_cut_off_at_every_io` | Kill during a three-segment batch, then two openings cut at every I/O, then a crash | passes, exit 0 | No fsync in `rewrite`: **FAILED**, exit 101 |
| `review_a_the_log_cut_off_at_every_io` | Writer with checkpoints and removals, cut at each of 81 I/Os in 4 modes; both manifest copies must open | passes, exit 0 | K ignored: **FAILED**, exit 101 |
| `review_a_removal_when_the_next_segment_does_not_exist` | F1 | **hangs**, stopped by a timer | The F1 fix makes it pass |
| `review_a_a_fault_does_not_explain_its_neighbour` | F2 | **fails**, exit 101 | `<` makes it pass |

```text
1798 runs, 80 with an unacknowledged batch found
test result: ok. 1 passed; 0 failed; ... finished in 1.24s      exit=0
  mutated: open::tests::review_a_openings_cut_off_at_every_io ... FAILED   exit 101

mode 0..3: 81 I/Os each
test result: ok. 1 passed; 0 failed; ... finished in 0.13s      exit=0
  mutated: mode 0 cut 56 copy 1: wal/0000000000000001.wal: missing         exit 101

review_a_removal_... has been running for over 60 seconds       exit=142 (SIGALRM)

wal.rs:1198:13: the sector behind
test result: FAILED. 0 passed; 1 failed                          exit=101
```

**Mutations against the scenario** (failures in 20,000 seeds):

| Mutation | Failures |
| --- | --- |
| Opening: no fsync after the rewrite | 109 |
| Batch: only the last segment fsynced | 5,338 |
| New segment: no fsync | 19,876 |
| New segment: name not synced | 13,504 |
| Opening: fsync without rewrite | 623 |
| `remove_below` takes one segment too many | 2,076 |
| Look-ahead switched off | 1,730 |
| fsync error of a batch ignored | 1,656 |
| K ignored | **0** (F3) |
| No `sync_dir` in `clean` | **0** (F4) |
| Constant nonce | **0** (F4) |

All mutations are reverted. The worktree contains only the tests below, not committed.

```diff
diff --git a/crates/wal/src/open.rs b/crates/wal/src/open.rs
index e19db12..1280f77 100644
--- a/crates/wal/src/open.rs
+++ b/crates/wal/src/open.rs
@@ -965,4 +965,104 @@ mod tests {
             assert_eq!(budget.used(), 0);
         });
     }
+
+    /// Review A: a batch over three segments is in flight when the process
+    /// dies. The next opening is cut off after its `first`-th I/O, the one
+    /// after that at its `second`-th. What was acknowledged, and what a
+    /// completed opening reported, must be there in the end.
+    #[test]
+    fn review_a_openings_cut_off_at_every_io() {
+        let body = |id: u8, len: usize| vec![vec![id; len]; 3];
+        let (mut runs, mut extra) = (0, 0);
+        // The last batch needs two segments (12 I/Os), writes and fsyncs.
+        for seed in 11..20u64 {
+            let mut first = 1;
+            loop {
+                let mut second = 1;
+                let mut first_done = false;
+                loop {
+                    let env = new_env(seed);
+                    let durable = run(&env, move |e| async move {
+                        let (mut opening, _) = start(&e, new_log(), new_log().redo).await;
+                        let mut least = 0;
+                        for (n, len) in [(1u8, 20_000), (2, 8), (3, 30_000)] {
+                            write(&e, &mut opening, &[body(n, len)]).await.unwrap();
+                            least += 1;
+                        }
+                        e.sim_disk().set_faults(DiskFaults {
+                            crash_after_io: Some(e.sim_disk().io_count() + seed),
+                            ..DiskFaults::default()
+                        });
+                        let big = [body(4, 32_000), body(5, 8), body(6, 32_000)];
+                        if write(&e, &mut opening, &big).await.is_ok() {
+                            least += 3;
+                        }
+                        least
+                    });
+                    env.kill();
+                    let least = Rc::new(RefCell::new(durable));
+                    let mut completed = [false; 2];
+                    for (k, cut) in [first, second].into_iter().enumerate() {
+                        env.sim_disk().set_faults(DiskFaults {
+                            crash_after_io: Some(env.sim_disk().io_count() + cut),
+                            torn_ppm: 500_000,
+                            ..DiskFaults::default()
+                        });
+                        let l = Rc::clone(&least);
+                        completed[k] = run(&env, move |e| async move {
+                            let mut seen = Seen::default();
+                            let mut visit = |r: &Record<'_>| seen.record(r);
+                            let keep = new_log().redo;
+                            let config = config(1 << 30);
+                            match Opening::start(e, config, new_log(), keep, &mut visit).await {
+                                Ok(o) => {
+                                    assert!(seen.0.len() >= *l.borrow());
+                                    *l.borrow_mut() = seen.0.len();
+                                    o.close().await;
+                                    true
+                                }
+                                Err(WalError::Stopped { .. }) => false,
+                                Err(e) => panic!("seed {seed} {first} {second}: {e}"),
+                            }
+                        });
+                        if (first + second + k as u64) % 2 == 0 {
+                            env.crash();
+                        } else {
+                            env.kill();
+                        }
+                    }
+                    // Whatever is only in the cache goes now.
+                    env.crash();
+                    env.sim_disk().set_faults(DiskFaults::default());
+                    let want = *least.borrow();
+                    let found = run(&env, |e| async move {
+                        let (o, seen) = start(&e, new_log(), new_log().redo).await;
+                        assert!(second_read(&o).await == seen);
+                        seen.0
+                    });
+                    assert!(
+                        found.len() >= want,
+                        "seed {seed} {first} {second}: {} of {want}",
+                        found.len()
+                    );
+                    for (i, g) in found.iter().enumerate() {
+                        assert!(g.iter().all(|b| b[0] as usize == i + 1));
+                    }
+                    runs += 1;
+                    extra += usize::from(want > durable);
+                    first_done |= completed[0];
+                    if completed[1] {
+                        break;
+                    }
+                    second += 1;
+                }
+                if first_done {
+                    break;
+                }
+                first += 1;
+            }
+        }
+        eprintln!("{runs} runs, {extra} with an unacknowledged batch found");
+        assert!(runs > 1000 && extra > 0);
+    }
 }
diff --git a/crates/wal/src/writer.rs b/crates/wal/src/writer.rs
index 8c39933..74e46de 100644
--- a/crates/wal/src/writer.rs
+++ b/crates/wal/src/writer.rs
@@ -1173,4 +1173,137 @@ mod tests {
             assert_eq!(e.disk().len(file).await, Err(SysError::BadHandle));
         });
     }
+
+    /// Review A: one fixed run with checkpoints and removals, cut off after
+    /// every single I/O. Both manifest copies must still open the log, and
+    /// what was acknowledged is there.
+    #[test]
+    fn review_a_the_log_cut_off_at_every_io() {
+        #[derive(Clone)]
+        struct Manifest {
+            /// The newest and the older copy.
+            copies: [Anchor; 2],
+            placed: Vec<(u64, Lsn)>,
+            acknowledged: Vec<u64>,
+            done: bool,
+        }
+        for mode in 0..4u64 {
+            let mut cut = 1;
+            loop {
+                let env = new_env(40);
+                let shared = Rc::new(RefCell::new(Manifest {
+                    copies: [new_log(); 2],
+                    placed: Vec::new(),
+                    acknowledged: Vec::new(),
+                    done: false,
+                }));
+                env.sim_disk().set_faults(DiskFaults {
+                    crash_after_io: Some(env.sim_disk().io_count() + cut),
+                    torn_ppm: 300_000,
+                    strict_dir_sync: mode & 1 == 1,
+                    ..DiskFaults::default()
+                });
+                let m = Rc::clone(&shared);
+                run(&env, |e| async move {
+                    let work = async {
+                        let (wal, _) = open(&e, new_log(), new_log().redo).await?;
+                        for id in 0..28u64 {
+                            let end = append(&wal, id, 8 + (id as usize % 5) * 7000).await?;
+                            m.borrow_mut().placed.push((id, end));
+                            if id % 3 == 0 {
+                                wal.wait_durable(end).await?;
+                                m.borrow_mut().acknowledged.push(id);
+                            }
+                            if id % 9 == 8 {
+                                let redo = wal.insert_position();
+                                let c = wal.checkpoint(|| vec![1; 5000]).await?;
+                                let new = Anchor {
+                                    redo,
+                                    end: c.end,
+                                    crc: c.crc,
+                                };
+                                let keep = {
+                                    let m = &mut *m.borrow_mut();
+                                    m.copies = [new, m.copies[0]];
+                                    m.copies[1].redo
+                                };
+                                wal.remove_below(keep).await?;
+                            }
+                        }
+                        wal.close().await
+                    };
+                    match work.await {
+                        Ok(()) => m.borrow_mut().done = true,
+                        Err(WalError::Stopped { .. }) => {}
+                        Err(e) => panic!("{e}"),
+                    }
+                });
+                let before = env.sim_disk().has_crashed();
+                if mode & 2 == 0 {
+                    env.crash();
+                } else {
+                    env.kill();
+                }
+                env.sim_disk().set_faults(DiskFaults::default());
+                let m = shared.borrow().clone();
+                // An opening from the newer copy must leave what the older one
+                // needs, and the other way round.
+                for which in if cut % 2 == 0 { [0, 1] } else { [1, 0] } {
+                    let anchor = m.copies[which];
+                    let keep = m.copies[1].redo;
+                    let m = m.clone();
+                    run(&env, move |e| async move {
+                        let (wal, found) = open(&e, anchor, keep)
+                            .await
+                            .unwrap_or_else(|e| panic!("mode {mode} cut {cut} copy {which}: {e}"));
+                        let end_of = |id: &u64| m.placed.iter().find(|p| p.0 == *id).map(|p| p.1);
+                        for id in &m.acknowledged {
+                            let needed = end_of(id).unwrap() > anchor.redo;
+                            assert!(!needed || found.contains(id), "cut {cut}: {id}");
+                        }
+                        let names = e.disk().list(DIR).await.unwrap();
+                        assert!(names.iter().all(|n| n.ends_with(".wal")), "{names:?}");
+                        wal.close().await.unwrap();
+                    });
+                }
+                if m.done && !before {
+                    eprintln!("mode {mode}: {cut} I/Os");
+                    break;
+                }
+                cut += 1;
+            }
+        }
+    }
+
+    /// Review A: `remove_below` promises never to touch the segment in use.
+    /// Here the log continues at the start of a segment that does not exist
+    /// yet, as after an opening whose open record filled the last block.
+    #[test]
+    fn review_a_removal_when_the_next_segment_does_not_exist() {
+        let env = new_env(50);
+        run(&env, |e| async move {
+            // Openings move the end by one block each.
+            loop {
+                let mut ignore = |_: &Record<'_>| {};
+                let o = Opening::start(
+                    e.clone(),
+                    config(1 << 30),
+                    new_log(),
+                    new_log().redo,
+                    &mut ignore,
+                );
+                let o = o.await.unwrap();
+                if o.durable() == SMALL.segment_start(2).unwrap() {
+                    let wal = o.into_wal();
+                    wal.remove_below(Lsn::new(u64::MAX)).await.unwrap();
+                    append(&wal, 1, 8).await.unwrap();
+                    wal.close().await.unwrap();
+                    let names = e.disk().list(DIR).await.unwrap();
+                    assert!(names.contains(&crate::segment::file_name(2)), "{names:?}");
+                    return;
+                }
+                o.close().await;
+            }
+        });
+    }
 }
diff --git a/testing/sim/src/wal.rs b/testing/sim/src/wal.rs
index a7bacd5..a8708de 100644
--- a/testing/sim/src/wal.rs
+++ b/testing/sim/src/wal.rs
@@ -1137,4 +1137,66 @@ mod tests {
             assert!(caught >= least, "{bug:?}: caught {caught}");
         }
     }
+
+    /// Review A: damage right behind the sectors of a recorded fault was not
+    /// caused by it.
+    #[test]
+    fn review_a_a_fault_does_not_explain_its_neighbour() {
+        let sim = SimEnv::new(1, SimConfig::default());
+        let bug = Bug::None;
+        let disk = BugDisk {
+            sim: sim.clone(),
+            bug,
+            fsyncs: Rc::default(),
+            written: Rc::default(),
+        };
+        let env = BugEnv {
+            sim: sim.clone(),
+            disk,
+        };
+        let geometry = Geometry::new(SEGMENT).unwrap();
+        let start = geometry.segment_start(1).unwrap();
+        let log = LogId {
+            cluster_id: [0x5A; 16],
+            timeline: 1,
+            geometry,
+        };
+        let world = Rc::new(World {
+            env: env.clone(),
+            log,
+            silent: true,
+            model: RefCell::new(Model {
+                groups: Vec::new(),
+                durable: start,
+                anchor: Anchor::new_log(start),
+                keep: start,
+            }),
+            coverage: Cell::default(),
+        });
+        let w = Rc::clone(&world);
+        sim.block_on(async move {
+            env.sim.disk().create_dir("wal").await.unwrap();
+            create(&env, &log).await.unwrap();
+            let path = format!("wal/{}", file_name(1));
+            let file = env.disk().open(&path).await.unwrap();
+            let lose = DiskFaults {
+                lost_write_ppm: 1_000_000,
+                ..DiskFaults::default()
+            };
+            env.sim.sim_disk().set_faults(lose);
+            // Sectors 5 and 6 are hit, and nothing else.
+            let buf = AlignedBuf::zeroed(2 * SECTOR);
+            env.disk()
+                .write_at(file, 5 * SECTOR as u64, buf)
+                .await
+                .0
+                .unwrap();
+            assert_eq!(env.sim.sim_disk().injected().len(), 1);
+            assert!(w.explain(1, 4, 5).is_err(), "the sector before");
+            assert!(w.explain(1, 5, 6).is_ok() && w.explain(1, 6, 7).is_ok());
+            assert!(w.explain(1, 8, 9).is_err(), "two behind");
+            assert!(w.explain(1, 7, 8).is_err(), "the sector behind");
+        })
+        .unwrap();
+    }
 }
```

## 5. Limits

- **Rule 1, one deviation:** I ran `git log --oneline` in the same call that opened the task prompt, before I had read the rule. It showed the subjects of the last five commits, and the harness had already shown me others. I read no commit bodies, no earlier diffs, and nothing in `docs/review/reports/` or `docs/review/audits/`.
- **Linux not tested:** I did not run the `uring` backend or the Docker tests. Everything ran on the simulator on macOS, so real `O_DIRECT`, page cache and kernel fsync-error behaviour is taken from the simulator's model.
- **Simulator limits:** the operation that reaches a crash point is never itself in flight. My every-I/O tests therefore cover the states between I/Os; partly applied writes come from the random scenario and the torn-sector setting.
- **Small geometry only:** all runs use 128 KiB segments, where a segment is written in one piece. Pieces of 1 MiB inside 64 MiB segments were checked by reading only.
- **My own reader:** I did not write an independent reader from the specification. My tests use the log's own scanner.
- **Mutation runs:** my first attempt ran two mutation scripts at once on the same tree. I discarded the affected results (all but the first two mutants), restored the files, checked the diff, and reran those mutants one at a time. The table uses only valid runs.
- **Q8 to Q11 and Q13** belong to lens B; I answered them by trace only.
