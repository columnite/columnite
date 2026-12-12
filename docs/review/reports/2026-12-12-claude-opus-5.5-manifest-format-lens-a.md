# S4 review, lens A (damage and crashes): manifest format

- **Reviewer:** Claude Opus 5.5 (agent, fresh context)
- **Author model:** Claude Opus 5.5
- **Reviewed commit:** `627b247`

## 1. Verdict: `reject`

There is one blocking defect, by the brief's own rule that a "yes" to Q3 blocks. A single misdirected write of a manifest copy leaves a copy that the specification classifies as *refused*, while the other copy can still be good.

- It fails safe: the database does not open, and no data is lost or overwritten.
- It sits in the classification rule (check 8) and its justification. The byte layout and `Manifest::decode` are not at fault.
- Everything else I tried within torn, lost and partial writes, bit rot and foreign bytes was classified correctly.
- If the maintainers declare misdirected manifest writes out of scope, the fix is a documentation change. On the remaining points my verdict would then be `approve with findings`.

## 2. Findings

### F1 (blocking, Q3): a misdirected copy is *refused*, although the other copy can be good

**Location:** `docs/format/manifest.md`, "Reading a copy": check 8 and the row "refused | 4, 7 or 8 | No crash leaves this". P1-A18, "Choosing a copy", also lists parity under *refused*. In code, `crates/storage/src/manifest.rs:67` (`file_name`) and `tools/columnitectl/src/manifest.rs:54-63` ("The engine refuses a copy under the other copy's name").

**Scenario**
1. `.a` holds copy 3 and `.b` holds copy 4. Both are durable and have all their log.
2. `update` writes copy 5 for `.a`, and the device puts the 4 KiB where `.b` is.
3. `.a` still holds copy 3, whole. `.b` holds copy 5, intact but with an odd sequence, so check 8 refuses it.
4. The process stops before segments below the new *K* are removed, or both *R* lie in the same segment so nothing is removed. Copy 3 then still has all its log.
5. Opening is refused "whatever the other copy says", with the advice to restore from a backup.

P1-A18 reads a copy back only at the *next* update, so the state lasts a whole checkpoint interval.

**Evidence**
- `lens_a_misdirected_to_the_other_file` fails on the unchanged code. It applies check 8 as specified, because the engine's comparison is not written yet.
- `columnitectl dump-manifest` on such a file prints `status: intact, but this copy belongs in MANIFEST.a, not in MANIFEST.b`.

**Assessment:** The stated reason for refusing is that an older release could destroy a newer manifest. That does not apply here, because the format is known and both checksums are right. The fault table in P1-D12 lists torn, lost, read error and bit rot for the manifest, and says nothing about misdirected writes.

**Suggested fix, one of:**
- **(a)** Make check 8 *unusable*.
  - If the segment holding the other copy's *R* is gone, opening must still fail. P1-A18 has that test only for the older of two valid copies, so it has to cover a sole remaining copy too.
  - The fallback has a lower *M*, so the misplaced copy's *M* is worth reporting or using as a lower bound.
  - Two swapped files are then both unusable and still do not open.
- **(b)** Keep *refused*, add "misdirected write of a copy: detected, `XX001`" to P1-D12, and correct "No crash leaves this".

### F2 (low): check 8 exists only as a duty of the caller

**Location:** `manifest.rs:103-104, 113, 202-236`.

- `decode` returns `Ok` for a copy under the wrong name, and `CopyError` has no variant for it. The specification's `XX001` for this failure therefore has no code, text or hint.
- `dump-manifest` says "intact", not "refused" or "unusable", although the specification promises one of those for any copy that is not valid.
- A caller that forgets the comparison would overwrite the wrong file.

**Suggested fix:** add `decode_named(name, bytes)` or a `CopyError::WrongFile` variant, used by both the engine and the tool.

### F3 (low, for the first new format): no rule for upgrading the pair

**Location:** `manifest.md`, "When the format number is raised".

