# S4 follow-up review, Lens A: log buffer, credit and format additions (`b90e883..d43346b`)

- **Reviewer:** Claude Opus 5.5, as a fresh agent in its own worktree
- **Author model:** Claude Opus 5.5
- **Reviewed diff:** `b90e883..d43346b`

## 1. Verdict: `reject`, on the letter of question 8 only

I found no defect in Lens A's questions (1 to 5 and 9). The fixes in `buffer.rs`, `credit.rs`, `scan.rs` and `segment.rs` held against my tests.

The brief makes any "no" to question 8 blocking, and one test fails on the unchanged code. It affects only a log that never got a second segment, with segments of 128 to 164 KiB. The exception named in P1-A17 is stated too narrowly. I found no loss of data or of granted space. Correcting the P1-A17 sentence, the brief's exception and the matching test would remove the only blocking item. If the maintainer reads the named exception as covering this whole case, the verdict is `approve with findings`.

## 2. Findings

**F1. The exception for a new log is wrong when openings come first.** Blocking by the letter of Q8; low practical severity.
- **Location:** `docs/design/05-phase-1-decisions.md:680`; `crates/wal/src/credit.rs:49-58` and `:190-206`; existing test `s4_the_reserve_exists_in_a_new_log` (`credit.rs:1093`).
- **Claim:** before the first ordinary grant, the rest of the only segment serves as the reserve, and "with the smallest size (128 KiB, tests only) it covers one opening less".
- **Scenario:** the disk is full, only segment 1 exists, and an ordinary request was refused. The process opens the log 25 times (24 at 128 KiB), then asks for two checkpoints.
  - 128 to 152 KiB: both checkpoints are refused with `53100`.
  - 156 to 164 KiB: one is refused.
  - From 168 KiB (tested to 240 KiB), and whenever at least one more segment could be created: both are granted.
- **Cause:** `headroom` subtracts 32 KiB from the current segment, so the credit refuses although bytes remain. The existing test takes the checkpoints first and so misses this.
- **Impact:** small. No ordinary record was ever granted, and no segment lies below the current one, so `space_short` is false (`credit.rs:333`) and a checkpoint would free nothing. By P1-A17 a shutdown continues without a checkpoint. Real databases use 64 MiB segments.
- **Evidence:** `fa_a_new_log_with_openings_first` fails on unchanged code.
- **Suggested fix:** say in P1-A17 and the brief that in a log with only its first segment, below 168 KiB, checkpoints after 24 or 25 openings may be refused, and that this is harmless because nothing can be freed. Test both orders.

**F2. The opener can keep almost 2 *L*, not "about one batch, at most *L*".** Not blocking; matters for step 3b-3.
- **Location:** `docs/design/05-phase-1-decisions.md:723`; `scan.rs:157` and `:168`; `scan.rs:311-315`.
- **Scenario:** batch N+1 is about *L* bytes, and batch N+2 is one group of about *L* bytes that crosses segments. `progress().durable` rises only when a group completes. Until N+2's group ends, the kept range starts at the end of batch N and covers N+1 plus most of N+2. The reader's copy of the open group adds up to another *L*.
- **Evidence:** `fa_bytes_kept_are_at_most_one_batch` fails on unchanged code: it kept 2,031,616 bytes with *L* = 1,048,576. Both groups are sizes the credit allows.
- **Impact:** if 3b-3 sizes its budget from this sentence (one segment + 2 *L*), opening a healthy log after a crash could fail with `53200`. The need is about one segment + 3 *L*.
- **Suggested fix:** correct the estimate. `progress` itself is right and must not use an incomplete group's claim.

**F3. The `progress` documentation omits block rounding.** Nit.
- **Location:** `scan.rs:152-155`.
- It says to keep bytes "from `durable`, or from the checkpoint's end if that is higher". The checkpoint's end *M* can lie inside a block, and the rewrite is in 4 KiB blocks, so the bytes before *M* in its block are needed too. P1-A17 says "from the block of". An opener written from the rustdoc alone would miss them.
- **Suggested fix:** add "from the start of the 4 KiB block that holds".

## 3. Answers

