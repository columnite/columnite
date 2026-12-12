# S4 follow-up review, Lens B: log files, opening and the writer (`7c7cb51..b84565e`)

- **Reviewed commit:** `b84565e` (diff since `7c7cb51`), in its own worktree, started with the prompt and nothing else

## 1. Verdict: `reject`

There is one blocking defect, F1 (question 6). It is narrow and cheap to fix. After an `OutOfMemory`, `Replay::next` can be called again. In a release build it then drops groups, reports a fragment of an atomic group as a whole group, and ends with `Ok(None)`. Its documentation defines `Ok(None)` as the proof that both reads saw the same log.

The verdict depends on how question 6 is read. If "or fail" is satisfied by one `Err` that the caller may ignore, F1 is not blocking and the verdict is `approve with findings`. I did not choose that reading, because nothing tells step 6 that the error is final, and a wrong use goes unnoticed.

I found no defect in the other fixes: removal clamp, closing all handles, memory returned at `close`, copy of an incomplete group, checker changes.

## 2. Findings

### F1. A second read continued after `OutOfMemory` silently loses records: blocking (Q6, interface)

**Location:** `crates/wal/src/open.rs:495-500`, `crates/wal/src/scan.rs:272`, `:316-318`

`next` calls `scanner.read`, which advances `next_segment` and drops the reported groups' context. Only then does it reserve memory. If `try_resize` fails, it returns before `scanner.carry`, and the scanner stays usable. The next call reads the following segment:

- every group that ended in the refused segment is never reported;
- the part of the open group in that segment is never copied, so the rest of the group is reported alone, with `group_end` set;
- the chain of checksums is intact, so `finish` succeeds and `next` returns `Ok(None)`.

**Scenario:** redo gets `53200`, other memory is released, and redo calls `next` again. Redo misses acknowledged records and applies half a group.

**Evidence:** `fb_replay_goes_on_after_out_of_memory` fails on the unchanged code.
- Release build: records per group `[1, 4]` instead of `[2, 3, 4]`, then `Ok(None)`.
- Debug build: panic at `scan.rs:272`, "the last segment was not carried".

From the diff, the old code also lost the refused segment's groups on a retry. The fragment is new, because `carry` is now a separate step. I did not run the old code.

**Fix:** make every error of `next` final. Keep the error and return it again. Setting `scanner` to `None` alone is not enough, because line 479 would then return `Ok(None)`. With a temporary change that made the scanner unusable after the refusal, the test passed. Also state in the documentation that a `Replay` is over after an error.

### F2. No test or checker looks at the positions of records carried from an earlier segment: medium, not blocking (Q12)

**Location:** `testing/sim/src/wal.rs:278-296`, `crates/wal/src/scan.rs:292-301`

`Reader` keeps only a group's *end*, plus each record's manager and body. The module comment claims groups are found "at the same positions". I changed `Piece::start` in `carry` so that every carried record is reported 4096 bytes too high. All 33 tests of `columnite-sim`, including the scenario, passed, and so did all the existing tests of `columnite-wal`. Only my own test caught it.

Comparing the two reads cannot help, because both use the same `Piece`. Redo will compare these positions with `page_lsn`, so such an error would skip or repeat changes. The present code is correct here.

**Fix:** record every record's end in the model (`GroupEnds::of`) and compare it. I did not class this as blocking because the groups themselves and their ends are checked.

### F3. The second read can hold more capacity than it reserved: low (Q11)

**Location:** `crates/wal/src/open.rs:277`, `crates/wal/src/files.rs:238`

`Replay::segment` starts as `Vec::new()` and grows by doubling. `open` uses `with_capacity` (`open.rs:330`). If the first read of a segment is short, the doubling no longer lands on the segment size.

**Evidence:** `fb_the_second_read_holds_what_it_reserved` fails: 133,169,152 bytes of capacity with 68,157,440 reserved (64 MiB segment, every read short). With no short reads, and in two runs with 2% short reads, both numbers were equal.

I rate it low because the excess is spare capacity that is never written, so it should mostly not become resident memory.

**Fix:** `Vec::with_capacity(log.geometry.segment_size())`. With that change the test passed.

### F4. Notes

