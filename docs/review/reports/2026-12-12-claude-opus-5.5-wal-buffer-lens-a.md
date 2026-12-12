# S4 review, lens A: log buffer, credit and format additions

- **Reviewed commit:** `b90e883`, in its own worktree, started with the prompt and nothing else

## 1. Verdict: `reject`

The brief makes a "yes" to question 6 and a "no" to question 8 blocking, and I have a failing test for each.

- **F1** (Q6) is a real liveness defect, also at the production sizes (64 MiB segments, 16 MiB buffer). It has a small fix.
- **F2** (Q8) is one block short, and only at the smallest, test-only segment size.

**Neither defect touches durability.** On my own lens (Q1 to Q5 and Q9) I found no wrong byte, claim, link or checkpoint anchor, and no over-granted space.

## 2. Findings

### F1. A request can be refused with `53100` although no creation was attempted since it arrived (medium; blocking by Q6)

**Location:** `crates/wal/src/credit.rs:132-134`, `:202`, `:312`

**Scenario**
1. A spare segment cannot be created, so `full = true` (`:300`). Headroom *H* is still above `floor()`, for tens of MiB with 64 MiB segments.
2. Someone frees the disk. Nothing tells the log. `request` clears `full` only if `headroom < floor` (`:132`), and `wants_segment` is false while `full` is set (`:312`). So no attempt is made.
3. Operation A is granted. Operation B arrives while *H* ≥ floor and waits for the *buffer*, not for the disk.
4. A's group is placed, *H* drops below the floor, and the required `settle` takes `!enough_log && full` (`:202`). B, and everything queued behind it, gets `DiskFull`.

P1-A17 (`05-phase-1-decisions.md:669-670`) says the mark is cleared "by the next request, which causes one new attempt". The code adds a headroom condition to that.

**Impact:** a burst of false "no space left" errors under load. Nothing is lost, and a retry works.

**Evidence:** `rva_a_request_is_not_refused_without_an_attempt` fails on the unchanged code at 1 MiB / 1 MiB and at 64 MiB / 16 MiB: "attempts since it came: 0", with room for 100 segments.

**Suggested fix** (tried, then reverted): remember `failed_at = self.next` in `creation_failed`. In `settle`, if the head does not fit, log space is short and `head.ticket.0 > failed_at`, clear `full` and keep waiting. With this the F1 test and all existing credit tests pass. Each failed attempt covers every ticket issued so far, so attempts stay bounded.

### F2. A new 128 KiB-segment log has room for 24 openings, not 25 (low; blocking only by the letter of Q8)

**Location:** `credit.rs:21`, `:113-115`; `crates/wal/src/segment.rs:66`

**Scenario:** the disk fills before segment 2 exists. The first ordinary request is refused, but *H* never reached `L + V`, so the 128 KiB reserve was never set aside. Segment 1 has 126,976 bytes of data. The creation's open record takes 4,096 and two checkpoints take 24,576, which leaves 98,304 bytes, or 24 blocks.

**Evidence:** `rva_the_reserve_exists_in_a_new_log`. Of 128, 132, 160, 164 and 1024 KiB, each with room for 0 to 7 more segments, only "128 KiB, room 0" fails. If the creation's open record counts as one of the 25, the claim holds exactly.

**Suggested fix:** state the exception in P1-A17, or raise the minimum segment size by one block.

### F3. `Group::append` works on a checkpoint group (low)

**Location:** `buffer.rs:57-64`, `:81-92`

`Group::checkpoint` returns an ordinary `Group` with a limit of 8,216 bytes. With a short body, `append` then succeeds. The reader accepts the result, but as **two** atomic groups, because the checkpoint already carries `GROUP_END`. So what looks like one group is not atomic.

**Evidence:** a temporary probe returned `Ok(1)`, and the reader saw `rm 0 group_end true`, then `rm 9 group_end true`.

**Suggested fix:** set the checkpoint group's limit to its own length, or refuse `append` there.

### F4. Arithmetic panics at extreme parameters (low)

**Location:** `credit.rs:30`, `:114`

