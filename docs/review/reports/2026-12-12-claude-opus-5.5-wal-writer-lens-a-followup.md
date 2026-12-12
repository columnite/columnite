# S4 follow-up review, Lens A (durability and correctness): `7c7cb51..b84565e`

- **Reviewed commit:** `b84565e` (diff since `7c7cb51`), in its own worktree, started with the prompt and nothing else

## 1. Verdict: `reject`, on one narrow point

Once the log has stopped, the flusher can still start writes. A short write is continued without looking at the stop again. The brief makes a "yes" to question 2 blocking, and a test on the unchanged code shows it in 101 of 200 runs.

- **Severity:** I found no way for this to lose or falsely acknowledge data. I rate it medium, and it is blocking only because of the brief's literal rule.
- **Age:** `write_batch` and `write_all` are not changed by this diff, so the defect is older than it. `files.rs`, `open.rs` and `writer.rs` are all in scope for re-answering.
- **If the maintainer reads question 2 as covering only the flusher's own errors**, my verdict would be `approve with findings`.

I found no defect in the fixes themselves: scanner copies, `replay` bounded at *E*, `remove_below`, handle closing, or memory release.

## 2. Findings

### F1 (medium; blocking by the brief's rule): the flusher writes after the log has stopped

**Location:** `crates/wal/src/files.rs:66-77`, called from `crates/wal/src/open.rs:89-95`.

**Scenario:**
1. The flusher's `write_at` is in flight.
2. The segment task's `sync_dir` fails, and `state.stop` runs (`writer.rs:496`). `Wal::stop` after a page-file error takes the same path (`writer.rs:375-377`).
3. The flusher's write returns short.
4. `write_all` loops and starts another `write_at`. `write_batch` asks `file(segment)` once per piece of up to 1 MiB, not once per operation.

**Claims this contradicts:**
- P1-A17: "After it no I/O of the flusher is started".
- `write_batch`: "Asked before every operation, so that its error keeps the next one from starting" (`open.rs:77-78`).
- `Wal::stop`: "Nothing more is written" (`writer.rs:372`).

**What limits the harm:**
- The fsyncs do ask first (`open.rs:101`).
- Nothing is published after a stop (`writer.rs:456-460`).
- `close` waits for the flusher (`writer.rs:401-403`).
- An error of the flusher's own write ends the loop at once (`files.rs:71`).

**Evidence:** test T1 fails on the unchanged code.

**Suggested fix:** ask for the file again before each continued write. For example, `write_all` could take the `file` closure instead of a `FileId`. I tried this temporarily inside `write_batch`: T1 and all other `columnite-wal` tests passed (134 passed, exit 0). I then reverted it.

### F2 (low): the simulator rarely or never notices some broken reader rules

I removed one rule at a time and ran the `wal` scenario.

| Rule removed | Simulator | Unit tests |
| --- | --- | --- |
| `prev_crc` chain check (`scan.rs:329`) | 0 of 20,000 seeds; 6 of 200,000 | caught only by `crashsim::many_crashes_in_sequence` |
| Checkpoint checksum *C* (`scan.rs:346`) | 0 of 20,000 | caught by 5 tests |
| Claim of an incomplete group (`scan.rs:334`, `443`) | 0 of 20,000 | caught by 2 tests |
| Directory sync in `clean` (`files.rs:190`) | 1 of 20,000 | caught by 2 tests |

This is weak detection, not a state that the checker wrongly accepts. The unit tests cover every case. The chain check rests on one randomised test.

**Suggested fix:** add a directed test with an intact stale record exactly at the block after the new open record. Add a scenario variant in which records often start at block boundaries.

### F3 (low): the checker cannot see F1

The scenario combines short writes, errors and `stop` (`testing/sim/src/wal.rs:870-876`, `924-927`). `BugDisk` does not check whether I/O starts after a stop, so all my runs on unchanged code passed despite F1. The module does not claim to check this.

**Suggested fix:** count writes and fsyncs that start once the log has stopped, as T1 does.

