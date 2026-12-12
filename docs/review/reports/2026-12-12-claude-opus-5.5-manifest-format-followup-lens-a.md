# S4 follow-up review: manifest format, lens A (damage and crashes)

- **Reviewer:** Claude Opus 5.5 (agent, fresh context)
- **Author model:** Claude Opus 5.5
- **Reviewed diff:** `627b247..06c37ac`

Scope: `git diff 627b247..06c37ac -- crates tools testing docs/design docs/format`, reviewed at `06c37ac`.

## 1. Verdict: `approve with findings`

I found no blocking defect. Every torn, lost, misdirected or foreign write I could build from whole 512-byte sectors gives either a whole copy or an unusable one, never a refused one. Removing the parity rule fixes the misdirected update: in a model of the P1-A18 rules, no single write fault plus a crash stops the next opening.

All findings are low severity. F1 and F2 concern the design text that the next pull request will implement.

## 2. Findings

**F1 (low, design, not blocking): a transient read error followed by a misdirected repair leaves two different copies with the same sequence, and opening is then refused for good.**
- Location: `docs/design/05-phase-1-decisions.md:857-861`, and "Both copies are made good".
- Scenario:
  1. `.a` holds copy 5 (anchor A5) and `.b` holds copy 4 (anchor A4).
  2. Reading `.a` fails twice with `EIO`, so `.a` is unusable and copy 4 is used.
  3. The repair writes "*n* + 1 with the same anchor", a second copy 5 holding A4, meant for `.a`. The device puts it on `.b`.
  4. Reading back finds the wrong bytes, so this opening fails.
  5. The next opening reads `.a` = 5/A5 and `.b` = 5/A4. The sequences are equal and the bytes differ, so it refuses. Yet `.a` is the acknowledged, intact, newest copy.
- Severity: it needs two independent faults, it stops safely, and no code implements it yet. But the sequence number is reused although an unreadable file may still hold it.
- Evidence: trace of the text. I did not run it as a test.
- Suggested fix: when the other copy is unusable because it *could not be read*, write *n* + 2. Alternatively, record the case as out of scope in P1-D12, and add it to the directed tests.

**F2 (low, documentation): the fault table promises more than the rules give for a foreign manifest.**
- Location: `05-phase-1-decisions.md:377` against `:857`.
- Scenario: two databases share one device. A manifest write of database B lands on `MANIFEST.b` of database A. That copy decodes as *valid*, which is right for a single copy. The pair then disagrees in cluster ID and opening is refused. The table lists "misdirected write … of one copy" as tolerated.
- Evidence: in `s4fa_foreign_sectors_and_word_tears` the whole foreign copy is accepted by `decode`. The refusal of the pair is a trace of line 857.
- Suggested fix: refusing is the safe choice, so say so in the table. The error should name both cluster IDs, so that the operator can move the foreign file away.

**F3 (nit, specification): the sequence row was corrected in P1-A18 but not in the format.**
- Location: `docs/format/manifest.md:33` says "one more with every update". `manifest.md:15` ("every new copy") and P1-A18 ("every write of a new copy") are right, because a repair at opening also raises the number.
- Suggested fix: use the P1-A18 wording. The doc comment of `Manifest::sequence` has the same wording.

**F4 (nit, tests): a failed assertion can now leave a helper process alive for up to 10 minutes.**
- Location: `crates/sys/src/uring/tests.rs:319` and `:2362`.
- Scenario: `the_lock_outlives_a_slow_fsync` panics at line 2362 ("the fsync was not slow") before `child.kill()`. The child now sleeps for 600 s, holding the lock on its test directory. Before this change it ended by itself with the deadlock report.
- The change itself is sound, and successful runs kill the child.
- Suggested fix: hold the child in a guard that kills it on drop.

**Observation, no action needed now:** `decode` accepts sequence `u64::MAX` (`manifest.rs:142`), after which no update can be numbered. Only a hostile file reaches this. `Manifests` should use a checked addition and return an error. A wrap to 0 would panic in `encode` (`manifest.rs:74`).

## 3. Answers (changed files only)