**Scenario**
1. A format-2 release opens a format-1 pair and makes one update. One file is now format 2 and the other format 1.
2. Damage in bytes 0..36 of the format-2 copy makes it merely unusable (`manifest.rs:117-121`).
3. An older release then falls back to the format-1 copy and overwrites the newer one, unless the WAL format was raised as well.

No frozen bytes can prevent this. A procedure can.

**Evidence:** code trace only. Format 2 does not exist.

**Suggested fix:** state that a release raising the format must make both copies durable in the new format before it writes anything an older release could misread.

### F4 (cosmetic): text of format 0

`manifest.rs:285` prints "manifest format 0 is not supported", while the SQLSTATE is `XX001` and the hint says to restore a backup. "Impossible format 0" would match.

## 3. Answers

Line numbers are those of the unmodified files.

- **Q1: yes** — `encode` (`manifest.rs:83-99`) and `decode` (`:113-168`) use the table's offsets, and bytes 80..4092 must be zero (`:146`). A Python encoder and decoder reproduced the test vector and agreed with `dump-manifest` on 3000 generated files.
- **Q2: no panic or overflow found; yes, there is a limit** — every index follows the 36-byte check (`:114`) or the exact-length check (`:126`). The segment size goes through `try_from` (`:136`). `locate` and `normalize` cannot overflow (`segment.rs:104-124`). 9.0 million fuzz runs were clean. The tool reads at most 4097 bytes (`columnitectl/src/lib.rs`, `DumpManifest` arm and `read_file`).
- **Q3: yes (blocking)** — F1, for a whole copy misdirected to the other file. For torn, lost, partial and shifted writes the answer is no. All differing fields lie in sector 0 and the checksum in sector 7 (`manifest.rs:86-97, 129`), so a sector mixture is either a whole copy or fails. If two copies had equal checksums, their last sectors would be equal too, so the mixture would still be a whole copy.
- **Q4: first question yes, second unsure** — every failure after the header checksum, other than length and body checksum, is refused (`:244-252`). With two newer copies, an older release always meets at least one intact header and refuses. With a mixed pair it can fall back (F3), and that depends on an upgrade procedure nobody has written.
- **Q5: yes** — only bytes 0..36 are read before the format decision (`:114-125`), and length is checked after it (`:126`). A newer file of any length of at least 36 bytes is recognised. F3 is about procedure, not about these bytes.
- **Q6: yes; the scanner change is as claimed** — `scan.rs:67-80` accepts *M* at the start of the next segment, *C* = 0 with *R* < *M*, and *R* in the last possible segment. Anchors there were scanned without a panic, for 128 and 132 KiB segments. The old and new conditions differ only in `segment_start(..).is_some()`, which excludes segments that cannot exist. One theoretical exception: a checkpoint ending exactly at the end of the last possible segment is refused, which needs about 2^64 bytes of log.
- **Q7: yes** — odd is `.a` and even is `.b` in the specification, in `file_name` (`manifest.rs:67-73`) and in the tool (`columnitectl/src/manifest.rs:54`). `u64::MAX` is odd.
- **Q8: yes, for the failures that have a variant** — `manifest.rs:257-263, 302-317` matches the specification. Check 8 has no variant (F2) and format 0 has an odd text (F4). The hint for an unusable copy ("restore from a backup") must not reach the user when the other copy is good.
- **Q9: yes** — the Python reader and writer needed only `manifest.md` and the position rule of `wal.md`, and the vector follows from them. I found no contradiction in layout. Two loose ends: `wal.md` allows a timeline of "at least 1" where the manifest demands exactly 1, and the tool's wording for check 8 (F2).
- **Q10: yes** — cluster ID, segment size, timeline and anchor are what `wal.md` "Opening" and P1-A18 need. *K* comes from the two copies, and mapping root, next page ID and high-water mark come from the checkpoint record. The upgrade rule (F3) could be settled now.

## 4. Tests

