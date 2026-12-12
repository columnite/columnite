# S4 second follow-up review, Lens A (durability and correctness): `b84565e..701042d`

- **Reviewed commit:** `701042d` (diff since `b84565e`), in its own worktree, by the agent of the first follow-up, resumed

## 1. Verdict: `approve with findings`

The blocking defect from my last review is fixed, and I found no blocking defect in the new diff. The one new finding is informational, concerns only the simulator, and is older than this diff.

### Status of my earlier findings

| Finding | Status | Evidence |
| --- | --- | --- |
| F1: the flusher writes after a stop | **Fixed** | `write_all` asks for the file before every operation (`files.rs:72-76`), and `write_batch` passes the check through (`open.rs:93-94`). Undoing this makes two tests fail. |
| F2: rarely tested reader rules | **Main gap closed** | `a_stale_record_after_the_open_record` tests the `prev_crc` link directly, and fails when that check is removed. The simulator itself is still weak there. |
| F3: the simulator does not see I/O after a stop | **Open in the simulator, covered by unit tests** | `s4_no_flusher_io_after_the_segment_task_failed` and my T1. I consider this enough. |
| F4: one failed opening relaxes the model | **Fixed** | The model now relaxes only if the opening had begun to write (`testing/sim/src/wal.rs:584-585`). T3 confirms both directions. |

## 2. Findings

### G1 (informational, not from this diff): some crash points never fire in silent-fault seeds

**Location:** `testing/sim/src/wal.rs`, where `World::open` calls `judge`.

**Scenario:**
1. `round_faults` sets `crash_after_io` to an absolute I/O number.
2. `judge` turns faults off, reads every segment, then restores them. Its reads still advance the I/O count.
3. `SimDisk::begin` compares with `==`, so a crash point that falls within those reads is skipped for good.

**Effect:** a few rounds have no crash where one was planned. The point is drawn from 250 I/Os and `judge` does roughly one read per segment, so I estimate a few percent of the affected rounds. I did not measure it. It costs a little coverage and cannot hide a violation.

**Evidence:** the first version of my T3 hit this. With the cut set to 1, the opening succeeded for all 12 seeds. Adding the number of `judge`'s reads fixed the test.

**Suggested fix:** after judging, move `crash_after_io` forward by the number of I/Os that `judge` used.

## 3. Answers

Only where the diff matters.

- **Q1: yes** — each piece is written in full, every touched segment is then fsynced (`open.rs:87-105`), and only then is the position published (`writer.rs:453-459`). An early exit from `write_all` is returned as an error, so a partly written batch never reaches `complete`.
- **Q2: no** — the stop is checked before each write, including the rest of a short one (`files.rs:72-76`), and before each fsync (`open.rs:102`). Nothing is published after a stop (`writer.rs:456-460`). T1 stops the log at random moments in 600 runs and found no late operation and no late publication.
- **Q3: yes** — `rewrite` keeps its order and its error handling. It passes a constant file because no other task runs during an opening (`open.rs:408-413`).
- **Q4: no** — the diff does not change the order of steps in `open`. Nothing but `.tmp` files is touched before `finish` succeeds.
- **Q5: yes** — the reader's logic is unchanged; `scan.rs` gained only tests. No healthy log was refused in 100,000 new seeds.
- **Q6: yes, and stronger than before** — every error of the second read is now kept and returned again (`open.rs:488-493`). Before, a caller who went on after an error could have missed groups. This also covers an error from the final `finish`, after which the old code would have reported a normal end. The bound at *E* is unchanged (`open.rs:502`).
- **Q7: no** — the only change for creation is the new signature of `write_all`. For removal, only the documentation changed, and it matches the code (`writer.rs:331-333`).
- **Q12: no acceptance found** — the relaxation is now tied to a write by the opening (`wal.rs:584-585`). It also counts the rewrite of step 6, before the log is really cut. That is right: the rewrite can copy damaged bytes after *E* into the checker's record of what was written. Comparing the end of every record, not only of the group, makes the check stricter.

## 4. Tests

All three pass on the unchanged code. Mutations were run strictly one at a time, and the tree was compared with its saved state afterwards.

### T1: `writer::tests::s4ga_a_stop_at_any_moment_ends_the_flusher`

Batches over several segments, short writes, and a stop at a random moment. It checks that nothing starts or is published afterwards, and that what was acknowledged is found after a crash.

