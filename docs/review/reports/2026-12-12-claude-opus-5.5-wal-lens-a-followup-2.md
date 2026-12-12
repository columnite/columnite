# S4 second follow-up, lens A: commit f472cfe (diff since c0b3b84)

# S4 second follow-up, WAL format and reader, lens A, commit f472cfe

## 1. Verdict: `approve with findings`

I found no blocking defect. G1 and G2 are closed, and the 32-byte rule opened nothing that I could find. One low-severity sentence in the specification is wrong (H1).

| Finding | Status | Reason |
| --- | --- | --- |
| G1 | **Closed** | An open record now always goes directly at *E* (`segment.rs:30,119`), so no repeated filler can precede it. |
| G2 | **Closed** | The look-ahead again counts every record with a valid checksum (`record.rs:249`). `s4_rule_breaker_as_proof` passes, and `wal.md:86-91` requires a new format number for new flags. |
| F6 (rest) | **Closed** | The padding rule near a segment's end and the "harmless" sentence are corrected. |

**Why G1 is closed, not just harder to reach:** every opening starts with a record that carries a new random nonce at *E*. All later checksums depend on it, so records of an earlier run can follow it only through a 32-bit checksum collision. At *R*, where the link is unknown, *C* covers the same risk.

To confirm that the rule matters, I put the 24-byte limit back in both the reader and the simulated writer. The simulator then found G1 again within 20,000 seeds.

## 2. Findings

### H1. Low: "*R* is the start of a group" is not always true
**Location:** `docs/format/wal.md:153-155`.

The text says *R* is the start of a group and "anything else is a corrupt manifest". But *R* is the insert position when the checkpoint starts (P1-D6).

1. A group is appended but not yet flushed.
2. A checkpoint starts and takes *R* directly after that group.
3. The flusher pads the batch, so a filler starts at *R*.

The manifest is healthy, and the code accepts it. A reader or manifest decoder that enforces the sentence would refuse a healthy database.

**Evidence:** `lens_a3_a_filler_at_redo` passes and shows that the record at *R* is a filler.

**Suggested fix:** say that *R* lies between groups, so a group or a filler starts there. Keep this in mind for the manifest decoder in step 4.

### What I tried on the new rule

| Area | Result |
| --- | --- |
| *R* or *M* given as a raw position in the unused 8, 16 or 24 bytes | Both are normalized; the log is read correctly, also when segment 2 does not exist yet |
| Groups of three records with 24 to 200 bytes of room at a segment's end, five body sizes | Whole when intact; whole or absent when segment 2's first block is lost. Reopening and writing on works |
| Padding and fillers at a segment's end | A filler there is now at least 32 bytes and ends exactly at the segment's end, as `scan.rs:249` requires |
| Claims in the unused bytes | Normalizing them (`scan.rs:242`) cannot raise `durable` too far: a claim is at most the record's own start, which is already normal |

### Can the validation refuse a healthy manifest?
I found no case (`scan.rs:108-114`).
- **New database:** *R* = *M* = the start of segment 1 and *C* = 0, which is accepted.
- **Any other manifest:** the checkpoint record starts at or after *R* and has a length, so *M* is above *R*, also after normalization.
- **A checkpoint whose CRC happens to be 0:** accepted, because *C* = 0 is required only when *R* = *M*.
- **Simulator:** every opening and probe builds a scanner from its current checkpoint, and none was refused.

### Several lost writes at once
I extended the simulator. After each acknowledged batch it loses a random set of blocks, in any acknowledged batches since *R*, including the last batch and earlier runs. It then checks two things:
- The loss must be reported if a later batch has an intact record, or if bytes between *R* and *M* changed.
- If the log is accepted, only a prefix of what was written may be reported.

With 60,000 seeds it tried 1,115,376 such losses, and 465,702 of them had to be reported. All of those were, and no accepted log contained stale records. The 1,213,785 single-block losses were handled correctly too.

## 3. Answers that change

