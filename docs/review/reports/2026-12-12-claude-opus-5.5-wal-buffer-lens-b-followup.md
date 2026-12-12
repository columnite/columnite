# Follow-up review, Lens B: log buffer, credit, `b90e883..d43346b`

- **Reviewer:** Claude Opus 5.5, as a fresh agent in its own worktree
- **Author model:** Claude Opus 5.5
- **Reviewed diff:** `b90e883..d43346b`

## 1. Verdict: `reject`, on a narrow point

A test written against the fixes fails on the unchanged code. It gives a literal "no" to Q8, which the brief lists as blocking.

- **What is wrong:** P1-A17 names one exception to the reserve: 128 KiB segments, "one opening less". That is true only if the checkpoints come *before* the openings. With the openings first, the order P1-A17 itself uses, ten segment sizes fall short, and 128 KiB loses ten openings, not one.
- **Practical weight: small.** It affects only segments of 128 to 164 KiB, used by tests and the simulator, and only while the log has a single segment. Nothing granted is lost and no wrong log is written. Correcting the claim and its test is enough; `credit.rs` logic need not change.

I found no defect in the new retry logic, the limits, `keep_until`, `Group::checkpoint`, `LogBuffer::new` or `is_unsupported`.

## 2. Findings

### F1. The exception to the reserve is understated (blocking under Q8; low practical impact)

**Location:** `docs/design/05-phase-1-decisions.md`, Space, "The reserve"; the test `s4_the_reserve_exists_in_a_new_log`, `crates/wal/src/credit.rs:1093-1113`; cause in `credit.rs:49-58` and `:191-194`.

**Scenario:** a new log has one segment, the disk is full, and ordinary requests are refused. The process is then opened several times, and two checkpoints follow. Openings need no credit and can use the whole segment. A checkpoint needs `headroom >= 12,328`, and headroom leaves out the segment's last 32 KiB. So the order matters, but the existing test tries only checkpoints first (`:1102-1107`).

Measured openings that still leave room for two checkpoints (25 promised):

| KiB | 128 | 132 | 136 | 140 | 144 | 148 | 152 | 156 | 160 | 164 | 168 to 256 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| openings | 15 | 16 | 17 | 18 | 19 | 20 | 21 | 22 | 23 | 24 | 25 |

A wider run used sizes 128, 132, 164, 168, 180, 224, 256, 512, 1024 and 4096 KiB, limits 64 KiB, 100 KiB, 1 MiB, 16 MiB and 1 GiB, and room for 0 to 3 more segments. Only 128, 132 and 164 KiB failed, only with no second segment, at every limit.

**Evidence:** `fb_openings_first_in_a_new_log` fails on the unchanged code.

**Fix:** state the exception as "below 168 KiB, while the log has only its first segment, fewer openings fit before the two checkpoints (15 at 128 KiB)". Test both orders. A checkpoint in a one-segment log frees nothing, so the note could instead say that the promise starts with the second segment.

### F2. "The reserve covers 8 such rounds" holds only without the two checkpoints (low, document)

**Location:** P1-A17, Space, last bullet.

I started at headroom exactly 144 KiB and ran rounds of one checkpoint plus one opening. After 7 rounds both space-freeing checkpoints were granted. After 8, one was refused. After 9, both were. The sentence applies "before the two checkpoints that free space" to the 30 openings, so a reader will assume it for the 8 rounds too. By arithmetic, the openings-only figure is 29; a 30th leaves the second checkpoint 40 bytes short.

**Fix:** say 7 rounds, or 29 openings, before the two checkpoints.

### F3. `keep_until()` does not move down if the next segment does not exist (low, interface trap for 3b-3)

**Location:** `crates/wal/src/scan.rs:161-173`, `:338-358`.

If an incomplete group reaches the end of the last existing segment, `next` stays `Some` (`:233-235`). `finish` then returns an `end` below the last `keep_until()`. The rustdoc says it "moves down … when an incomplete group turns out to be the end of the log", but here no call to `segment` discovers that. An opener that rewrites everything it kept would write past *E*. `wal.md` step 6 allows writing only up to *E*.

I see no corruption from this: those bytes were just read, and their claims are at most *E*.