`request(usize::MAX, _)` panics with an overflow instead of returning `TooLarge`. `Credit::new(_, u64::MAX)` is accepted, and the first `request` then panics in `floor()`. Both were confirmed by temporary probes. `overflow-checks = true` in the release profile (`Cargo.toml`) prevents a silent wrap, which would otherwise grant a tiny charge.

**Suggested fix:** saturating addition in `charge`, and an upper bound in `new`.

## 3. Answers

- **Q1: yes.** Fillers and padding `buffer.rs:220-223`, `:283-291`; unused bytes zeroed `:300-307`; group end `:214`; chain and claims `:376-394`. Byte-equal to my own writer.
- **Q2: yes**, every record claims exactly what is durable. No order gives a high claim, a wrong link or a block written twice: `cut` takes `prev_crc`, so a second batch cannot be cut (`:240`); the claim is fixed at the cut (`:252`); the next start is the batch's end (`:247`, `:271`).
- **Q3: no.** Every record passes the reader's own `check` (`:99-103`), and `rm` 0 is refused (`:82`). A record that does not fit gets a filler of 32 to 32,760 bytes first (`:220-223`). See F3 for a misuse that still reads as valid.
- **Q4: yes.** The end is normalized and the checksum is the record's own (`:381-389`). `place` returns the same end (`:226`).
- **Q5: yes.** Derivation:
  - Placing moves `cut_end` by at most *n* + 4,112 plus one waste below 32 KiB per segment left. `headroom` already deducts that waste (`credit.rs:35-53`).
  - So *H* minus outstanding charges never falls when a group is placed, and cutting does not move `cut_end` (`buffer.rs:192-195`).
  - Ordinary grants need *H* ≥ *L* + *V* with all charges at most *L* (`credit.rs:199-201`). Checkpoint grants need *H* ≥ outstanding + charge (`:184`).
  - *H* = 0 for a missing segment hides no deficit, because that state is reached only at the segment's first byte.
- **Q6: yes (defect).** None at all: F1. I found no endless waiting and no endless attempts: below the floor `wants_segment` is always true unless `full` (`:310-313`), and each failure sets `full` (`:300`).
- **Q7: no.** A cancelled grant is released (`:256-265`). A failed reservation leaves `outstanding` unchanged (`:224-226`). A double return panics (`:272`).
- **Q8: no.** F2, only at 128 KiB in a log that never got a second segment. Once an ordinary request was granted, *H* minus charges is at least 131,072, and 2 × 12,328 + 25 × 4,096 = 127,056 fits.
- **Q9: yes.** Claims of an incomplete group are not merged until it completes (`scan.rs:280-300`), and the claim is at most the record's start. In my test it equals the true durable position at the last cut. It can be lower than the highest claim read, which only makes the opener rewrite more.
- **Q10: yes, it can overflow** (F4). No endless loop: `place` and `stamp_next` advance by at least 24 bytes, and `settle` pops or breaks (`credit.rs:200-214`). The panics at `buffer.rs:104`, `:160`, `:213`, `:270`, `record.rs:205` and `credit.rs:273` are justified by C4. The one at `:248` (outcome fetched twice) guards a caller error. The two in F4 are not justified.
- **Q11: yes.** Codes at `error.rs:88-102`. `DiskFull` comes only from `settle`, before any grant (`credit.rs:194`, `:211`), so nothing was changed. In F1 its text is untrue.

**Duty for step 3b-3:** the list of when to call `settle` (`credit.rs:165-167`) omits `cancel`. Cancelling the head can make the next request grantable, so `cancel` belongs there.

## 4. Tests

Each mutation was reverted after its run.