| Test | What it tries | Result on unchanged code | Mutation that makes it fail |
| --- | --- | --- | --- |
| `lens_a_every_mixture_of_sectors` | all 5^8 = 390,625 mixtures of 512-byte sectors from three generations, zeros and foreign bytes | passes | M1 |
| `lens_a_tear_at_every_byte` | a tear at every byte between any two generations, every shorter length, zeros from every offset | passes | M1, M2 |
| `lens_a_shifted_copy` | a copy landing 1 to 7 sectors early or late | passes | M1 |
| `lens_a_misdirected_to_the_other_file` | F1 | **fails** | none needed |
| `lens_a_anchor_at_the_largest_lsn` | anchors in and beyond the last possible segment, four geometries | passes | M3 |

- **M1:** `manifest.rs:130`, `?` replaced by `.ok()`, so the body checksum is ignored.
- **M2:** `manifest.rs:247`, `WrongLength` removed from the unusable list.
- **M3:** `scan.rs:71`, `segment_start(..).is_some()` replaced by `locate(at).0 >= FIRST_SEGMENT`.

Mutations ran one at a time and were reverted. I confirmed by `cmp` that both files returned to the test-only state.

```text
unchanged, storage (lens_a):
  lens_a_misdirected_to_the_other_file panicked: one misdirected write leaves a refused copy
  test result: FAILED. 3 passed; 1 failed; 9 filtered out                          exit 101
unchanged, wal (lens_a):
  test result: ok. 1 passed; 0 failed; 144 filtered out                            exit 0
M1, storage:
  lens_a_every_mixture_of_sectors: assertion `left == right` failed: mix 1
  lens_a_shifted_copy: late: a crash left non-zero bytes after the fields
  lens_a_tear_at_every_byte: zeros from 36: a crash left WAL segment size 0 is not supported
  test result: FAILED. 0 passed; 4 failed; 9 filtered out                          exit 101
M2, storage:
  lens_a_tear_at_every_byte: length 0: a crash left wrong length: 0 bytes instead of 4096
  test result: FAILED. 2 passed; 2 failed; 9 filtered out                          exit 101
M3, wal:
  131072 Anchor { redo: Lsn(18446744073709408256), end: Lsn(18446744073709535232), crc: 0 }
  test result: FAILED. 0 passed; 1 failed; 144 filtered out                        exit 101
```

In M1 and M2 the F1 test is among the failures, as it is without a mutation.

Other runs:
- **Brief's command** (`cargo test -p columnite-storage -p columnite-wal -p columnitectl`, with `--offline --no-fail-fast`): the storage lib target is the only failing target, because of the F1 test. Exit 101. Storage: 12 passed, 1 failed. WAL: 144 passed, 1 ignored. `columnitectl`: 28 passed.
- **Fuzz target** with `-max_total_time=90`: `Done 9032918 runs in 91 second(s)`, exit 0.
- **Python cross-check:** `vector 8B7BF95C CFAFD239`, then `agree {'valid': 244, 'unusable': 1032, 'refused': 1724}`, exit 0. I ran no mutation against it, so it is supporting evidence only. Script: `/private/tmp/claude-501/s/926675888846/scratchpad/mfa/ind.py`.