**Fix:** add to the rustdoc: "after the last segment, cut what was kept at `finish()?.end`".

### F4. A checkpoint blocked only by other grants causes no attempt, although P1-A17 says it does (low, document)

**Location:** `credit.rs:191-199`; P1-A17, "Checkpoint record": "it waits for the charges to be placed and causes one attempt".

With the log marked full, 1,000 bytes granted and headroom of exactly 12,328, the checkpoint was pending and `wants_segment` was `false`. This is still live: the next release makes it either fit or become `hopeless`, which does cause the attempt. The code is reasonable; the text is not exact.

### F5. Duties and limits missing from the interface text (low)

- P1-A17 still says *L* is "at least 64 KiB". The new maximum of 1 GiB, which panics at `credit.rs:107-110`, is not mentioned.
- When no segment number is left, `wants_segment` stays `true` (`credit.rs:326-329`). The caller must then call `creation_failed`. P1-A17 says so; the rustdoc of `wants_segment` and `creation_failed` ("The disk was full") does not. A 3b-3 that skips this would retry without end.

## 3. Answers (changed files only)

- **Q1: yes** — the diff changes no byte-producing code. `Group::checkpoint` only lowers its limit (`buffer.rs:64`). The specification writer test passes (`buffer.rs:863`).
- **Q2: yes** — `cut`, `next_piece` and `complete` are unchanged (`buffer.rs:240-284`, `:353-398`). `new` now also rejects segment 0 and the unaddressable last segment (`:161-167`).
- **Q3: no** — nothing can follow a checkpoint in its group: the limit equals its length (`buffer.rs:64`) and `push` asserts it (`:106`). `place` inserts a filler when a record does not fit (`:224-227`).
- **Q4: yes** — the end is normalized and the checksum is the record's own (`buffer.rs:385-392`); unchanged.
- **Q5: yes** — grants keep `headroom >= outstanding` (`credit.rs:191`, `:210`). The retry fix changes only when a request is refused, never when one is granted. My model asserted this after every step.
- **Q6: no** — a request newer than the last failure clears the mark and waits (`credit.rs:195-196`, `:215-217`). Headroom is then below the floor, so `wants_segment` is true (`:327-328`). A failure covers everything already queued (`:316`), so attempts are bounded by requests. This needs the caller to run `settle` and then check `wants_segment`, as documented at `:167-170`.
- **Q7: no** — `cancel` releases only unfetched grants (`credit.rs:271-280`), refusals add no charge (`:223-227`), and an out-of-memory refusal returns before charging (`:240-241`).
- **Q8: no** — F1 (`credit.rs:49-58`, `:1109`). The new 144 KiB reserve itself held in every configuration I ran with a second segment, or with segments of 168 KiB and more.
- **Q9: yes** — `progress` excludes claims of an incomplete group (`scan.rs:311-315`), and `keep_until` supplies the missing upper bound (`:168-173`). An opener built from the P1-A17 text kept every needed byte. See F3 for the last segment.
- **Q10: no overflow, no endless loop** — `charge` saturates (`credit.rs:35`), the limit is bounded (`:108`), and each `settle` iteration pops or breaks (`:209-229`). Panics in the changed code:
  - `buffer.rs:106` and `:162` are justified: continuing would write a wrong log.
  - `credit.rs:107` is a configuration check at construction, harmless but not strictly C4. 3b-3 should validate *L* first.
- **Q11: yes** — the SQLSTATEs are unchanged (`error.rs:88-103`). `DiskFull` comes only from `credit.rs:203` and `:226`, before any charge. Format 0 is corruption and formats above 1 are `0A000` (`segment.rs:319-321`).

## 4. Tests

Command: `cargo test --offline -p columnite-wal -p columnitectl`. Before my tests: all passed, exit 0.

**T1 `fb_openings_first_in_a_new_log`** — N openings, then two checkpoints, in a one-segment log. It fails on unchanged code, so no mutation is needed:

```text
(KiB, openings before 2 checkpoints): [(128, Some(15)), (132, Some(16)), ... (164, Some(24))]
test result: FAILED. 0 passed; 1 failed        exit 101 (run together with T2 and T3)
```