- **Q1: yes** — The diff changes no byte-producing code. `new` now also refuses impossible segments (`buffer.rs:161-167`). Filler, padding and normalization traced at `buffer.rs:224-229`, `:287-311`. The existing byte-for-byte specification test passes.
- **Q2: yes** — One batch is in flight at a time (`buffer.rs:244`). The claim is fixed at the cut (`:256`), and `durable` and the link move only in `complete` (`:279-280`). Unchanged by the diff.
- **Q3: no (good)** — `Group::checkpoint` now closes its limit (`buffer.rs:64`), so nothing can follow the record. `push` applies the reader's own `check` (`:101`).
- **Q4: yes** — The end is normalized and the checksum is the record's own (`buffer.rs:385-392`).
- **Q5: yes** —
  - Placing a group lowers `headroom` by at most its charge, because a filler is shorter than 32 KiB and that tail already counts as 0 (`credit.rs:54-57`).
  - An ordinary grant needs *H* ≥ *L* + *V*, and all charges together, a checkpoint's included, stay within *L* (`:208-210`).
  - The reserve adds up: 3 × 12,328 + 25 × 4,096 = 139,384, below 147,456 (`:23`).
  - `fa_the_reserve_in_any_order` confirms it with the real buffer.
- **Q6: no (good)** — A refusal needs a failed attempt after the request (`credit.rs:195`, `:215`, `:314-317`). A newer request clears the mark, so `wants_segment` becomes true (`:328`). If *H* is below the floor, fewer than the wanted spares exist, so an attempt always follows.
- **Q7: no (good)** — `cancel` returns only undelivered grants (`credit.rs:271-280`). A failed `reserve` leaves `outstanding` unchanged (`:240-241`). A double return panics (`:287`).
- **Q8: no** — see F1. After at least one ordinary grant I found no counterexample with segments of 128 to 316 KiB and *L* = 64 KiB. The existing extremes test covers segments to 1 GiB and limits to 16 MiB.
- **Q9: yes** — `progress` uses claims of complete groups only (`scan.rs:311-315`). `keep_until` retains a group that crosses segments and falls back to the end when the chain stops (`:168-173`, `:240`). F2 concerns memory, not correctness.
- **Q10: no overflow or endless loop found** — `charge` saturates (`credit.rs:35`) and the limit is capped at 1 GiB (`:108`), far below the 32 GiB a claim can express. The changed panics are the group limit (`buffer.rs:106`), the start position (`:162`) and the limit range (`credit.rs:107`). The first two prevent a wrong log; the third is a configuration check at construction.
- **Q11: yes** — `error.rs` is not in the diff. `DiskFull` is produced only at `credit.rs:203` and `:226`, where nothing was charged. An intact format above 1 is unsupported and format 0 is corrupt (`segment.rs:320`), as `wal.md` says.

## 4. Tests

Command: `cargo test -p columnite-wal -p columnitectl`.
- **Unmodified checkout:** all pass (82 + 25 + 1 + 2 passed, 1 ignored), exit 0.
- **With my five tests:** 85 passed, 2 failed, 1 ignored in `columnite-wal`, exit 101. The two failures are F1 and F2.

| Test | What it tries | Unchanged code | One-line mutation and result |
| --- | --- | --- | --- |
| `fa_the_opener_kept_what_it_must_rewrite` | Torn last batch, spare or missing segments; an opener that uses only `progress` and `keep_until` | ok | `keep_until`: `Some(_) => self.end.end`. `kept 159744..253952, needed 159744..400424`; `0 passed; 1 failed`; exit 101 |
| `fa_the_reserve_in_any_order` | Last grant near or at the floor, a checkpoint beside it, then 25 openings and 2 checkpoints shuffled | ok | `RESERVE` = `128 << 10`. `not granted: Pending, Space { headroom: 4096, undurable: 0 }`; `0 passed; 1 failed`; exit 101 |
| `fa_refusals_follow_attempts` | Shadow count of failed attempts; nobody may wait at the end | ok | `if false &&` before the queue's `failed_at` check, and separately `if false && hopeless` for the checkpoint's. Both: `refused without an attempt`; `0 passed; 1 failed`; exit 101 |
| `fa_a_new_log_with_openings_first` | F1 | **FAILED** | not needed |
| `fa_bytes_kept_are_at_most_one_batch` | F2 | **FAILED** | not needed |