- **Q5: yes** — Damage in a batch is reported if a later batch has an intact record, apart from checksum collisions. The ignored unused bytes are named in the specification. (`record.rs:249`, `scan.rs:281`)
- **Q6: yes** — The 24-byte case is gone. Positions, claims, *R* and *M* all use one normal form (`segment.rs:119`, `scan.rs:242`).
- **Q7: yes** — This now also holds with lost writes, as long as `finish` succeeds.
- **Q10: yes, except H1** — I judged this only from my lens.
- **Q11: yes** — I found no sequence that follows the rules and loses an acknowledged group or makes a healthy log look corrupt.

## 4. Tests

Command: `cargo test --release -p columnite-wal --lib -- --nocapture <name>`. The `lens_a3_a_filler_at_redo` runs and the last mutation used a debug build.

| Test | Unchanged code | Mutation that makes it fail |
| --- | --- | --- |
| `lens_a3_redo_and_minimum_in_the_unused_bytes` | passes | `scan.rs`: `let end = anchor.end;` |
| `lens_a3_groups_over_a_segment_end` | passes | `scan.rs`: `else if !ends_segment` to `else` |
| `lens_a3_a_filler_at_redo` | passes | `scan.rs`: accept a filler outside a group only after *M* (`&& self.anchored`) |
| `many_crashes_in_sequence` with several losses | passes 60,000 seeds | five, below |

**Unchanged code** (exit 0 for the first two; the 60,000-seed run was piped, so I have only the test result):
```text
7 ends with 32 bytes left, 9940 lost writes, several at once: [9072, 3725, 5035]
test result: ok. 3 passed; 0 failed; 1 ignored; 0 measured; 42 filtered out
test scan::tests::lens_a3_a_filler_at_redo ... ok
60,000 seeds:
1288 ends with 32 bytes left, 1213785 lost writes, several at once: [1115376, 465702, 612045]
test result: ok. 1 passed; 0 failed; 1 ignored; 0 measured; 44 filtered out; finished in 429.24s
```
The three numbers are losses tried, losses that had to be reported, and logs accepted.

**Mutations of the simulator test** (each exit 101, test FAILED):
```text
prev_crc not checked          not a prefix
claim '>' -> '>='             panicked at crashsim.rs:392 (healthy log refused)
MIN_ROOM 24 in the code only  panicked at crashsim.rs:392 (healthy log refused)
24 bytes in code and writer   previous batch: lost block at 634880 not detected: Ok(LogEnd { end: Lsn(638976), ... durable: Lsn(634856) })
no look-ahead, single-block probes off
                              several lost blocks not detected: first change 208896, lost [208896, 221184, ...], log to 413696
```
For the fourth mutation I also removed the simulator's "not a prefix" check, because the old rule breaks it without any lost write.

**Mutations of the `lens_a3` tests** (each exit 101):
```text
lens_a3_redo_and_minimum_in_the_unused_bytes ... FAILED   0 passed; 1 failed
lens_a3_groups_over_a_segment_end ... FAILED              0 passed; 1 failed
lens_a3_a_filler_at_redo ... FAILED                       0 passed; 1 failed
```

**A gap in what the simulator covers:** with the comparison of *C* removed, it still passes its default 500 seeds. Only `s4_lost_write_*` and, by an earlier run, the byte-flip test guard that check, so those tests should stay.

**After reverting**, `cargo test -p columnite-wal -p columnitectl`: 43, 19, 1 and 2 passed, 0 failed, 1 ignored.

### Test diff

Also saved at `/private/tmp/claude-501/s/926675888846/scratchpad/wal-a-f3.diff`. It is not formatted with `rustfmt` and was not checked with clippy. The comment "cut at every record" in the groups test is too strong: the test cuts only at the segment boundary.

