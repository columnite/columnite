# Second follow-up review, Lens B: log buffer, credit, `d43346b..e104369`

- **Reviewer:** Claude Opus 5.5, the session of the first follow-up
- **Author model:** Claude Opus 5.5
- **Reviewed diff:** `d43346b..e104369`

## 1. Verdict: `approve with findings`

- **Scope:** the diff changes no executable code outside tests. It changes rustdoc in `credit.rs` and `scan.rs`, the P1-A17 text, one line of the brief, and adds tests.
- **Earlier findings:** all five are resolved. I checked the corrected statements by test or trace.
- **New tests:** seven of the eight fail under at least one mutation, so they do test something. I did not mutate in a way that targets the eighth's unique claim; see section 4.
- **Remaining:** one newly added sentence is not exact (G1). My test for it fails on the unchanged code, but it concerns a memory estimate and is in no blocking class.

### Status of my earlier findings

| Finding | Status | Check |
| --- | --- | --- |
| F1, exception to the reserve | resolved | "Below 168 KiB, 15 openings with 128 KiB, one more for every 4 KiB" is true. `fb2_the_one_exception` found no other exception in 400 random cases. |
| F2, rounds covered | resolved | 7 rounds or 29 openings is right from a reserve of exactly 144 KiB. See G2 for a nuance. |
| F3, `keep_until` without a next segment | resolved | The rustdoc now says to cut at the end `finish` returns (`scan.rs:166-168`). |
| F4, checkpoint blocked by grants | resolved | The text now matches `credit.rs:191-199`. |
| F5, *L* maximum, no segment number left | resolved | P1-A17 says "64 KiB to 1 GiB"; the duty is in the rustdoc of `creation_failed` (`credit.rs:313-315`). |

"It does no harm, because such a log has nothing to free" is also true. With one segment, `space_short` cannot become true (`credit.rs:335-337`), and P1-A17 lets a shutdown go on without a checkpoint.

## 2. Findings

### G1. "The bytes kept are up to 2 *L*" leaves out segment-end fillers (low, document)

**Location:** P1-A17, Opening, the memory bullet; `s4_bytes_kept_are_at_most_two_batches`, `crates/wal/src/scan.rs`.

**Scenario:** two batches, each one group within a charge of *L*, made of 32 KiB records in 128 KiB segments. Every segment then ends with a long filler. Fillers are not charged, as P1-A17 says under Space ("*L* bounds the buffer softly"). The opener kept **242% of *L***. Checkpoints are also granted outside *L*.

**Evidence:** `fb2_bytes_kept_with_fillers` fails on the unchanged code. Of the 12 combinations tried (segments of 128, 256, 1024 and 4096 KiB; records of 8, 31 and 32 KiB), only that one exceeded 2 *L*. The author's test uses 8 KiB records, so its fillers stay short.

**Impact:** negligible with real segments, where a filler is under 32 KiB per 64 MiB. It matters only if 3b-3 reserves a fixed 2 *L* from the budget, or asserts it: the simulator's small segments would break that.

**Fix:** write "about 2 *L*, plus segment-end fillers and checkpoints", and have 3b-3 reserve what it really keeps.

### G2. "7 rounds, or 29 openings" assumes an untouched reserve (low, document)

The bullet before it says that a checkpoint granted beside the last ordinary request also uses the reserve. By arithmetic, that takes 12 KiB, leaving 26 openings or 6 rounds. The promise of 25 still holds, and `s4_the_reserve_in_any_order` tests exactly that case. Adding "from a full reserve" would make it exact.

## 3. Answers

The non-test code is unchanged since my last review, so the traces carry over; I rechecked the lines below.