- **Q1: yes** — fields are written at `manifest.rs:83-99` and read at `manifest.rs:112-165`. My Python encoder, written from the table, gives the new vector (`3ce64aa0`, `39d2afcf`). Bytes 80..4092 are specified as zero and checked. It also confirms that the checksum at 4092 does not depend on the header.
- **Q2: no panic found; there is a read limit** — the length is checked before any access (`manifest.rs:113`, `:125`). `dump-manifest` reads at most 4097 bytes (`lib.rs:437`). `encode` now panics by design (`manifest.rs:74`), exactly when `decode` would refuse (tested), and no decoding path calls it. 4.9 million fuzz runs gave no crash.
- **Q3: no** — all non-zero fields lie in sector 0 and the checksum in sector 7. If a sector mixture passes the check at `manifest.rs:128`, it equals a whole copy. Tears finer than a sector rely on the CRC (2^-32 for an arbitrary mixture).
- **Q4: first part yes, second part no** — only length, magic and the two checksums are unusable (`manifest.rs:243`), and every later check refuses. The format is compared before the length (`manifest.rs:121-125`), so an older release refuses a newer format of any length. The new "Upgrading" rule (`manifest.md:60`) closes the case where only one copy is new.
- **Q5: yes** — 36 bytes are enough for `manifest.rs:113-124`. `manifest.md:52` freezes exactly those, and the names of the files are now fixed too.
- **Q6: yes** — the code of `is_possible` (`scan.rs:67`) and `LogScanner::new` (`scan.rs:154`) is unchanged in this diff, which only adds tests. Positions up to the largest LSN behave as specified. Whether the extraction changed the scanner earlier lies outside this diff; `scan.rs:155` uses the same predicate.
- **Q7: yes** — `file_name()` is gone and `dump_manifest` no longer receives a name. The specification forbids conclusions from the name (`manifest.md:16`). The model passes with swapped files and misdirected writes. Choosing between copies is not implemented yet, so this covers the rules, not engine code.
- **Q8: yes** — see `manifest.rs:256` and `:303-318`. Format 0 is `XX001` and now has a matching text (`manifest.rs:284`).
- **Q9: yes for one copy** — the independent encoder agrees. I found no contradiction that changes bytes, only the wording in F3. Choosing between two copies is explicitly left to P1-A18 (`manifest.md:96`).
- **Q10: yes** — identity, geometry, timeline and anchor are present, and P1-A18 takes everything else from the checkpoint record. Nothing in this diff has to change soon.

## 4. Tests

The unchanged code passes: `cargo test -p columnite-storage -p columnite-wal -p columnitectl`, exit 0 (13 + 146 + 29 unit tests, plus doc tests; 1 ignored).

With my three tests:

| Run | Last line | Exit |
| --- | --- | --- |
| macOS, `cargo test -p columnite-storage` | `test result: ok. 16 passed; 0 failed` | not captured (my `echo $?` followed a `grep`) |
| Linux, `docker/test.sh cargo nextest run -p columnite-storage -p columnitectl -p columnite-sys` | `192 tests run: 192 passed, 5 skipped` | 0 |
| Fuzz, `manifest`, 60 s | `Done 4902258 runs in 61 second(s)`, no crash | not captured (piped) |

**My tests**

| Test | What it tries | Mutation that made it fail | Output (each exit 101) |
| --- | --- | --- | --- |
| `s4fa_foreign_sectors_and_word_tears` | 4^8 sector mixtures of two own copies, another database's copy and a WAL segment header; 3^5 mixtures of 8-byte words | `verify(file, CRC_AT)` → `verify(header, HEADER_CRC_AT)` | `assertion left == right failed: mix 1`; `FAILED. 2 passed; 1 failed` |
| `s4fa_encode_panics_exactly_when_decode_refuses` | 845 combinations at the limits of the fields | `self.sequence != 0 &&` removed from `encode` | `left == right failed: … sequence: 0`; `FAILED. 2 passed; 1 failed` |
| same | same | the `is_possible` check removed from `encode` | `left == right failed: … redo: Lsn(0), end: Lsn(0)`; `FAILED. 0 passed; 1 failed` |
| `s4fa_one_fault_and_a_crash_never_stop_an_opening` | 23,040 runs of a model of P1-A18: one lost, misdirected, torn, or misdirected and torn write; a crash after any write; files swapped or not | `Self::Checksum { .. }` removed from `is_refused` | `a fault left a refused copy: checksum mismatch …`; `FAILED. 1 passed; 2 failed` |
| same | same | even sequences refused in `decode` | `a fault left a refused copy: impossible sequence number 0`; `FAILED. 0 passed; 1 failed` |