| Mutation | Result |
| --- | --- |
| File asked once per piece (`open.rs:93`) | exit 101: `seed 10: started after the stop: ["write"]`. The author's test fails too: `101 of 200 runs wrote after the stop` |
| Published despite the stop (`writer.rs:456`) | exit 101: `published after the stop` |
| No fsync of a batch (`open.rs:101`) | exit 101: `Corrupt(Lost { end: Lsn(126976), proof: Lsn(131072) })` |

### T2: `open::tests::s4ga_an_io_error_ends_the_second_read_for_good`

A read error at each segment in turn, after which the device works again. `next` must keep returning the same error, and a new `replay` must be complete.

| Mutation | Result |
| --- | --- |
| Error not kept (`open.rs:492`) | exit 101: `assertion left == right failed: after 0`. The author's `s4_replay_goes_on_after_out_of_memory` fails too |

### T3: `wal::tests::s4ga_a_failed_opening_relaxes_the_model_only_after_a_write` (simulator)

The last durable batch is lost silently, and the next opening is cut off after each of its I/Os.

| Mutation | Result |
| --- | --- |
| Relaxed without a write (`wal.rs:585`) | exit 101: `seed 0 cut 1` |
| Never relaxed (`wal.rs:585`) | exit 101: `seed 0 cut 6` |

### Other runs

- Removing the `prev_crc` check makes the author's new `a_stale_record_after_the_open_record` fail (exit 101).
- Full suite with my tests, exit 0:
  ```text
  test result: ok. 34 passed; 0 failed; 0 ignored
  test result: ok. 141 passed; 0 failed; 1 ignored
  ```
- Simulator, exit 0: `wal: 100000 seeds from 20000000, 0 failed`

### Test source

The same diff is in `/private/tmp/claude-501/s/926675888846/scratchpad/fa-work/ga.diff`.