### F4 (informational): one failed opening relaxes the model

- With a silent fault, any `Stopped` or `DiskFull` lowers `m.durable` and sets `silent_loss` for good (`wal.rs:577-581`). This happens even if the opening failed before it wrote anything.
- After that, `judge` accepts "proof without damage" for the rest of the seed (`wal.rs:474`).
- Groups before the damage are still demanded, so I found no violation that gets through. The relaxation is wider than its comment says.

**Suggested fix:** relax only if the opening had started to write.

## 3. Answers

- **Q1: yes** — `write_batch` writes every piece, then fsyncs each segment touched (`open.rs:87-103`). Only then does `complete` move the durable position (`writer.rs:453-459`, `buffer.rs:301-312`). A segment becomes usable only after fill, fsync, rename and `sync_dir` (`files.rs:104-110`, `159-167`; `writer.rs:491-494`). Fsyncing only the last segment of a batch failed 5,971 of 20,000 seeds. Not syncing the new name failed 13,502.
- **Q2: yes (bad)** — more flusher I/O is possible, see F1 (`files.rs:66-77`). An acknowledgement of what the error concerned is not possible (`writer.rs:456-461`, `624-639`).
- **Q3: yes** — names are synced (`files.rs:190`), kept blocks are rewritten and every segment read is fsynced (`open.rs:369`, `396-417`), and only then is the open record written and fsynced (`open.rs:383`, `437-440`). Dropping the rewrite failed 938 of 20,000 seeds. Dropping its fsyncs failed 141.
- **Q4: no** — before `finish` succeeds (`open.rs:365`) only `.tmp` files are removed (`files.rs:182-187`), which the specification allows. Segments go afterwards, and only below min(*K*, *R*) (`open.rs:373-376`). Removing up to *R* instead failed 895 seeds. Bytes before *R* in the first kept block are written back unverified. This is now documented (`open.rs:140-143`) and matters only if a read returned wrong data.
- **Q5: yes** — the chain, anchor, claim and look-ahead checks are at `scan.rs:328-351`, `418-430` and `437-457`. A missing segment is refused at `open.rs:336-340`. A gap between *K* and *R* is not reported, which matches the specification ("kept and not read"). No healthy log was refused in 180,000 unmodified seeds.
- **Q6: yes** — `replay` is anchored on the open record's checksum (`open.rs:262-269`) and bounded at *E* (`open.rs:506`). Groups that cross segments come from `crossed` (`scan.rs:393-403`, `open.rs:525`). T2 checks those copies against an independent parse. Removing the bound failed 19,910 of 20,000 seeds.
- **Q7: no** — creation is atomic by rename (`files.rs:98-117`), removal runs from the lowest number up (`files.rs:256-266`), and leftovers go at the next opening (`files.rs:182-187`; `open.rs:374-375`). `remove_below` now keeps the last existing segment (`writer.rs:331-333`).
- **Q12: no acceptance found, but weak in places** — `judge` derives its proof from the disk independently of the log (`wal.rs:473`, `484-501`). Disabling look-ahead failed 1,890 of 20,000 seeds. See F2 to F4 for the limits.

## 4. Tests

### T1: `writer::tests::s4fa_no_flusher_io_after_the_segment_task_failed`

It makes `sync_dir` fail in the segment task while the flusher's writes are short, and records every write or fsync that starts once the log's error is set.

**Unchanged code, fails (exit 101):**
```text
101 of 200 runs wrote after the stop, first (0, ["write", "write", "write"])
test result: FAILED. 133 passed; 1 failed; 1 ignored
```
**Control, same test with `short_io_ppm: 0`, passes (exit 0):** short writes are the only cause.
```text
test result: ok. 1 passed; 0 failed
```
**Control plus mutation, `Wal::file` ignores the error (`writer.rs:419-421`), fails (exit 101):**
```text
panicked at crates/wal/src/writer.rs:1777:9
test result: FAILED. 0 passed; 1 failed
```
**With the suggested fix (exit 0):**
```text
test result: ok. 134 passed; 0 failed; 1 ignored
```