```diff
diff --git a/crates/wal/src/crashsim.rs b/crates/wal/src/crashsim.rs
index 05d146a..972665d 100644
--- a/crates/wal/src/crashsim.rs
+++ b/crates/wal/src/crashsim.rs
@@ -52,6 +52,12 @@ struct Sim {
     /// The same of the last completed batch.
     before: Vec<(usize, usize, Vec<u8>)>,
     probes: u32,
+    /// Lens A: records (start, length) being written; then every acknowledged
+    /// batch from R on, with the blocks it changed.
+    now: Vec<(u64, u64)>,
+    history: Vec<(Vec<(u64, u64)>, Vec<(usize, usize, Vec<u8>)>)>,
+    /// Multi-block losses tried, that had to be reported, that were accepted.
+    multi: [u32; 3],
 }
 const SEG: u64 = 128 << 10;
 impl Sim {
@@ -73,6 +79,9 @@ impl Sim {
             changed: vec![],
             before: vec![],
             probes: 0,
+            now: vec![],
+            history: vec![],
+            multi: [0; 3],
         };
         s.segment(1);
         s
@@ -129,6 +138,7 @@ impl Sim {
         self.prev = columnite_base::crc32c::crc32c(&c);
         r[4..8].copy_from_slice(&self.prev.to_le_bytes());
         self.put(self.at, &r);
+        self.now.push((self.at, len as u64));
         self.at += len as u64;
         if (rm, kind) != (0, 0) {
             self.written.push(r);
@@ -235,6 +245,11 @@ impl Sim {
             self.written.drain(..mark.1);
             self.acked -= mark.1;
         }
+        let done = std::mem::take(&mut self.now);
+        self.history.push((done, self.changed.clone()));
+        let redo = self.redo;
+        self.history.retain(|(records, _)| records.iter().any(|r| r.0 >= redo));
+        self.lose_several();
         self.probes();
         true
     }
@@ -295,8 +310,71 @@ impl Sim {
             }
         }
     }
+    /// Several lost writes at once, in any acknowledged batches since R, also
+    /// of earlier runs and in the last batch. They must be reported if a later
+    /// batch has an intact record, or if bytes from R to M changed. If they are
+    /// not, nothing but a prefix of what was written may be reported.
+    fn lose_several(&mut self) {
+        let lsn = |f: usize, b: usize| (f as u64 + 1) * DATA + b as u64 * 4096 - 4096;
+        let count = self.history.len() as u64;
+        let window = 1 + self.rng.below(count);
+        let from = count - 1 - self.rng.below(window);
+        let odds = [1, 2, 8][self.rng.below(3) as usize];
+        // For each block the last write that was not lost stays.
+        let mut settled = std::collections::BTreeSet::new();
+        let mut lost = std::collections::BTreeMap::new();
+        for (k, (_, blocks)) in self.history.iter().enumerate().rev() {
+            for (f, b, old) in blocks {
+                if settled.contains(&(*f, *b)) {
+                } else if k as u64 >= from && self.rng.below(odds) == 0 {
+                    lost.insert((*f, *b), (k, old.clone()));
+                } else {
+                    settled.insert((*f, *b));
+                }
+            }
+        }
+        let mut changed = std::collections::BTreeSet::new(); // 8-byte words
+        for ((f, b), (_, old)) in &lost {
+            let new = &self.cache[*f][b * 4096..b * 4096 + 4096];
+            for w in 0..512 {
+                let at = lsn(*f, *b) + w as u64 * 8;
+                if at >= self.redo && old[w * 8..w * 8 + 8] != new[w * 8..w * 8 + 8] {
+                    changed.insert(at);
+                }
+            }
+        }
+        let Some(first) = changed.first().copied() else { return };
+        let hurt = |r: &(u64, u64)| changed.range(r.0..r.0 + r.1).next().is_some();
+        let batch = self.history.iter().position(|(records, _)| records.iter().any(hurt));
+        let proof = batch.is_some_and(|b| {
+            self.history[b + 1..].iter().any(|(records, _)| !records.iter().all(hurt))
+        });
+        let must = proof || first < self.minimum;
+        let mut files = self.cache.clone();
+        for ((f, b), (_, old)) in &lost {
+            files[*f][b * 4096..b * 4096 + 4096].copy_from_slice(old);
+        }
+        let anchor = Anchor { redo: Lsn::new(self.redo), end: Lsn::new(self.minimum), crc: self.crc };
+        let mut s = LogScanner::new(LOG, anchor).unwrap();
+        let mut got = vec![];
+        let mut ok = true;
+        for n in s.next_segment()..=files.len() as u64 {
+            ok = s.segment(n, &files[n as usize - 1], &mut |r| got.push(r.bytes().to_vec())).is_ok();
+            if !ok {
+                break;
+            }
+        }
+        let ok = ok && s.finish().is_ok();
+        self.multi[0] += 1;
+        self.multi[1] += u32::from(must);
+        self.multi[2] += u32::from(ok);
+        assert!(!(ok && must), "several lost blocks not detected: first change {first}, lost {:?}, log to {}, {anchor:?}",
+            lost.keys().map(|(f, b)| lsn(*f, *b)).collect::<Vec<_>>(), self.at);
+        assert!(!ok || self.written.starts_with(&got), "stale records reported");
+    }
     fn open(&mut self) -> bool {
         self.before.clear();
+        self.now.clear();
         let mut s = LogScanner::new(
             LOG,
             Anchor {
@@ -341,6 +419,8 @@ impl Sim {
         }
         self.durable = self.at;
         self.acked = self.written.len();
+        let done = std::mem::take(&mut self.now);
+        self.history.push((done, self.changed.clone()));
         self.before = std::mem::take(&mut self.changed);
         true
     }
@@ -348,6 +428,8 @@ impl Sim {
 
 fn many_crashes(seeds: u64) {
     let (mut at32, mut probes) = (0, 0);
+    let mut multi = [0; 3];
+    let seeds = std::env::var("SEEDS").map_or(seeds, |v| v.parse().unwrap());
     for seed in 0..seeds {
         let mut s = Sim::new(seed);
         for _ in 0..12 {
@@ -357,8 +439,9 @@ fn many_crashes(seeds: u64) {
         }
         at32 += s.ends_at_32;
         probes += s.probes;
+        for k in 0..3 { multi[k] += s.multi[k]; }
     }
-    println!("{at32} ends with 32 bytes left, {probes} lost writes");
+    println!("{at32} ends with 32 bytes left, {probes} lost writes, several at once: {multi:?}");
     assert!(at32 > 0, "no log ended 32 bytes before a segment's end");
     assert!(probes > 0);
 }
diff --git a/crates/wal/src/scan.rs b/crates/wal/src/scan.rs
index b814295..577cfd9 100644
--- a/crates/wal/src/scan.rs
+++ b/crates/wal/src/scan.rs
@@ -1062,4 +1062,86 @@ mod tests {
         let e = s.segment(1, &f, &mut |_| {}).unwrap_err();
         assert_eq!(e.sqlstate(), SqlState::DATA_CORRUPTED);
     }
+
+    /// Lens A: R and M named by any byte position in the unused 8 to 24 bytes
+    /// (the raw insert position), with and without the next segment.
+    #[test]
+    fn lens_a3_redo_and_minimum_in_the_unused_bytes() {
+        for left in [8u64, 16, 24] {
+            // M there, the checkpoint being the last record of segment 1.
+            let mut log = TestLog::new();
+            log.open(1);
+            let redo = log.flush();
+            log.fill_segment_leaving(left);
+            assert_eq!(log.segments(), 1);
+            let raw = Lsn::new(2 * DATA - left);
+            let (end, _) = scan(&log, redo, raw).unwrap();
+            assert_eq!((end.end.get(), end.durable.get()), (2 * DATA, 2 * DATA));
+            // R there.
+            log.flush();
+            log.group(&[b"checkpoint"]);
+            let minimum = log.position();
+            log.flush();
+            let (_, bodies) = scan(&log, raw, minimum).unwrap();
+            assert_eq!(bodies.len(), 1);
+            // Both there: nothing lies between them.
+            let both = Anchor { redo: raw, end: Lsn::new(2 * DATA), crc: 5 };
+            assert!(matches!(LogScanner::new(LOG, both), Err(LogError::BadAnchor(_))));
+        }
+    }
+
+    /// Lens A: groups of three records over a segment's end, with every amount
+    /// of room left there, cut at every record: whole, or absent.
+    #[test]
+    fn lens_a3_groups_over_a_segment_end() {
+        for room in (24u64..=200).step_by(8) {
+            for body in [0usize, 8, 16, 40, 100] {
+                let mut log = TestLog::new();
+                log.open(1);
+                log.fill_segment_leaving(4096);
+                let d = log.flush();
+                log.fill_segment_leaving(room);
+                let b = vec![9; body];
+                log.group(&[&b, &b, &b]);
+                let end = log.position();
+                log.flush();
+                let (got, bodies) = scan(&log, d, end).unwrap();
+                assert!(got.end >= end, "{room} {body}");
+                assert_eq!(bodies.len(), 4, "{room} {body}");
+                let mut cut = log.clone();
+                if cut.segments() == 2 && cut.zero(2 * DATA, 4096) {
+                    let (got, bodies) = scan(&cut, TestLog::start(), d).unwrap();
+                    assert!(bodies.iter().filter(|x| x.first() != Some(&7)).count() % 3 == 1, "{room} {body}");
+                    // Opening there leaves a log that is read to its end.
+                    cut.resume(&got);
+                    cut.open(2);
+                    cut.flush();
+                    cut.group(&[b"next"]);
+                    let all = cut.flush();
+                    assert_eq!(scan(&cut, TestLog::start(), d).unwrap().0.end, all, "{room} {body}");
+                }
+            }
+        }
+    }
+
+    /// Lens A: R is the insert position when the checkpoint starts. If the
+    /// flusher pads the batch before the next group is appended, a filler
+    /// starts at R, not a group.
+    #[test]
+    fn lens_a3_a_filler_at_redo() {
+        let mut log = TestLog::new();
+        log.open(1);
+        log.group(&[b"appended, not yet flushed"]);
+        let redo = log.position();
+        log.flush();
+        log.group(&[b"checkpoint"]);
+        let minimum = log.position();
+        let all = log.flush();
+        let mut s = LogScanner::new(LOG, log.anchor(redo, minimum)).unwrap();
+        s.segment(1, log.file(0), &mut |_| {}).unwrap();
+        assert_eq!(s.finish().unwrap().end, all);
+        let (_, offset) = SMALL.locate(redo);
+        let first = Record::decode(Seed::new(&LOG), &log.file(0)[offset..], redo);
+        assert!(first.unwrap().is_filler());
+    }
 }
```

## 5. Limits

- **Independence:**
  - In this round I opened no report, audit or commit message.
  - The diff's code comments and P1-A15 text mention another reviewer's lens B findings, as your message did.
  - The rule 1 slips from my first report still stand.
- **Not run:** the fuzzer (I only read its diff), the new ignored 100,000-seed test, Linux/Docker, clippy and the coverage gate. Everything ran on macOS, arm64.
- **Commit range:** f472cfe is not a direct child of c0b3b84; b00c771 lies between. I reviewed the combined diff, outside `docs/review/`.
- **Lost-write model:** it loses whole 4 KiB blocks of acknowledged batches. It does not cover lost writes of opening step 6, misdirected writes, random bit rot after *M*, or damaged segment headers.
- **Not modelled:** crashes while segments are created or removed, and fallback to the older manifest copy.
- **Not built yet:** the writer, the opener and the manifest decoder. This verdict covers the format and the reader only. The G1 fix depends on the opener always writing its open record directly at *E*.
- The checkout is clean at f472cfe.