**T2 `fb_refusals_and_attempts`** — a disk whose room comes and goes: no immediate refusal, bounded attempts, nobody stuck. Unchanged: ok, 3,000 cases.

- Mutation `credit.rs:215` to `if false && head.ticket > self.failed_at`: `assertion failed: m.refused - refused <= before.len()`, `0 passed; 1 failed`, exit 101.
- Mutation `credit.rs:316` to `Ticket(0)`: endless attempts. I stopped it after 15 s (exit 142). This is a hang, not an assertion failure.
- **Gap:** mutation `credit.rs:195` to `if false && …` (the checkpoint branch) is *not* caught by T2, which passed. The author's `a_checkpoint_uses_the_reserve` does catch it (panic at `credit.rs:486`). T2 is therefore evidence for ordinary requests only.

**T3 `fb_the_opener_keeps_what_it_rewrites`** — the P1-A17 opener over random groups, checkpoints, lost tails and spare segments. Unchanged: ok, 1,500 cases.

- Mutation `scan.rs:170` to `Some(_) => self.end.end`: `Test failed: bytes before E were dropped`, `0 passed; 1 failed`, exit 101.

**Author's test `s4_an_overlapping_checkpoint_leaves_the_reserve_usable`** — mutation `RESERVE` to 128 KiB: panicked at `credit.rs:1444`, `0 passed; 1 failed`, exit 101.

**Full suite with my tests:** `84 passed; 1 failed; 1 ignored` in `columnite-wal` (the failure is T1); everything else ok; exit 101.

F2, F4 and the wider run in F1 used a throwaway exploration test that is not in the diff.

The diff is also saved as `/private/tmp/claude-501/s/926675888846/scratchpad/fb_tests.diff`. That file is authoritative; the copy below was transcribed from it, with hunk context abbreviated.