```diff
diff --git a/crates/wal/src/open.rs b/crates/wal/src/open.rs
index 4eb17c2..1cfd406 100644
--- a/crates/wal/src/open.rs
+++ b/crates/wal/src/open.rs
@@ -1439,4 +1439,39 @@ mod tests {
             worst.1
         );
     }
+
+    /// Second follow-up, Q6: a read error at any segment ends the second read
+    /// for good, also when the device works again. A new read is complete.
+    #[test]
+    fn s4ga_an_io_error_ends_the_second_read_for_good() {
+        run(&new_env(70), |e| async move {
+            let (opening, groups) = three_segments(&e).await;
+            opening.close().await;
+            let (opening, _) = start(&e, new_log(), new_log().redo).await;
+            let mut whole = 0;
+            let mut replay = opening.replay().unwrap();
+            while replay.next().await.unwrap().is_some() {
+                whole += 1;
+            }
+            assert!(whole >= 3);
+            for good in 0..whole {
+                let mut replay = opening.replay().unwrap();
+                for _ in 0..good {
+                    assert!(replay.next().await.unwrap().is_some());
+                }
+                e.sim_disk().set_faults(DiskFaults {
+                    io_error_ppm: 1_000_000,
+                    ..DiskFaults::default()
+                });
+                let error = replay.next().await.err();
+                assert!(matches!(error, Some(WalError::Stopped { .. })));
+                e.sim_disk().set_faults(DiskFaults::default());
+                for _ in 0..3 {
+                    assert_eq!(replay.next().await.err(), error, "after {good}");
+                }
+            }
+            assert_eq!(second_read(&opening).await.0, groups);
+            opening.close().await;
+        });
+    }
 }
diff --git a/crates/wal/src/writer.rs b/crates/wal/src/writer.rs
index d250e9a..60961bb 100644
--- a/crates/wal/src/writer.rs
+++ b/crates/wal/src/writer.rs
@@ -1834,4 +1834,79 @@ mod tests {
             late[0]
         );
     }
+
+    /// Second follow-up, Q1 and Q2: the log is stopped at any moment of
+    /// batches over several segments, with short writes. The flusher starts
+    /// nothing more, nothing more is published, and what was published is
+    /// found after a crash.
+    #[test]
+    fn s4ga_a_stop_at_any_moment_ends_the_flusher() {
+        let (mut in_flight, mut partial) = (0, 0);
+        for seed in 0..600u64 {
+            let fenv = FaultEnv::new(seed);
+            let sim = fenv.sim.clone();
+            let (acknowledged, late, busy) = sim
+                .block_on(async move {
+                    let mut ignore = |_: &Record<'_>| {};
+                    let keep = new_log().redo;
+                    let cfg = config(1 << 30);
+                    let opening = Opening::start(fenv.clone(), cfg, new_log(), keep, &mut ignore);
+                    let wal = opening.await.unwrap().into_wal();
+                    fenv.sleep(Duration::from_millis(50)).await;
+                    fenv.sim.sim_disk().set_faults(DiskFaults {
+                        short_io_ppm: 700_000,
+                        ..DiskFaults::default()
+                    });
+                    let mut ends = Vec::new();
+                    for id in 0..8u64 {
+                        let len = HEADER.record_len(28_000).unwrap();
+                        let credit = wal.credit(len).await.unwrap();
+                        let mut group = wal.begin(credit).unwrap();
+                        let mut body = vec![0; 28_000];
+                        body[..8].copy_from_slice(&id.to_le_bytes());
+                        group.append(&HEADER, &body).unwrap();
+                        ends.push(group.finish().last());
+                    }
+                    fenv.sleep(Duration::from_nanos(fenv.sim.below(1_500_000)))
+                        .await;
+                    let busy = wal.with(|s| s.buffer.in_flight());
+                    let probe = wal.clone();
+                    *fenv.disk.stopped.borrow_mut() =
+                        Some(Rc::new(move || probe.with(|s| s.error.is_some())));
+                    wal.stop("fsync", "pages/0", SysError::Io);
+                    let durable = wal.durable();
+                    let stopped = failed("fsync", "pages/0")(SysError::Io);
+                    assert_eq!(wal.close().await, Err(stopped.clone()));
+                    assert_eq!(wal.durable(), durable, "published after the stop");
+                    let mut acknowledged = 0;
+                    for end in ends {
+                        let waited = wal.wait_durable(end).await;
+                        if end <= durable {
+                            assert_eq!(waited, Ok(()));
+                            acknowledged += 1;
+                        } else {
+                            assert_eq!(waited, Err(stopped.clone()));
+                        }
+                    }
+                    *fenv.disk.stopped.borrow_mut() = None;
+                    (acknowledged, fenv.disk.late.take(), busy)
+                })
+                .unwrap();
+            assert!(
+                late.is_empty(),
+                "seed {seed}: started after the stop: {late:?}"
+            );
+            in_flight += u32::from(busy);
+            partial += u32::from(busy && acknowledged > 0);
+            sim.sim_disk().set_faults(DiskFaults::default());
+            sim.crash();
+            run(&sim, move |e| async move {
+                let (wal, found) = open(&e, new_log(), new_log().redo).await.unwrap();
+                assert!(found.len() >= acknowledged, "seed {seed}");
+                assert!((0..).zip(&found).all(|(i, id)| i == *id), "seed {seed}");
+                wal.close().await.unwrap();
+            });
+        }
+        assert!(in_flight > 100 && partial > 30, "{in_flight} {partial}");
+    }
 }
diff --git a/testing/sim/src/wal.rs b/testing/sim/src/wal.rs
index 3d309b1..bf32986 100644
--- a/testing/sim/src/wal.rs
+++ b/testing/sim/src/wal.rs
@@ -1468,4 +1468,120 @@ mod tests {
             "checker blind spots: adjacent_explained={adjacent_explained} (expected false), verdict={verdict:?} (expected proof=true)"
         );
     }
+
+    /// Second follow-up, Q12: the last durable batch is lost silently, and
+    /// the next opening is cut off after each of its I/Os. The model gives up
+    /// the batch only if that opening had begun to write, and the log then
+    /// opens in any case.
+    #[test]
+    fn s4ga_a_failed_opening_relaxes_the_model_only_after_a_write() {
+        let mut kinds = [0; 2];
+        for seed in 0..12 {
+            for cut in 1.. {
+                let sim = SimEnv::new(seed, SimConfig::default());
+                let disk = BugDisk {
+                    sim: sim.clone(),
+                    bug: Bug::None,
+                    fsyncs: Rc::default(),
+                    written: Rc::default(),
+                };
+                let env = BugEnv {
+                    sim: sim.clone(),
+                    disk,
+                };
+                let geometry = Geometry::new(SEGMENT).unwrap();
+                let start = geometry.segment_start(1).unwrap();
+                let log = LogId {
+                    cluster_id: [0x5A; 16],
+                    timeline: 1,
+                    geometry,
+                };
+                let world = Rc::new(World {
+                    env: env.clone(),
+                    log,
+                    silent: true,
+                    model: RefCell::new(Model {
+                        groups: Vec::new(),
+                        durable: start,
+                        anchor: Anchor::new_log(start),
+                        older: Anchor::new_log(start),
+                        silent_loss: false,
+                    }),
+                    coverage: Cell::default(),
+                });
+                let w = Rc::clone(&world);
+                sim.block_on(async move {
+                    env.sim.disk().create_dir("wal").await.unwrap();
+                    env.sim.disk().sync_dir("").await.unwrap();
+                    let budget = MemoryBudget::root("wal", Limit::Unlimited);
+                    create(&env, &log, &budget).await.unwrap();
+                    let Opened::Log(wal) = w.open(false).await.unwrap() else {
+                        panic!("not open");
+                    };
+                    env.sleep(Duration::from_millis(50)).await;
+                    for lost in [0, 1_000_000] {
+                        env.sim.sim_disk().set_faults(DiskFaults {
+                            lost_write_ppm: lost,
+                            ..DiskFaults::default()
+                        });
+                        let end = loop {
+                            if let Some(end) = append(&w, &wal).await.unwrap().unwrap() {
+                                break end;
+                            }
+                        };
+                        acknowledged(&w, &wal, end).await.unwrap().unwrap();
+                    }
+                })
+                .unwrap();
+                sim.sim_disk().set_faults(DiskFaults::default());
+                sim.crash();
+                let w = Rc::clone(&world);
+                // `open` judges too, and its reads count.
+                let before = sim.sim_disk().io_count();
+                let verdict = sim
+                    .block_on(async move { w.judge().await })
+                    .unwrap()
+                    .unwrap();
+                if verdict.first.is_none() || verdict.header || verdict.proof {
+                    break;
+                }
+                let judged = sim.sim_disk().io_count() - before;
+                let durable = world.model.borrow().durable;
+                let writes = world.env.disk.written.borrow().writes;
+                sim.sim_disk().set_faults(DiskFaults {
+                    crash_after_io: Some(sim.sim_disk().io_count() + judged + cut),
+                    ..DiskFaults::default()
+                });
+                let w = Rc::clone(&world);
+                let opened = sim
+                    .block_on(async move { w.open(true).await })
+                    .unwrap()
+                    .unwrap();
+                if !matches!(opened, Opened::NotNow) {
+                    break;
+                }
+                let wrote = world.env.disk.written.borrow().writes > writes;
+                if world.coverage.get().opened == 1 && world.coverage.get().not_opened == 1 {
+                    let m = world.model.borrow();
+                    assert_eq!(m.silent_loss, wrote, "seed {seed} cut {cut}");
+                    assert_eq!(m.durable < durable, wrote, "seed {seed} cut {cut}");
+                    kinds[usize::from(wrote)] += 1;
+                }
+                if cut % 2 == 0 {
+                    sim.crash()
+                } else {
+                    sim.kill()
+                }
+                sim.sim_disk().set_faults(DiskFaults::default());
+                let w = Rc::clone(&world);
+                let opened = sim.block_on(async move { w.open(false).await }).unwrap();
+                match opened {
+                    Ok(Opened::Log(_)) => {}
+                    Ok(_) => panic!("seed {seed} cut {cut}: did not open"),
+                    Err(e) => panic!("seed {seed} cut {cut}: {e}"),
+                }
+            }
+        }
+        assert!(kinds.iter().all(|&n| n > 10), "{kinds:?}");
+    }
 }
```

## 5. Limits

- **Not run:** the Linux `uring` backend in Docker, clippy, and the coverage gate.
- **Not reviewed in depth:** the memory fix for the second read (`open.rs:279`) and what happens to handles that outlive `close`. Both belong to Lens B. I only checked that they do not affect correctness of the log.
- **Segment size:** my tests use 128 KiB segments. Only the author's memory test uses 64 MiB.
- **Not mutated:** the stop check before each fsync (`open.rs:102`). It is unchanged, and T1 would record a late fsync, but I did not prove that with a mutation of its own.
- **Final state:** the worktree holds only my three tests, uncommitted. No mutation remains. I did not touch the earlier checkout, and nothing was committed or pushed.
- **Rule 1:** followed. I read only the permitted diff and the code, not `docs/review/reports/` or `docs/review/audits/`, and ran no `git log` or `git show`.
- **Independence:** this is my second look at the same code, and one of the new tests is mine from the last round. My view of F1 is therefore not as fresh as a new reviewer's would be.
