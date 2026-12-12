# S4 follow-up, lens A: commit c0b3b84 (diff since a34b258)

# S4 follow-up, WAL format and reader, lens A, commit c0b3b84

## 1. Verdict: `reject`

One blocking defect remains (**G1**). An acknowledged batch can still be dropped silently although a later batch is intact. The stale records are now accepted after *M* instead of at *R*. The specification calls this exact situation "harmless".

**I share the blame for G1.** My F6 called the repeated filler harmless. That holds for crashes, but not when the device loses a write. I had not tested that.

The new anchor itself is sound: I could not break it between *R* and *M*. The simulator was ported faithfully.

### Status of F1 to F6

| Finding | Status | Reason |
| --- | --- | --- |
| F1 | **Closed at *R***, but the same kind of hole remains elsewhere (G1) | `scan.rs:203-208`; all three `s4_lost_write_*` tests pass, and fail if the CRC comparison is removed |
| F2 | **Closed** | `wal.md` step 7 now says every record of the batch claims *E*, with `durable_back` 3 in this case |
| F3 | **Closed** | The gap is now specified as "ignored by readers" |
| F4 | **Closed as documentation** | The cost is now stated as about 0.4 s per MiB. I measured 5.98 s for 16 MiB of the integer 32760, which matches. The value 32768 now takes 24 ms |
| F5 | **Closed** | The specified order matches `segment.rs`, and only an unknown format is unsupported (`segment.rs:304-308`) |
| F6 | **Partly closed** | The filler wording is fixed. "The boundary after it" (`wal.md:127`) is unchanged and low severity. The "harmless" exception (`wal.md:179`) is wrong: G1 |

## 2. Findings

### G1. Blocking: a stale open record is accepted after the repeated 24-byte filler
**Location:** `scan.rs:188-199`, `scan.rs:268` (claim must be strictly above *E*), `docs/format/wal.md:179-181` and `188`.

**Scenario**
1. *E* has 24 bytes left in segment *n*. Opening 2 writes filler F there and open record O2 in segment *n*+1.
2. Power fails. F is lost, O2 survives, so *E* is unchanged.
3. Opening 3 writes the same F, byte for byte, and its own open record O3 over O2. Both are fsynced.
4. Batch N+1 is written, fsynced and acknowledged.
5. The device lost the write of O3's block, so O2 is still there.

**Result:** O2 links correctly to F. Its padding ends exactly where batch N+1 starts. Batch N+1 does not link to it, but claims exactly *E*, not more. The scanner returns `Ok` with *E* before batch N+1, and the acknowledged batch is gone. `wal.md:188` promises `XX001`.

The hole closes when a second later batch exists, or when a checkpoint's *M* lies beyond the spot.

**Evidence**
- `lens_a2_stale_open_record_after_the_same_filler` fails on the unchanged code.
- The simulator, extended with lost-write probes, also found it on its own within 30,000 seeds. The lost block is the start of segment 7, and `durable` is 24 bytes before it.

**Suggested fix**
- In `read_chain`, report `Lost` if a record at *E* has a valid checksum, the wrong `prev_crc`, and a claim equal to *E*. This is safe for healthy logs: its writer knew that everything below *E* was durable, so later runs must have kept the same predecessor.
- I tried it. The G1 test and all `s4_*` tests passed, as did 30,000 simulator seeds with 607,873 lost-write probes.
- **It is not complete.** By reasoning, not by test: if the first record of batch N+1 is damaged too, the remaining ones also claim only *E*, which looks like an ordinary torn batch.
- A complete fix makes the repeated filler impossible or harmless. For example, in the 24-byte case the opening could write and fsync a second batch before anything is acknowledged. Every acknowledged batch would then claim more than *E*. I did not test this.
- Correct the "harmless" sentence in the specification either way.

### G2. Low: the rule check in the look-ahead can hide a proof
**Location:** `record.rs:248-249` (`decode_claiming_above`; I found no function named `find_claim`), `wal.md:162`.

- **Records of a conforming writer: no.** `check` looks only at single-record rules that such a writer always keeps. A damaged record fails its checksum anyway.
- **Other records: yes.** A record with a valid checksum and a claim above *E*, but with an unknown flag or log kind, no longer counts. The log is then cut short silently. In the chain, the same record is reported as corruption.

This needs a writer bug, or a later version that adds a flag without raising the format number. The specification still says that any "record with a valid checksum" is proof, so code and text disagree.

**Evidence:** `lens_a2_rule_breaker_as_proof` fails on the unchanged code and passes with the check removed.