```diff
diff --git a/crates/wal/src/credit.rs b/crates/wal/src/credit.rs
index 19da301..7d4d763 100644
--- a/crates/wal/src/credit.rs
+++ b/crates/wal/src/credit.rs
@@ -1455,4 +1455,103 @@ mod tests {
+
+    /// Openings come before the checkpoints that free space (P1-A17), in a
+    /// log that never got a second segment.
+    #[test]
+    fn fb_openings_first_in_a_new_log() {
+        let mut bad = Vec::new();
+        for kib in (128..=256).step_by(4) {
+            let most = |checkpoints: usize| {
+                (0..=25).rev().find(|&openings| {
+                    let mut m = S4Model::new(s4_geometry(kib), MIN_LIMIT, 0);
+                    assert!(m.reopen());
+                    while m.refused == 0 {
+                        m.request(5000);
+                        m.drain();
+                    }
+                    for _ in 0..openings {
+                        if !m.reopen() {
+                            return false;
+                        }
+                    }
+                    m.refused = 0;
+                    for _ in 0..checkpoints {
+                        m.request(CHECKPOINT_BYTES);
+                        m.drain();
+                    }
+                    m.refused == 0
+                })
+            };
+            let n = most(2);
+            if n != Some(25) {
+                bad.push((kib, n));
+            }
+        }
+        assert!(bad.is_empty(), "(KiB, openings before 2 checkpoints): {bad:?}");
+    }
+
+    proptest! {
+        #![proptest_config(ProptestConfig::with_cases(3000))]
+
+        /// A disk whose room comes and goes. Nobody is refused unless an
+        /// attempt failed after the request was made; every attempt that
+        /// fails is paid for by a request; nobody waits when all is idle.
+        #[test]
+        fn fb_refusals_and_attempts(
+            kib in prop_oneof![Just(128u32), Just(256), Just(1024)],
+            limit in prop_oneof![Just(MIN_LIMIT), Just(300u64 << 10)],
+            steps in proptest::collection::vec((0u8..16, any::<u64>()), 1..150),
+        ) {
+            let mut m = S4Model::new(s4_geometry(kib), limit, 0);
+            let most = usize::try_from(limit).unwrap() - MAX_PADDING;
+            let mut made: BTreeMap<Ticket, usize> = BTreeMap::new();
+            let mut requests = 0;
+            for (what, n) in steps {
+                let i = usize::try_from(n % 1_000_003).unwrap();
+                let before: Vec<Ticket> = m.waiting.iter().map(|w| w.0).collect();
+                let (refused, granted) = (m.refused, m.granted.len());
+                match what {
+                    0..=4 | 15 => {
+                        let cp = what == 15;
+                        if cp && m.waiting.iter().any(|w| w.1 == CHECKPOINT_BYTES) { continue; }
+                        let bytes = if cp { CHECKPOINT_BYTES } else { (i % (most + 1)) & !7 };
+                        if !cp && bytes == CHECKPOINT_BYTES { continue; }
+                        requests += 1;
+                        m.request(bytes);
+                        // A new request is never refused at once.
+                        let new = Ticket(m.credit.next);
+                        made.insert(new, m.failed);
+                        prop_assert!(m.refused - refused <= before.len());
+                        if m.granted.len() == granted && m.refused == refused {
+                            prop_assert!(m.waiting.iter().any(|w| w.0 == new));
+                        }
+                    }
+                    5..=7 => m.place(i, n),
+                    8 | 9 => { m.write(); m.cut(); }
+                    10..=12 => { m.create(); }
+                    13 => m.room = n % 3,
+                    _ => if let Some(&(t, _)) = m.waiting.get(i % m.waiting.len().max(1)) {
+                        m.waiting.retain(|w| w.0 != t);
+                        m.credit.cancel(t);
+                        m.settle();
+                        continue;
+                    },
+                }
+                if m.refused > refused {
+                    // Every ticket that left without a grant saw a failure.
+                    let gone: Vec<_> = before.iter().filter(|t| !m.waiting.iter().any(|w| w.0 == **t)).collect();
+                    let unexplained = gone.iter().filter(|t| made[**t] >= m.failed).count();
+                    prop_assert!(unexplained <= m.granted.len().saturating_sub(granted) + usize::from((5..=7).contains(&what)));
+                }
+                prop_assert!(m.failed <= requests + 1, "{} attempts, {requests} requests", m.failed);
+                // Whoever waits for log space has an attempt under way.
+                if !m.waiting.is_empty() && m.granted.is_empty() && m.buffer.undurable() == 0 {
+                    prop_assert!(m.credit.wants_segment(m.buffer.cut_end(), m.ready), "stuck");
+                }
+            }
+            m.drain();
+            prop_assert_eq!((m.waiting.len(), m.credit.outstanding(), m.credit.decided.len()), (0, 0, 0));
+        }
+    }
 }
diff --git a/crates/wal/src/scan.rs b/crates/wal/src/scan.rs
index c1b4b3a..67abe82 100644
--- a/crates/wal/src/scan.rs
+++ b/crates/wal/src/scan.rs
@@ -1274,4 +1274,85 @@ mod tests {
+
+    proptest! {
+        #![proptest_config(ProptestConfig::with_cases(1500))]
+
+        /// The opener of P1-A17, from its text: after each segment it keeps
+        /// the bytes from the block of the larger of claim and M up to
+        /// `keep_until()`. In the end it must hold every block from there to E.
+        #[test]
+        fn fb_the_opener_keeps_what_it_rewrites(
+            groups in proptest::collection::vec((1usize..9, 0usize..=32_744, 0u8..6), 1..14),
+            lost in 0usize..60,
+            spare in 0usize..3,
+        ) {
+            let start = SMALL.segment_start(1).unwrap();
+            let data = usize::try_from(SMALL.data_len()).unwrap();
+            let hdr = RecordHeader { rm: 9, ..RecordHeader::OPEN };
+            let mut buf = crate::buffer::LogBuffer::new(&LOG, start, 0);
+            let mut disk: Vec<u8> = Vec::new();
+            let mut anchor = Anchor::new_log(start);
+            let mut floor = 0;
+            let mut flush = |buf: &mut crate::buffer::LogBuffer, disk: &mut Vec<u8>| {
+                floor = disk.len();
+                let mut b = buf.cut().unwrap();
+                while let Some(p) = b.next_piece() { disk.extend_from_slice(p.bytes); }
+                buf.complete(b)
+            };
+            for (records, len, how) in groups {
+                if how == 5 {
+                    let redo = buf.position();
+                    buf.place(crate::buffer::Group::checkpoint(&[3; 100]).unwrap());
+                    let c = flush(&mut buf, &mut disk)[0];
+                    anchor = Anchor { redo, end: c.end, crc: c.crc };
+                    continue;
+                }
+                let mut g = crate::buffer::Group::new(usize::MAX);
+                for _ in 0..records { g.append(&hdr, &vec![how + 1; len]).unwrap(); }
+                buf.place(g);
+                if how < 2 { flush(&mut buf, &mut disk); }
+            }
+            if buf.undurable() > 0 { flush(&mut buf, &mut disk); }
+            // Lose a tail of the last batch, not what M covers.
+            let low = floor.max(usize::try_from(anchor.end.get() - start.get()).unwrap().next_multiple_of(4096).min(disk.len()));
+            let keep = disk.len().saturating_sub(lost * 4096).max(low);
+            disk.truncate(keep);
+            // `spare` = 0 also leaves out a segment that the chain needs.
+            let count = disk.len().div_ceil(data).max(SMALL.locate(anchor.redo).0.try_into().unwrap()) + spare;
+            disk.resize(count * data, 0);
+            let mut s = LogScanner::new(LOG, anchor).unwrap();
+            let block = |l: Lsn| l.get() - (l.get() - start.get()) % SMALL.data_len() % 4096;
+            let (mut from, mut kept) = (u64::MAX, Vec::<u8>::new());
+            while usize::try_from(s.next_segment()).unwrap() <= count {
+                let n = s.next_segment();
+                let first = SMALL.segment_start(n).unwrap().get();
+                let i = usize::try_from(n - 1).unwrap() * data;
+                let mut file = SegmentHeader::new(LOG, n).unwrap().encode();
+                file.extend_from_slice(&disk[i..i + data]);
+                s.segment(n, &file, &mut |_| {}).unwrap();
+                let lower = block(s.progress().durable.max(anchor.end));
+                let upper = s.keep_until().get();
+                if from == u64::MAX { from = first; }
+                prop_assert_eq!(from + kept.len() as u64, first.min(from + kept.len() as u64));
+                if upper > first && from + kept.len() as u64 == first {
+                    let end = usize::try_from(upper - first).unwrap().min(data);
+                    kept.extend_from_slice(&file[4096..4096 + end]);
+                }
+                kept.truncate(usize::try_from(upper.saturating_sub(from)).unwrap());
+                let drop = usize::try_from(lower.saturating_sub(from)).unwrap().min(kept.len());
+                kept.drain(..drop);
+                from += drop as u64;
+            }
+            let until = s.keep_until();
+            let end = s.finish().unwrap();
+            prop_assert!(until >= end.end);
+            let lower = block(end.durable);
+            prop_assert!(from <= lower, "kept from {from}, needed from {lower}");
+            prop_assert!(from + kept.len() as u64 >= end.end.get(), "bytes before E were dropped");
+            let a = usize::try_from(from - start.get()).unwrap();
+            let want = usize::try_from(end.end.get() - from).unwrap();
+            prop_assert!(kept[..want] == disk[a..a + want]);
+        }
+    }
 }
```

## 5. Limits

- **Not run:** the Linux/Docker command and the coverage gate. No claim above depends on them.
- **Sizes above 4 MiB** were not run in my own F1 model. The author's arithmetic test covers 64 MiB and 1 GiB, with limits up to 16 MiB. For 1 GiB limits on larger segments I rely on the code trace.
- **Step 3b-3 does not exist.** Q6 assumes its tasks follow the documented calling rules. Whether step 6 can start more than one checkpoint that frees nothing, after the last ordinary grant, cannot be checked yet; the reserve allows for exactly one.
- **An interrupted run:** my first mutation batch hung on the `Ticket(0)` mutation, and a second batch overlapped it in the same files. I stopped both, restored the sources and reran the affected mutations one at a time. The first mutation result (`credit.rs:215`) comes from the original batch, before the overlap.
- **Rule 1:** followed. I did not open review reports, audits or the full diff, and did not run `git log` or `git show`. The session context I was started with listed five recent commit titles; I did not use them.
- **Checkout:** nothing was committed. The working tree is clean again, and the test diff was checked to apply to it.