- **Q1: yes** — `buffer.rs` is not in the diff; the specification writer test passes (`buffer.rs:863`).
- **Q2: yes** — unchanged (`buffer.rs:240-284`, `:353-398`).
- **Q3: no** — unchanged (`buffer.rs:64`, `:106`, `:224-227`).
- **Q4: yes** — unchanged (`buffer.rs:385-392`).
- **Q5: yes** — grants keep `headroom >= outstanding` (`credit.rs:191`, `:210`). The new `s4_the_reserve_in_any_order` supports it with the real buffer.
- **Q6: no** — later requests cause an attempt instead of being refused (`credit.rs:195-196`, `:215-217`). `s4_refusals_follow_attempts` now covers the checkpoint branch, which my own earlier test missed.
- **Q7: no** — unchanged (`credit.rs:223-227`, `:240-241`, `:271-280`).
- **Q8: yes, with the named exception** — it is now stated correctly and follows from `headroom` leaving out the last 32 KiB (`credit.rs:49-58`).
- **Q9: yes** — `progress` excludes claims of incomplete groups (`scan.rs`, `advance`), and the rustdoc now covers both the 4 KiB block and the missing next segment. G1 is about memory, not about which bytes are needed.
- **Q10: no overflow, no endless loop** — no new code. The one way to loop without end, a caller that does not report a failed creation, is now documented (`credit.rs:313-315`).
- **Q11: yes** — `error.rs` is not in the diff; `DiskFull` still comes only from `credit.rs:203` and `:226`, before any charge.

## 4. Tests

Command: `cargo test --offline -p columnite-wal -p columnitectl`.

- **Unmodified `e104369`:** `89 passed; 0 failed; 1 ignored` in `columnite-wal`, everything else ok, exit 0.
- **With my two tests:** `90 passed; 1 failed; 1 ignored`, exit 101. The failure is G1.

### Mutations against the author's new tests

| Mutation | Result |
| --- | --- |
| `credit.rs:195`, checkpoint branch off | `s4_refusals_follow_attempts`: "refused without an attempt", `0 passed; 1 failed`, exit 101 |
| `failed_at = Ticket(0)` | same test: "waits for ever", `0 passed; 1 failed`, exit 101 (it fails instead of hanging) |
| `RESERVE` 128 KiB | `s4_the_reserve_in_any_order` and `s4_what_the_reserve_covers`: `0 passed; 2 failed`, exit 101 |
| `RESERVE` 136 KiB | same two: `0 passed; 2 failed`, exit 101 |
| `RESERVE` 140 KiB | only `s4_what_the_reserve_covers`: `1 passed; 1 failed`, exit 101 |
| `headroom` counts the last 32 KiB of the current segment | `s4_a_new_log_with_openings_first`, `s4_openings_before_the_checkpoints_in_a_new_log`, `s4_the_reserve_in_any_order`: `0 passed; 3 failed`, exit 101 |
| `keep_until` returns `progress().end` | `s4_the_opener_kept_what_it_must_rewrite`, `s4_bytes_kept_are_at_most_two_batches`: `0 passed; 2 failed`, exit 101 |
| `progress().durable` also counts claims of incomplete groups | `s4_bytes_kept_are_at_most_two_batches` fails, `s4_the_opener_kept_what_it_must_rewrite` passes, exit 101 |

The 140 KiB row is expected: 25 openings and three checkpoints need just over 136 KiB, so 144 KiB has some slack.

The last row shows a limit of the opener property test. It takes its lower bound from `finish`, which shares the mutated field, so it cannot detect a claim that is too high. I did not run the older tests against that mutation.

Correction to the "seven of eight" count in section 1: the diff adds **seven** new tests (five in `credit.rs`, two in `scan.rs`), and **all seven** failed under at least one mutation above.

### My tests

- **`fb2_the_one_exception`** — random segment sizes of 128 to 1196 KiB, limits of 64 KiB to 1 GiB, room for 0 to 8 more segments, and the two checkpoints placed after 0 to 25 openings. Unchanged: ok. I made no mutation specifically against it, so treat it as a search for counterexamples, not as proof.
- **`fb2_bytes_kept_with_fillers`** — fails on the unchanged code, so no mutation is needed:

```text
(KiB, record, kept in % of L): [(128, 32768, 242)]
test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 90 filtered out
exit 101
```

The diff is also at `/private/tmp/claude-501/s/926675888846/scratchpad/fb2_tests.diff`.

