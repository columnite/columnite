# S4 follow-up review, manifest format, lens B (specification and compatibility)

- **Reviewer:** Claude Opus 5.5 (agent, fresh context)
- **Author model:** Claude Opus 5.5
- **Reviewed diff:** `627b247..06c37ac`

Scope: diff `627b247..06c37ac`. Line numbers are those of the unmodified commit `06c37ac`.

## 1. Verdict

**approve with findings.** I found no defect in the code and none in the brief's blocking class. An independent reader and writer, written in Python from the specification, agreed with `columnitectl dump-manifest` on all 6,001 files. The findings are gaps in the text. F1 should be settled before the next pull request builds on that text.

## 2. Findings

### F1 (medium, not blocking): the upgrade procedure omits, and read literally forbids, making the copy in use durable first

**Location:** `docs/format/manifest.md:60-64`, against `docs/design/05-phase-1-decisions.md:881-888`.

The new text says the release "writes both copies in the new format, one after the other … before it writes anything else in the data directory". P1-A18 requires the bytes of copy *n* to be written again and fsynced before copy *n* − 1 is overwritten, because *n* may be readable but not durable.

**Scenario:**
1. A process writes copy *n* to `.a` and is killed before the fsync. `.b` holds *n* − 1.
2. A new release starts and reads both copies as valid. Following `manifest.md` literally, it writes *n* + 1 in format 2 to `.b`.
3. The power fails. `.b` is torn and the cached write of `.a` is gone or torn. No valid copy is left.

**Evidence:** trace of the two texts. No code implements the upgrade yet. P1-A18 calls its rule "the rule behind everything else", so a careful author would combine the two. `manifest.md` does not mention the rule and contradicts it on its face.

**Fix:** "First make both copies good in the old format, as at every opening (P1-A18). Then write the new format to the file that does not hold the copy in use, fsync, read back; then to the other. Nothing outside the two manifest files is written before that."

### F2 (low): "Of two valid copies the one with the higher sequence is used" has no exceptions in the specification

**Location:** `docs/format/manifest.md:96`, against `05-phase-1-decisions.md:857-864`.

P1-A18 refuses two valid copies that differ in cluster ID, segment size or timeline, or where the newer one has the lower *R*. It also has a rule for equal sequences. A reader written from `manifest.md` alone would choose between copies of two different databases, for example after an operator copied one file from another directory. The next sentence refers to P1-A18 for "how they are compared", so this is incomplete rather than wrong.

**Fix:** add "provided they agree; otherwise the database is not opened" and the equal-sequence case, or drop the sentence until the rules move there.

### F3 (low): the end of the sequence range is not defined

**Location:** `docs/format/manifest.md:33`, `crates/storage/src/manifest.rs:74-79` and `:141-144`.

Sequence 2^64 − 1 is valid, and a test fixes that (`manifest.rs:669`). No successor exists. A crafted file with correct checksums therefore decodes, but the repair or update planned for the next pull request must compute *n* + 1. Unchecked, that overflows; if it wraps to 0, the new assertion in `encode` panics. Real use never gets there.

**Fix:** state that a copy with the largest sequence is refused, or that the next update fails with an error. Use `checked_add` and test it in the next pull request.

### F4 (low): `dump-manifest` says `status: ok` for `MANIFEST.new`

**Location:** `docs/format/manifest.md:20-21`, `tools/columnitectl/src/manifest.rs:52`, `tools/columnitectl/src/lib.rs:437-440`.

The specification says `MANIFEST.new` "is not a copy, whatever it contains". After a crash between the write and the rename in step 3 of creation, it holds intact bytes. The tool now reports them as `ok`, with no hint that the creation never finished. Before the diff, the name check would have flagged the file. Ignoring `.a` against `.b` is right; this name is the one exception.

**Fix:** one sentence under "Inspecting a file", or a note line for this name.

### F5 (nit): wording

- `manifest.md:33` and `manifest.rs:57` say "one more with every update". A repair also raises the sequence. `manifest.md:15` and P1-A18 correctly say "every new copy".
- `manifest.md:42`, `:93`, `:96` and `:107` and `wal.md:162` are no longer wrapped like the text around them.

## 3. Answers

Re-answered for the changed files only.