```diff
diff --git a/crates/storage/src/manifest.rs b/crates/storage/src/manifest.rs
index e46a551..2a88fb1 100644
--- a/crates/storage/src/manifest.rs
+++ b/crates/storage/src/manifest.rs
@@ -514,6 +514,109 @@ mod tests {
         }
     }
 
+    // S4 review, lens A.
+
+    /// Copies 4, 5 and 6 of one database, the states that a file of either
+    /// name can hold around an update: consecutive updates move the anchor, a
+    /// repair at an opening does not.
+    fn lens_a_generations() -> [Manifest; 3] {
+        let mut m = sample();
+        m.sequence = 4;
+        let mut next = m;
+        next.sequence = 5; // a repair: the same anchor
+        let mut last = next;
+        last.sequence = 6;
+        last.anchor = Anchor {
+            redo: Lsn::new(START + 8000),
+            end: Lsn::new(START + 2 * START), // the start of segment 3
+            crc: 0,
+        };
+        [m, next, last]
+    }
+
+    /// Whole copies only, or unusable: never refused, never a mixture.
+    fn lens_a_check(bytes: &[u8], whole: &[Manifest], what: &str) {
+        match Manifest::decode(bytes) {
+            Ok(m) => {
+                assert!(whole.contains(&m), "{what}: mixture accepted: {m:?}");
+                assert_eq!(m.encode(), bytes, "{what}");
+            }
+            Err(e) => assert!(!e.is_refused(), "{what}: a crash left {e}"),
+        }
+    }
+
+    /// Every choice of the eight sectors among three generations, zeros and
+    /// the bytes of another file.
+    #[test]
+    fn lens_a_every_mixture_of_sectors() {
+        let whole = lens_a_generations();
+        let mut sources: Vec<Vec<u8>> = whole.iter().map(Manifest::encode).collect();
+        sources.push(vec![0; MANIFEST_SIZE]);
+        sources.push(vec![0xA5; MANIFEST_SIZE]);
+        let n = sources.len();
+        let mut b = vec![0; MANIFEST_SIZE];
+        for mix in 0..n.pow(8) {
+            let mut rest = mix;
+            for sector in 0..8 {
+                let at = sector * 512..(sector + 1) * 512;
+                b[at.clone()].copy_from_slice(&sources[rest % n][at]);
+                rest /= n;
+            }
+            lens_a_check(&b, &whole, &format!("mix {mix}"));
+        }
+    }
+
+    /// A tear at any byte, in both directions, and any shorter file. This is
+    /// finer than a device tears.
+    #[test]
+    fn lens_a_tear_at_every_byte() {
+        let whole = lens_a_generations();
+        for old in &whole {
+            for new in &whole {
+                let (o, n) = (old.encode(), new.encode());
+                for cut in 0..=MANIFEST_SIZE {
+                    let torn = [&n[..cut], &o[cut..]].concat();
+                    lens_a_check(&torn, &whole, &format!("cut {cut}"));
+                    let mut grown = n[..cut].to_vec();
+                    lens_a_check(&grown, &whole, &format!("length {cut}"));
+                    grown.resize(MANIFEST_SIZE, 0);
+                    lens_a_check(&grown, &whole, &format!("zeros from {cut}"));
+                }
+            }
+        }
+    }
+
+    /// A copy that lands some sectors away from its place, over an old copy.
+    #[test]
+    fn lens_a_shifted_copy() {
+        let whole = lens_a_generations();
+        for old in &whole {
+            for new in &whole {
+                let (o, n) = (old.encode(), new.encode());
+                for shift in (512..MANIFEST_SIZE).step_by(512) {
+                    let late = [&o[..shift], &n[..MANIFEST_SIZE - shift]].concat();
+                    lens_a_check(&late, &whole, "late");
+                    let early = [&n[shift..], &o[MANIFEST_SIZE - shift..]].concat();
+                    lens_a_check(&early, &whole, "early");
+                }
+            }
+        }
+    }
+
+    /// The device puts copy 5, meant for `.a`, where `.b` is. `.a` still holds
+    /// copy 3, which is whole. The specification's check 8 makes `.b` refused.
+    #[test]
+    fn lens_a_misdirected_to_the_other_file() {
+        let new = lens_a_generations()[1];
+        assert_eq!(new.file_name(), "MANIFEST.a");
+        let in_b = Manifest::decode(&new.encode());
+        let refused = match in_b {
+            Ok(m) => m.file_name() != "MANIFEST.b", // check 8
+            Err(e) => e.is_refused(),
+        };
+        assert!(!refused, "one misdirected write leaves a refused copy");
+    }
+
     proptest! {
         #[test]
         fn round_trip(
diff --git a/crates/wal/src/scan.rs b/crates/wal/src/scan.rs
index adbe6e8..a9f94e2 100644
--- a/crates/wal/src/scan.rs
+++ b/crates/wal/src/scan.rs
@@ -1062,6 +1062,51 @@ mod tests {
         }
     }
 
+    /// S4 review, lens A: anchors around the last segment that can exist. The
+    /// scanner takes a possible one and reads without a panic; positions
+    /// beyond it are refused.
+    #[test]
+    fn lens_a_anchor_at_the_largest_lsn() {
+        for size in [128 << 10, 132 << 10, 64 << 20, 1 << 30] {
+            let g = Geometry::new(size).unwrap();
+            let log = LogId { geometry: g, ..LOG };
+            let mut last = u64::MAX / g.data_len();
+            while g.segment_start(last).is_none() {
+                last -= 1;
+            }
+            let start = g.segment_start(last).unwrap().get();
+            let beyond = start + g.data_len();
+            for end in [start + 8, start + 64, beyond - 32] {
+                for redo in [start - g.data_len(), start - 32, start] {
+                    let anchor = Anchor {
+                        redo: Lsn::new(redo),
+                        end: Lsn::new(end),
+                        crc: 1,
+                    };
+                    let mut s = LogScanner::new(log, anchor).unwrap();
+                    while s.next_segment() <= last && size < 1 << 20 {
+                        let number = s.next_segment();
+                        let mut file = SegmentHeader::new(log, number).unwrap().encode();
+                        file.resize(g.segment_size(), 0);
+                        s.segment(number, &file, &mut |_| {}).unwrap();
+                    }
+                    assert!(s.finish().is_err());
+                }
+            }
+            for at in (beyond..=u64::MAX).step_by(8).take(40_000) {
+                for (redo, end) in [(start, at), (at, at), (at, u64::MAX), (at, start)] {
+                    let anchor = Anchor {
+                        redo: Lsn::new(redo),
+                        end: Lsn::new(end),
+                        crc: 0,
+                    };
+                    assert!(!anchor.is_possible(g), "{size} {anchor:?}");
+                    assert!(LogScanner::new(log, anchor).is_err());
+                }
+            }
+        }
+    }
+
     /// The shortest room for an open record: a group that began there is lost,
     /// and the open record takes exactly the rest of the segment. With one
     /// record less room, a filler that is the same in every opening would come
```