- `LogBuffer::release` says "Nothing can be placed … any more" (`buffer.rs:314`), but nothing enforces it. A `WalGroup` begun before `close` and finished afterwards is placed, allocates unreserved memory and returns ends. `wait_durable` then reports the error, so nothing is wrongly acknowledged. The design forbids an `.await` there. Correct the comment.
- `remove_below` now always keeps the last existing segment (`writer.rs:329-333`). P1-A17 (Segments) does not say so, and neither does the function's public documentation.

## 3. Answers (changed files only)

- **Q6: no.** An uninterrupted second read is exact: it is capped at *E* (`open.rs:506`), anchored at the open record (`open.rs:265-269`), and equal in 150 random logs. Continued after `OutOfMemory` it is neither exact nor failing (`open.rs:495-500`, F1).
- **Q7: no.** Removal goes from the lowest number up and ends with a sync (`files.rs:260-270`). The clamp keeps the last segment (`writer.rs:332`). Opening removes only below `min(K, R)` (`open.rs:373-376`).
- **Q8: yes.** Dropped requests and waiters withdraw themselves (`writer.rs:619-625`, `:650-654`, `:659-663`). Disk work runs in the two tasks. `remove` now closes every file before it returns an error (`writer.rs:576-587`). The second read's `Corrupt` path in the checker closes too (`testing/sim/src/wal.rs`, `World::open`).
- **Q9: yes to the first question, no to the second.** `update` wakes every list on an error or closing (`writer.rs:128-149`), and `close` wakes other closers (`writer.rs:410`). The clamp removes the endless loop that an empty `segments` map caused, because `oldest() < remove_to` now always names an existing segment (`writer.rs:99-101`, `:471-475`). `close` awaits both tasks before it closes files (`writer.rs:401-405`).
- **Q10: yes, it becomes possible again, and attempts do end.** A failed creation sets the mark and a removal clears it (`writer.rs:495`, `:506`). The 25-openings test and the scenario cover it. `credit.rs` is unchanged and I did not review it again in full.
- **Q11: yes for the bytes held, with F3 as an exception for spare capacity.** Copies are reserved before `carry` (`open.rs:354-362`, `:497-500`). I/O buffers are in `io_memory` (`open.rs:44-46`). `create` reserves (`open.rs:63`). `close` returns everything (`writer.rs:408-409`).
- **Q12: yes, it can miss something, but I found nothing in the blocking class.** It accepts wrong positions inside a group (F2). The changed parts hold up by trace:
  - `explain` is half-open now;
  - `claims_more` searches every 8-byte position behind the end, whatever the record's age;
  - `Corrupt` is accepted only with a damaged header or a proof;
  - `silent_loss` only suppresses the "nothing was lost" failure; the demand to refuse still comes from the bytes on disk.
- **Q13: one unjustified panic, in debug builds only.** The `debug_assert!` at `scan.rs:272` is reachable through the public interface (F1). I found no other new panic in the changed code. The SQLSTATEs are right (`error.rs`): `53100`, `53200`, I/O error, shutdown, corruption. The checker now verifies that of `Corrupt`.
- **Specification, design note and code agree** on the changed points, except for F4. The new `wal.md` text on losses that show later matches `silent_loss` in the checker. The stated exception for unverified bytes before *R* matches `Kept`.
- **Wrong use by steps 4 to 6:** possible without notice through F1.

## 4. Tests

Unchanged code: `cargo test -p columnite-wal -p columnite-sim` passed (last unit-test result: 132 passed, 0 failed, 1 ignored). Random runs: `wal: 300000 seeds from 20000000, 0 failed`, exit 0.

### My tests

| Test | What it tries | Change made | Result |
| --- | --- | --- | --- |
| `fb_replay_goes_on_after_out_of_memory` | continue the second read after a refusal | none | **fails**, exit 101 |
| same | same | temporary fix of F1 | `1 passed`, exit 0 |
| `fb_the_second_read_holds_what_it_reserved` | capacity against reservation | none | **fails**, exit 101 |
| same | same | temporary fix of F3 | `1 passed`, exit 0 |
| `fb_both_reads_give_the_same_records` | both reads, random groups over several segments, all segment ends, *R* inside a segment | none | passes |
| same | same | remove `.min(opening.end)` (`open.rs:506`) | `seed 0` … `0 passed; 1 failed`, exit 101 |
| same | same | remove `self.group = Some(SEGMENT_HEADER)` (`scan.rs:317`) | panic at `scan.rs:84` … `1 failed`, exit 101 |
| same | same | `range.start as u64` in `carry` (`scan.rs:297`) | `seed 0: overlapping positions`, exit 101 |
| `fb_what_outlives_a_stopped_log` | stop with a batch in flight; waiters, credit and a group that outlive `close` | none | passes |
| same | same | remove `state.memory.shrink(…)` (`writer.rs:409`) | `left: 1224672, right: 0` … `1 failed`, exit 101 |

