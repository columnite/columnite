# S4 follow-up review, lens B (specification and compatibility): `fc11a90..91cc9ec`

# S4 follow-up, page file format, lens B, reserved bytes, at 91cc9ec

## 1. Verdict: **approve with findings**

There is no defect in the brief's blocking class. The new order of checks and the format-0 rule agree between `page.md` and the code. I checked this with an independent model over 46,080 page cases and 20 file headers.

The diff did introduce one small disagreement between `page.md` and `dump-page`. Two of my four tests fail on the unchanged code. Both concern the diagnostic tool, not the engine's decoder.

## 2. Findings

### F1. Low, introduced by this diff: `dump-page --cluster-id` now gives a page verdict for a file whose intact slot 0 says format 0

- **Location:** `crates/buffer/src/page.rs:590`, `tools/columnitectl/src/lib.rs:393-411`, `docs/format/page.md:185-189`.
- **Scenario:** Slot 0 has the right magic, a checksum that holds, and format 0. The user runs `dump-page f 1 --cluster-id <id>`.
  - `page.md:186-188` says the checksum is reported as not checked "always when slot 0 is intact but has an unknown format".
  - `is_unsupported()` is now false for format 0, so the match falls through to `(_, Some(id)) => Ok(PageCodec::new(id))`.
  - The tool prints `status: ok` and never mentions slot 0. The engine would refuse the whole file.
- **Evidence:** `lens_b2_format_zero_header_with_a_cluster_id` fails on the unchanged code. Restoring the pre-diff pattern `UnknownFileFormat(_)` makes it pass, so the change of behaviour comes from this diff.
- **Why only low:** The new text also calls format 0 "corruption" (`page.md:170-171`), and a damaged slot 0 is meant to honour a given ID. The code is defensible on that reading, but the specification now supports both.
- **Suggested fix:** Either change the text to "intact but written in a newer format (above 1) or another page size", or key the tool on "checksum held but header refused" instead of `is_unsupported()`. Separately, add a `note:` whenever slot 0 is unusable and `--cluster-id` was used, so `ok` never hides a broken file header.

### F2. Low, pre-existing, in a touched function: `dump-page` hides the common header of a page with a newer type format

- **Location:** `page.rs:249-252`, `tools/columnitectl/src/lib.rs:264-286`.
- **Scenario:** A page has type 4, format 2 and a valid checksum. The output is only `header: unknown btree-leaf page format 2` plus the same text as status. `page_id`, `page_lsn` and owner are missing.
- **Why it matters:** `page.md` (end of "Page header") says the common 32-byte header is the same for every type format. The diff builds on that by checking the owner before the format. Line 184-185 promises "a slot's header fields". These are the fields an operator needs when an older release meets a newer page.
- **Evidence:** `lens_b2_newer_type_format_still_shows_the_common_header` fails on the unchanged code.
- **Suggested fix:** Split field decoding from the format check, or print the raw common fields in the tool when the error is `UnknownFormat`.

### F3. Low, documentation: the format-0 rule is stated as an exception after two sentences that contradict it

- **Location:** `page.md:168-171`.
- The text says "A failure of check 5 means the page is intact but written by a newer release: `0A000`" and "The same holds for an unknown file format". Two sentences later, format 0 is corruption. An implementer who stops at the first sentence returns the wrong SQLSTATE.
- **Suggested fix:** "A failure of check 5 with a format above 1 means…; format 0 was never issued and is corruption."

### F4. Informational: the "never issued" argument is not applied to the page size

- **Location:** `page.rs:591`, and the file header table in `page.md`.
- In file format 1 the page size is always 16384, and bytes 12..32 belong to the format version. A format 1 header with page size 8192 or 0 was therefore also never issued, yet it is reported as `0A000`, "use a newer release".
- Specification and code agree here, so this is not a defect. The file is refused either way.
- **Suggested fix:** Treat it as `XX001`, or state that a later release may change the page size within format 1.

### F5. Nits

- `tools/columnitectl/src/lib.rs:287`: the comment "With a codec, the status line says it" is not true when the checksum fails. The status is then the mismatch, and a set reserved byte is not mentioned anywhere.
- `docs/design/05-phase-1-decisions.md:507`: "It is a function of its own" used to refer to the reserved-bytes check. After the inserted text it has no clear referent.
- `page.md:171` runs past the document's line width.

### Outside scope, worth a check

`crates/wal/src/segment.rs:318-320` still classes every `UnknownFormat(_)`, including 0, as unsupported. If "format 0 was never issued" is a rule for all formats, the WAL needs the same change. I did not read `wal.md`, so I cannot say what it promises.

## 3. Answers (changed files only)

