# S4 second follow-up review, Lens B: log files, opening and the writer (`b84565e..701042d`)

- **Reviewed commit:** `701042d` (diff since `b84565e`), in its own worktree, by the agent of the first follow-up, resumed

## 1. Verdict: `approve`

F1 to F4 of my last report are fixed, and each fix has a test that fails without it or a correct text. I found no defect in the changed code, including the fix for the other reviewer's finding (no flusher I/O after a stop). Two cosmetic notes are in section 2; neither needs another review.

## 2. Findings

### Earlier findings

| Finding | State | Evidence |
| --- | --- | --- |
| F1, second read continued after an error | **fixed** | `next` stores the first error and returns it on every later call (`crates/wal/src/open.rs:488-494`). Documented there and in P1-A17. |
| F2, record positions not checked | **fixed** | The model compares the end of every record (`testing/sim/src/wal.rs`, `Group`, `Reader::record`, `append`). The mutation that passed the simulator last time now fails at seed 1. |
| F3, capacity above the reservation | **fixed** | `Vec::with_capacity` (`open.rs:279`), evaluated after the reservation has succeeded. |
| F4, comment on `release`; last segment always kept | **fixed** | `buffer.rs:314-315`, `writer.rs:322`, P1-A17 "Segments". |

### New notes (cosmetic)

- **N1.** The comment on `cut` in `World::open` (`testing/sim/src/wal.rs:582-584`) says that an opening which has begun to write "has cut the log". `cut` is also true if only step 6 wrote, which writes back what was read and cuts nothing. The rule is still needed: after such a write the model takes the damaged bytes for the intended ones, so `judge` cannot see the damage any more. I suggest giving that reason in the comment.
- **N2.** Some doc comments begin in lower case ("the log stops with…", "both reads report…") or are not wrapped (`writer.rs:322`, and the removal item in P1-A17).

## 3. Answers (only where the diff matters)

- **Q6: yes.** An uninterrupted second read is unchanged: same cap at *E* (`open.rs:502`), same anchor. After any error it can no longer reach `Ok(None)` (`open.rs:488-494`). `Opening::replay` starts a new one with a new scanner.
- **Q8: yes.** A `next` that is dropped during its read leaves the scanner where it was, because the scanner advances only after the read. The transfer buffer is gone, so by trace the next call gets 0 bytes and fails (`files.rs`, `whole_blocks`), and that error is then final. In my test no read that was dropped and continued looked whole without being whole. The design still requires awaiting these futures.
- **Q9: yes to the first question, no to the second.** A stop during a short write now ends the batch at the next `file()` call (`files.rs:73`). The flusher then keeps the first error and ends, so `close` returns. `Wal::file` refuses only after an error, not while closing (`writer.rs:417-428`), so `close` still finishes a short write.
- **Q2, as far as the flusher's liveness is concerned: no.** Every write, also the rest of a short one, and every fsync asks for the file first. A stop therefore prevents every later operation (`files.rs:72-76`, `write_batch` in `open.rs`). Creating a segment deliberately goes on after a stop (`|| Ok(file)` in `fill`), as P1-A17 says.
- **Q11: yes.** The exception I reported is gone (`open.rs:279`).
- **Q12: I found no violation that it misses.**
  - Positions are compared for every record.
  - The narrower rule for failed openings makes the checker stricter: an opening that failed before its first write no longer lowers what must be found. 300,000 seeds passed with it.
  - The exception itself is needed: with `cut` always false, 15 of 300,000 seeds failed.
  - The checker does not compare a record's `kind` or the flags other than the group's end. The checksums cover both.
- **Q13: no unjustified panic.** The `debug_assert!` at `scan.rs:272` can no longer be reached through `Replay`. The panic in `Wal::file` for a segment that is not open is now also evaluated between the parts of a short write. It stays unreachable, because only segments below the durable position are removed (`writer.rs:329-333`). Error values are unchanged: `write_all` passes on the stop error and wraps only I/O errors.
- **Specification, design note and code agree** on the changed points. The format document did not change and did not need to.

## 4. Tests

**Unchanged code, with my two tests added:** `cargo test -p columnite-wal -p columnite-sim`

```text
test result: ok. 33 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 33.21s
test result: ok. 141 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 37.12s
exit 0
```

An earlier run of this command overlapped with my mutation script, so I discarded it. The output above is from a repeat on the restored tree.

**Random runs:** `wal: 300000 seeds from 40000000, 0 failed`, exit 0.

### My tests