Output of the two failures on unchanged code:

```text
(KiB, room, openings, checkpoints refused): [(128, 0, 24, 2), (132, 0, 25, 2), (136, 0, 25, 2), (140, 0, 25, 2), (144, 0, 25, 2), (148, 0, 25, 2), (152, 0, 25, 2), (156, 0, 25, 1), (160, 0, 25, 1), (164, 0, 25, 1)]
kept 2031616 of L = 1048576
test result: FAILED. 3 passed; 2 failed; 0 ignored; 0 measured; 83 filtered out
exit 101
```

I also mutated the code behind four existing tests. Each failed with exit 101:
- `nothing_follows_a_checkpoint`: removed the `group.limit` line.
- `s4_rejects_zero_and_unaddressable_start_lsns`: removed the `segment_start` check.
- `segment::tests::rejections`: changed `*v > FORMAT` to `*v > 0`.
- `extreme_parameters`: replaced the saturating add with a plain one.

All mutations were reverted, and the files compared equal to their backups. Nothing was committed. The tests remain as uncommitted changes in the checkout. The same diff is at `/private/tmp/claude-501/s/926675888846/scratchpad/fa-tests.diff`:

```diff
diff --git a/crates/wal/src/credit.rs b/crates/wal/src/credit.rs
--- a/crates/wal/src/credit.rs
+++ b/crates/wal/src/credit.rs
@@ -1455,4 +1455,166 @@ mod tests {
             buf.complete(b);
         }
     }
+
+    proptest! {
+        #![proptest_config(ProptestConfig::with_cases(2000))]
+
+        /// A shadow of the rule for a full disk: a refusal needs a failed
+        /// attempt since the request, and when both sides have done their
+        /// work nobody waits.
+        #[test]
+        fn fa_refusals_follow_attempts(
+            steps in proptest::collection::vec((0u8..9, 0usize..61_425), 1..120),
+        ) {
+            let mut c = credit();
+            let start = SMALL.segment_start(1).unwrap().get();
+            let (mut at, mut ready, mut room) = (start, 1u64, 2u64);
+            let mut attempts = 0u32; // failed ones
+            let mut open: Vec<(Ticket, u32, bool)> = Vec::new();
+            let mut held: Vec<u64> = Vec::new();
+            let tail = std::iter::repeat_n([(6u8, 0usize), (4, 0)], 200).flatten();
+            for (what, n) in steps.into_iter().chain(tail) {
+                match what {
+                    0..=2 => open.push((c.request(n).unwrap(), attempts, false)),
+                    3 if !open.iter().any(|o| o.2) =>
+                        open.push((c.request_checkpoint(), attempts, true)),
+                    // A group is placed, at its worst.
+                    4 | 5 => if let Some(charge) = held.pop() {
+                        at = SMALL.normalize(Lsn::new(at + charge / 8 * 8)).get();
+                        c.release(charge);
+                    },
+                    6 => if c.wants_segment(Lsn::new(at), ready) {
+                        if room > 0 { room -= 1; ready += 1; }
+                        else { attempts += 1; c.creation_failed(); }
+                    },
+                    7 => room = (n % 3) as u64,
+                    8 if !open.is_empty() => {
+                        let (t, ..) = open.swap_remove(n % open.len());
+                        c.cancel(t);
+                    }
+                    _ => {}
+                }
+                let h = headroom(SMALL, Lsn::new(at), ready);
+                settle(&mut c, Space { headroom: h, undurable: 0 });
+                let mut still = Vec::new();
+                for (t, since, cp) in open {
+                    match poll(&mut c, t) {
+                        Poll::Pending => still.push((t, since, cp)),
+                        Poll::Ready(Ok(charge)) => held.push(charge),
+                        Poll::Ready(Err(_)) => prop_assert!(attempts > since, "refused without an attempt"),
+                    }
+                }
+                open = still;
+                prop_assert!(h >= c.outstanding());
+            }
+            prop_assert!(open.is_empty(), "waits for ever: {open:?}");
+        }
+
+        /// The last ordinary grant at exactly the floor, a checkpoint granted
+        /// beside it, then 25 openings and two checkpoints in any order, with
+        /// the real buffer and the smallest segments that allow it.
+        #[test]
+        fn fa_the_reserve_in_any_order(
+            blocks in 32u32..80,
+            sizes in proptest::collection::vec(0usize..=32_744, 8),
+            order in any::<[u8; 27]>(),
+            skew in 0u64..8,
+        ) {
+            let g = Geometry::new(blocks * 4096).unwrap();
+            let log = crate::segment::LogId { geometry: g, ..LOG };
+            let floor = MIN_LIMIT + RESERVE;
+            let ready = 1 + floor.div_ceil(usable(g));
+            let start = g.segment_start(1).unwrap();
+            // The last block boundary with enough headroom, or a few before.
+            let mut at = start;
+            let mut p = start;
+            while g.locate(p).0 <= ready {
+                if headroom(g, p, ready) >= floor { at = p; }
+                p = g.normalize(Lsn::new(p.get() + 4096));
+            }
+            let at = Lsn::new(at.get().saturating_sub(skew * 4096).max(start.get()));
+            let mut buf = LogBuffer::new(&log, at, 0);
+            let mut c = Credit::new(g, MIN_LIMIT);
+            let write = |buf: &mut LogBuffer| {
+                let mut b = buf.cut().unwrap();
+                while let Some(p) = b.next_piece() {
+                    assert!(p.segment <= ready, "segment {} is missing", p.segment);
+                }
+                buf.complete(b);
+            };
+            let grant = |c: &mut Credit, buf: &LogBuffer, t: Ticket| {
+                let space = Space { headroom: headroom(g, buf.cut_end(), ready), undurable: buf.undurable() };
+                settle(c, space);
+                match poll(c, t) {
+                    Poll::Ready(Ok(n)) => n,
+                    other => panic!("not granted: {other:?}, {space:?}"),
+                }
+            };
+            let header = RecordHeader { rm: 1, ..RecordHeader::OPEN };
+            let t = c.request(61_424).unwrap();
+            let ordinary = grant(&mut c, &buf, t);
+            let t = c.request_checkpoint();
+            let beside = grant(&mut c, &buf, t);
+            let mut group = Group::new(61_424);
+            let mut left = 61_424;
+            for s in sizes.iter().chain(std::iter::repeat(&32_744)) {
+                if left < RECORD_HEADER { break; }
+                let body = (*s).min(left - RECORD_HEADER) / 8 * 8;
+                group.append(&header, &vec![1; body]).unwrap();
+                left -= RECORD_HEADER + body;
+            }
+            buf.place(group);
+            c.release(ordinary);
+            write(&mut buf);
+            buf.place(Group::checkpoint(&[1; MAX_CHECKPOINT]).unwrap());
+            c.release(beside);
+            write(&mut buf);
+            let mut order: Vec<(u8, usize)> = order.into_iter().zip(0..).collect();
+            order.sort_unstable();
+            for (_, i) in order {
+                if i < 2 {
+                    let t = c.request_checkpoint();
+                    let n = grant(&mut c, &buf, t);
+                    buf.place(Group::checkpoint(&[1; MAX_CHECKPOINT]).unwrap());
+                    c.release(n);
+                } else {
+                    let mut open = Group::new(32);
+                    open.append(&header, &[0; 8]).unwrap();
+                    buf.place(open);
+                }
+                write(&mut buf);
+            }
+        }
+    }
+
+    /// P1-A17: before the first ordinary grant the rest of the only segment
+    /// is the reserve, and "with the smallest size it covers one opening
+    /// less". Here the openings come before the two checkpoints.
+    #[test]
+    fn fa_a_new_log_with_openings_first() {
+        let mut bad = Vec::new();
+        for room in 0..6 {
+            for kib in (128..=240).step_by(4) {
+                let mut m = S4Model::new(s4_geometry(kib), MIN_LIMIT, room);
+                assert!(m.reopen());
+                while m.refused == 0 {
+                    m.request(5000);
+                    m.drain();
+                }
+                let want = if (kib, room) == (128, 0) { 24 } else { 25 };
+                let opened = (0..want).take_while(|_| m.reopen()).count();
+                m.refused = 0;
+                for _ in 0..2 {
+                    m.request(CHECKPOINT_BYTES);
+                    m.drain();
+                }
+                if opened < want || m.refused > 0 {
+                    bad.push((kib, room, opened, m.refused));
+                }
+            }
+        }
+        assert!(
+            bad.is_empty(),
+            "(KiB, room, openings, checkpoints refused): {bad:?}"
+        );
+    }
 }
diff --git a/crates/wal/src/scan.rs b/crates/wal/src/scan.rs
--- a/crates/wal/src/scan.rs
+++ b/crates/wal/src/scan.rs
@@ -1274,4 +1274,153 @@ mod tests {
         sb.segment(2, &files_b[1], &mut |_| {}).unwrap();
         assert_eq!(sb.keep_until(), buf_b.durable());
     }
+
+    /// What an opener that follows P1-A17 keeps in memory.
+    #[derive(Default)]
+    struct FaKept {
+        from: u64,
+        to: u64,
+        peak: u64,
+    }
+
+    /// Reads segment by segment and keeps only what `progress` and
+    /// `keep_until` say. Bytes dropped once cannot come back.
+    fn fa_open(log: LogId, anchor: Anchor, files: &[Vec<u8>]) -> (LogEnd, FaKept) {
+        let g = log.geometry;
+        let mut s = LogScanner::new(log, anchor).unwrap();
+        let mut k = FaKept::default();
+        while let Some(f) = files.get(usize::try_from(s.next_segment() - 1).unwrap()) {
+            let n = s.next_segment();
+            s.segment(n, f, &mut |_| {}).unwrap();
+            let from = s.progress().durable.max(anchor.end).get();
+            let from = from - from % g.data_len() % 4096;
+            let to = s.keep_until().get();
+            let (lo, hi) = (n * g.data_len(), (n + 1) * g.data_len());
+            if k.from == k.to {
+                (k.from, k.to) = (lo, lo);
+            }
+            if k.to == lo {
+                k.to = hi; // the segment just read can be added
+            }
+            k.to = k.to.min(to);
+            k.from = k.from.max(from).min(k.to);
+            k.peak = k.peak.max(k.to - k.from);
+        }
+        (s.finish().unwrap(), k)
+    }
+
+    fn fa_write(files: &mut Vec<Vec<u8>>, log: LogId, b: &mut crate::buffer::Batch) {
+        while let Some(p) = b.next_piece() {
+            while files.len() < usize::try_from(p.segment).unwrap() {
+                let n = files.len() as u64 + 1;
+                let mut f = SegmentHeader::new(log, n).unwrap().encode();
+                f.resize(log.geometry.segment_size(), 0);
+                files.push(f);
+            }
+            let at = usize::try_from(p.offset).unwrap();
+            files[usize::try_from(p.segment).unwrap() - 1][at..at + p.bytes.len()]
+                .copy_from_slice(p.bytes);
+        }
+    }
+
+    const FA_HEADER: RecordHeader = RecordHeader {
+        rm: 9,
+        ..RecordHeader::OPEN
+    };
+
+    proptest! {
+        #![proptest_config(ProptestConfig::with_cases(400))]
+
+        /// The last batch is torn at any position, spare segments follow or
+        /// the file of the rest is missing. What the opener kept must be
+        /// all that steps 6 and 7 write again.
+        #[test]
+        fn fa_the_opener_kept_what_it_must_rewrite(
+            batches in proptest::collection::vec(
+                (proptest::collection::vec((1usize..9, 0usize..=32_744), 1..5), any::<bool>()), 1..7),
+            tear in any::<u64>(),
+            spares in 0usize..3,
+            drop_files in any::<bool>(),
+        ) {
+            let g = SMALL;
+            let start = g.segment_start(1).unwrap();
+            let mut buf = crate::buffer::LogBuffer::new(&LOG, start, 0);
+            let mut files = Vec::new();
+            let mut anchor = Anchor::new_log(start);
+            let mut last = start;
+            for (groups, checkpoint) in &batches {
+                for (records, n) in groups {
+                    let mut group = crate::buffer::Group::new(usize::MAX);
+                    for i in 0..*records {
+                        group.append(&FA_HEADER, &vec![7; (n * (i + 1)) % 32_745]).unwrap();
+                    }
+                    buf.place(group);
+                }
+                let redo = buf.position();
+                if *checkpoint {
+                    buf.place(crate::buffer::Group::checkpoint(&[1; 99]).unwrap());
+                }
+                last = buf.durable();
+                let mut b = buf.cut().unwrap();
+                fa_write(&mut files, LOG, &mut b);
+                if let Some(c) = buf.complete(b).first() {
+                    anchor = Anchor { redo, end: c.end, crc: c.crc };
+                }
+            }
+            // Tear: nothing from `cut` on reached the disk.
+            let low = last.max(anchor.end).get();
+            let cut = low + tear % (buf.durable().get() - low + 1) / 8 * 8;
+            for (i, f) in files.iter_mut().enumerate() {
+                let first = (i as u64 + 1) * g.data_len();
+                let keep = usize::try_from(cut.saturating_sub(first).min(g.data_len())).unwrap();
+                f[SEGMENT_HEADER + keep..].fill(0);
+            }
+            if drop_files {
+                let n = usize::try_from(g.locate(Lsn::new(cut)).0).unwrap();
+                files.truncate(n.max(1));
+            } else {
+                for _ in 0..spares {
+                    let mut f = SegmentHeader::new(LOG, files.len() as u64 + 1).unwrap().encode();
+                    f.resize(g.segment_size(), 0);
+                    files.push(f);
+                }
+            }
+            let (end, kept) = fa_open(LOG, anchor, &files);
+            prop_assert!(end.end >= last.max(anchor.end));
+            let from = end.durable.get() - end.durable.get() % g.data_len() % 4096;
+            if from < end.end.get() {
+                prop_assert!(kept.from <= from && kept.to >= end.end.get(),
+                    "kept {}..{}, needed {}..{}", kept.from, kept.to, from, end.end.get());
+            }
+        }
+    }
+
+    /// P1-A17, Opening: "the bytes kept" are "about one batch, at most L".
+    /// Two batches that the credit allows: each is charged exactly L.
+    #[test]
+    fn fa_bytes_kept_are_at_most_one_batch() {
+        let limit = 1usize << 20;
+        let start = SMALL.segment_start(1).unwrap();
+        let mut buf = crate::buffer::LogBuffer::new(&LOG, start, 0);
+        let mut files = Vec::new();
+        for _ in 0..2 {
+            let most = limit - crate::buffer::MAX_PADDING;
+            let mut group = crate::buffer::Group::new(most);
+            for _ in 0..most / 8192 {
+                group
+                    .append(&FA_HEADER, &[7; 8192 - RECORD_HEADER])
+                    .unwrap();
+            }
+            buf.place(group);
+            let mut b = buf.cut().unwrap();
+            fa_write(&mut files, LOG, &mut b);
+            buf.complete(b);
+        }
+        let (_, kept) = fa_open(LOG, Anchor::new_log(start), &files);
+        assert!(
+            kept.peak <= limit as u64 * 5 / 4,
+            "kept {} of L = {limit}",
+            kept.peak
+        );
+    }
 }
```

## 5. Limits

- The flusher, segment task and opener do not exist yet. The opener and the disk in my tests are models built from P1-A17.
- I ran the tests on macOS only, not the Linux/Docker command. The code under review does no I/O.
- My reserve test uses *L* = 64 KiB and segments of 128 to 316 KiB. No test that I wrote or saw exercises the reserve with limits between 16 MiB and 1 GiB; there I rely on the trace in Q5.
- Tears in my opener test leave zeros, not blocks of an earlier run.
- F2's figure of one segment + 3 *L* is derived: I measured the kept bytes, not the reader's group copy.
- **Rule 1:** followed. I did not open `docs/review/reports/` or `docs/review/audits/`, and did not run `git log` or `git show`. I read only the permitted diff. My session's startup context did show five recent commit titles that I had not asked for; I did not use them.
