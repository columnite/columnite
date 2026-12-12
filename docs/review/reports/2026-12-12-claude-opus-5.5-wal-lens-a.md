# S4 review, lens A (durability and corruption): WAL format and reader

# S4 review, WAL format and reader, lens A (durability and corruption), commit a34b258

## 1. Verdict: `reject`

There are two blocking defects, each shown by a test that fails on the unchanged code:

- **F1 (Q5):** a lost write at the redo position goes undetected. The scanner then reports stale, never-acknowledged groups as valid and drops acknowledged ones.
- **F2 (Q11):** following Opening step 7 of the specification literally makes a healthy log look corrupt after an ordinary crash.

Outside these cases, the reader held up. A writer and crash simulator I wrote from `wal.md` ran 1.2 million openings without a failure. It models power loss, process kill and failed fsync, with lost 512-byte sectors.

## 2. Findings

### F1. Blocking: stale records are accepted at the redo position
**Location:** `crates/wal/src/scan.rs:151-152` (`is_none_or` accepts any first record), `scan.rs:249` (the only check against *M* is a position), `docs/format/wal.md:138,170,171`.

**Scenario**
1. Run 1 tears its last batch. Block B1 is lost, but B2 survives with a whole group and its filler.
2. Run 2 ends the log at B1. Its open record and filler fill exactly B1.
3. A checkpoint starts, so *R* = B2. The checkpoint record goes into B2 and is fsynced, and the manifest stores *R* and *M*.
4. The device loses or misdirects the write of B2, so the stale B2 from run 1 is still there.
5. The scanner starts at *R* and cannot check `prev_crc`. It accepts the stale group and the stale filler.

**Result**
- `finish` returns `Ok` with `end` ≥ *M*. A group that was never acknowledged is handed to redo, and the checkpoint record is gone. `wal.md:171` promises `XX001` for any damage below *M*.
- With one later, intact, acknowledged batch, the result is still `Ok`. The stale filler ends exactly where that batch starts. Its claim therefore equals *E* and is not above it, so the acknowledged batch is dropped silently. `wal.md:170` promises `XX001` here too.
- Only a second later batch exposes the damage (control test).

The table's "not told apart" row covers only damage after *M*, so the specification does not name this case.

**Evidence:** `lens_a_lost_write_below_the_minimum` and `lens_a_lost_write_before_a_later_batch` fail on the unchanged code.

**Suggested fix**
- Store in the manifest the `prev_crc` expected at *R*, or the `crc` of the checkpoint record that ends at *M*, and check it. This covers both variants.
- Also treat this as `Lost`: a record at *E* with a valid checksum, a wrong `prev_crc`, and a claim equal to *E*. Its writer knew a different, durable predecessor. I tried this in `read_chain`: the later-batch test passed, and so did all existing tests and the 5,000-seed crash test. It does not fix the "below *M*" variant.

### F2. Blocking: step 7's "`durable_back` is 0" is false when *E* has 24 bytes left
**Location:** `docs/format/wal.md:155`, against `wal.md:63` and `wal.md:88`.

Step 7 says the open record claims *E* and that "`durable_back` is 0, as *E* is a normal position". A position with 24 bytes left is normal, but the open record needs 32. A 24-byte filler goes at *E* and the open record goes at the start of the next segment. The correct value is then 3. Zero claims that the filler is durable, although it is in the same unsynced batch and in another file.

**Scenario**
1. A group starts with a 24-byte record (empty body) in a segment's last 24 bytes and continues in the next segment.
2. A crash loses the continuation, so *E* = segment end − 24. No torn sector is needed.
3. Opening writes the filler and the open record with `durable_back` 0.
4. Power fails before the fsync. The open record survives; the filler does not.
5. The next opening returns `Lost { end: 253928, proof: 253952 }`. The database refuses to open although nothing durable was lost.

**Evidence**
- `lens_a_open_record_in_the_next_segment_with_durable_back_0` fails on the unchanged code. The same sequence with a claim of *E* passes.
- The simulator found it independently with the literal rule: `healthy log: Lost { end: Lsn(1142760), proof: Lsn(1142784) }`. This took a run of up to 100,000 seeds; 5,000 seeds do not reach it.