| Test | Unchanged code | Mutation | Result with the mutation |
| --- | --- | --- | --- |
| `rva_bytes_follow_the_specification`: own writer and bitwise CRC32C, 4 segment sizes, any interleaving, then read from every checkpoint | `ok. 1 passed`, exit 0 (also 4,000 cases) | `n + BLOCK` → `n + 2 * BLOCK` (`buffer.rs:288`) | `left: 139264, right: 135168`, exit 101 |
| same | | unused bytes resized with 1 (`:306`) | `bytes differ`, exit 101 |
| same | | claim + 8 (`:252`) | `a record at Lsn(126976) cannot claim Lsn(126984)`, exit 101 |
| same | | checkpoint `end: record.end()` (`:386`) | `left … Lsn(262136)`, `right … Lsn(262144)`, exit 101 |
| same | | `durable = end` (`scan.rs:299`) | `left: Lsn(131072), right: Lsn(126976)`, exit 101 |
| `rva_granted_space_exists`: 6 segment sizes, 4 limits, reopenings, reserve used up under held grants | `ok. 1 passed`, exit 0 (also 20,000 cases) | 32 KiB not deducted (`credit.rs:36`) | `overcommitted`, exit 101 |
| same | | checkpoint ignores `outstanding` (`:184`) | `overcommitted`, exit 101 |
| same | | padding not charged (`:30`) | `overcommitted`, exit 101 |
| `rva_a_request_is_not_refused_without_an_attempt` | **FAILED**: `1024 KiB: refused; attempts since it came: 0`, `left: 1 right: 0`, exit 101. With only the 64 MiB case: the same for `65536 KiB` | none needed; passes with the F1 fix | |
| `rva_the_reserve_exists_in_a_new_log` | **FAILED**: `128 KiB, room 0: openings`, `left: 24 right: 25`, exit 101 | none needed | |

- My first versions of the two property tests let four of these mutations survive. I strengthened them until each failed; the table shows the final versions.
- `cargo test -p columnite-wal -p columnitectl` passed (exit 0) before I added tests. With them, `columnite-wal` gives `74 passed; 2 failed; 1 ignored`; the two failures are F1 and F2.
- The tests are uncommitted in the checkout, and the same diff is at `/private/tmp/claude-501/s/926675888846/scratchpad/rva-out/tests.diff`.