**The author's new tests can fail too** (each exit 101)

| Mutation | Failing tests |
| --- | --- |
| `segment_start(..).is_some()` removed from `is_possible` | `anchor_at_the_largest_lsn`, `anchors_at_last_possible_segment_end_and_largest_lsn`, `anchor_must_name_a_record` |
| `Some((0, MANIFEST_SIZE + 1))` → `None` | `dump_manifest_bounded_read_future_format_and_readonly` |
| the text for format 0 removed | `texts_and_hints` |

All mutations were run one at a time and reverted. Only my tests remain in the checkout, uncommitted.

```diff
diff --git a/crates/storage/src/manifest.rs b/crates/storage/src/manifest.rs
index 901413b..bf8d130 100644
--- a/crates/storage/src/manifest.rs
+++ b/crates/storage/src/manifest.rs
@@ -767,6 +767,237 @@ mod tests {
         ));
     }
 
+    /// Follow-up S4, lens A: sectors of two databases and of a WAL segment,
+    /// and a tear between any two 8-byte words that hold a field.
+    #[test]
+    fn s4fa_foreign_sectors_and_word_tears() {
+        let own = generations();
+        let mut foreign = own[1];
+        foreign.log.cluster_id = [0xC3; 16];
+        let wal = columnite_wal::segment::SegmentHeader::new(own[0].log, 1)
+            .unwrap()
+            .encode();
+        let whole = [own[0], own[2], foreign];
+        let mut sources: Vec<Vec<u8>> = whole.iter().map(Manifest::encode).collect();
+        sources.push(wal);
+        let mut b = vec![0; MANIFEST_SIZE];
+        let mut valid = 0;
+        for mix in 0..4usize.pow(8) {
+            for s in 0..8 {
+                let at = s * 512..(s + 1) * 512;
+                b[at.clone()].copy_from_slice(&sources[mix >> (2 * s) & 3][at]);
+            }
+            whole_or_unusable(&b, &whole, &format!("mix {mix}"));
+            valid += usize::from(Manifest::decode(&b).is_ok());
+        }
+        assert!(valid >= 3);
+        // Words: header CRC with C, sequence, redo, end, checksum.
+        let gens: Vec<Vec<u8>> = own.iter().map(Manifest::encode).collect();
+        for mix in 0..3usize.pow(5) {
+            let (mut b, mut rest) = (gens[0].clone(), mix);
+            for at in [32, 40, 64, 72, 4088] {
+                b[at..at + 8].copy_from_slice(&gens[rest % 3][at..at + 8]);
+                rest /= 3;
+            }
+            whole_or_unusable(&b, &own, &format!("words {mix}"));
+        }
+    }
+
+    /// Follow-up S4, lens A: `encode` panics exactly when `decode` refuses.
+    #[test]
+    fn s4fa_encode_panics_exactly_when_decode_refuses() {
+        let d = START;
+        let last = (u64::MAX / d) * d; // the end of the last possible segment
+        let at = [0, d - 32, d, d + 4, d + 8, 2 * d - 32, 2 * d - 24, 2 * d];
+        let top = [last - 40, last - 32, last - 8, last, u64::MAX];
+        let positions: Vec<u64> = at.into_iter().chain(top).collect();
+        let (mut good, mut bad) = (0, 0);
+        for &redo in &positions {
+            for &end in &positions {
+                for (crc, sequence, timeline) in
+                    [(0, 1, 1), (9, u64::MAX, 1), (0, 0, 1), (0, 2, 0), (0, 2, 2)]
+                {
+                    let mut m = sample();
+                    (m.sequence, m.log.timeline) = (sequence, timeline);
+                    m.anchor = Anchor {
+                        redo: Lsn::new(redo),
+                        end: Lsn::new(end),
+                        crc,
+                    };
+                    let decoded = Manifest::decode(&m.encode_unchecked());
+                    let encoded = std::panic::catch_unwind(|| m.encode());
+                    assert_eq!(decoded.is_ok(), encoded.is_ok(), "{m:?}: {decoded:?}");
+                    if let Ok(read) = decoded {
+                        assert_eq!(read, m);
+                        good += 1;
+                    } else {
+                        assert!(decoded.unwrap_err().is_refused());
+                        bad += 1;
+                    }
+                }
+            }
+        }
+        assert!(good > 20 && bad > 20, "{good} {bad}");
+    }
+
+    #[derive(Clone, Copy, Debug, PartialEq)]
+    enum Fault {
+        None,
+        Lost,
+        Misdirected,
+        Torn,
+        /// Lands on the other file and is torn there.
+        MisdirectedTorn,
+    }
+
+    /// The two files and the rules of P1-A18, with one fault in one write and
+    /// a crash after any write.
+    struct Model {
+        files: [Vec<u8>; 2],
+        /// The copy in use, and its file.
+        used: (Manifest, usize),
+        /// Log below this is removed.
+        floor: u64,
+        acked: u64,
+        writes: usize,
+        fault: (usize, Fault),
+        crash_after: usize,
+    }
+
+    impl Model {
+        /// `None`: the process is gone.
+        fn write(&mut self, to: usize, m: &Manifest) -> Option<()> {
+            let hit = self.writes == self.fault.0;
+            let fault = if hit { self.fault.1 } else { Fault::None };
+            self.writes += 1;
+            let new = m.encode();
+            match fault {
+                Fault::None => self.files[to] = new,
+                Fault::Lost => {}
+                Fault::Misdirected => self.files[1 - to] = new,
+                Fault::Torn => self.files[to][..512].copy_from_slice(&new[..512]),
+                Fault::MisdirectedTorn => {
+                    self.files[1 - to][..512].copy_from_slice(&new[..512]);
+                }
+            }
+            let gone = matches!(fault, Fault::Torn | Fault::MisdirectedTorn)
+                || self.writes > self.crash_after;
+            (!gone).then_some(())
+        }
+
+        fn open(&mut self) -> Option<()> {
+            let copies = [0, 1].map(|i| match Manifest::decode(&self.files[i]) {
+                Ok(m) => Some(m),
+                Err(e) => {
+                    assert!(!e.is_refused(), "a fault left a refused copy: {e}");
+                    None
+                }
+            });
+            let at = match copies {
+                [Some(a), Some(b)] => {
+                    assert!(a.sequence != b.sequence || a == b, "{a:?} {b:?}");
+                    usize::from(b.sequence > a.sequence)
+                }
+                [Some(_), None] => 0,
+                [None, Some(_)] => 1,
+                [None, None] => panic!("both copies are gone"),
+            };
+            let m = copies[at].unwrap();
+            assert!(m.anchor.redo.get() >= self.floor, "log of {m:?} is gone");
+            let other = copies[1 - at].filter(|o| {
+                assert!(o.anchor.redo <= m.anchor.redo);
+                o.sequence + 1 == m.sequence && o.anchor.redo.get() >= self.floor
+            });
+            self.used = (m, at);
+            if other.is_some() {
+                self.write(at, &m)
+            } else {
+                let next = Manifest {
+                    sequence: m.sequence + 1,
+                    ..m
+                };
+                self.write(1 - at, &next)?;
+                // Read back; opening fails if it is wrong.
+                (self.files[1 - at] == next.encode()).then_some(())?;
+                self.used = (next, 1 - at);
+                Some(())
+            }
+        }
+
+        fn update(&mut self) -> Option<()> {
+            let (m, at) = self.used;
+            if self.files[at] != m.encode() {
+                self.write(at, &m)?;
+                (self.files[at] == m.encode()).then_some(())?;
+            }
+            let mut next = m;
+            next.sequence += 1;
+            next.anchor.redo = Lsn::new(m.anchor.redo.get() + 64);
+            next.anchor.end = Lsn::new(next.anchor.redo.get() + 32);
+            next.anchor.crc = u32::try_from(next.sequence).unwrap() * 0x0101_0101;
+            self.write(1 - at, &next)?;
+            self.used = (next, 1 - at);
+            self.acked = next.anchor.redo.get();
+            self.floor = self.floor.max(m.anchor.redo.get());
+            Some(())
+        }
+    }
+
+    /// Follow-up S4, lens A: no single lost, torn or misdirected write (nor
+    /// one that is both), with a crash after any write and the files swapped
+    /// or not, leaves a refused copy, two copies that contradict each other,
+    /// or a choice whose log was removed.
+    #[test]
+    fn s4fa_one_fault_and_a_crash_never_stop_an_opening() {
+        use Fault::{Lost, Misdirected, MisdirectedTorn, None as No, Torn};
+        let mut runs = 0;
+        for kind in [No, Lost, Misdirected, Torn, MisdirectedTorn] {
+            for hit in 0..8 {
+                for crash_after in 0..9 {
+                    for ops in 0..1u32 << 5 {
+                        for swap in [false, true] {
+                            let mut first = sample();
+                            first.sequence = 1;
+                            let mut second = first;
+                            second.sequence = 2;
+                            let mut s = Model {
+                                files: [first.encode(), second.encode()],
+                                used: (second, 1),
+                                floor: first.anchor.redo.get(),
+                                acked: first.anchor.redo.get(),
+                                writes: 0,
+                                fault: (hit, kind),
+                                crash_after,
+                            };
+                            for op in 0..5 {
+                                let alive = if ops >> op & 1 == 0 {
+                                    s.update()
+                                } else {
+                                    s.open()
+                                };
+                                if alive.is_none() {
+                                    break;
+                                }
+                            }
+                            if swap {
+                                s.files.swap(0, 1);
+                            }
+                            (s.fault.1, s.crash_after) = (No, usize::MAX);
+                            let what = format!("{kind:?} {hit} {crash_after} {ops:05b} {swap}");
+                            assert!(s.open().is_some(), "{what}");
+                            if matches!(kind, No | Misdirected | Torn) {
+                                assert!(s.used.0.anchor.redo.get() >= s.acked, "{what}");
+                            }
+                            assert!(s.update().is_some() && s.open().is_some(), "{what}");
+                            runs += 1;
+                        }
+                    }
+                }
+            }
+        }
+        assert_eq!(runs, 5 * 8 * 9 * 32 * 2);
+    }
+
     proptest! {
         #[test]
         fn round_trip(
```