- **Q1: yes** — every field is written at the specified place (`manifest.rs:86-97`) and read back there (`:121-157`). Bytes 80..4092 must be zero (`:145`). Every byte is under one of the two checksums (`:170-189`). The claim in `manifest.md:45-47` that the checksum at 4092 does not depend on bytes 0..32 holds: the vector's cluster ID changed and `0xCFAFD239` did not. "Unsigned" and "16 bytes, no integer" close two gaps.
- **Q2: no panic or overflow; yes, reading is limited** — the header is taken with `get` (`manifest.rs:113`), and the length is fixed at `:125` before any later index. The segment size goes through `try_from` (`:135`). `normalize` saturates (`segment.rs`), and `segment_start` uses checked arithmetic. The tool reads at most 4097 bytes (`lib.rs:437`, `:494`). The new panic in `encode` (`manifest.rs:74`) cannot be reached from `decode`: every accepted copy satisfies it. 5.7 million fuzz runs found nothing.
- **Q3: no** — sector 0 holds all fields and the header checksum, and the checksum at 4092 ties it to the rest. A misdirected copy is now simply valid (`manifest.rs:112-167` has no name). `every_mixture_of_sectors` and `tear_at_every_byte` support this. I also traced P1-A18's example (copy 5 landing on copy 4) through the next update: reading back finds copy 3 in `.a` and writes 5 again before anything else is overwritten.
- **Q4: yes to the first, no to the second** — only wrong length, magic and the two checksums are unusable (`manifest.rs:243-251`), and the format is checked before the length (`:121-127`). An older release does overwrite an interrupted upgrade if sector 0 of the first new copy never landed. That is safe, because nothing else has been written by then.
- **Q5: yes** — magic, format and header checksum are enough for any length from 36 bytes up (`manifest.rs:113-124`). Tested with formats of 512, 2048, 4096 and 8192 bytes. With both copies upgraded, damage to either one still leaves a refusal. The new "Upgrading" section is needed for that; see F1 for its gap.
- **Q6: yes** — `scan.rs:67-82` matches a separate model in 128-bit arithmetic, also for *S* = 33 × 4096, where the data length divides 2^64. A checkpoint ending exactly at the end of the last possible segment would be refused, but no such position can be used. The diff adds only tests to `scan.rs`. `LogScanner::new` uses the same check (`scan.rs:155`).
- **Q7: yes** — specification `manifest.md:15-18`, code `manifest.rs:112`, tool `lib.rs:437-440`. It is safe by the rules in P1-A18 (agreement, *n* − 1, existing segment), which are not implemented yet. `MANIFEST.new` is the one name that does matter (F4).
- **Q8: yes** — `manifest.rs:256-262` and `:302-317` agree with `manifest.md:92-94`. Format 0 is `XX001`; newer formats and other sizes are `0A000`.
- **Q9: yes** — the Python reader and writer needed only `manifest.md`, the "Positions" section of `wal.md` and the README. The vector follows: `0xA04AE63C` and `0xCFAFD239`, with the stated byte order. The changed sentence in `wal.md:160-162` now agrees. No contradiction about the format-1 layout; F1 and F2 concern procedures for the two files.
- **Q10: yes** — identity, geometry, timeline and anchor are there, and the rest is in the checkpoint record. F3 could be settled now.

**Other file in the diff:** `crates/sys/src/uring/tests.rs:319`. The three helpers now sleep for 600 s instead of ending with a deadlock error. Every parent kills its helper (`:344`, `:2364`, `:2599`). If a parent's assertion fails first, its helper can stay for up to 10 minutes; acceptable in tests.

## 4. Tests

**Baseline**, unchanged code: macOS 13 + 146 + 29 unit tests passed, plus doc tests. Linux in Docker (storage, columnitectl, sys): `189 tests run: 189 passed, 5 skipped`, exit 0.

**With my tests:**
- macOS: `15 passed`, `146 passed`, `30 passed`, exit 0.
- Linux (storage, columnitectl): `45 tests run: 45 passed, 0 skipped`.

Every mutation below was run alone and reverted; the diff was compared afterwards.

| Test | What it tries | Mutation | Result with the mutation |
| --- | --- | --- | --- |
| `s4b_encode_and_decode_agree_with_the_specification` | Positions around segments 1, 2 and the last two, four sizes; `encode` must panic exactly when `decode` refuses | `manifest.rs:75`: drop `self.sequence != 0` | `left: true right: false … sequence: 0`; `13 passed; 2 failed`, exit 101 |
| same | same | `scan.rs`: `segment_start(..).is_some()` → `at.get() >= geometry.data_len()` | `end: Lsn(18446744073709551608)` accepted; `13 passed; 2 failed`, exit 101 |
| `s4b_an_interrupted_upgrade_is_never_overwritten` | Sector subsets (the first 10 sectors at most) of either upgrade write, four new lengths, later damage | `manifest.rs:122`: add `&& file.len() == MANIFEST_SIZE` | `second write: left: Some(… sequence: 5 …) right: None`; `12 passed; 3 failed`, exit 101 |
| `s4b_the_name_of_a_manifest_does_not_matter` | The same copy under five names | `lib.rs:439`: make the status depend on `path.ends_with(".b")` | `assertion failed: d/MANIFEST.a`; `28 passed; 2 failed`, exit 101 |
| Python reader/writer against `columnitectl` (6,001 files, names alternating) | Independent implementation in another language | the `scan.rs` mutation above | `6001 cases 50 differences`, exit 1; unchanged code: `6001 cases 0 differences []`, exit 0 |