- **`gb_a_broken_second_read_never_looks_whole`**: an I/O error, changed contents or a dropped future, in each of three segments. The same read must stay failed or have reported everything; a new read must report everything; the memory must be returned. Passes.
- **`gb_stop_or_close_during_short_writes`**: `stop` or `close` at 300 moments around a batch written with mostly short writes. Nothing may start after `stop`, `close` must finish the batch, and the log must open again with what was durable. Passes.

### Mutations, one at a time

| Change | Test | Result |
| --- | --- | --- |
| error not stored in `next` | `gb_a_broken…` | panic at `open.rs:1507`, `0 passed; 1 failed`, exit 101 |
| same | `s4_replay_goes_on_after_out_of_memory` | panic at `scan.rs:272`, exit 101 |
| `write_all` asks for the file only once | `gb_stop_or_close…` | `seed 2: ["write", "write"] after the stop`, exit 101 |
| same | `s4_no_flusher_io_after_the_segment_task_failed` | `101 of 200 runs wrote after the stop`, exit 101 |
| `Wal::file` also refuses while closing | `gb_stop_or_close…` | `left: true, right: false`, exit 101 |
| carried records 4096 bytes too high | `the_log_keeps_its_promises` | `seed=1 … group 15 found … is not the one appended`, exit 101 |
| same | `s4_both_reads_give_the_same_records` | `seed 0: overlapping positions`, exit 101 |
| same | `s4_long_groups_are_copied_exactly` | `0 passed; 1 failed`, exit 101 |
| `Vec::new()` again | `s4_the_second_read_holds_what_it_reserved` | `0 passed; 1 failed`, exit 101 |
| `cut` always false | 300,000 seeds from 0 | `15 failed`, exit 1 |

With the first mutation, `gb_a_broken…` fails because errors stop repeating (its count of errors is too low), not because it saw an incomplete read. The existing out-of-memory test covers that case directly.

All mutations are reverted; I compared the tree with the saved diff afterwards. Only the two tests remain, uncommitted, in `/private/tmp/claude-501/s/926675888846/scratchpad/rev-wr-gb`. The same diff is in `/private/tmp/claude-501/s/926675888846/scratchpad/gbmut/tests.diff`.