### T2: `scan::tests::s4fa_long_groups_are_copied_exactly`

It builds groups over many segments, with stale bytes in the unused 8 to 24 bytes at a segment's end. It compares the first read, `crossed`, `held` and `pending` with a parser written from the specification's tables. It passes on the unchanged code. Each mutation makes it fail (exit 101):

| Mutation in `scan.rs` | Last output |
| --- | --- |
| `from..read_to` to `from..file.len()` (line 325) | `index out of bounds`; `0 passed; 1 failed` |
| `crossed` not kept (line 401) | `assertion failed: (left == right)`; `0 passed; 1 failed` |
| wrong start in `carry` (line 297) | `assertion failed: (left == right)`; `0 passed; 1 failed` |

### Simulator

- **Unchanged code:** `30000 seeds from 0, 0 failed` and `150000 seeds from 10000000, 0 failed`.
- **Further mutations, per 20,000 seeds:** ignoring the part of a group that crosses segments when keeping bytes (`open.rs:347`) failed 706. `remove_below` going one segment too far failed 5,283.
- **Existing suite before my tests:** `cargo test -p columnite-wal -p columnite-sim` passed.

### Test source

The same diff is in `/private/tmp/claude-501/s/926675888846/scratchpad/fa-work/tests.diff`.

```diff
diff --git a/crates/wal/src/scan.rs b/crates/wal/src/scan.rs
index 0acdbd9..ec07f6a 100644
--- a/crates/wal/src/scan.rs
+++ b/crates/wal/src/scan.rs
@@ -1553,4 +1553,96 @@ mod tests {
             kept.peak
         );
     }
+
+    /// The complete groups of an undamaged log, read by the tables of
+    /// `docs/format/wal.md` alone: start, resource manager and body of each
+    /// record.
+    fn s4fa_by_the_specification(log: &TestLog) -> Vec<Vec<(u64, u8, Vec<u8>)>> {
+        let (mut groups, mut open) = (Vec::new(), Vec::new());
+        for index in 0..log.segments() {
+            let file = log.file(index);
+            let mut offset = 4096;
+            while file.len() - offset >= 32 {
+                let len = u32::from_le_bytes(file[offset..offset + 4].try_into().unwrap()) as usize;
+                if len == 0 {
+                    return groups;
+                }
+                let (rm, kind, flags) = (file[offset + 16], file[offset + 17], file[offset + 18]);
+                if (rm, kind) != (0, 0) {
+                    let at = (index as u64 + 1) * DATA + offset as u64 - 4096;
+                    open.push((at, rm, file[offset + 24..offset + len].to_vec()));
+                    if flags & 1 == 1 {
+                        groups.push(std::mem::take(&mut open));
+                    }
+                }
+                offset += len;
+            }
+        }
+        groups
+    }
+
+    proptest! {
+        #![proptest_config(ProptestConfig::with_cases(300))]
+
+        /// Follow-up review, Q5 and Q6: groups over up to a dozen segments,
+        /// with segments that end 0 to 24 bytes after a record, where bytes
+        /// of an earlier run lie. The first read, the copies for the second
+        /// one and their sizes must follow from the specification.
+        #[test]
+        fn s4fa_long_groups_are_copied_exactly(
+            groups in proptest::collection::vec(
+                proptest::collection::vec((0usize..=4093, 0u64..6), 1..50), 1..5),
+            stale in any::<u8>(),
+        ) {
+            let mut log = TestLog::new();
+            log.open(1);
+            log.flush();
+            for group in &groups {
+                for (k, &(words, left)) in group.iter().enumerate() {
+                    // Now and then a record ends just before the segment does.
+                    let at = log.position();
+                    let room = SMALL.segment_size() - SMALL.locate(at).1;
+                    let fitted = room.checked_sub(usize::try_from(left * 8).unwrap());
+                    let fitted = fitted.filter(|n| left < 4 && (24..=MAX_RECORD).contains(n));
+                    let len = fitted.map_or(words * 8, |n| n - RECORD_HEADER);
+                    let mut r = rec(&vec![k.to_le_bytes()[0]; len], k + 1 == group.len());
+                    if r.len() > room {
+                        let mut filler = Vec::new();
+                        append_filler(room, &mut filler);
+                        log.raw(filler, None);
+                    }
+                    log.raw(std::mem::take(&mut r), None);
+                    let end = log.position();
+                    if SMALL.locate(end).1 == SEGMENT_HEADER && fitted.is_some() && left > 0 {
+                        let bytes = vec![stale; usize::try_from(left * 8).unwrap()];
+                        log.write(end.get() - left * 8, &bytes);
+                    }
+                }
+            }
+            log.flush();
+            let want = s4fa_by_the_specification(&log);
+            prop_assert_eq!(want.len(), groups.len() + 1);
+
+            let seen = |r: &Record<'_>| (r.start().get(), r.header().rm, r.body().to_vec());
+            let mut s = LogScanner::new(LOG, Anchor::new_log(TestLog::start())).unwrap();
+            let (mut first, mut read) = (Vec::new(), 0);
+            for index in 0..log.segments() {
+                let number = index as u64 + 1;
+                let before = first.len();
+                s.read(number, log.file(index), &mut |r| first.push(seen(r))).unwrap();
+                // What came from the segments before, and no more.
+                let start = number * DATA;
+                let crossed: Vec<_> = s.crossed().iter().flat_map(Piece::records).map(|r| seen(&r)).collect();
+                let wanted: Vec<_> = first[before..].iter().filter(|r| r.0 < start).cloned().collect();
+                prop_assert_eq!(crossed, wanted);
+                let size = s.held() + s.pending();
+                s.carry(log.file(index));
+                prop_assert_eq!((s.held(), s.pending()), (size, 0));
+                read = first.len();
+            }
+            prop_assert_eq!(read, first.len());
+            prop_assert_eq!(first, want.concat());
+            prop_assert_eq!(s.finish().unwrap().end, log.position());
+        }
+    }
 }
diff --git a/crates/wal/src/writer.rs b/crates/wal/src/writer.rs
index 7ee7413..0f45b4f 100644
--- a/crates/wal/src/writer.rs
+++ b/crates/wal/src/writer.rs
@@ -1355,6 +1355,19 @@ mod tests {
         sim: SimEnv,
         fail_next_close: Rc<std::cell::Cell<bool>>,
         fail_sync_if_empty: Rc<std::cell::Cell<bool>>,
+        fail_sync: Rc<std::cell::Cell<bool>>,
+        stopped: Rc<RefCell<Option<Rc<dyn Fn() -> bool>>>>,
+        late: Rc<RefCell<Vec<&'static str>>>,
+    }
+
+    impl FaultDisk {
+        /// Notes an operation that starts although the log has stopped.
+        fn note(&self, what: &'static str) {
+            let probe = self.stopped.borrow().clone();
+            if probe.is_some_and(|stopped| stopped()) {
+                self.late.borrow_mut().push(what);
+            }
+        }
     }
 
     impl FaultEnv {
@@ -1366,6 +1379,9 @@ mod tests {
                     sim,
                     fail_next_close: Rc::default(),
                     fail_sync_if_empty: Rc::default(),
+                    fail_sync: Rc::default(),
+                    stopped: Rc::default(),
+                    late: Rc::default(),
                 },
             }
         }
@@ -1433,9 +1449,11 @@ mod tests {
             offset: u64,
             buf: AlignedBuf,
         ) -> (columnite_sys::Result<usize>, AlignedBuf) {
+            self.note("write");
             self.sim.disk().write_at(file, offset, buf).await
         }
         async fn fsync(&self, file: FileId) -> columnite_sys::Result<()> {
+            self.note("fsync");
             self.sim.disk().fsync(file).await
         }
         async fn set_len(&self, file: FileId, len: u64) -> columnite_sys::Result<()> {
@@ -1457,6 +1475,9 @@ mod tests {
             self.sim.disk().list(dir).await
         }
         async fn sync_dir(&self, dir: &str) -> columnite_sys::Result<()> {
+            if self.fail_sync.get() {
+                return Err(SysError::Io);
+            }
             if self.fail_sync_if_empty.get()
                 && dir == DIR
                 && self.sim.disk().list(DIR).await?.is_empty()
@@ -1704,4 +1725,63 @@ mod tests {
         });
         assert_eq!(budget.used(), 0);
     }
+
+    /// Follow-up review, Q2: once the log has stopped, because the segment
+    /// task could not sync the directory, the flusher must start no I/O, not
+    /// even the rest of a write that was short.
+    #[test]
+    fn s4fa_no_flusher_io_after_the_segment_task_failed() {
+        let (mut stops, mut late) = (0, Vec::new());
+        for seed in 0..200 {
+            let fenv = FaultEnv::new(seed);
+            let sim = fenv.sim.clone();
+            let stopped = sim
+                .block_on(async move {
+                    let mut ignore = |_: &Record<'_>| {};
+                    let opening = Opening::start(
+                        fenv.clone(),
+                        config(1 << 30),
+                        new_log(),
+                        new_log().redo,
+                        &mut ignore,
+                    );
+                    let wal = opening.await.unwrap().into_wal();
+                    fenv.sleep(Duration::from_millis(50)).await;
+                    let probe = wal.clone();
+                    *fenv.disk.stopped.borrow_mut() =
+                        Some(Rc::new(move || probe.with(|s| s.error.is_some())));
+                    fenv.disk.fail_sync.set(true);
+                    fenv.sim.sim_disk().set_faults(DiskFaults {
+                        short_io_ppm: 1_000_000,
+                        ..DiskFaults::default()
+                    });
+                    for _ in 0..40 {
+                        let len = HEADER.record_len(29_000).unwrap();
+                        let Ok(credit) = wal.credit(len).await else {
+                            break;
+                        };
+                        let Ok(mut group) = wal.begin(credit) else {
+                            break;
+                        };
+                        group.append(&HEADER, &[7; 29_000]).unwrap();
+                        group.finish();
+                    }
+                    let stopped = wal.close().await.is_err();
+                    *fenv.disk.stopped.borrow_mut() = None;
+                    (stopped, fenv.disk.late.take())
+                })
+                .unwrap();
+            stops += usize::from(stopped.0);
+            if !stopped.1.is_empty() {
+                late.push((seed, stopped.1));
+            }
+        }
+        assert!(stops > 100, "{stops}");
+        assert!(
+            late.is_empty(),
+            "{} of {stops} runs wrote after the stop, first {:?}",
+            late.len(),
+            late[0]
+        );
+    }
 }
```

## 5. Limits

- **Not run:** the Linux `uring` backend in Docker. How often real direct I/O returns short writes is unknown to me. T1 forces them.
- **Not tested:** 64 MiB segments. Everything ran with small ones, mostly 128 KiB.
- **Not reviewed:** questions 8 to 11 and 13, which belong to Lens B. `credit.rs` is not changed by the diff and I did not read it.
- **Process error, mutations overlapped twice:** commands that ran past their time limit moved to the background while I started the next batch. I discarded every unit-test result from those runs, stopped only my own tasks and restored the source. I then repeated the affected mutations one at a time, and the table in F2 uses those repeats. The 200,000-seed chain-check run had finished before the first overlap. A 200,000-seed run without the checkpoint checksum also found nothing, but it overlapped, so I do not count it.
- **Final state:** the worktree holds only the two test additions above, uncommitted. No mutation remains, and nothing was committed or pushed.
- **Rule 1:** followed. I did not open `docs/review/reports/` or `docs/review/audits/`, and ran no `git log` or `git show`. The only diff I read of the author's work was the permitted one. My session context did show the subject lines of five recent commits on `main`, which I had not asked for. They did not inform any finding.