My first version of `fb_both_reads…` did not catch the third mutation. I added the check for overlapping positions, which is how F2 was found.

### Existing tests of the fixes, mutated to see whether they can fail

| Test | Change | Result |
| --- | --- | --- |
| `s4_remove_below_at_segment_end_keeps_last_existing_segment` | remove `.min(state.ready())` | "deleted the only existing WAL segment", exit 101 |
| `s4_failed_close_on_removal_still_closes_remaining_handles` | return at the first close error | "segment 2 handle … leaked open", exit 101 |
| `s4_checker_detects_stale_lookahead_proof_and_adjacent_sector_damage` | remove `claims_more` from `proof` | `1 failed`, exit 101 |

### Last lines of the final run on the unchanged code

```text
failures:
    open::tests::fb_replay_goes_on_after_out_of_memory
    open::tests::fb_the_second_read_holds_what_it_reserved

test result: FAILED. 2 passed; 2 failed; 0 ignored; 0 measured; 133 filtered out; finished in 3.05s
error: test failed, to rerun pass `-p columnite-wal --lib`
exit 101
```

In the release build, F1's test ended with:

```text
assertion `left == right` failed: records per group
  left: [1, 4]
 right: [2, 3, 4]
```

All mutations are reverted. Only the tests below remain, uncommitted, in `/private/tmp/claude-501/s/926675888846/scratchpad/rev-wr-fb`. The same diff is in `/private/tmp/claude-501/s/926675888846/scratchpad/fbmut/tests.diff`.