**Suggested fix:** skip only candidates that break a rule *and* fail the checksum. If that is too slow, state the exception in step 5 and require a new format number for every new flag or log kind.

### The anchor: what I tried

| Attempt | Result |
| --- | --- |
| One bit flipped in every byte from *R* to the checkpoint's end | always an error |
| Checkpoint ending 0, 8, 16, 24, 32 or 4096 bytes before a segment's end | healthy log accepted, all damage reported |
| *M* wrong by 24 bytes either way, or one wrong bit in *C* | error |
| A random changed block between *R* and *M* put back to its old contents (simulator) | no miss |
| *R* = *M* in a new log, first block lost, later batch intact | `Lost` |

- **Why *C* is enough:** each CRC covers the previous one, so a different predecessor gives a different CRC for otherwise equal bytes. A genuine checkpoint record after stale records breaks the chain, which gives `TooShort` (`scan.rs:292`).
- **Remaining risk:** a chance match of a 32-bit checksum.
- **Position before a gap:** both sides are normalized (`scan.rs:96-97,203-204`), so it has one name.
- ***R* = *M* in an existing database:** the scanner accepts it. If *C* were wrong there, the log could end at *M* without an error. The specification calls such a manifest corrupt, so the step 4 decoder must refuse it, as P1-A15 says.

### Simulator port
It was not weakened. The writer, disk model, crash types, size choices and assertions are the same, and it now passes *C* as well. Two things changed:
- It runs 1,000 seeds instead of 5,000.
- The literal `durable_back` 0 variant is gone. `s4_open_record_in_the_next_segment_with_durable_back_0` covers that case directly.

The committed version passed 100,000 seeds. It cannot find G1, because it models crashes but no lost writes after a successful fsync. I suggest keeping the probes from my diff.

## 3. Answers that change

- **Q5: no** — G1.
- **Q7: yes for healthy logs** — under G1 a stale open record is reported in place of the real one.
- **Q10: mostly** — `wal.md:127`, `162` and `179` need correction.
- **Q11: yes for crashes** — F2 is closed, and no sequence of crashes alone broke a healthy log.

The other answers are unchanged. Q8's note about F1 no longer applies.

## 4. Tests

Command: `cargo test --release -p columnite-wal --lib -- --nocapture <name>`

| Test | Unchanged code | Mutation that makes it fail |
| --- | --- | --- |
| `lens_a2_stale_open_record_after_the_same_filler` | **fails** (G1) | not needed |
| `lens_a2_rule_breaker_as_proof` | **fails** (G2) | not needed |
| `lens_a2_stale_open_record_two_later_batches` | passes | `record.rs`: look-ahead claim test replaced by `false` |
| `lens_a2_new_log` | passes | the same |
| `lens_a2_everything_between_redo_and_minimum` | passes | `scan.rs`: remove `\|\| record.crc() != self.anchor.crc` |
| `many_crashes_in_sequence` with probes | passes 1,000 seeds, **fails** within 30,000 (G1) | four, below |
| `lens_a2_slow` (ignored) | measurement | not evidence of correctness |

**Unchanged code** (exit 101):
```text
acknowledged batch dropped: Ok(LogEnd { end: Lsn(258048), prev_crc: 3139534311, durable: Lsn(253928) }), written to Lsn(262144)
hidden: Ok(LogEnd { end: Lsn(131072), prev_crc: 2638314471, durable: Lsn(131072) })
23 ends with 24 bytes left, 20039 lost writes probed
test result: FAILED. 4 passed; 2 failed; 1 ignored; 0 measured; 37 filtered out
```

**Unchanged code, `SEEDS=0:30000`** (exit 101):
```text
previous batch: lost block at 888832 not detected: Ok(LogEnd { end: Lsn(892928), prev_crc: 1411124907, durable: Lsn(888808) }), log to 897024, anchor Anchor { redo: Lsn(380928), end: Lsn(380976), crc: 1949565989 }
```

**Committed simulator, 100,000 seeds, no probes:** `test result: ok. 1 passed; 0 failed`

**Mutations** (each exit 101):
```text
no CRC comparison   everything_between_redo_and_minimum and all three s4_lost_write_* FAILED   1 passed; 4 failed
no look-ahead       new_log, two_later_batches, many_crashes FAILED                            0 passed; 4 failed
'> end' -> '>= end'          healthy log: Lost { end: Lsn(602112), proof: Lsn(642352) }
normalize 'left < 8'         healthy log: Lost { end: Lsn(253936), proof: Lsn(270336) }
advance: durable = end       healthy log: Lost { end: Lsn(196608), proof: Lsn(311296) }
```