## 5. Limits

- **The model is mine, not the engine.** `Manifests` does not exist yet. The model simplifies: a position stands for its segment, *K* counts as raised as soon as an update succeeds, and reads never fail. It does not model two write faults, the swapping of files while the process runs, or a lost write that reads hide until the power fails.
- **An acknowledged anchor can be lost.** For a lost write, and for one that is misdirected and torn, the model checks only that the chosen copy still has its log. P1-D12 accepts this for the lost write by falling back to the other copy. It does not mention the combined fault.
- **Tears below a sector** were tested only as the 8-byte word mixtures above and by the author's byte cuts. The rest relies on CRC32C.
- **`crates/sys/src/uring/tests.rs`:** the non-ignored tests passed on Linux. I did not run the ones that need a throttled device (`docker/lock-test.sh`), nor check the claim about broken coverage files.
- **Not run:** `cargo xtask ci`, clippy and the coverage gate, with or without my tests.
- **Left behind:** the Docker volume `columnite-target-mf-fa`.
- **Rule 1:** I did not open `docs/review/reports/` or `docs/review/audits/`, and ran no `git log` or `git show`. Two things to disclose: my session context listed the titles of five commits on `main` before I started, and one `grep` for "parity" over `docs/design` printed three unrelated lines from `01-research.md` and `03-phase-plan.md`. I also read parts of `05-phase-1-decisions.md` around P1-A18, and `crates/wal/src/segment.rs`, which the code in scope calls.