```diff
diff --git a/crates/wal/src/buffer.rs b/crates/wal/src/buffer.rs
index 22ad0dd..0465075 100644
--- a/crates/wal/src/buffer.rs
+++ b/crates/wal/src/buffer.rs
@@ -769,4 +769,216 @@ mod tests {
             prop_assert!(scan(&model, TestLog::start(), model.position()).is_ok());
         }
     }
+
+    // ---- review A ----
+
+    /// CRC32C, bit by bit.
+    fn rva_crc(parts: &[&[u8]]) -> u32 {
+        let mut c = !0u32;
+        for b in parts.iter().copied().flatten() {
+            c ^= u32::from(*b);
+            for _ in 0..8 {
+                c = (c >> 1) ^ (0x82F6_3B78 & (c & 1).wrapping_neg());
+            }
+        }
+        !c
+    }
+
+    /// A writer made from `docs/format/wal.md` alone.
+    struct RvaWriter {
+        data: u64,
+        at: u64,
+        durable: u64,
+        prev: u32,
+        out: Vec<u8>,
+        first: u64,
+    }
+
+    impl RvaWriter {
+        fn left(&self) -> u64 {
+            self.data - self.at % self.data
+        }
+        fn raw(&mut self, rm: u8, kind: u8, flag: u8, body: &[u8], len: u64) -> u32 {
+            let mut r = vec![0u8; usize::try_from(len).unwrap()];
+            r[..4].copy_from_slice(&u32::try_from(len).unwrap().to_le_bytes());
+            r[8..12].copy_from_slice(&self.prev.to_le_bytes());
+            let back = u32::try_from((self.at - self.durable) / 8).unwrap();
+            r[12..16].copy_from_slice(&back.to_le_bytes());
+            r[16..19].copy_from_slice(&[rm, kind, flag]);
+            r[24..24 + body.len()].copy_from_slice(body);
+            let crc = rva_crc(&[
+                &LOG.cluster_id,
+                &1u64.to_le_bytes(),
+                &self.at.to_le_bytes(),
+                &r[..4],
+                &r[8..],
+            ]);
+            r[4..8].copy_from_slice(&crc.to_le_bytes());
+            self.out.extend_from_slice(&r);
+            self.at += len;
+            if self.left() < 32 {
+                self.at += self.left();
+            }
+            self.out
+                .resize(usize::try_from(self.at - self.first).unwrap(), 0);
+            self.prev = crc;
+            crc
+        }
+        fn record(&mut self, rm: u8, kind: u8, flag: u8, body: &[u8]) -> (u64, u32) {
+            let len = (24 + body.len() as u64).div_ceil(8) * 8;
+            if len > self.left() {
+                self.raw(0, 0, 0, &[], self.left());
+            }
+            let crc = self.raw(rm, kind, flag, body, len);
+            (self.at, crc)
+        }
+        fn flush(&mut self) {
+            // Segment data starts at a block boundary of the file.
+            let used = self.at % self.data % 4096;
+            if used != 0 {
+                let gap = 4096 - used;
+                self.raw(0, 0, 0, &[], if gap < 24 { gap + 4096 } else { gap });
+            }
+            self.durable = self.at;
+        }
+    }
+
+    proptest! {
+        #![proptest_config(ProptestConfig::with_cases(150))]
+
+        /// Byte equality with a writer made from the specification, for
+        /// several segment sizes, sizes that aim at block and segment ends,
+        /// and any interleaving of place, cut, pieces and complete. Then the
+        /// reader accepts the log from a checkpoint's R on.
+        #[test]
+        fn rva_bytes_follow_the_specification(
+            size in prop_oneof![Just(128u32 << 10), Just(132 << 10), Just((1 << 20) + 4096), Just((1 << 20) + 8192)],
+            steps in proptest::collection::vec((0u8..12, 0usize..6, 0usize..=32_744), 1..70),
+        ) {
+            let log = LogId { geometry: Geometry::new(size).unwrap(), ..LOG };
+            let first = log.geometry.segment_start(1).unwrap();
+            let data = log.geometry.data_len();
+            let mut buffer = LogBuffer::new(&log, first, 0);
+            let mut spec = RvaWriter {
+                data, at: first.get(), durable: first.get(), prev: 0, out: Vec::new(), first: first.get(),
+            };
+            let mut disk: Vec<u8> = Vec::new();
+            let mut batch: Option<Batch> = None;
+            let mut last_cut = first;
+            // The specification's writer runs a batch at its cut.
+            let mut pending: Vec<Vec<(u8, Vec<u8>)>> = Vec::new();
+            let mut ends: Vec<Lsn> = Vec::new();
+            let mut anchors: Vec<(Lsn, CheckpointEnd)> = Vec::new();
+            let mut redos: Vec<Lsn> = Vec::new();
+            let mut want: Vec<CheckpointEnd> = Vec::new();
+            let mut tail = steps.clone();
+            tail.extend([(9, 0, 0), (8, 0, 0), (9, 0, 0)]);
+            for (what, many, n) in tail {
+                match what {
+                    0..=5 => {
+                        let mut g = Group::new(usize::MAX);
+                        let mut bodies = Vec::new();
+                        for k in 0..=many % 4 {
+                            // Aim: leave 0 to 40 bytes before a block's or a segment's end.
+                            let pos = buffer.position().get() % data;
+                            let gap = if what < 2 { 4096 - pos % 4096 } else { data - pos };
+                            let aim = usize::try_from(gap).unwrap().checked_sub(24 + n % 6 * 8);
+                            let len = match aim {
+                                Some(a) if what < 4 && k == 0 && a <= 32_744 => a,
+                                // Leave room for a checkpoint that ends there.
+                                Some(a) if what == 4 && k == 0 && (8000..39_000).contains(&a) => a - 7000,
+                                _ if what == 5 => n,
+                                _ => n % 300,
+                            };
+                            let body = vec![0xA0 | what; len];
+                            g.append(&HEADER, &body).unwrap();
+                            bodies.push((1u8, body));
+                        }
+                        ends.extend(buffer.place(g));
+                        pending.push(bodies);
+                    }
+                    6 | 7 => {
+                        redos.push(buffer.position());
+                        let left = usize::try_from(data - buffer.position().get() % data).unwrap();
+                        let aim = left.checked_sub(24 + many * 8);
+                        let body = vec![0xCC; aim.filter(|a| *a <= 8192).unwrap_or(n % 8193)];
+                        ends.extend(buffer.place(Group::checkpoint(&body).unwrap()));
+                        pending.push(vec![(2, body)]);
+                    }
+                    8 | 10 => {
+                        let flying = batch.is_some();
+                        if let Some(b) = buffer.cut() {
+                            prop_assert!(!flying);
+                            last_cut = buffer.durable();
+                            batch = Some(b);
+                            for g in pending.drain(..) {
+                                let last = g.len() - 1;
+                                for (i, (kind, body)) in g.iter().enumerate() {
+                                    let rm = if *kind == 2 { 0 } else { 9 };
+                                    let (end, crc) = spec.record(rm, *kind, u8::from(i == last), body);
+                                    prop_assert_eq!(ends.remove(0).get(), end);
+                                    if *kind == 2 {
+                                        want.push(CheckpointEnd { end: Lsn::new(end), crc });
+                                    }
+                                }
+                            }
+                            spec.flush();
+                        }
+                    }
+                    _ => {
+                        if let Some(b) = &mut batch {
+                            if let Some(p) = b.next_piece() {
+                                let at = (p.segment - 1) * data + p.offset - 4096;
+                                prop_assert_eq!(at, disk.len() as u64, "a gap or a block written twice");
+                                disk.extend_from_slice(p.bytes);
+                                if what == 11 { continue; }
+                            }
+                            while let Some(p) = b.next_piece() {
+                                let at = (p.segment - 1) * data + p.offset - 4096;
+                                prop_assert_eq!(at, disk.len() as u64);
+                                disk.extend_from_slice(p.bytes);
+                            }
+                            let found = buffer.complete(batch.take().unwrap());
+                            prop_assert_eq!(&found, &want);
+                            want.clear();
+                            for f in found { anchors.push((redos.remove(0), f)); }
+                            prop_assert_eq!(buffer.durable().get(), spec.durable);
+                            prop_assert!(disk == spec.out, "bytes differ");
+                        }
+                    }
+                }
+            }
+            prop_assert_eq!(disk.len(), spec.out.len());
+            prop_assert_eq!(buffer.durable(), buffer.position());
+            if disk.is_empty() { return Ok(()); }
+            // Every checkpoint is an anchor that the reader accepts.
+            let data = usize::try_from(data).unwrap();
+            let files: Vec<Vec<u8>> = disk.chunks(data).enumerate().map(|(i, c)| {
+                let mut f = crate::segment::SegmentHeader::new(log, i as u64 + 1).unwrap().encode();
+                f.extend_from_slice(c);
+                f.resize(size as usize, 0);
+                f
+            }).collect();
+            let all = anchors.iter().map(|(redo, e)| crate::scan::Anchor { redo: *redo, end: e.end, crc: e.crc })
+                .chain([crate::scan::Anchor::new_log(first)]);
+            for anchor in all {
+                let mut s = crate::scan::LogScanner::new(log, anchor).unwrap();
+                let mut before = s.progress();
+                while let Some(f) = usize::try_from(s.next_segment() - 1).ok().and_then(|i| files.get(i)) {
+                    s.segment(s.next_segment(), f, &mut |_| {}).unwrap();
+                    let now = s.progress();
+                    prop_assert!(now.end >= before.end && now.durable >= before.durable);
+                    prop_assert!(now.durable <= now.end);
+                    before = now;
+                }
+                let end = s.finish().unwrap();
+                prop_assert_eq!(end.end, buffer.durable());
+                prop_assert_eq!((before.end, before.prev_crc, before.durable.max(anchor.end)),
+                                (end.end, end.prev_crc, end.durable));
+                prop_assert_eq!(end.prev_crc, spec.prev);
+                // Exactly what was durable when the last batch was cut.
+                prop_assert_eq!(end.durable, last_cut.max(anchor.end));
+            }
+        }
+    }
 }
diff --git a/crates/wal/src/credit.rs b/crates/wal/src/credit.rs
index 86b687a..bbf2503 100644
--- a/crates/wal/src/credit.rs
+++ b/crates/wal/src/credit.rs
@@ -787,4 +787,295 @@ mod tests {
             prop_assert_eq!(m.credit.outstanding(), 0);
         }
     }
+
+    // ---- review A ----
+
+    /// A disk whose room changes for reasons outside the log.
+    struct RvaModel {
+        g: Geometry,
+        limit: u64,
+        credit: Credit,
+        buffer: LogBuffer,
+        batch: Option<Batch>,
+        ready: u64,
+        room: u64,
+        waiting: Vec<(Ticket, usize)>,
+        granted: Vec<(u64, usize)>,
+        refused: usize,
+        /// Failed attempts to create a segment.
+        failed: usize,
+    }
+
+    impl RvaModel {
+        fn new(g: Geometry, limit: u64, room: u64) -> Self {
+            let log = crate::segment::LogId { geometry: g, ..LOG };
+            Self {
+                g,
+                limit,
+                credit: Credit::new(g, limit),
+                buffer: LogBuffer::new(&log, g.segment_start(1).unwrap(), 0),
+                batch: None,
+                ready: 1,
+                room,
+                waiting: Vec::new(),
+                granted: Vec::new(),
+                refused: 0,
+                failed: 0,
+            }
+        }
+        fn headroom(&self) -> u64 {
+            headroom(self.g, self.buffer.cut_end(), self.ready)
+        }
+        fn settle(&mut self) {
+            let space = Space {
+                headroom: self.headroom(),
+                undurable: self.buffer.undurable(),
+            };
+            settle(&mut self.credit, space);
+            for (t, n) in std::mem::take(&mut self.waiting) {
+                match poll(&mut self.credit, t) {
+                    Poll::Ready(Ok(c)) => self.granted.push((c, n)),
+                    Poll::Ready(Err(_)) => self.refused += 1,
+                    Poll::Pending => self.waiting.push((t, n)),
+                }
+            }
+            assert!(self.headroom() >= self.credit.outstanding(), "overcommitted");
+        }
+        fn request(&mut self, n: usize) {
+            let h = self.headroom();
+            let t = if n == CHECKPOINT_BYTES {
+                self.credit.request_checkpoint(h)
+            } else {
+                self.credit.request(n, h).unwrap()
+            };
+            self.waiting.push((t, n));
+            self.settle();
+        }
+        /// Records that waste as much as possible at a segment's end.
+        fn place(&mut self, i: usize, mut seed: u64) {
+            if self.granted.is_empty() {
+                return;
+            }
+            let (c, n) = self.granted.swap_remove(i % self.granted.len());
+            if n == CHECKPOINT_BYTES {
+                self.buffer
+                    .place(Group::checkpoint(&[1; MAX_CHECKPOINT]).unwrap());
+            } else if n >= RECORD_HEADER {
+                let header = RecordHeader {
+                    rm: 1,
+                    ..RecordHeader::OPEN
+                };
+                let mut group = Group::new(n);
+                let mut left = n & !7;
+                while left >= RECORD_HEADER {
+                    let most = left.min(MAX_RECORD) - RECORD_HEADER;
+                    let body = if seed & 3 == 0 {
+                        usize::try_from(seed >> 8).unwrap() % (most + 1)
+                    } else {
+                        most
+                    };
+                    seed = seed.rotate_right(7);
+                    let before = left;
+                    group.append(&header, &vec![1; body]).unwrap();
+                    left = before - header.record_len(body).unwrap();
+                }
+                self.buffer.place(group);
+            }
+            self.credit.release(c);
+            self.settle();
+        }
+        fn cut(&mut self) {
+            if self.batch.is_none() {
+                self.batch = self.buffer.cut();
+            }
+            self.settle();
+        }
+        fn write(&mut self) {
+            if let Some(mut b) = self.batch.take() {
+                while let Some(p) = b.next_piece() {
+                    assert!(p.segment <= self.ready, "segment {} is missing", p.segment);
+                }
+                self.buffer.complete(b);
+            }
+            self.settle();
+        }
+        fn create(&mut self) -> bool {
+            let wants = self
+                .credit
+                .wants_segment(self.buffer.cut_end(), self.ready);
+            if wants && self.room > 0 {
+                self.room -= 1;
+                self.ready += 1;
+            } else if wants {
+                self.failed += 1;
+                self.credit.creation_failed();
+            }
+            self.settle();
+            wants
+        }
+        /// The process dies; the log ends at `at`, and an open record and its
+        /// padding are written there without credit.
+        fn reopen(&mut self) -> bool {
+            let log = crate::segment::LogId {
+                geometry: self.g,
+                ..LOG
+            };
+            let (segment, offset) = self.g.locate(self.buffer.position());
+            if segment > self.ready {
+                return false;
+            }
+            let end = offset + 32;
+            let gap = end.next_multiple_of(4096) - end;
+            let end = end + gap + if gap > 0 && gap < 24 { 4096 } else { 0 };
+            let start = self.g.segment_start(segment).unwrap().get();
+            let at = self.g.normalize(Lsn::new(start + end as u64 - 4096));
+            self.buffer = LogBuffer::new(&log, at, 0);
+            self.credit = Credit::new(self.g, self.limit);
+            self.batch = None;
+            self.waiting.clear();
+            self.granted.clear();
+            self.settle();
+            true
+        }
+        fn drain(&mut self) {
+            loop {
+                let moved =
+                    self.create() || !self.granted.is_empty() || self.buffer.undurable() > 0;
+                self.place(0, u64::MAX);
+                self.write();
+                self.cut();
+                if !moved {
+                    return;
+                }
+            }
+        }
+    }
+
+    fn rva_geometry(kib: u32) -> Geometry {
+        Geometry::new(kib << 10).unwrap()
+    }
+
+    proptest! {
+        #![proptest_config(ProptestConfig::with_cases(300))]
+
+        #[test]
+        fn rva_granted_space_exists(
+            kib in prop_oneof![Just(128u32), Just(132), Just(160), Just(256), Just(1024), Just(3072)],
+            limit in prop_oneof![Just(64u64 << 10), Just((64 << 10) + 1), Just(200 << 10), Just(1 << 20)],
+            room in 0u64..40,
+            steps in proptest::collection::vec((0u8..24, any::<u64>()), 1..100),
+            hold in any::<u8>(),
+        ) {
+            let mut m = RvaModel::new(rva_geometry(kib), limit, room);
+            let most = usize::try_from(limit).unwrap() - MAX_PADDING;
+            for (what, n) in steps {
+                let i = usize::try_from(n % 1_000_003).unwrap();
+                match what {
+                    0..=5 => m.request(match i % (most + 1) { CHECKPOINT_BYTES => 1, k => k }),
+                    6 => m.request(most),
+                    7..=12 => m.place(i, n),
+                    13..=15 => m.cut(),
+                    16 | 17 => m.write(),
+                    18..=20 => { m.create(); }
+                    21 => if !m.waiting.iter().any(|w| w.1 == CHECKPOINT_BYTES) { m.request(CHECKPOINT_BYTES) },
+                    22 => if n % 8 == 0 { m.reopen(); },
+                    _ => if let Some(&(t, _)) = m.waiting.get(i % m.waiting.len().max(1)) {
+                        m.waiting.retain(|w| w.0 != t);
+                        m.credit.cancel(t);
+                        m.settle();
+                    },
+                }
+            }
+            // The disk is full. Use everything down to the floor, keep the last
+            // grants, and let checkpoints use up the reserve under them.
+            m.room = 0;
+            m.drain();
+            m.refused = 0;
+            let part = most / (1 + usize::from(hold % 4));
+            while m.refused == 0 {
+                for _ in 0..=hold % 4 {
+                    m.request(part - part % 8);
+                }
+                m.create();
+                if m.headroom() >= m.credit.floor() + limit {
+                    m.drain();
+                    continue;
+                }
+                let held = std::mem::take(&mut m.granted);
+                loop {
+                    m.request(CHECKPOINT_BYTES);
+                    m.create();
+                    if m.granted.is_empty() {
+                        break;
+                    }
+                    m.place(0, 1);
+                    m.cut();
+                    m.write();
+                }
+                m.granted = held;
+                while !m.granted.is_empty() {
+                    m.place(0, if hold & 64 == 0 { u64::MAX } else { u64::from(hold) << 5 });
+                    m.cut();
+                    m.write();
+                }
+                break;
+            }
+            m.drain();
+            prop_assert_eq!((m.waiting.len(), m.credit.outstanding()), (0, 0));
+        }
+    }
+
+    /// Question 6: a spare could not be created, but there was plenty of
+    /// headroom. Then the disk gets room. A request that comes after that
+    /// must not be refused without an attempt.
+    #[test]
+    fn rva_a_request_is_not_refused_without_an_attempt() {
+        for (kib, limit, room) in [(1024, 1 << 20, 2), (64 << 10, 16 << 20, 1)] {
+            let big = limit / 10 * 6;
+            let mut m = RvaModel::new(rva_geometry(kib), limit as u64, room);
+            let floor = m.credit.floor();
+            while m.failed == 0 || m.headroom() >= floor + limit as u64 / 5 {
+                m.request(30_000);
+                m.place(0, 1);
+                m.cut();
+                m.write();
+                m.create();
+            }
+            m.drain();
+            assert!(m.headroom() >= floor && m.refused == 0 && m.failed == 1);
+            m.room = 100; // somebody frees the disk
+            m.request(big);
+            m.request(big); // waits for the buffer, not for the disk
+            assert_eq!((m.granted.len(), m.waiting.len()), (1, 1));
+            m.drain();
+            assert_eq!(
+                m.refused, 0,
+                "{kib} KiB: refused; attempts since it came: {}",
+                100 - m.room + m.failed as u64 - 1
+            );
+        }
+    }
+
+    /// Question 8: after ordinary requests are refused, two checkpoints and
+    /// 25 openings must fit, also in a log that never got a second segment.
+    #[test]
+    fn rva_the_reserve_exists_in_a_new_log() {
+        for kib in [1024, 164, 160, 132, 128] {
+            for room in 0..8 {
+                let mut m = RvaModel::new(rva_geometry(kib), MIN_LIMIT, room);
+                assert!(m.reopen(), "the creation's open record");
+                while m.refused == 0 {
+                    m.request(5000);
+                    m.drain();
+                }
+                for _ in 0..2 {
+                    m.request(CHECKPOINT_BYTES);
+                    m.drain();
+                }
+                assert_eq!(m.refused, 1, "{kib} KiB, room {room}: no checkpoint");
+                let opened = (0..25).take_while(|_| m.reopen()).count();
+                assert_eq!(opened, 25, "{kib} KiB, room {room}: openings");
+            }
+        }
+    }
 }
```

## 5. Limits

- **Rule 1 was broken once, by accident.** My first command ran `git log --oneline` together with reading the prompt, before I had seen the rule. It showed five commit subject lines: the brief, "add the log buffer and the credit for log space", "add the checkpoint record kind and the reader's progress", a WAL writer design / process kill simulation, and the page reserve. I saw no commit bodies or diffs of the author's commits, and opened neither `docs/review/reports/` nor `docs/review/audits/`. `git diff` was used only on my own tests. I do not think it influenced the findings, but the caller should decide whether it affects this review's validity.
- **Linux:** I ran the tests on macOS only, not the Docker command. This code does no I/O.
- **Size coverage:** the property tests cover segments up to 3 MiB and limits up to 1 MiB; 64 MiB / 16 MiB only in the F1 test. Sizes up to 1 GiB rest on the derivation in Q5.
- **Memory:** I did not check whether `reserve(undurable + 2 * outstanding)` covers the real `Vec` capacities, including growth, `spare` and uncharged segment-end fillers.
- **Callers do not exist yet.** The answers assume `settle` runs after every listed event, `place` and `release` happen in one synchronous step, and a cut batch is never dropped without stopping the log.