The author's new tests can fail too:
- `anchor_at_the_largest_lsn` and `anchors_at_last_possible_segment_end_and_largest_lsn` fail with the `scan.rs` mutation.
- `a_copy_that_would_be_refused_is_not_encoded` fails with the sequence mutation.
- `limits_and_the_order_of_the_checks` and `dump_manifest_bounded_read_future_format_and_readonly` fail with the format mutation.
- `tear_at_every_byte` fails if `HeaderChecksum` counts as refused.
- I did not mutate `the_last_possible_segment_is_read_to_its_end` or `shifted_copy` to failure, so I do not cite them as evidence.

**Fuzzing:** target `manifest`, nightly, 60 s: `Done 5717427 runs in 61 second(s)`, no finding.

The Python script is `/private/tmp/claude-501/s/926675888846/scratchpad/py-mf-fb/spec.py`. The test diff is also at `/private/tmp/claude-501/s/926675888846/scratchpad/py-mf-fb/tests.diff`, and the tests are still uncommitted in the checkout.

```diff
diff --git a/crates/storage/src/manifest.rs b/crates/storage/src/manifest.rs
index 901413b..e896a6f 100644
--- a/crates/storage/src/manifest.rs
+++ b/crates/storage/src/manifest.rs
@@ -767,6 +767,109 @@ mod tests {
         ));
     }
 
+    /// S4 follow-up, lens B: the rules of the specification in 128-bit arithmetic.
+    /// `encode` panics for exactly the copies that a reader refuses.
+    #[test]
+    fn s4b_encode_and_decode_agree_with_the_specification() {
+        for size in [128u32 << 10, 33 * 4096, 64 << 20, 1 << 30] {
+            let geometry = Geometry::new(size).unwrap();
+            let d = u128::from(size) - 4096;
+            let max = u128::from(u64::MAX);
+            let possible = |at: u128| {
+                at.is_multiple_of(8) && d - at % d >= 32 && at / d >= 1 && (at / d + 1) * d <= max
+            };
+            let mut at = vec![0, 8, max, max - 7];
+            for k in [1, 2, max / d - 1, max / d] {
+                for delta in [-40i128, -32, -24, -8, 0, 4, 8, 32] {
+                    at.push((k * d).checked_add_signed(delta).unwrap().min(max));
+                }
+            }
+            for &r in &at {
+                for &m in &at {
+                    for (crc, sequence, timeline) in
+                        [(0, 1, 1), (9, u64::MAX, 1), (0, 0, 1), (9, 2, 2)]
+                    {
+                        let new = r == m && r == d && crc == 0;
+                        let want = sequence != 0
+                            && timeline == 1
+                            && (new || r < m && possible(r) && possible(m));
+                        let copy = Manifest {
+                            log: LogId {
+                                cluster_id: [3; 16],
+                                timeline,
+                                geometry,
+                            },
+                            sequence,
+                            anchor: Anchor {
+                                redo: Lsn::new(u64::try_from(r).unwrap()),
+                                end: Lsn::new(u64::try_from(m).unwrap()),
+                                crc,
+                            },
+                        };
+                        let read = Manifest::decode(&copy.encode_unchecked());
+                        assert_eq!(read.is_ok(), want, "{copy:?}");
+                        assert!(want || read.unwrap_err().is_refused());
+                        let written = std::panic::catch_unwind(|| copy.encode());
+                        assert_eq!(written.is_ok(), want, "{copy:?}");
+                    }
+                }
+            }
+        }
+    }
+
+    /// S4 follow-up, lens B: this release opens a directory in which a newer one
+    /// was interrupted at any sector of either write of "Upgrading", or
+    /// in which one new copy was damaged later. It may go on only with the
+    /// old copy in use, and only before the second write began.
+    #[test]
+    fn s4b_an_interrupted_upgrade_is_never_overwritten() {
+        // What this release would do with two files; `None`: refuses.
+        fn open(files: [&[u8]; 2]) -> Option<Manifest> {
+            let read = files.map(Manifest::decode);
+            if read.iter().any(|r| r.is_err_and(|e| e.is_refused())) {
+                return None;
+            }
+            let best = read.into_iter().flatten().max_by_key(|m| m.sequence);
+            Some(best.expect("the upgrade lost both copies"))
+        }
+        // The sectors of `new` in `mask` over `old`; the file has `len` bytes.
+        fn torn(old: &[u8], new: &[u8], mask: u32, len: usize) -> Vec<u8> {
+            let mut b = old.to_vec();
+            b.resize(len, 0);
+            for (i, sector) in new.chunks(512).enumerate() {
+                if mask >> i & 1 == 1 && (i + 1) * 512 <= len {
+                    b[i * 512..(i + 1) * 512].copy_from_slice(sector);
+                }
+            }
+            b
+        }
+        let [older, in_use, _] = generations();
+        let (older, used) = (older.encode(), in_use.encode());
+        for new_len in [512usize, 2048, 4096, 8192] {
+            let mut new = vec![0xC3; new_len];
+            new[..8].copy_from_slice(&MAGIC);
+            new[8..12].copy_from_slice(&2u32.to_le_bytes());
+            let crc = crc32c(&new[..32]);
+            new[32..36].copy_from_slice(&crc.to_le_bytes());
+            let sectors = new_len / 512;
+            // The length changes before or after the bytes.
+            for len in [4096, new_len] {
+                for mask in 0..1u32 << sectors.min(10) {
+                    let first = torn(&older, &new, mask, len);
+                    let got = open([&used, &first]);
+                    let want = (mask & 1 == 0).then_some(in_use);
+                    assert_eq!(got, want, "first write, {new_len}/{len}, {mask:b}");
+                    let second = torn(&used, &new, mask, len);
+                    assert_eq!(open([&second, &new]), None, "second write");
+                }
+            }
+            for damaged in [&[][..], &[0; 4096], &[0xFF; 8192], &new[..35]] {
+                assert_eq!(open([&new, damaged]), None);
+                assert_eq!(open([damaged, &new]), None);
+            }
+        }
+    }
+
     proptest! {
         #[test]
         fn round_trip(
diff --git a/tools/columnitectl/src/lib.rs b/tools/columnitectl/src/lib.rs
index 5cc3937..cb33a2a 100644
--- a/tools/columnitectl/src/lib.rs
+++ b/tools/columnitectl/src/lib.rs
@@ -928,6 +928,42 @@ mod dump_tests {
         assert_eq!(after, bytes);
     }
 
+    /// S4 follow-up, lens B: the name of the file never changes what is said about a copy.
+    #[test]
+    fn s4b_the_name_of_a_manifest_does_not_matter() {
+        use columnite_storage::manifest::Manifest;
+        use columnite_wal::scan::Anchor;
+        use columnite_wal::segment::{Geometry, LogId};
+
+        let geometry = Geometry::DEFAULT;
+        for sequence in [1, 2, 3, u64::MAX] {
+            let copy = Manifest {
+                log: LogId {
+                    cluster_id: ID,
+                    timeline: 1,
+                    geometry,
+                },
+                sequence,
+                anchor: Anchor::new_log(geometry.segment_start(1).unwrap()),
+            };
+            let want = dump_manifest(&copy.encode());
+            assert!(want.ends_with("\nstatus: ok\n"), "{want}");
+            for path in [
+                "d/MANIFEST.a",
+                "d/MANIFEST.b",
+                "MANIFEST.new",
+                "/x/saved copy",
+                "..",
+            ] {
+                let (mut out, mut err) = (Vec::new(), Vec::new());
+                let read = |_: &str, _: Option<(u64, usize)>| Ok(copy.encode());
+                let code = run_with(["dump-manifest", path], &read, &mut out, &mut err);
+                assert_eq!((code, err.len()), (ExitCode::SUCCESS, 0));
+                assert_eq!(String::from_utf8(out).unwrap(), want, "{path}");
+            }
+        }
+    }
+
     // From the S4 lens B review (Gemini).
     #[test]
     #[expect(clippy::disallowed_methods, reason = "tests of a tool use real files")]
```

## 5. Limits

- Choosing between two files, repair, update and creation do not exist as code. I checked those rules of P1-A18 only by reading. The `open` in my upgrade test is my own model of them.
- F1 is a trace through two texts, not a failing run.
- For the 8192-byte format, the upgrade test varies only the first 10 of 16 sectors.
- I did not run the ignored `uring` tests that need a throttled device, the coverage gate or `cargo xtask ci`.
- **Rule 1:** followed. I read the prompt first, then the brief, the code and the documents the brief names. My diffs were restricted to the allowed paths. I did not open `docs/review/reports/` or `docs/review/audits/` and ran no `git log` or `git show`. Two exposures I did not seek: my session's start-up context listed the titles of five recent commits on `main`, and the review record inside P1-A18, which the brief allows, summarises earlier findings.
- Nothing was committed or pushed. I removed the Docker volume and the build directories I created.