- **Q1: yes** — Page fields are read at 4, 5, 6, 8, 16, 24, 28 and 30, little-endian (`page.rs:243-262`), and written at the same places (`page.rs:222-230`). Slot 0 is at `page.rs:474-494`. The diff only reorders reads.
- **Q2: yes** — Header 0..32, body 32..16320 and reserve 16320..16384 (`page.rs:46`, `276`) cover the page. Slot 0 bytes 36..16384 must be zero (`page.rs:490`). Body layouts are explicitly deferred.
- **Q3: yes** — The order is never-written and checksum, reserve, type, owner, format, page ID (`page.rs:409-417`, `243-252`), as in `page.md` checks 1 to 6. Every entry point checks the length before indexing (`page.rs:240`, `273`, `375`, `468`), so I found no panic on any input. `seal` refuses a wrong size or a set reserve before it writes (`page.rs:356-365`).
- **Q4: yes** — The checksum covers bytes 4.. and the slot (`page.rs:334-339`), and the stored value is compared in full (`page.rs:387`). `Slot` stays below 2^32 (`id.rs:142-151`), so two slots differ in a burst of at most 32 bits. The diff does not touch this.
- **Q5: yes, meaning they cannot be mistaken for valid data** (the question is phrased negatively) — The all-zero test comes first (`page.rs:383`, `471`) and the page size is refused (`page.rs:487`). A page of another database passes only with the stated 2^-32 probability (`page.rs:323`, `336`).
- **Q6: yes** — `page_lsn` is stored and returned unchanged (`page.rs:226`, `257`). The specification and P1-D2 state the same convention. Applying it is later work.
- **Q7: yes** — A page format other than 1 is refused (`page.rs:250`), and a file format other than 1 is refused before the page size or padding is interpreted (`page.rs:483-492`). Moving the type and owner checks ahead of the format is safe for later versions: a new type raises the file format, and `page.md:167` fixes the owner rule and the reserve for every type format. A later release that wants to relax either must raise the file format, and the text says so for the reserve.
- **Q8: yes** — The reserve exists and is checked (`page.rs:272-280`), and types 2 and 6 are refused (`page.rs:81-89`). The other P1-D14 fields belong to other formats.
- **Q9: yes, with F1 and F2** — It reads only the requested slot and slot 0 (`columnitectl/src/lib.rs:384`, `393`) through a read-only callback. `ok` requires the checksum, reserve and header to hold (`columnitectl/src/lib.rs:294-298`). In F1 the page itself is valid; what is missing is a word about slot 0.
- **Q10: yes** — A separate bitwise CRC32C in Python, written from the text alone, gives `0x2C4CB751` for the test vector. The stated guarantees follow from the polynomial and the slot bound.

## 4. Tests

**Baseline:** the existing `columnite-buffer` and `columnitectl` tests passed before I added mine. With mine, `cargo test -p columnite-buffer -p columnitectl --no-fail-fast` exits 101, with 45 passed in buffer and 24 passed, 2 failed in columnitectl. The two failures are the F1 and F2 tests.

### T1. `lens_b2_first_failure_matches_the_specification` (passes)

Tries every type byte × 5 formats × 6 owners × 3 reserve states × 2 page IDs, plus 20 slot-0 headers. It compares the first failure, the SQLSTATE, the hint and the decoded fields with a model written from `page.md`.

Unchanged code: `test result: ok. 1 passed; 0 failed`, exit 0.

| Mutation | Result (exit 101 each) |
| --- | --- |
| Swap `check_reserved` and `read_from` in `verify` (two adjacent lines) | `0 0 0x0 Some(16320) 77: Err(BadType(0))`; FAILED, 1 failed |
| `UnknownFormat { format: 1.., .. }` → `UnknownFormat { .. }` | left `"0A000"`, right `"XX001"`; FAILED, 1 failed |
| `UnknownFileFormat(1..)` → `(_)` | left `Some("0A000")`, right `Some("XX001")`; FAILED, 1 failed |
| Owner tested only when the format is 1 | `1 0 0x80000000 None 77: Err(UnknownFormat { page_type: Mapping, format: 0 })`; FAILED, 1 failed |

### T2. `lens_b2_reserve_is_a_note_without_a_codec_and_the_status_with_one` (passes)

Tries a set reserved byte together with each header fault, with and without a codec.

Unchanged code: `test result: ok. 1 passed; 0 failed`, exit 0.

| Mutation | Result (exit 101 each) |
| --- | --- |
| Status from `header.map(\|_\| ()).and(reserved)` | `status: invalid page type 6`; FAILED, 1 failed |
| Note printed with a codec too (`(_, Err(e))`) | FAILED, 1 failed |