```diff
diff --git a/crates/wal/src/open.rs b/crates/wal/src/open.rs
index 4eb17c2..ada529a 100644
--- a/crates/wal/src/open.rs
+++ b/crates/wal/src/open.rs
@@ -1439,4 +1439,71 @@ mod tests {
             worst.1
         );
     }
+
+    /// Lens B: whatever ends a second read, be it an error of any kind in any
+    /// segment or a dropped future, the same read never claims to be whole
+    /// afterwards, unless it has reported everything. A new one does.
+    #[test]
+    fn gb_a_broken_second_read_never_looks_whole() {
+        let (mut errors, mut dropped) = (0, 0);
+        for at in 0..3 {
+            for kind in 0..3 {
+                let (e1, d1) = run(&new_env(70), move |e| async move {
+                    let (opening, groups) = three_segments(&e).await;
+                    opening.close().await;
+                    let (opening, _) = start(&e, new_log(), new_log().redo).await;
+                    let used = opening.config.budget.used();
+                    let mut replay = opening.replay().unwrap();
+                    let mut seen = Seen::default();
+                    for _ in 0..at {
+                        let found = replay.next().await.unwrap().unwrap();
+                        found.records().for_each(|r| seen.record(&r));
+                    }
+                    let (mut errors, mut dropped) = (0, 0);
+                    let victim = path(at + 1);
+                    match kind {
+                        0 => e.sim_disk().set_faults(DiskFaults {
+                            io_error_ppm: 1_000_000,
+                            ..DiskFaults::default()
+                        }),
+                        1 => assert!(e.sim_disk().corrupt(&victim, 10, 3)),
+                        _ => {
+                            let mut next = Box::pin(replay.next());
+                            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
+                            assert!(next.as_mut().poll(&mut cx).is_pending());
+                            dropped += 1;
+                        }
+                    }
+                    let mut last = None;
+                    for _ in 0..6 {
+                        match replay.next().await {
+                            Ok(Some(found)) => found.records().for_each(|r| seen.record(&r)),
+                            Ok(None) => {
+                                assert_eq!(seen.0, groups, "kind {kind} at {at}");
+                                break;
+                            }
+                            Err(error) => {
+                                errors += 1;
+                                assert!(last.is_none_or(|l| l == error));
+                                last = Some(error);
+                                // The cause is gone, the error stays.
+                                e.sim_disk().set_faults(DiskFaults::default());
+                                if kind == 1 && errors == 1 {
+                                    assert!(e.sim_disk().corrupt(&victim, 10, 3));
+                                }
+                            }
+                        }
+                    }
+                    drop(replay);
+                    assert_eq!(opening.config.budget.used(), used);
+                    assert_eq!(second_read(&opening).await.0, groups);
+                    opening.close().await;
+                    (errors, dropped)
+                });
+                errors += e1;
+                dropped += d1;
+            }
+        }
+        assert!(errors >= 36 && dropped == 3, "{errors} {dropped}");
+    }
 }
diff --git a/crates/wal/src/writer.rs b/crates/wal/src/writer.rs
index d250e9a..8613171 100644
--- a/crates/wal/src/writer.rs
+++ b/crates/wal/src/writer.rs
@@ -1834,4 +1834,67 @@ mod tests {
             late[0]
         );
     }
+
+    /// Lens B: `stop` or `close` at any moment of a batch whose writes are all
+    /// short. After `stop` the flusher starts nothing; after `close` the rest
+    /// of the write is still done. What was acknowledged is found again.
+    #[test]
+    fn gb_stop_or_close_during_short_writes() {
+        let mut unfinished = 0;
+        for seed in 0..300u64 {
+            let fenv = FaultEnv::new(2000 + seed);
+            let sim = fenv.sim.clone();
+            let stop = seed % 2 == 0;
+            let lost = sim
+                .block_on(async move {
+                    let cfg = config(1 << 30);
+                    let budget = cfg.budget.clone();
+                    let keep = new_log().redo;
+                    let opening =
+                        Opening::start(fenv.clone(), cfg, new_log(), keep, &mut |_| {}).await;
+                    let wal = opening.unwrap().into_wal();
+                    fenv.sleep(Duration::from_millis(50)).await;
+                    let probe = wal.clone();
+                    *fenv.disk.stopped.borrow_mut() =
+                        Some(Rc::new(move || probe.with(|s| s.error.is_some())));
+                    fenv.sim.sim_disk().set_faults(DiskFaults {
+                        short_io_ppm: 900_000,
+                        ..DiskFaults::default()
+                    });
+                    let mut ends = Vec::new();
+                    for id in 0..2u64 {
+                        let len = HEADER.record_len(29_000).unwrap();
+                        let mut group = wal.begin(wal.credit(len).await.unwrap()).unwrap();
+                        let mut body = vec![0; 29_000];
+                        body[..8].copy_from_slice(&id.to_le_bytes());
+                        group.append(&HEADER, &body).unwrap();
+                        ends.push(group.finish().last());
+                    }
+                    fenv.sleep(Duration::from_micros(seed * 2)).await;
+                    if stop {
+                        wal.stop("write", "pages/0", SysError::Io);
+                    }
+                    assert_eq!(wal.close().await.is_err(), stop);
+                    let durable = wal.durable();
+                    let late = fenv.disk.late.take();
+                    assert!(late.is_empty(), "seed {seed}: {late:?} after the stop");
+                    *fenv.disk.stopped.borrow_mut() = None;
+                    assert_eq!(budget.used(), 0);
+                    assert!(stop || durable >= ends[1], "seed {seed}");
+
+                    fenv.sim.sim_disk().set_faults(DiskFaults::default());
+                    let mut found = 0;
+                    let mut count = |r: &Record<'_>| found += usize::from(r.header().rm == 9);
+                    let cfg = config(1 << 30);
+                    let again = Opening::start(fenv.clone(), cfg, new_log(), keep, &mut count);
+                    again.await.unwrap().close().await;
+                    let least = ends.iter().filter(|&&end| end <= durable).count();
+                    assert!(found >= least, "seed {seed}: {found} of {least}");
+                    least < 2
+                })
+                .unwrap();
+            unfinished += usize::from(lost);
+        }
+        assert!((20..150).contains(&unfinished), "{unfinished}");
+    }
 }
```

## 5. Limits

- Everything ran on macOS with the simulated disk. I did not run the Linux tests in Docker or the `uring` backend.
- I reviewed only the diff and the functions it touches. The rest of my lens rests on the previous report.
- Apart from the part of question 2 above, I do not answer questions 1 to 5, which belong to Lens A.
- I am the reviewer who reported F1 to F4, so this check of their fixes is not a fresh pair of eyes.
- Rule 1: I did not read `docs/review/reports/` or `docs/review/audits/`, and I did not run `git log` or `git show`. The only diff of the project I read is the permitted one. My session's start-up context contained five recent commit subjects, the project's `CLAUDE.md` and an index of project notes; I did not use them as evidence.