## 5. Limits

- **F1 is not shown in an engine.** Choosing a copy, updating and removing segments are the next pull request. The test applies the specified rule by hand.
- **Cross-database misdirection:** a whole manifest of another database, under the matching name, decodes as valid. Only the later comparison of cluster IDs can catch it, and I could not test that.
- **Checksum collisions:** random damage passes CRC32C with probability of about 2^-32. I did not treat that as a defect.
- **Linux and Docker were not run.** All runs were on macOS aarch64. The code in scope has no platform-specific part that I saw.
- **Large segments:** for 64 MiB and 1 GiB I tested only whether anchors are accepted, not a scan. The last-segment scan used empty segments, not real records.
- **The Python decoder is not fully independent.** I wrote it from the specification, but had already read the Rust code.

**Rule 1:** I did not open `docs/review/reports/` or `docs/review/audits/`. Two disclosures:
- **Git history:** before any finding was written, I used no `git log`, `git show` or history diff. My session context did show five commit subjects of `main`, unasked. After writing the findings to a scratch file, I ran `git log` (three subjects seen) and one diff of `scan.rs`, only to answer the second half of Q6. It changed no finding.
- **Extra reading:** I also read the P1-D12 fault table, which P1-A18 refers to, a few neighbouring lines of that document that a search returned, and unchanged code in `crates/wal`.

Nothing was committed or pushed. The tests above remain as uncommitted changes in `/private/tmp/claude-501/s/926675888846/scratchpad/rev-mf-a`.