The writer does not exist yet, and `testlog.rs` claims *E* correctly, so this is a specification defect.

**Suggested fix:** delete the parenthesis. Say that every record of the opening batch, including a filler before the open record, claims *E*, and add this case to the 3b crash tests.

### F3. Low: damage in the unused 8 or 16 bytes at a segment's end is not reported
**Location:** `scan.rs:147-148`, `wal.md:30`.

The specification says these bytes are zero, but the reader skips them. No record is lost. `lens_a_damaged_gap` shows it.

**Suggested fix:** check them, or say in the specification that readers ignore them.

### F4. Low: ordinary data can make the look-ahead slow
**Location:** `scan.rs:105-108`, `record.rs:238`.

The documentation promises O(segment size) unless the file holds bytes "made to look like records". A column of the 64-bit integer 32768 is enough: each position has a valid length, `durable_back` 0 and so a high claim, and costs a 32 KiB checksum. 16 MiB of it, one full WAL buffer, took 5.9 s in a release build on an Apple M4. A full 64 MiB segment would take about four times that (extrapolated).

**Suggested fix:** correct the comment, or first reject candidates with unknown flags or an impossible claim.

### F5. Low: header checks differ from the specified order
**Location:** `segment.rs:202-264,305`, `wal.md:49`.

The specification checks the file's length first. The code checks the full length only after magic, checksum, format, size, padding and first LSN.
- A cut-off file with an unknown format is reported as unsupported (`0A000`), not as corrupt.
- An intact header with another valid segment size is also `0A000`, even if it belongs to another database. The specification gives `0A000` only to unknown formats.

In real databases *S* is always 64 MiB, so the second case should not occur there.