```diff
diff --git a/crates/wal/src/open.rs b/crates/wal/src/open.rs
index a51f16d..e990c47 100644
--- a/crates/wal/src/open.rs
+++ b/crates/wal/src/open.rs
@@ -1252,4 +1252,172 @@ mod tests {
             opening.close().await;
         });
     }
+
+    /// Lens B: both reads report the same records at the same positions, for
+    /// random groups over several segments, with every kind of segment end,
+    /// also when the redo position lies inside a segment.
+    #[test]
+    fn fb_both_reads_give_the_same_records() {
+        type All = Vec<(Lsn, Lsn, u32, bool, Vec<u8>)>;
+        fn note(all: &mut All, r: &Record<'_>) {
+            let body = r.body().to_vec();
+            all.push((r.start(), r.end(), r.crc(), r.header().group_end, body));
+        }
+        let mut crossings = 0;
+        for seed in 0..150 {
+            let env = new_env(1000 + seed);
+            crossings += run(&env, |e| async move {
+                let (mut opening, _) = start(&e, new_log(), new_log().redo).await;
+                let mut anchor = new_log();
+                let mut crossings = 0;
+                for n in 0..6u64 {
+                    let redo = opening.buffer.position();
+                    let count = 1 + e.below(14);
+                    let bodies: Vec<Vec<u8>> = (0..count)
+                        .map(|i| {
+                            let most = (MAX_RECORD - RECORD_HEADER) as u64;
+                            let mut len = usize::try_from(e.below(most) / 8 * 8).unwrap();
+                            if i == 0 {
+                                // Leave 0 to 40 bytes of the segment, if it fits.
+                                let at = SMALL.locate(redo).1;
+                                let left = SMALL.segment_size() - at;
+                                let spare = usize::try_from(e.below(6) * 8).unwrap();
+                                if left > 100 && left <= MAX_RECORD {
+                                    len = left - spare - RECORD_HEADER;
+                                }
+                            }
+                            vec![u8::try_from(n).unwrap() + 1; len]
+                        })
+                        .collect();
+                    write(&e, &mut opening, &[bodies]).await.unwrap();
+                    let end = opening.durable();
+                    crossings += u32::from(SMALL.locate(end).0 > SMALL.locate(redo).0 + 1);
+                    if n == 2 {
+                        opening.buffer.place(Group::checkpoint(&[7; 9]).unwrap());
+                        let mut batch = opening.buffer.cut().unwrap();
+                        let last = opening.segments.keys().max().unwrap() + 1;
+                        let file = create_segment(e.disk(), &LOG, last).await.unwrap();
+                        opening.segments.insert(last, Some(file));
+                        let segments = &opening.segments;
+                        let file = |n| open_file(segments, n);
+                        let mut io = AlignedBuf::zeroed(PIECE);
+                        write_batch(e.disk(), &mut batch, &file, &mut io)
+                            .await
+                            .unwrap();
+                        let c = opening.buffer.complete(batch)[0];
+                        anchor = Anchor {
+                            redo,
+                            end: c.end,
+                            crc: c.crc,
+                        };
+                    }
+                }
+                opening.close().await;
+                let mut first = All::new();
+                let keep = new_log().redo;
+                let cfg = config(1 << 30);
+                let budget = cfg.budget.clone();
+                let mut visit = |r: &Record<'_>| note(&mut first, r);
+                let opening = Opening::start(e, cfg, anchor, keep, &mut visit).await;
+                let opening = opening.unwrap();
+                let before = budget.used();
+                let mut second = All::new();
+                let mut replay = opening.replay().unwrap();
+                while let Some(groups) = replay.next().await.unwrap() {
+                    groups.records().for_each(|r| note(&mut second, &r));
+                }
+                drop(replay);
+                assert!(first.len() > 4 && first == second, "seed {seed}");
+                let in_order = first.windows(2).all(|w| w[0].1 <= w[1].0);
+                assert!(in_order, "seed {seed}: overlapping positions");
+                assert_eq!(budget.used(), before);
+                opening.close().await;
+                crossings
+            });
+        }
+        assert!(crossings > 50, "{crossings}");
+    }
+
+    /// Lens B: the second read fails for lack of memory, and its caller goes
+    /// on once there is some. It must fail again or report every group.
+    #[test]
+    fn fb_replay_goes_on_after_out_of_memory() {
+        run(&new_env(60), |e| async move {
+            let (opening, groups) = three_segments(&e).await;
+            opening.close().await;
+            let cfg = config(1 << 30);
+            let budget = cfg.budget.clone();
+            let keep = new_log().redo;
+            let opening = Opening::start(e, cfg, new_log(), keep, &mut |_| {}).await;
+            let opening = opening.unwrap();
+            let mut seen = Seen::default();
+            let mut replay = opening.replay().unwrap();
+            budget.set_limit(Limit::Bytes(budget.used()));
+            let mut refused = 0;
+            loop {
+                match replay.next().await {
+                    Ok(Some(found)) => found.records().for_each(|r| seen.record(&r)),
+                    Ok(None) => break,
+                    Err(WalError::OutOfMemory(_)) => {
+                        refused += 1;
+                        budget.set_limit(Limit::Bytes(1 << 30));
+                    }
+                    Err(_) => return, // it failed again: fine
+                }
+            }
+            assert_eq!(refused, 1);
+            let sizes = |g: &[Vec<Vec<u8>>]| g.iter().map(Vec::len).collect::<Vec<_>>();
+            assert_eq!(sizes(&seen.0), sizes(&groups), "records per group");
+        });
+    }
+
+    /// Lens B: what the second read holds is reserved, with the real segment
+    /// size and a device that sometimes reads less than it was asked to.
+    #[test]
+    fn fb_the_second_read_holds_what_it_reserved() {
+        let geometry = Geometry::new(64 << 20).unwrap();
+        let log = LogId { geometry, ..LOG };
+        let mut worst = (0, 0);
+        for (seed, short) in [
+            (1, 0),
+            (2, 20_000),
+            (3, 20_000),
+            (4, 1_000_000),
+            (5, 1_000_000),
+        ] {
+            let env = SimEnv::new(seed, SimConfig::default());
+            let got = run(&env, |e| async move {
+                e.disk().create_dir(DIR).await.unwrap();
+                let budget = MemoryBudget::root("wal", Limit::Unlimited);
+                create(&e, &log, &budget).await.unwrap();
+                let cfg = Config {
+                    log,
+                    buffer_limit: 16 << 20,
+                    budget,
+                };
+                let anchor = Anchor::new_log(geometry.segment_start(1).unwrap());
+                let opening =
+                    Opening::start(e.clone(), cfg, anchor, anchor.redo, &mut |_| {}).await;
+                let opening = opening.unwrap();
+                e.sim_disk().set_faults(DiskFaults {
+                    short_io_ppm: short,
+                    ..DiskFaults::default()
+                });
+                let mut replay = opening.replay().unwrap();
+                replay.next().await.unwrap().unwrap();
+                let holds = replay.segment.capacity() + replay.io.capacity();
+                (holds, replay.memory.size())
+            });
+            println!("short_io_ppm {short}: holds {} reserved {}", got.0, got.1);
+            if got.0 > worst.0 {
+                worst = got;
+            }
+        }
+        assert!(
+            worst.0 <= worst.1,
+            "holds {}, reserved {}",
+            worst.0,
+            worst.1
+        );
+    }
 }
diff --git a/crates/wal/src/writer.rs b/crates/wal/src/writer.rs
index 7ee7413..de04367 100644
--- a/crates/wal/src/writer.rs
+++ b/crates/wal/src/writer.rs
@@ -1704,4 +1704,52 @@ mod tests {
         });
         assert_eq!(budget.used(), 0);
     }
+
+    /// Lens B: the log stops with a batch in flight while every kind of
+    /// caller is there. `close` gives back memory and files, and handles and
+    /// credit that outlive it neither panic nor take memory again.
+    #[test]
+    fn fb_what_outlives_a_stopped_log() {
+        let env = new_env(61);
+        run(&env, |e| async move {
+            let cfg = config(1 << 30);
+            let budget = cfg.budget.clone();
+            let keep = new_log().redo;
+            let opening = Opening::start(e.clone(), cfg, new_log(), keep, &mut |_| {}).await;
+            let wal = opening.unwrap().into_wal();
+            e.sleep(Duration::from_millis(50)).await;
+            append(&wal, 1, 9000).await.unwrap();
+            e.sleep(Duration::from_nanos(1)).await; // in flight
+            let end = append(&wal, 2, 9000).await.unwrap();
+            let held = wal.credit(1000).await.unwrap();
+            let begun = wal.begin(wal.credit(1000).await.unwrap()).unwrap();
+            let files: Vec<FileId> = wal.with(|s| s.segments.values().filter_map(|f| *f).collect());
+            assert!(!files.is_empty());
+            let mut waiting = Box::pin(wal.wait_durable(end));
+            assert!(poll_once(&mut waiting).is_pending());
+            let mut asking = Box::pin(wal.credit(60_000));
+            assert!(poll_once(&mut asking).is_pending());
+            wal.stop("write", "pages/0", SysError::Io);
+            let stopped = failed("write", "pages/0")(SysError::Io);
+            assert_eq!(wal.close().await, Err(stopped.clone()));
+            assert_eq!(budget.used(), 0);
+            for file in files {
+                assert_eq!(e.disk().len(file).await, Err(SysError::BadHandle));
+            }
+            assert_eq!(waiting.await, Err(stopped.clone()));
+            assert!(matches!(asking.await, Err(WalError::Stopped { .. })));
+            assert_eq!(wal.wait_durable(end).await, Err(stopped.clone()));
+            assert!(matches!(wal.begin(held), Err(WalError::Stopped { .. })));
+            let mut begun = begun;
+            begun.append(&HEADER, &[1; 500]).unwrap();
+            let late = begun.finish().last();
+            assert_eq!(wal.wait_durable(late).await, Err(stopped.clone()));
+            assert_eq!(wal.remove_below(late).await, Err(stopped.clone()));
+            assert_eq!(wal.close().await, Err(stopped));
+            assert_eq!(
+                (budget.used(), wal.with(|s| s.credit.outstanding())),
+                (0, 0)
+            );
+        });
+    }
 }
```

## 5. Limits

- I did not run the Linux tests in Docker or the `uring` backend. Everything ran on macOS with the simulated disk.
- Resident memory in F3 is reasoned, not measured. I measured capacity.
- I did not check how much memory `Kept` holds for a moment while `reserve_exact` or `shrink_to_fit` moves it.
- `credit.rs` and the simulated disk are outside the diff. I read only parts of them.
- Questions 1 to 5 belong to Lens A, and I do not answer them.
- Rule 1: I did not read `docs/review/reports/` or `docs/review/audits/`, and I did not run `git log` or `git show`. The only diff of the project I read is the permitted one. My session's start-up context did contain the subject lines of five recent commits, the project's `CLAUDE.md` and an index of project notes; I did not use them as evidence.
