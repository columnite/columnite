# S4 second follow-up review, Lens A: log buffer, credit and format additions (`d43346b..e104369`)

- **Reviewer:** Claude Opus 5.5, the session of the first follow-up
- **Author model:** Claude Opus 5.5
- **Reviewed diff:** `d43346b..e104369`

## 1. Verdict: `approve with findings`

There is no defect in the brief's blocking class. No production logic changed in this range: `credit.rs` and `scan.rs` got only doc comments and tests.

F1 and F3 are resolved. F2 is resolved for real segment sizes, but the corrected bound is still too low for the small segments that step 3b-3's scenario will use.

## 2. Status of my earlier findings

- **F1 (new log, openings first): resolved.**
  - The corrected text is true: with segments below 168 KiB the two checkpoints fit only after fewer than 25 openings, 15 with 128 KiB and one more for every 4 KiB.
  - I derived it as ⌊(data − 57,384) / 4,096⌋ − 1, where the 1 is the creation's own open record. For 128 KiB that gives 15, for 168 KiB 25.
  - "Nothing to free" is also true, because `oldest` equals the current segment (`credit.rs:335`).
- **F2 (bytes kept): mostly resolved.** See N1.
- **F3 (block rounding in the rustdoc): resolved** (`scan.rs:152-155`).

The other corrected statements are true as well:
- **Checkpoint waiting or refused:** matches `credit.rs:190-206`.
- **`creation_failed` must also be called when no segment number is left:** otherwise `full` stays false and `wants_segment` stays true (`credit.rs:328`).
- **What was kept must be cut at the end that `finish` returns:** `next` is still set when the files run out (`scan.rs:170`).
- **7 rounds or 29 openings before the two checkpoints:** confirmed with the real buffer, including the opening needed after the seventh crash.

## 3. New findings

**N1. "The bytes kept are up to 2 *L*" ignores segment-end fillers.** Low, not blocking; matters for step 3b-3.
- **Location:** `docs/design/05-phase-1-decisions.md:724`; test `s4_bytes_kept_are_at_most_two_batches` in `scan.rs`.
- **Scenario:** 128 KiB segments and two full batches of 32 KiB records. Every segment ends with a filler of about 28 KiB, which is not charged. The same note says so at line 652 ("*L* bounds the buffer softly").
- **Evidence:** `fb_bytes_kept_with_long_fillers` fails on unchanged code: 2,539,520 bytes kept with *L* = 1,048,576, so about 2.4 *L*. The committed test uses 8 KiB records, whose fillers are short, and so misses this.
- **Impact:** negligible with 64 MiB segments, at most 32 KiB per segment crossed. The planned `wal` scenario uses 128 KiB segments with a small *L*. A budget of exactly 2 *L* there could make opening a healthy log fail with `53200`.
- **Suggested fix:** write "up to 2 *L* plus the segment-end fillers", and have 3b-3 reserve by the bytes really kept instead of a formula.

**N2. The reserve numbers leave out the checkpoint beside the last request.** Nit.
- **Location:** `docs/design/05-phase-1-decisions.md:689`.
- "7 rounds, or 29 openings" assumes the whole reserve is left. If a periodic checkpoint was granted beside the last ordinary request, which line 682 allows for, I measured 6 rounds or 26 openings (224 KiB, 1 MiB and 64 MiB segments). The promised 25 openings still hold.
- **Suggested fix:** add "(6 or 26 if such a checkpoint used it too)".

## 4. Answers for the changed files