### F6. Low: wording that could mislead another implementation
- `wal.md:141`, "a filler directly after it": two fillers in a row are normal (batch padding, then a segment's end). The code accepts any number. A reader that accepts only one would end too early and then report corruption.
- `wal.md:123`, "the boundary after it": with 8 or 16 bytes left in a segment, that boundary is in the next segment. Only the normal-position rule resolves this.
- Opening says leftovers "cannot be taken for new ones". With 24 bytes left, the filler at *E* is identical on every opening, so an earlier unacknowledged open record can chain after a new filler. The simulator reached this. It is harmless, because nothing can follow that open record, but the argument should mention it.

## 3. Answers

- **Q1: yes** — Header fields match (`segment.rs:183-195,202-239`), as do record fields (`record.rs:148,188-207`). The header is 4096 bytes with zero padding checked. My simulator's own encoder is read correctly.
- **Q2: no panic or endless loop found; slow input yes** — Lengths are bounded (`record.rs:168,373`), and `segment_start` excludes overflow (`segment.rs:83-88`). Both loops advance by at least 8 bytes (`scan.rs:222`, `tools/columnitectl/src/wal.rs:50-64`). Slowness: F4.
- **Q3: yes** — Batch N+1 claims the end of batch N, which is at most *E*, and the comparison is strict (`scan.rs:225`). Simulator: no failure.
- **Q4: yes, if the open record claims *E*** — Stale claims are at most an earlier *E*. With the literal step 7: no, see F2.
- **Q5: no** — F1 (`scan.rs:151-152`). Away from *R*, the `prev_crc` chain closes this hole.
- **Q6: yes in the code** — Positions are normalized at `scan.rs:68,72,147,211`. The 24-byte case is wrong in the specification (F2), and the gap's contents are unchecked (F3).
- **Q7: yes for healthy logs** — Groups are buffered and reported once, at their end (`scan.rs:192-205`). Under F1 a stale group is reported.
- **Q8: yes for healthy logs** — `durable` is the maximum of claims read, *R* and *M* (`scan.rs:210-214,255`). Setting it to `end` makes the simulator fail. Under F1, `durable` = *M* describes lost bytes.
- **Q9: yes, apart from F5** — `segment.rs:246-264`, `scan.rs:115-120,237-242`. Listing the directory is the caller's job and is not in this code.
- **Q10: no** — The test vector is right: I recomputed `0x5fdcb0d5` and all 32 record bytes with a separate Python CRC. But step 7 contradicts the field definition (F2), and F6 lists ambiguities.
- **Q11: no** — F2.

## 4. Tests

All tests are in `crates/wal/src/scan.rs`. Command for the rows below: `cargo test --release -p columnite-wal --lib -- --nocapture <name>`.

| Test | Tries | Result on unchanged code | Mutation that makes it fail |
| --- | --- | --- | --- |
| `lens_a_lost_write_below_the_minimum` | F1 | **fails** | not needed |
| `lens_a_lost_write_before_a_later_batch` | F1, acknowledged batch lost | **fails** | not needed |
| `lens_a_lost_write_before_two_later_batches` | control | passes | `record.rs`: `(r.durable_claim() > end && false)` |
| `lens_a_open_record_in_the_next_segment_with_durable_back_0` | F2 | **fails** | not needed |
| `lens_a_open_record_in_the_next_segment_claiming_e` | control | passes | `record.rs`: `>` to `>=` |
| `lens_a_damaged_gap` | F3 | **fails** | not needed |
| `lens_a_many_crashes` | random crashes | passes (also 100,000 seeds) | three, below |
| `lens_a_many_crashes_with_durable_back_0` | F2, random | passes at 5,000 seeds, **fails** in the 100,000-seed run | not needed |
| `lens_a_slow_look_ahead` (ignored) | F4 | measurement | not evidence of correctness |

**Unchanged code, all `lens_a` tests** (exit 101):
```text
stale records accepted: Ok((LogEnd { end: Lsn(139264), prev_crc: 2211671507, durable: Lsn(135208) }, ...
healthy log called corrupt: Err(Lost { end: Lsn(253928), proof: Lsn(253952) })
60000 openings, 120 with 24 bytes left
test result: FAILED. 4 passed; 4 failed; 1 ignored; 0 measured; 31 filtered out
```

**100,000 seeds, both simulator tests** (exit 101, from the `durable_back_0` variant only):
```text
healthy log: Lost { end: Lsn(1142760), proof: Lsn(1142784) }
test scan::tests::lens_a_many_crashes_with_durable_back_0 ... FAILED
1200000 openings, 2193 with 24 bytes left
test scan::tests::lens_a_many_crashes ... ok
```

**Mutations of `lens_a_many_crashes`** (each exit 101, `0 passed; 1 failed`):
```text
record.rs  '> end' -> '>= end'                     healthy log: Lost { end: Lsn(1318912), proof: Lsn(1392344) }
segment.rs 'left < RECORD_HEADER as u64' -> 'left < 8'  healthy log: Lost { end: Lsn(1245928), proof: Lsn(1392344) }
scan.rs    advance: end.durable = end.end          healthy log: Lost { end: Lsn(1102328), proof: Lsn(1105920) }
```

**Mutations of the controls** (each exit 101):
```text
'&& false'  lens_a_lost_write_before_two_later_batches ... FAILED   0 passed; 1 failed
'>='        lens_a_open_record_in_the_next_segment_claiming_e ... FAILED
```

**Slow input** (exit 0): `16 MiB of 32768u64: 5.8610535s`

**After reverting**, `cargo test -p columnite-wal -p columnitectl`: 31, 19, 1 and 2 passed, 0 failed.

**A correction I made to my own test:** the first version of `lens_a_many_crashes` also failed in the 100,000-seed run. The cause was the harmless open-record case in F6, not a defect. The checker now compares open records without their nonces.

### Test diff

The same diff is saved at `/private/tmp/claude-501/s/926675888846/scratchpad/wal-a2.diff`. It is not formatted with `rustfmt` and was not checked with clippy.

```diff
diff --git a/crates/wal/src/scan.rs b/crates/wal/src/scan.rs
index 9110742..0222aba 100644
--- a/crates/wal/src/scan.rs
+++ b/crates/wal/src/scan.rs
@@ -713,4 +713,363 @@ mod tests {
         );
         assert_eq!(s.next_segment(), 5);
     }
+
+    // ---- S4 lens A: adversarial tests ----
+
+    /// Run 1's torn batch leaves an intact block B2 behind. Run 2 opens in B1,
+    /// checkpoints with R = B2, and the write of B2 is lost. The stale block is
+    /// read from R, where `prev_crc` is not checked.
+    fn stale_block_at_redo(later_batches: usize) -> (TestLog, Lsn, Lsn) {
+        let mut log = TestLog::new();
+        log.open(1);
+        let d = log.flush();
+        log.group(&[&[1; 4096 - 24]]); // exactly block B1
+        log.group(&[b"never acknowledged"]); // block B2, with its filler
+        log.flush();
+        log.zero(d.get(), 4096); // power loss: B1 did not reach the disk
+        let end = scan(&log, TestLog::start(), d).unwrap().0;
+        assert_eq!(end.end, d);
+        let stale = log.clone();
+        log.resume(&end);
+        log.open(2);
+        let redo = log.flush();
+        assert_eq!(redo.get(), d.get() + 4096);
+        log.group(&[b"checkpoint"]);
+        let minimum = log.position();
+        log.flush();
+        for _ in 0..later_batches {
+            log.group(&[b"acknowledged, in a later batch"]);
+            log.flush();
+        }
+        assert_eq!(scan(&log, redo, minimum).unwrap().1.len(), 1 + later_batches);
+        // The device loses the checkpoint's block.
+        let (s, o) = SMALL.locate(redo);
+        let old = stale.file(usize::try_from(s - 1).unwrap())[o..o + 4096].to_vec();
+        log.write(redo.get(), &old);
+        (log, redo, minimum)
+    }
+
+    #[test]
+    fn lens_a_lost_write_below_the_minimum() {
+        let (log, redo, minimum) = stale_block_at_redo(0);
+        let got = scan(&log, redo, minimum);
+        assert!(got.is_err(), "stale records accepted: {got:?}");
+    }
+
+    #[test]
+    fn lens_a_lost_write_before_a_later_batch() {
+        let (log, redo, minimum) = stale_block_at_redo(1);
+        let got = scan(&log, redo, minimum);
+        assert!(got.is_err(), "stale records accepted: {got:?}");
+    }
+
+    /// Control: two later batches are enough for the claim to prove it.
+    #[test]
+    fn lens_a_lost_write_before_two_later_batches() {
+        let (log, redo, minimum) = stale_block_at_redo(2);
+        let got = scan(&log, redo, minimum);
+        assert!(matches!(got, Err(LogError::Lost { .. })), "{got:?}");
+    }
+
+    /// E has 24 bytes left in its segment (a record without a body began a
+    /// group there; the rest was lost), so the 32-byte open record goes to the
+    /// next segment, after a filler. Then the filler is lost, the open record
+    /// is not.
+    fn open_after_24_bytes(durable_back_is_0: bool) -> Result<LogEnd, LogError> {
+        let mut log = TestLog::new();
+        log.open(1);
+        log.fill_segment_leaving(4096);
+        let d = log.flush();
+        log.fill_segment_leaving(24);
+        let e = log.position();
+        assert_eq!(e.get(), 2 * DATA - 24);
+        log.group(&[b"", b"continues in segment 2"]);
+        log.flush();
+        log.zero(2 * DATA, 4096); // power loss: segment 2's block is lost
+        let end = scan(&log, TestLog::start(), d).unwrap().0;
+        assert_eq!((end.end, end.durable), (e, d));
+        let before = log.file(0)[(128 << 10) - 24..].to_vec();
+        log.resume(&end); // step 6 is done: everything below E is durable
+        let mut filler = Vec::new();
+        append_filler(24, &mut filler);
+        log.raw(filler, None);
+        let mut open = Vec::new();
+        RecordHeader::OPEN.append_to(&[2; 8], &mut open).unwrap();
+        let claim = if durable_back_is_0 { log.position() } else { e };
+        log.raw(open, Some(claim));
+        // Power loss before the fsync of step 7: segment 1's block is lost.
+        log.write(e.get(), &before);
+        scan(&log, TestLog::start(), d).map(|r| r.0)
+    }
+
+    #[test]
+    fn lens_a_open_record_in_the_next_segment_claiming_e() {
+        assert_eq!(open_after_24_bytes(false).unwrap().end.get(), 2 * DATA - 24);
+    }
+
+    #[test]
+    fn lens_a_open_record_in_the_next_segment_with_durable_back_0() {
+        let got = open_after_24_bytes(true);
+        assert!(got.is_ok(), "healthy log called corrupt: {got:?}");
+    }
+
+    /// The unused 8 or 16 bytes at a segment's end are specified as zero.
+    #[test]
+    fn lens_a_damaged_gap() {
+        let mut log = TestLog::new();
+        log.open(1);
+        log.fill_segment_leaving(16);
+        log.flush();
+        for _ in 0..2 {
+            log.group(&[b"later"]);
+            log.flush();
+        }
+        log.flip(2 * DATA - 16, 1);
+        let got = scan(&log, TestLog::start(), TestLog::start());
+        assert!(got.is_err(), "not reported: {got:?}");
+    }
+
+    /// Ordinary data (a column of the 64-bit integer 32768) in a torn batch
+    /// of 16 MiB, the size of the WAL buffer.
+    #[test]
+    #[ignore = "a measurement"]
+    fn lens_a_slow_look_ahead() {
+        let log = LogId { geometry: Geometry::DEFAULT, ..LOG };
+        let start = Geometry::DEFAULT.segment_start(1).unwrap();
+        let mut f = SegmentHeader::new(log, 1).unwrap().encode();
+        for _ in 0..2 << 20 { f.extend(32768u64.to_le_bytes()); }
+        f.resize(64 << 20, 0);
+        let t = std::time::Instant::now();
+        let mut s = LogScanner::new(log, start, start);
+        s.segment(1, &f, &mut |_| {}).unwrap();
+        println!("16 MiB of 32768u64: {:?}", t.elapsed());
+    }
+
+    struct Rng(u64);
+    impl Rng {
+        fn below(&mut self, n: u64) -> u64 {
+            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
+            let mut z = self.0;
+            z = (z ^ z >> 30).wrapping_mul(0xBF58_476D_1CE4_E5B9);
+            z = (z ^ z >> 27).wrapping_mul(0x94D0_49BB_1331_11EB);
+            (z ^ z >> 31) % n
+        }
+    }
+
+    /// Writer written from wal.md alone, over a page cache and a disk that
+    /// differ by dirty 512-byte sectors.
+    struct Sim {
+        rng: Rng,
+        cache: Vec<Vec<u8>>,
+        disk: Vec<Vec<u8>>,
+        dirty: std::collections::BTreeSet<(usize, usize)>,
+        at: u64,
+        durable: u64,
+        prev: u32,
+        /// Records (no fillers) from R on, and how many are acknowledged.
+        written: Vec<Vec<u8>>,
+        acked: usize,
+        redo: u64,
+        minimum: u64,
+        ends_at_24: u32,
+        literal: bool,
+    }
+    const SEG: u64 = 128 << 10;
+    impl Sim {
+        fn new(seed: u64) -> Self {
+            let mut s = Self {
+                rng: Rng(seed), cache: vec![], disk: vec![], dirty: Default::default(),
+                at: DATA, durable: DATA, prev: 0, written: vec![], acked: 0,
+                redo: DATA, minimum: DATA, ends_at_24: 0, literal: false,
+            };
+            s.segment(1);
+            s
+        }
+        fn segment(&mut self, n: usize) {
+            while self.disk.len() < n {
+                let k = self.disk.len() as u64 + 1;
+                let mut f = b"CLMNWLOG".to_vec();
+                f.extend(1u32.to_le_bytes());
+                f.extend((SEG as u32).to_le_bytes());
+                f.extend(LOG.cluster_id);
+                for v in [k, k * DATA, 1] { f.extend(v.to_le_bytes()); }
+                let c = columnite_base::crc32c::crc32c(&f);
+                f.extend(c.to_le_bytes());
+                f.resize(SEG as usize, 0);
+                self.disk.push(f.clone());
+                self.cache.push(f);
+            }
+        }
+        fn left(&self) -> u64 { DATA - self.at % DATA }
+        fn normal(&mut self) { if self.left() < 24 { self.at += self.left(); } }
+        fn put(&mut self, at: u64, b: &[u8]) {
+            let (n, o) = ((at / DATA) as usize, (at % DATA) as usize + 4096);
+            self.segment(n);
+            self.cache[n - 1][o..o + b.len()].copy_from_slice(b);
+            for s in o / 512..(o + b.len()).div_ceil(512) { self.dirty.insert((n - 1, s)); }
+        }
+        fn raw(&mut self, rm: u8, kind: u8, fl: u16, body: &[u8]) {
+            let len = (24 + body.len()).next_multiple_of(8);
+            let mut r = (len as u32).to_le_bytes().to_vec();
+            r.extend([0; 4]);
+            r.extend(self.prev.to_le_bytes());
+            r.extend((((self.at - self.durable) / 8) as u32).to_le_bytes());
+            r.extend([rm, kind]);
+            r.extend(fl.to_le_bytes());
+            r.extend([0; 4]);
+            r.extend(body);
+            r.resize(len, 0);
+            let mut c = LOG.cluster_id.to_vec();
+            c.extend(1u64.to_le_bytes());
+            c.extend(self.at.to_le_bytes());
+            c.extend(&r[..4]);
+            c.extend(&r[8..]);
+            self.prev = columnite_base::crc32c::crc32c(&c);
+            r[4..8].copy_from_slice(&self.prev.to_le_bytes());
+            self.put(self.at, &r);
+            self.at += len as u64;
+            if (rm, kind) != (0, 0) { self.written.push(r); }
+        }
+        fn record(&mut self, rm: u8, kind: u8, fl: u16, body: &[u8]) {
+            self.normal();
+            let left = self.left();
+            if (24 + body.len() as u64).next_multiple_of(8) > left {
+                self.raw(0, 0, 0, &vec![0; left as usize - 24]);
+                self.normal();
+            }
+            self.raw(rm, kind, fl, body);
+        }
+        fn pad(&mut self) {
+            self.normal();
+            let o = self.at % DATA;
+            if o % 4096 != 0 {
+                let mut n = 4096 - o % 4096;
+                if n < 24 { n += 4096; }
+                self.raw(0, 0, 0, &vec![0; n as usize - 24]);
+            }
+            self.normal();
+        }
+        /// `false`: the process is gone (power loss, kill or failed fsync).
+        fn fsync(&mut self) -> bool {
+            let fate = self.rng.below(12);
+            if fate == 1 { return false; } // killed: the cache survives
+            let some = fate == 0 || fate == 2; // power loss, failed fsync
+            let odds = 1 + self.rng.below(8);
+            let dirty: Vec<_> = std::mem::take(&mut self.dirty).into_iter().collect();
+            // Lose random sectors, all after a cut, or one segment's.
+            let how = self.rng.below(3);
+            let cut = self.rng.below(dirty.len() as u64 + 1);
+            let victim = dirty.get(cut as usize).map(|d| d.0);
+            for (k, (f, s)) in dirty.into_iter().enumerate() {
+                let keep = match how {
+                    0 => self.rng.below(9) < odds,
+                    1 => (k as u64) < cut,
+                    _ => Some(f) != victim,
+                };
+                if !some || keep {
+                    let r = s * 512..s * 512 + 512;
+                    let b = self.cache[f][r.clone()].to_vec();
+                    self.disk[f][r].copy_from_slice(&b);
+                }
+            }
+            if fate == 0 { self.cache.clone_from(&self.disk); }
+            !some
+        }
+        fn batch(&mut self) -> bool {
+            let mark = (self.at, self.written.len());
+            let mut first = 0;
+            for g in 0..1 + self.rng.below(4) {
+                self.normal();
+                // With 24 bytes left, begin a group with an empty record.
+                let at_24 = self.left() == 24;
+                let n = 1 + u64::from(at_24) + self.rng.below(4);
+                for k in 0..n {
+                    self.normal();
+                    let left = self.left();
+                    let want = [0, 8, 16, 24, 24, 24, 32][self.rng.below(7) as usize];
+                    let size = match self.rng.below(4) {
+                        _ if at_24 && k == 0 => 0,
+                        0 => 0,
+                        1 if left >= 24 + want && left - want <= 32768 => left - want - 24,
+                        1 | 2 => self.rng.below(32_700),
+                        _ => self.rng.below(600),
+                    };
+                    let fill = self.rng.below(256) as u8;
+                    self.record(9, 1, u16::from(k + 1 == n), &vec![fill; size as usize]);
+                }
+                if g == 0 { self.normal(); first = self.at; }
+            }
+            self.pad();
+            if !self.fsync() { return false; }
+            self.durable = self.at;
+            self.acked = self.written.len();
+            if self.rng.below(5) == 0 { // a checkpoint whose record was group 0
+                (self.redo, self.minimum) = (mark.0, first);
+                self.written.drain(..mark.1);
+                self.acked -= mark.1;
+            }
+            true
+        }
+        fn open(&mut self) -> bool {
+            let mut s = LogScanner::new(LOG, Lsn::new(self.redo), Lsn::new(self.minimum));
+            let mut got = vec![];
+            for n in s.next_segment()..=self.cache.len() as u64 {
+                s.segment(n, &self.cache[n as usize - 1], &mut |r| got.push(r.bytes().to_vec()))
+                    .expect("healthy log");
+            }
+            let end = s.finish().expect("healthy log");
+            assert!(got.len() >= self.acked, "acknowledged records lost");
+            // The open record of an earlier opening may chain after the filler
+            // of the same 24 bytes: only the nonce differs.
+            let same = |(a, b): (&Vec<u8>, &Vec<u8>)| a == b || a[16..20] == [0, 1, 1, 0] && b[16..20] == a[16..20];
+            assert!(got.iter().zip(&self.written).all(same) && got.len() <= self.written.len(), "not a prefix");
+            assert!(got.last().is_none_or(|r| r[18] & 1 == 1), "half a group");
+            assert!(end.durable <= end.end);
+            self.written = got;
+            self.ends_at_24 += u32::from(DATA - end.end.get() % DATA == 24);
+            // Step 6.
+            let mut p = end.durable.get() / 512 * 512;
+            while p < end.end.get() {
+                let (f, o) = ((p / DATA) as usize - 1, (p % DATA) as usize + 4096);
+                self.dirty.insert((f, o / 512));
+                p += 512;
+            }
+            (self.at, self.durable, self.prev) = (end.end.get(), end.end.get(), end.prev_crc);
+            if !self.fsync() { return false; }
+            self.acked = self.written.len();
+            // Step 7.
+            let nonce = self.rng.below(u64::MAX);
+            if self.literal && self.left() == 24 {
+                self.raw(0, 0, 0, &[]);
+                self.durable = self.at; // "durable_back is 0"
+            }
+            self.record(0, 1, 1, &nonce.to_le_bytes());
+            self.pad();
+            if !self.fsync() { return false; }
+            self.durable = self.at;
+            self.acked = self.written.len();
+            true
+        }
+    }
+
+    fn many_crashes(literal: bool) {
+        let (mut opens, mut at24) = (0u32, 0);
+        for seed in 0..5000 {
+            let mut s = Sim::new(seed);
+            s.literal = literal;
+            for _ in 0..12 {
+                opens += 1;
+                if s.open() { while s.batch() {} }
+            }
+            at24 += s.ends_at_24;
+        }
+        println!("{opens} openings, {at24} with 24 bytes left");
+        assert!(at24 > 0);
+    }
+
+    #[test]
+    fn lens_a_many_crashes() { many_crashes(false); }
+
+    #[test]
+    fn lens_a_many_crashes_with_durable_back_0() { many_crashes(true); }
 }
```

For the 100,000-seed runs I changed `0..5000` to `0..100_000`.

## 5. Limits

- **Rule 1 was not followed completely.**
  - My first command included `git log --oneline` and showed the subject lines of five commits. I saw no commit bodies or diffs, and the findings do not rely on them.
  - A search in the design document also displayed the table row P1-A14, which the brief does not list.
  - I did not open `docs/review/reports/` or `docs/review/audits/`.
- **Not run:** the Linux/Docker tests, the fuzzer, clippy and the coverage gate. Everything ran on macOS, arm64.
- **Not covered by the simulator:**
  - crashes while segments are created, renamed or removed; it treats new segments as durable at once
  - torn writes inside a 512-byte sector
  - bit rot and misdirected writes, which I covered only by code trace and the F1 tests
  - sectors that become unreadable while a block is rewritten in step 7
- **Model sharing:** the F1, F2 and F3 tests use the author's `testlog.rs`. I checked it against the specification and found no defect. The simulator uses its own writer but shares the crate's CRC32C function; the Python check covers that only for the test vector.
- **Writer and opener:** they do not exist yet, so Q3, Q4 and Q11 are judged against the specification's rules.
- The checkout is clean; all test and mutation changes are reverted.