### T3. `lens_b2_format_zero_header_with_a_cluster_id` (**fails on the unchanged code**, F1)

Last lines: `format 0: … status: ok`, `test result: FAILED. 0 passed; 1 failed`, exit 101.

With `UnknownFileFormat(_)` it passes: `test result: ok. 1 passed; 0 failed`. That run exited 101 overall, because T1 matched the same filter and correctly failed.

### T4. `lens_b2_newer_type_format_still_shows_the_common_header` (**fails on the unchanged code**, F2)

Last lines: `status: unknown btree-leaf page format 2`, `test result: FAILED. 0 passed; 1 failed`, exit 101.

I have no one-line change that makes it pass. Relaxing the format check at `page.rs:250` makes the tool print `status: ok`, so the test still fails, on its first assertion. The fix needs the split described in F2.

All mutations are reverted, checked with `cmp` against copies. Only the tests remain, uncommitted, in `/private/tmp/claude-501/s/926675888846/scratchpad/review-page-b2`.

### Test diff

```diff
diff --git a/crates/buffer/src/page.rs b/crates/buffer/src/page.rs
index 2932650..f9d02be 100644
--- a/crates/buffer/src/page.rs
+++ b/crates/buffer/src/page.rs
@@ -1878,4 +1878,88 @@ mod tests {
             assert_eq!(code_err.sqlstate(), spec_state);
         }
     }
+
+    /// Lens B follow-up: the exact first failure, its SQLSTATE and the decoded
+    /// fields against a model written from `page.md` only, for every type byte
+    /// combined with format, owner, reserve and page ID faults; then the same
+    /// for slot 0.
+    #[test]
+    fn lens_b2_first_failure_matches_the_specification() {
+        for t in 0..=255u8 {
+            for format in [0u16, 1, 2, 0x0100, u16::MAX] {
+                for owner in [0u32, 1, 0x7FFF_FFFF, 0x8000_0000, 0x8000_0001, u32::MAX] {
+                    for reserve in [None, Some(16_320usize), Some(16_383)] {
+                        let mut p = vec![0u8; 16_384];
+                        p[4] = t;
+                        p[5] = 0xFF;
+                        p[6..8].copy_from_slice(&format.to_le_bytes());
+                        p[16..24].copy_from_slice(&77u64.to_le_bytes());
+                        p[24..28].copy_from_slice(&owner.to_le_bytes());
+                        p[28..32].copy_from_slice(&[0x34, 0x12, 0x78, 0x56]);
+                        p[16_319] = 0xFF;
+                        if let Some(at) = reserve {
+                            p[at] = 0x10;
+                        }
+                        spec_seal_page(CLUSTER, 9, &mut p);
+                        for id in [77u64, 78] {
+                            let want = if reserve.is_some() {
+                                Some(("reserved bytes at", "XX001"))
+                            } else if !matches!(t, 1 | 3 | 4 | 5 | 7) {
+                                Some(("invalid page type", "XX001"))
+                            } else if owner == 0x8000_0000 {
+                                Some(("invalid owner", "XX001"))
+                            } else if format == 0 {
+                                Some(("unknown", "XX001"))
+                            } else if format != 1 {
+                                Some(("unknown", "0A000"))
+                            } else if id != 77 {
+                                Some(("slot holds page 77", "XX001"))
+                            } else {
+                                None
+                            };
+                            let got = codec().verify(SLOT, &p, PageId::new(id));
+                            let ctx = format!("{t} {format} {owner:#x} {reserve:?} {id}: {got:?}");
+                            match (want, got) {
+                                (None, Ok(h)) => {
+                                    assert_eq!((h.page_type as u8, h.flags), (t, 0xFF));
+                                    assert_eq!((h.count, h.free), (0x1234, 0x5678));
+                                    assert_eq!(h.owner.raw(), owner);
+                                }
+                                (Some((text, state)), Err(e)) => {
+                                    assert!(e.to_string().starts_with(text), "{ctx}");
+                                    assert_eq!(e.sqlstate().as_str(), state, "{ctx}");
+                                    assert_eq!(e.hint().contains("release"), state == "0A000");
+                                }
+                                _ => panic!("{ctx}"),
+                            }
+                        }
+                    }
+                }
+            }
+        }
+        for format in [0u32, 1, 2, 0x0001_0000, u32::MAX] {
+            for size in [16_384u32, 8192] {
+                for pad in [0u8, 1] {
+                    let mut s = vec![0u8; 16_384];
+                    s[..8].copy_from_slice(b"CLMNPAGE");
+                    s[8..12].copy_from_slice(&format.to_le_bytes());
+                    s[12..16].copy_from_slice(&size.to_le_bytes());
+                    let crc = spec_crc32c(&s[..32]);
+                    s[32..36].copy_from_slice(&crc.to_le_bytes());
+                    s[16_383] = pad;
+                    let want = match (format, size, pad) {
+                        (1, 16_384, 0) => None,
+                        (0, ..) | (1, 16_384, _) => Some("XX001"),
+                        _ => Some("0A000"),
+                    };
+                    let got = FileHeader::decode(&s).err().map(|e| e.sqlstate());
+                    assert_eq!(
+                        got.as_ref().map(SqlState::as_str),
+                        want,
+                        "{format} {size} {pad}"
+                    );
+                }
+            }
+        }
+    }
 }
diff --git a/tools/columnitectl/src/lib.rs b/tools/columnitectl/src/lib.rs
index 975fe9a..d1d4620 100644
--- a/tools/columnitectl/src/lib.rs
+++ b/tools/columnitectl/src/lib.rs
@@ -1140,4 +1140,61 @@ mod dump_tests {
             );
         }
     }
+
+    /// Lens B follow-up. `page.md`, "Inspecting a file": the checksum is
+    /// reported as not checked "always when slot 0 is intact but has an
+    /// unknown format", also when an ID is given.
+    #[test]
+    fn lens_b2_format_zero_header_with_a_cluster_id() {
+        let id = "ab".repeat(16);
+        for format in [2u32, 0] {
+            let mut f = file();
+            f[8..12].copy_from_slice(&format.to_le_bytes());
+            let crc = columnite_base::crc32c::crc32c(&f[..32]);
+            f[32..36].copy_from_slice(&crc.to_le_bytes());
+            let args = ["dump-page", "f", "1", "--cluster-id", &id];
+            let (out, _, _) = exec_bytes(&args, &f);
+            assert!(
+                out.contains("checksum not checked"),
+                "format {format}:\n{out}"
+            );
+        }
+    }
+
+    /// Lens B follow-up. The common header is the same for every type format,
+    /// so `dump-page` can print it for a newer one ("prints a slot's header
+    /// fields").
+    #[test]
+    fn lens_b2_newer_type_format_still_shows_the_common_header() {
+        let mut f = file();
+        f[PAGE_SIZE + 6] = 2;
+        seal(&mut f[PAGE_SIZE..]);
+        let (out, _, _) = exec_bytes(&["dump-page", "f", "1"], &f);
+        assert!(out.contains("unknown btree-leaf page format 2"), "{out}");
+        assert!(out.contains("page_id: 9\n"), "{out}");
+    }
+
+    /// Lens B follow-up. Without a codec the reserve is a note, never a
+    /// verdict; with one it is the status, ahead of every header fault.
+    #[test]
+    fn lens_b2_reserve_is_a_note_without_a_codec_and_the_status_with_one() {
+        for (at, v) in [(4usize, 6u8), (6, 2), (6, 0), (5, 0)] {
+            let mut p = file()[PAGE_SIZE..].to_vec();
+            p[at] = v;
+            p[16_383] = 1;
+            force_seal(&mut p);
+            let with = dump_page(Some(Slot::MIN), &p, &Ok(PageCodec::new(ID)));
+            assert!(
+                with.ends_with("status: reserved bytes at the end of the page are not zero\n"),
+                "{with}"
+            );
+            assert!(!with.contains("note:"), "{with}");
+            let without = dump_page(Some(Slot::MIN), &p, &Err("why".into()));
+            assert!(without.contains("note: reserved bytes"), "{without}");
+            assert!(
+                without.ends_with("status: checksum not checked: why\n"),
+                "{without}"
+            );
+        }
+    }
 }
```

T1 takes about 19 s in a debug build. If it is kept, reduce the type bytes or use a faster CRC in the test.

## 5. Limits

- I ran on macOS only, not the Docker/Linux command. I did not run clippy, the coverage gate or Miri.
- The rules for the opener, the buffer manager, full page images and redo (P1-A16, later steps) have no code yet. I checked only that their text agrees with `page.md`.
- Q4 rests on the code trace, the CRC burst argument and the existing tests. I did not rerun an exhaustive search of my own.
- **Rule 1:** I followed it for reports, audits, commit messages and diffs: I read only the allowed diff, with `docs/review/reports` and `audits` excluded. Three small excesses:
  - A repository-wide `grep` showed a few lines of `crates/wal/src`, and I then read `segment.rs:310-322`, which is code outside this brief.
  - While printing the P1-D and P1-A16 sections I also saw P1-A15 and the order of work in the same file.
  - The project's `CLAUDE.md` and memory index were in my context from the start.