- **Q1, Q2, Q4: yes** — `buffer.rs` and `record.rs` are not in this range; my previous traces stand (`buffer.rs:224-229`, `:244-256`, `:385-392`).
- **Q3: no (good)** — unchanged (`buffer.rs:64`, `:101`).
- **Q5: yes** — the logic is unchanged (`credit.rs:54-57`, `:208-210`). New this time: for limits of 64 MiB, 256 MiB + 5 and 1 GiB, with segments from 128 KiB to 1 GiB, at least the reserve was left after a largest ordinary grant at the floor.
- **Q6: no (good)** — `credit.rs:195`, `:215`, `:314-318`. The new comment states the caller's duty on which this depends.
- **Q7: no (good)** — unchanged (`credit.rs:271-291`).
- **Q8: yes, with the named exception** — the brief now names a log that has only its first segment, and P1-A17 gives the right numbers for it. I found no other counterexample.
- **Q9: yes** — `progress` counts claims of complete groups only (`scan.rs:311-317`), and `keep_until` covers a group that crosses segments (`scan.rs:170`). N1 concerns the memory estimate, not correctness.
- **Q10: no overflow or endless loop found** — no new panic outside tests. The one endless case, no segment number left, is now documented as the caller's duty (`credit.rs:313-318`). Nothing enforces it, so check it in the 3b-3 review.
- **Q11: yes** — unchanged (`credit.rs:203`, `:226`).

## 5. Tests

Command: `cargo test -p columnite-wal -p columnitectl`. On the unmodified checkout all pass (89 + 25 + 1 + 2 passed, 1 ignored), exit 0, and `cargo fmt --check` is clean.

**My tests on the unchanged code** (`cargo test -p columnite-wal fb_`):

| Test | What it tries | Result |
| --- | --- | --- |
| `fb_bytes_kept_with_long_fillers` | N1 | **FAILED** |
| `fb_the_reserve_in_rounds` | 7 rounds, 29 openings, and a checkpoint beside, with the real buffer | ok |
| `fb_the_reserve_with_large_limits` | Reserve left after a largest grant, limits to 1 GiB | ok |

```text
kept 2539520 of L = 1048576
test result: FAILED. 2 passed; 1 failed; 0 ignored; 0 measured; 90 filtered out
exit 101
```

**Mutations.** Each made at least one targeted test fail with exit 101. All were reverted, and the files compared equal to their backups.

| Mutation | Failing test | Last lines |
| --- | --- | --- |
| `RESERVE` 140 KiB, and separately 148 KiB | `s4_what_the_reserve_covers` | `0 passed; 1 failed` |
| `RESERVE` 132 KiB | `s4_the_reserve_in_any_order` | `not granted: Pending, Space { headroom: 8192, undurable: 0 }` |
| `RESERVE` 132 KiB | `fb_the_reserve_in_rounds` | `0 passed; 1 failed` |
| `headroom` without the 32 KiB deduction in the current segment | `s4_a_new_log_with_openings_first`, `s4_openings_before_the_checkpoints_in_a_new_log` | `2 passed; 2 failed` |
| `usable` without its 32 KiB deduction | `fb_the_reserve_with_large_limits` | `128 KiB, limit 67108864, records 32768: 0` |
| `space_short` with `<=` | `s4_a_new_log_with_openings_first` | `0 passed; 1 failed` |
| queue's `failed_at` check disabled | `s4_refusals_follow_attempts` | `refused without an attempt` |
| `keep_until` always returns `self.end.end` | `s4_the_opener_kept_what_it_must_rewrite` | `kept 217088..217088, needed 217088..272376` |
| `progress` counts claims of an open group | `s4_bytes_kept_are_at_most_two_batches` | `kept 1073152 of L = 1048576` |

So the adopted and changed tests do still test something. `s4_what_the_reserve_covers` computes positions instead of using the buffer; `fb_the_reserve_in_rounds` closes that gap and could replace it.

Nothing was committed. My tests are uncommitted in the checkout, and the old ones are still in the stash. The same diff is at `/private/tmp/claude-501/s/926675888846/scratchpad/fb-tests.diff`:

```diff
diff --git a/crates/wal/src/credit.rs b/crates/wal/src/credit.rs
index 925daf4..989a7a8 100644
--- a/crates/wal/src/credit.rs
+++ b/crates/wal/src/credit.rs
@@ -1689,4 +1689,134 @@ mod tests {
         assert!(fits(7 * 4) && !fits(8 * 4));
         assert!(fits(29) && !fits(30));
     }
+
+    /// Writes one group of one record of `len` bytes as a batch, if all its
+    /// segments exist.
+    fn fb_batch(buf: &mut LogBuffer, checkpoint: bool, ready: u64) {
+        let group = if checkpoint {
+            Group::checkpoint(&[1; MAX_CHECKPOINT]).unwrap()
+        } else {
+            let mut g = Group::new(32);
+            let header = RecordHeader {
+                rm: 1,
+                ..RecordHeader::OPEN
+            };
+            g.append(&header, &[0; 8]).unwrap();
+            g
+        };
+        buf.place(group);
+        let mut b = buf.cut().unwrap();
+        while let Some(p) = b.next_piece() {
+            assert!(p.segment <= ready, "segment {} is missing", p.segment);
+        }
+        buf.complete(b);
+    }
+
+    /// The numbers of P1-A17 with the real buffer: from exactly the reserve,
+    /// `beside` checkpoints that free nothing, crash rounds, openings, then
+    /// the two checkpoints.
+    fn fb_covers(kib: u32, beside: usize, rounds: usize, openings: usize) -> bool {
+        let g = s4_geometry(kib);
+        let log = crate::segment::LogId { geometry: g, ..LOG };
+        // The last position with exactly the reserve, if there is one.
+        let ready = 1 + RESERVE.div_ceil(usable(g));
+        let mut at = g.segment_start(1).unwrap();
+        while headroom(g, at, ready) > RESERVE {
+            at = g.normalize(Lsn::new(at.get() + 4096));
+        }
+        assert_eq!(headroom(g, at, ready), RESERVE);
+        let mut buf = LogBuffer::new(&log, at, 0);
+        let checkpoint = |buf: &mut LogBuffer| {
+            let mut c = Credit::new(g, MIN_LIMIT);
+            let t = c.request_checkpoint();
+            c.creation_failed();
+            let space = Space {
+                headroom: headroom(g, buf.cut_end(), ready),
+                undurable: 0,
+            };
+            settle(&mut c, space);
+            let ok = matches!(poll(&mut c, t), Poll::Ready(Ok(_)));
+            if ok {
+                fb_batch(buf, true, ready);
+            }
+            ok
+        };
+        (0..beside).all(|_| checkpoint(&mut buf))
+            && (0..rounds).all(|_| {
+                fb_batch(&mut buf, false, ready);
+                checkpoint(&mut buf)
+            })
+            && {
+                (0..openings).for_each(|_| fb_batch(&mut buf, false, ready));
+                (0..2).all(|_| checkpoint(&mut buf))
+            }
+    }
+
+    #[test]
+    fn fb_the_reserve_in_rounds() {
+        for kib in [128, 132, 160, 224, 1024, 64 << 10] {
+            // After the last crash the log is opened once more.
+            assert!(fb_covers(kib, 0, 7, 1), "{kib}: 7 rounds");
+            assert!(fb_covers(kib, 0, 0, 29), "{kib}: 29 openings");
+            assert!(fb_covers(kib, 1, 0, 25), "{kib}: one beside, 25 openings");
+            // With a checkpoint beside the last ordinary request.
+            let most = |f: &dyn Fn(usize) -> bool| (0..=40).rev().find(|n| f(*n)).unwrap();
+            let rounds = most(&|n| n < 9 && fb_covers(kib, 1, n, 1));
+            let openings = most(&|n| n < 33 && fb_covers(kib, 1, 0, n));
+            println!("{kib} KiB, one beside: {rounds} rounds, {openings} openings");
+        }
+    }
+
+    /// The reserve with limits up to the largest. The ordinary group is only
+    /// computed, with records that waste as much as possible.
+    #[test]
+    fn fb_the_reserve_with_large_limits() {
+        for kib in [128, 132, 224, 1024, 64 << 10, 1 << 20] {
+            for limit in [64 << 20, (256 << 20) + 5, MAX_LIMIT] {
+                for len in [MAX_RECORD as u64, MAX_RECORD as u64 - 8, 24_576, 16_392] {
+                    let g = s4_geometry(kib);
+                    let mut c = Credit::new(g, limit);
+                    let start = g.segment_start(1).unwrap();
+                    let ready = 1 + c.floor().div_ceil(usable(g));
+                    assert!(!c.wants_segment(start, ready) && c.wants_segment(start, ready - 1));
+                    let mut at = start;
+                    loop {
+                        let next = g.normalize(Lsn::new(at.get() + 4096));
+                        if headroom(g, next, ready) < c.floor() {
+                            break;
+                        }
+                        at = next;
+                    }
+                    let most = usize::try_from(limit).unwrap() - MAX_PADDING;
+                    let t = c.request(most).unwrap();
+                    let space = Space {
+                        headroom: headroom(g, at, ready),
+                        undurable: 0,
+                    };
+                    settle(&mut c, space);
+                    assert_eq!(poll(&mut c, t), Poll::Ready(Ok(limit)));
+                    let mut left = most as u64 / 8 * 8;
+                    while left >= 24 {
+                        let n = if left < len + 24 && left > MAX_RECORD as u64 {
+                            left / 16 * 8
+                        } else {
+                            left.min(len)
+                        };
+                        let room = g.data_len() - at.get() % g.data_len();
+                        let skip = if n > room { room } else { 0 };
+                        at = g.normalize(Lsn::new(at.get() + skip + n));
+                        left -= n;
+                    }
+                    let used = at.get() % g.data_len() % 4096;
+                    if used > 0 {
+                        let pad = 4096 - used;
+                        let pad = if pad < 24 { pad + 4096 } else { pad };
+                        at = g.normalize(Lsn::new(at.get() + pad));
+                    }
+                    let h = headroom(g, at, ready);
+                    assert!(h >= RESERVE, "{kib} KiB, limit {limit}, records {len}: {h}");
+                }
+            }
+        }
+    }
 }
diff --git a/crates/wal/src/scan.rs b/crates/wal/src/scan.rs
index d1b5cc8..71136fc 100644
--- a/crates/wal/src/scan.rs
+++ b/crates/wal/src/scan.rs
@@ -1426,4 +1426,33 @@ mod tests {
             kept.peak
         );
     }
+
+    /// P1-A17, Opening: "the bytes kept are up to 2 L". The same two batches
+    /// as above, but of records that leave long fillers at segment ends.
+    #[test]
+    fn fb_bytes_kept_with_long_fillers() {
+        let limit = 1usize << 20;
+        let start = SMALL.segment_start(1).unwrap();
+        let mut buf = crate::buffer::LogBuffer::new(&LOG, start, 0);
+        let mut files = Vec::new();
+        for _ in 0..2 {
+            let most = limit - crate::buffer::MAX_PADDING;
+            let mut group = crate::buffer::Group::new(most);
+            for _ in 0..most / MAX_RECORD {
+                group
+                    .append(&S4_HEADER, &[7; MAX_RECORD - RECORD_HEADER])
+                    .unwrap();
+            }
+            buf.place(group);
+            let mut b = buf.cut().unwrap();
+            s4_write(&mut files, LOG, &mut b);
+            buf.complete(b);
+        }
+        let (_, kept) = s4_open(LOG, Anchor::new_log(start), &files);
+        assert!(
+            kept.peak <= limit as u64 * 2,
+            "kept {} of L = {limit}",
+            kept.peak
+        );
+    }
 }
```

## 6. Limits

- The flusher, segment task and opener do not exist yet, so the opener and disk in the tests are models.
- I ran the tests on macOS only, not in Docker.
- In `fb_the_reserve_with_large_limits` the ordinary group is computed, not placed in a real buffer of up to 1 GiB.
- "The reader's copy is up to *L*" follows from the charge on a group (`credit.rs:134`); I did not measure it.
- **Rule 1:** followed. I read only the scoped diff and the allowed files. I opened no reports or audits, and did not run `git log` or `git show`. From `git stash list` I printed only the start of the line, which shows the base commit's hash and the first letter of its title.