```diff
diff --git a/crates/wal/src/credit.rs b/crates/wal/src/credit.rs
index 925daf4..b226c5c 100644
--- a/crates/wal/src/credit.rs
+++ b/crates/wal/src/credit.rs
@@ -1689,4 +1689,34 @@ mod tests {
         assert!(fits(7 * 4) && !fits(8 * 4));
         assert!(fits(29) && !fits(30));
     }
+
+    proptest! {
+        #![proptest_config(ProptestConfig::with_cases(400))]
+
+        /// Any limit and size, a disk with any room: once ordinary requests
+        /// are refused, 25 openings and then two checkpoints fit, except in
+        /// a log below 168 KiB that has only its first segment.
+        #[test]
+        fn fb2_the_one_exception(
+            blocks in 32u32..300,
+            limit in prop_oneof![MIN_LIMIT..(400 << 10), Just(4u64 << 20), Just(MAX_LIMIT)],
+            room in 0u64..9,
+            sizes in proptest::collection::vec(0usize..61_425, 1..6),
+            before in 0usize..26,
+        ) {
+            let mut m = S4Model::new(Geometry::new(blocks * 4096).unwrap(), limit, room);
+            prop_assert!(m.reopen());
+            for n in sizes.iter().cycle() {
+                if m.refused > 0 { break; }
+                if *n != CHECKPOINT_BYTES { m.request(*n); m.drain(); }
+            }
+            let only_first = m.ready == 1 && blocks < 42;
+            if only_first && before > usize::try_from(blocks).unwrap() - 17 { return Ok(()); }
+            m.refused = 0;
+            for _ in 0..before { prop_assert!(m.reopen()); }
+            for _ in 0..2 { m.request(CHECKPOINT_BYTES); m.drain(); }
+            prop_assert_eq!(m.refused, 0);
+            if !only_first { for _ in before..25 { prop_assert!(m.reopen()); } }
+        }
+    }
 }
diff --git a/crates/wal/src/scan.rs b/crates/wal/src/scan.rs
index d1b5cc8..e6e5477 100644
--- a/crates/wal/src/scan.rs
+++ b/crates/wal/src/scan.rs
@@ -1426,4 +1426,36 @@ mod tests {
             kept.peak
         );
     }
+
+    /// P1-A17: "in a healthy log the bytes kept are up to 2 L". Two batches
+    /// of one group each, charged exactly L, with records of `len` bytes.
+    #[test]
+    fn fb2_bytes_kept_with_fillers() {
+        let limit = 1usize << 20;
+        let most = limit - crate::buffer::MAX_PADDING;
+        let mut over = Vec::new();
+        for kib in [128u32, 256, 1024, 4096] {
+            let log = LogId { geometry: Geometry::new(kib << 10).unwrap(), ..LOG };
+            for len in [8192usize, 31_744, MAX_RECORD] {
+                let start = log.geometry.segment_start(1).unwrap();
+                let mut buf = crate::buffer::LogBuffer::new(&log, start, 0);
+                let mut files = Vec::new();
+                for _ in 0..2 {
+                    let mut group = crate::buffer::Group::new(most);
+                    for _ in 0..most / len {
+                        group.append(&S4_HEADER, &vec![7; len - RECORD_HEADER]).unwrap();
+                    }
+                    buf.place(group);
+                    let mut b = buf.cut().unwrap();
+                    s4_write(&mut files, log, &mut b);
+                    buf.complete(b);
+                }
+                let (_, kept) = s4_open(log, Anchor::new_log(start), &files);
+                if kept.peak > 2 * limit as u64 {
+                    over.push((kib, len, kept.peak * 100 / limit as u64));
+                }
+            }
+        }
+        assert!(over.is_empty(), "(KiB, record, kept in % of L): {over:?}");
+    }
 }
```

## 5. Limits

- **Not run:** the Linux/Docker command and the coverage gate.
- **Large segments:** my models went up to 4 MiB. The statement about 64 MiB segments in G1 is arithmetic, not a test.
- **Step 3b-3 does not exist**, so Q6 and the memory reservation in G1 depend on how it uses this interface.
- **Rule 1:** followed. I read only the scoped diff and the code and documents it touches; no review reports, audits, commit messages or full diff.
- **Checkout:** nothing was committed, the working tree is clean, and the test diff was checked to apply to it.