With the CRC comparison removed, the simulator still passed 1,000 seeds. The `s4_lost_write_*` tests and the byte-flip test are what protect the anchor.

**Trial fix for G1, 30,000 seeds** (exit 101, only because of the G2 test):
```text
617 ends with 24 bytes left, 607873 lost writes probed
test crashsim::many_crashes_in_sequence ... ok
test result: FAILED. 10 passed; 1 failed; 1 ignored; 0 measured; 32 filtered out
```

**After reverting**, `cargo test -p columnite-wal -p columnitectl`: 38, 19, 1 and 2 passed, 0 failed.

**Corrections to my own tests:** two first failed through my mistakes, and I fixed both. The fill helper cannot leave exactly 0 bytes, and the probe first counted changes after *M*.

### Test diff

Also saved at `/private/tmp/claude-501/s/926675888846/scratchpad/wal-a-f2.diff`. It is not formatted with `rustfmt` and was not checked with clippy. One test comment says "every stale block"; that test only flips bits, and the stale blocks are covered by the simulator's probes.

```diff
diff --git a/crates/wal/src/crashsim.rs b/crates/wal/src/crashsim.rs
index f6bace4..e4966c0 100644
--- a/crates/wal/src/crashsim.rs
+++ b/crates/wal/src/crashsim.rs
@@ -44,6 +44,11 @@ struct Sim {
     minimum: u64,
     crc: u32,
     ends_at_24: u32,
+    /// Blocks that the last successful fsync changed: file, block, old bytes.
+    changed: Vec<(usize, usize, Vec<u8>)>,
+    /// The same of the last completed batch.
+    before: Vec<(usize, usize, Vec<u8>)>,
+    probes: u32,
 }
 const SEG: u64 = 128 << 10;
 impl Sim {
@@ -62,6 +67,9 @@ impl Sim {
             minimum: DATA,
             crc: 0,
             ends_at_24: 0,
+            changed: vec![],
+            before: vec![],
+            probes: 0,
         };
         s.segment(1);
         s
@@ -153,6 +161,15 @@ impl Sim {
         let some = fate == 0 || fate == 2; // power loss, failed fsync
         let odds = 1 + self.rng.below(8);
         let dirty: Vec<_> = std::mem::take(&mut self.dirty).into_iter().collect();
+        self.changed.clear();
+        let mut blocks: Vec<_> = dirty.iter().map(|(f, s)| (*f, s / 8)).collect();
+        blocks.dedup();
+        for (f, b) in blocks {
+            let r = b * 4096..b * 4096 + 4096;
+            if self.disk[f][r.clone()] != self.cache[f][r.clone()] {
+                self.changed.push((f, b, self.disk[f][r].to_vec()));
+            }
+        }
         // Lose random sectors, all after a cut, or one segment's.
         let how = self.rng.below(3);
         let cut = self.rng.below(dirty.len() as u64 + 1);
@@ -214,9 +231,53 @@ impl Sim {
             self.written.drain(..mark.1);
             self.acked -= mark.1;
         }
+        self.probes();
         true
     }
+    /// A lost write of one block, found after everything was acknowledged.
+    fn probe(&mut self, f: usize, b: usize, old: &[u8], what: &str) {
+        self.probes += 1;
+        let at = (f as u64 + 1) * DATA + b as u64 * 4096 - 4096;
+        let new = self.cache[f][b * 4096..b * 4096 + 4096].to_vec();
+        self.cache[f][b * 4096..b * 4096 + 4096].copy_from_slice(old);
+        let anchor = Anchor {
+            redo: Lsn::new(self.redo),
+            end: Lsn::new(self.minimum),
+            crc: self.crc,
+        };
+        let mut s = LogScanner::new(LOG, anchor);
+        let mut got = Ok(());
+        for n in s.next_segment()..=self.cache.len() as u64 {
+            got = s.segment(n, &self.cache[n as usize - 1], &mut |_| {});
+            if got.is_err() {
+                break;
+            }
+        }
+        if got.is_ok() {
+            let end = s.finish();
+            assert!(end.is_err(), "{what}: lost block at {at} not detected: {end:?}, log to {}, anchor {anchor:?}", self.at);
+        }
+        self.cache[f][b * 4096..b * 4096 + 4096].copy_from_slice(&new);
+    }
+    fn probes(&mut self) {
+        let now = std::mem::take(&mut self.changed);
+        let before = std::mem::replace(&mut self.before, now);
+        let lsn = |f: usize, b: usize| (f as u64 + 1) * DATA + b as u64 * 4096 - 4096;
+        for (list, what) in [(before, "previous batch"), (self.before.clone(), "checkpoint")] {
+            let list: Vec<_> = list.into_iter().filter(|(f, b, old)| {
+                let at = lsn(*f, *b);
+                // Only bytes below M count in the checkpoint's own batch.
+                let n = if what == "checkpoint" { self.minimum.saturating_sub(at).min(4096) } else { 4096 };
+                at >= self.redo && old[..n as usize] != self.cache[*f][b * 4096..b * 4096 + n as usize]
+            }).collect();
+            if !list.is_empty() {
+                let (f, b, old) = list[self.rng.below(list.len() as u64) as usize].clone();
+                self.probe(f, b, &old, what);
+            }
+        }
+    }
     fn open(&mut self) -> bool {
+        self.before.clear();
         let mut s = LogScanner::new(
             LOG,
             Anchor {
@@ -268,6 +329,7 @@ impl Sim {
         }
         self.durable = self.at;
         self.acked = self.written.len();
+        self.before = std::mem::take(&mut self.changed);
         true
     }
 }
@@ -275,7 +337,9 @@ impl Sim {
 #[test]
 fn many_crashes_in_sequence() {
     let mut at24 = 0;
-    for seed in 0..1000 {
+    let (from, to) = std::env::var("SEEDS").ok().and_then(|v| { let (a, b) = v.split_once(':')?; Some((a.parse().ok()?, b.parse().ok()?)) }).unwrap_or((0, 1000));
+    let mut probes = 0;
+    for seed in from..to {
         let mut s = Sim::new(seed);
         for _ in 0..12 {
             if s.open() {
@@ -283,6 +347,8 @@ fn many_crashes_in_sequence() {
             }
         }
         at24 += s.ends_at_24;
+        probes += s.probes;
     }
+    println!("{at24} ends with 24 bytes left, {probes} lost writes probed");
     assert!(at24 > 0, "no log ended 24 bytes before a segment's end");
 }
diff --git a/crates/wal/src/scan.rs b/crates/wal/src/scan.rs
index a333a17..06466d2 100644
--- a/crates/wal/src/scan.rs
+++ b/crates/wal/src/scan.rs
@@ -913,4 +913,143 @@ mod tests {
         let got = open_after_24_bytes(true);
         assert!(matches!(got, Err(LogError::Lost { .. })), "{got:?}");
     }
+
+    // ---- S4 lens A follow-up ----
+
+    /// Opening with 24 bytes left writes the same filler every time. Opening 2
+    /// loses the filler but leaves its open record in segment 2; opening 3
+    /// succeeds and a batch is acknowledged; then the write of opening 3's
+    /// block in segment 2 turns out to be lost. Opening 2's block chains.
+    fn stale_open(later: usize) -> (TestLog, Lsn) {
+        let mut log = TestLog::new();
+        log.open(1);
+        log.fill_segment_leaving(4096);
+        let d = log.flush();
+        log.fill_segment_leaving(24);
+        let e = log.position();
+        log.group(&[b"", b"continues in segment 2"]);
+        log.flush();
+        log.zero(2 * DATA, 4096);
+        let end = scan(&log, TestLog::start(), d).unwrap().0;
+        assert_eq!(end.end, e);
+        let before = log.file(0)[(128 << 10) - 24..].to_vec();
+        log.resume(&end);
+        log.open(2);
+        log.flush();
+        let stale = log.file(1)[4096..8192].to_vec();
+        log.write(e.get(), &before); // power loss: segment 1's block is lost
+        let end = scan(&log, TestLog::start(), d).unwrap().0;
+        assert_eq!(end.end, e);
+        log.resume(&end);
+        log.open(3);
+        log.flush();
+        for _ in 0..later {
+            log.group(&[b"acknowledged"]);
+            log.flush();
+        }
+        assert_eq!(scan(&log, TestLog::start(), d).unwrap().0.end, log.position());
+        log.write(2 * DATA, &stale);
+        (log, d)
+    }
+
+    #[test]
+    fn lens_a2_stale_open_record_after_the_same_filler() {
+        let (log, d) = stale_open(1);
+        let got = scan(&log, TestLog::start(), d).map(|r| r.0);
+        assert!(got.is_err(), "acknowledged batch dropped: {got:?}, written to {:?}", log.position());
+    }
+
+    #[test]
+    fn lens_a2_stale_open_record_two_later_batches() {
+        let (log, d) = stale_open(2);
+        assert!(scan(&log, TestLog::start(), d).is_err());
+    }
+
+    /// Every damaged byte and every stale block from R to M, for a checkpoint
+    /// that ends 0 to 32 bytes before a segment's end.
+    #[test]
+    fn lens_a2_everything_between_redo_and_minimum() {
+        for left in [0u64, 8, 16, 24, 32, 4096] {
+            let mut log = TestLog::new();
+            log.open(1);
+            log.fill_segment_leaving(12288);
+            log.flush();
+            let redo = log.position();
+            log.group(&[&[1; 1000], &[2; 3072]]);
+            // The last record is the checkpoint.
+            if left == 0 {
+                log.fill_segment_leaving(1024);
+                log.raw(rec(&[7; 1000], true), None);
+            } else {
+                log.fill_segment_leaving(left);
+            }
+            let end = log.position();
+            let physical = 2 * DATA - left;
+            log.flush();
+            let good = log.anchor(redo, end);
+            let run = |log: &TestLog, anchor| {
+                let mut s = LogScanner::new(LOG, anchor);
+                for k in 0..log.segments() {
+                    s.segment(k as u64 + 1, log.file(k), &mut |_| {})?;
+                }
+                s.finish()
+            };
+            assert!(run(&log, good).unwrap().end >= end, "{left}");
+            for at in redo.get()..physical {
+                let mut hurt = log.clone();
+                hurt.flip(at, 1 << (at % 8));
+                assert!(run(&hurt, good).is_err(), "{left} {at}");
+            }
+            for near in [end.get() - 24, end.get() + 24] {
+                let bad = Anchor { end: Lsn::new(near), ..good };
+                assert!(run(&log, bad).is_err(), "{left} {near}");
+            }
+            assert!(run(&log, Anchor { crc: good.crc ^ 1, ..good }).is_err());
+        }
+    }
+
+    /// An intact later record that breaks a rule proves the loss no more.
+    #[test]
+    fn lens_a2_rule_breaker_as_proof() {
+        let mut log = TestLog::new();
+        log.open(1);
+        let d = log.flush();
+        log.group(&[b"lost"]);
+        log.flush();
+        let mut r = rec(b"unknown flag", true);
+        r[18] |= 1 << 5;
+        log.raw(r, None);
+        assert!(scan(&log, TestLog::start(), d).is_err(), "undamaged: rule");
+        log.zero(d.get(), 4096);
+        let got = scan(&log, TestLog::start(), d).map(|r| r.0);
+        assert!(got.is_err(), "hidden: {got:?}");
+    }
+
+    #[test]
+    fn lens_a2_new_log() {
+        let mut log = TestLog::new();
+        log.open(1);
+        log.flush();
+        log.group(&[b"later"]);
+        log.flush();
+        log.zero(TestLog::start().get(), 4096);
+        let got = scan(&log, TestLog::start(), TestLog::start());
+        assert!(matches!(got, Err(LogError::Lost { .. })), "{got:?}");
+    }
+
+    #[test]
+    #[ignore = "a measurement"]
+    fn lens_a2_slow() {
+        for v in [32768u64, 32760] {
+            let log = LogId { geometry: Geometry::DEFAULT, ..LOG };
+            let start = Geometry::DEFAULT.segment_start(1).unwrap();
+            let mut f = SegmentHeader::new(log, 1).unwrap().encode();
+            for _ in 0..2 << 20 { f.extend(v.to_le_bytes()); }
+            f.resize(64 << 20, 0);
+            let t = std::time::Instant::now();
+            let mut s = LogScanner::new(log, Anchor::new_log(start));
+            s.segment(1, &f, &mut |_| {}).unwrap();
+            println!("16 MiB of {v}u64: {:?}", t.elapsed());
+        }
+    }
 }
```

## 5. Limits

- **Independence:** I did not open `docs/review/reports/` or `docs/review/audits/`, and read no commit messages in this follow-up. The requested diff contains P1-D5 and P1-A15 text that names my lens and an `egm-design` result. The rule 1 slips from my first report still stand.
- **Not run:** the fuzzer (I only read its diff), Linux/Docker, clippy and the coverage gate. Everything ran on macOS, arm64.
- **Lost-write probes** put back one 4 KiB block at a time, in the previous batch or the checkpoint's batch. Several lost blocks at once, misdirected writes and bit rot after *M* were not tried at random.
- **Not modelled:** crashes while segments are created or removed, and fallback to the older manifest copy.
- **Not built yet:** the writer and the manifest decoder. The anchor's safety depends on both following the rules now in P1-A15.
- The checkout is clean at c0b3b84.
