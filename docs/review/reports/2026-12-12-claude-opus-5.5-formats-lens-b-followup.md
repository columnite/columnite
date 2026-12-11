# S4 follow-up review, page format, lens B (b573b3b, fixes since 9bbc7c1)

Follow-up review by Claude Opus 5.5 (agent, fresh session, own checkout). Saved unchanged.

## 1. Verdict

**approve with findings.** I found no defect in the brief's blocking class.

- The slot bound closes the wrong-slot hole. I proved this for every pair of valid slots, not a sample.
- The frozen part of slot 0 works for a version 2 that changes everything else in the slot.
- Three of my tests fail on the unchanged code. All three concern `dump-page` diagnostics, not the engine's decoder.

## 2. Findings

**F1 (low to medium): `dump-page --cluster-id` ignores the file format and calls intact pages of a newer file corrupt.**
- **Location:** `tools/columnitectl/src/lib.rs:346`. With an ID given, slot 0 is never read.
- **Scenario:** a format 2 release introduces overflow pages (type 6), and the user runs today's tool with `--cluster-id`. The output is `status: invalid page type 6`, with no word about the file format. `page.md:83` requires a new page type to raise the file format precisely so that intact pages are not reported as corrupt.
- **Also, from the code trace:** a page whose type and format look like version 1 would get `status: ok`, even if format 2 redefined the common header.
- **Evidence:** `b2_newer_file_with_cluster_id_is_not_interpreted_silently` fails on the unchanged code.
- **Fix:** always read slot 0 (the brief allows it). If it decodes to `UnknownFileFormat`, print that and do not print `ok` or a corruption status. Keep the override for a damaged slot 0. `dump_page_io_isolation_readonly_and_damage_status` pins "does not even touch slot 0" and would need to change.

**F2 (low, specification): how an existing file's format is raised is not specified.**
- **Location:** `page.md:83` says a release that writes a new page type "also raises the file format", but not when or in what order.
- **Scenario:** a version 2 release opens a version 1 file, writes a type 6 page, and crashes before slot 0 is durable. A version 1 release then opens the file (format 1) and reports the intact page as `XX001`. This is the case the rule exists to prevent.
- **Torn header:** slot 0 would be rewritten in place, and no document I read says how a torn rewrite is repaired. It matters once a format uses bytes 36..16384, because the update can then span sectors.
- **Evidence:** specification trace. No code raises the format yet, so there is nothing to test.
- **Fix:** add two sentences. The raised header must be durable before the first page that needs it is written, and the release must be able to recover from a torn slot 0. This can wait until before format 2, but is cheap now.

**F3 (low, specification): the frozen part of the *page* header is implicit.**
- **Location:** `page.md:62` and `page.md:83-85`. Slot 0 has an explicit frozen list; pages do not.
- **Scenario:** a new layout of an existing type raises only that type's format, so an old release still opens the file. It can say "newer" (`0A000`) only if the checksum rule, the type at byte 4 and the format at 6..8 are unchanged. A type format 2 that moved or re-seeded the checksum would be reported as damage.
- **Fix:** state that, within one file format, the checksum rule and bytes 0..8 are fixed for every type format, and say whether bytes 8..32 are too. The code already checks the format before the owner (`page.rs:236-241`), so owner could be redefined safely.

**F4 (low, documents disagree): P1-D2 says every verification failure is `XX001`.**
- **Location:** `docs/design/05-phase-1-decisions.md:108-110` ("Failure is `XX001`").
- **Conflict:** `page.md:141` and `page.rs` (`is_unsupported`, `sqlstate`) give `0A000` for an unknown page format, file format or page size. P1-D2 also omits the format and owner checks.
- **Fix:** refer to `page.md`, Verification, or add the exception.

**F5 (low): the code does not carry the "new page type raises the file format" rule.**
- **Location:** `page.rs:386` documents `FILE_FORMAT` as "Format version of the page file header". `PageType` (`page.rs:51-52`) does not mention it either.
- **Scenario:** someone adds `Overflow = 6` in Phase 2, updates the type tests and leaves `FILE_FORMAT` at 1. No test links the two.
- **Fix:** correct the comment, and add one test that pins the pair (accepted type set, `FILE_FORMAT`) with a message quoting the rule.

**F6 (low): an all-zero slot is reported as a bad type when slot 0 is unusable.**
- **Location:** `lib.rs:226-228`. "Never written" needs no cluster ID, but it is checked only through the codec.
- **Output:** `header: invalid page type 0`, then `status: checksum not checked…`.
- **Evidence:** `b2_never_written_slot_without_a_usable_header` fails on the unchanged code.
- **Fix:** test for all zero before looking at the codec.

**F7 (low, predates this diff): `--cluster-id` accepts signs.**
- **Location:** `lib.rs:77`. `u8::from_str_radix("+f", 16)` is 15, so `+f` repeated 16 times parses as `0f…0f`. The usage text promises 32 hex digits.
- **Effect:** a typo produces a false "checksum mismatch".
- **Evidence:** `b2_cluster_id_signs_are_not_hex_digits` fails on the unchanged code.
- **Fix:** require `is_ascii_hexdigit` for every byte.

**F8 (nit): text.**
- `page.rs:209`: the link [`seal`] is broken (`cargo doc` warns). It should be `PageCodec::seal`.
- `page.md:26` says only the mapping, the manifest and the checkpoint record hold slot numbers. P1-D2 says mapping changes are WAL-logged, so those records presumably hold slots too. The same 1..2^32 − 1 check must apply there.

## 3. Answers

- **Q1: yes.** Every offset, size and byte order matches the tables: pages at `page.rs:205-260`, slot 0 at `page.rs:405-460`.
- **Q2: yes**, reading it as "bytes a version 1 common reader interprets". Slot 0 is complete, and bytes 36..16384 are checked as zero (`page.rs:451`). Bytes 5, 28..32 and 32..16384 of a page are explicitly left to the type documents, which do not exist yet; the decoder returns flags, count and free without interpreting them.
- **Q3: yes.** The order is all-zero, checksum, type, format, owner, ID (`page.rs:337-380`, `page.rs:229-242`), as in `page.md`. The length is checked first, so no slice can panic.
- **Q4: yes.** All single-bit flips are tested exhaustively by an existing test. For slots, the 32 single-bit checksum differences are linearly independent, so all pairs in `1..=2^32-1` differ. `Slot::new` (`id.rs`) refuses anything else without truncating.
- **Q5: yes, safe** (reading: "is each of these refused?").
  - All-zero is caught before the checksum comparison (`page.rs:341-347`).
  - Another page size is refused (`page.rs:448`).
  - Another database is refused, except with the stated probability of 2^-32.
- **Q6: yes.** `page.md:149` and P1-D2 agree, and the header stores the LSN unchanged at 8..16. Applying and flushing are not implemented, so only the statement and the storage are checked.
- **Q7: yes.** The file format is checked after the magic and CRC but before the page size and padding (`page.rs:435-452`); the page format is checked at `page.rs:236`. F1 to F3 are follow-ups to this.
- **Q8: yes**, for what belongs to this document: types 2 and 6 are reserved and refused (`page.rs:73-82`). The P1-D14 mapping-entry fields belong to the type 1 layout, which is not specified yet.
- **Q9: yes**, reading it as "never reports *damage* as valid".
  - It reads only the requested slot and slot 0 (`lib.rs:343-348`) and opens the file read-only (`lib.rs:399`).
  - `ok` needs both the checksum and the header to hold (`lib.rs:253`).
  - It can do the opposite and report intact or unwritten slots as bad (F1, F6).
- **Q10: yes.** A separate Python implementation written from `page.md` gave `0x2C4CB751`, bytes `51 B7 4C 2C`. It also confirmed three claims:
  - Slots *s* and *s* XOR `0x105EC76F1` collide.
  - Two cluster IDs differ by one fixed XOR value (checked for one pair of IDs and three slots).
  - 32 slot bits are distinguishable and a 33rd is not.

**Version 2 check.** The specification, P1-A14 and the code agree on the frozen part (magic, format, CRC of bytes 0..32). A version 2 header with arbitrary bytes in 12..32 and 36..16384 gives `UnknownFileFormat` and `0A000`. Any single-bit flip in its first 36 bytes gives `XX001`.

## 4. Tests

Baseline `cargo test -p columnite-base -p columnite-buffer -p columnitectl`: all passed, exit 0.

| Test | Tries | Result on unchanged code | Mutation and result |
| --- | --- | --- | --- |
| `b2_frozen_part_tells_newer_from_damaged` | Version 2 slot 0, four variants, every flip in bytes 0..36 | ok | `page.rs:444`: `if format != FILE_FORMAT && u32_at(slot, 12) as usize == PAGE_SIZE {` → `left: PageSize(0) right: UnknownFileFormat(2)`; `FAILED. 0 passed; 1 failed`, exit 101 |
| `b2_every_pair_of_slots_differs` | Rank of the slot-to-checksum map | ok | `page.rs:310`: `&(slot.get() & 0x7FFF_FFFF).to_le_bytes()` → `slot bit 31 depends on lower bits`; `FAILED. 0 passed; 1 failed`, exit 101 |
| `b2_newer_file_with_cluster_id_is_not_interpreted_silently` | F1 | **FAILED** | not needed: `status: invalid page type 6` |
| `b2_never_written_slot_without_a_usable_header` | F6 | **FAILED** | not needed: `header: invalid page type 0` |
| `b2_cluster_id_signs_are_not_hex_digits` | F7 | **FAILED** | not needed: `left: Some([15, 15, …]) right: None` |

- Buffer tests, unmutated: `test result: ok. 2 passed; 0 failed`. They passed again after the mutations were reverted.
- `columnitectl` tests: `test result: FAILED. 0 passed; 3 failed`.
- The combined run of both crates exited 101, because of those three.

```diff
diff --git a/crates/buffer/src/page.rs b/crates/buffer/src/page.rs
index fdbdc61..c1a30f4 100644
--- a/crates/buffer/src/page.rs
+++ b/crates/buffer/src/page.rs
@@ -1288,4 +1288,47 @@ mod tests {
         slot0[FILE_HEADER_LEN..].fill(0xFF);
         assert_eq!(FileHeader::decode(&slot0), Err(PageError::BadMagic));
     }
+
+    // ---- From the S4 lens B follow-up review ----
+
+    /// A plausible version 2: any meaning of bytes 12..32 and 36..16384 of
+    /// slot 0, with only the frozen part kept. Version 1 must call it newer,
+    /// never damaged, and a damaged one damaged, never newer.
+    #[test]
+    fn b2_frozen_part_tells_newer_from_damaged() {
+        for (format, fill) in [(2u32, 0u8), (2, 0xFF), (0x0100_0000, 0x50), (u32::MAX, 1)] {
+            let mut s = vec![fill; PAGE_SIZE];
+            s[..8].copy_from_slice(b"CLMNPAGE");
+            s[8..12].copy_from_slice(&format.to_le_bytes());
+            let crc = spec_crc32c(&s[..32]);
+            s[32..36].copy_from_slice(&crc.to_le_bytes());
+            let e = FileHeader::decode(&s).unwrap_err();
+            assert_eq!(e, PageError::UnknownFileFormat(format));
+            assert_eq!(e.sqlstate(), SqlState::FEATURE_NOT_SUPPORTED);
+            for bit in 0..36 * 8 {
+                let mut bad = s.clone();
+                bad[bit / 8] ^= 1 << (bit % 8);
+                let e = FileHeader::decode(&bad).unwrap_err();
+                assert_eq!(e.sqlstate(), SqlState::DATA_CORRUPTED, "bit {bit}: {e}");
+            }
+        }
+    }
+
+    /// Every pair of valid slots, not a sample: the checksum is affine in the
+    /// slot, so it is injective iff the 32 single-bit differences are linearly
+    /// independent.
+    #[test]
+    fn b2_every_pair_of_slots_differs() {
+        let p = sealed(&sample());
+        let base = codec().checksum(SLOT, &p);
+        let mut basis: Vec<u32> = Vec::new();
+        for bit in 0..32 {
+            let mut v = codec().checksum(slot(SLOT.get() ^ 1 << bit), &p) ^ base;
+            for b in &basis {
+                v = v.min(v ^ b);
+            }
+            assert_ne!(v, 0, "slot bit {bit} depends on lower bits");
+            basis.push(v);
+        }
+    }
 }
diff --git a/tools/columnitectl/src/lib.rs b/tools/columnitectl/src/lib.rs
index 0f43d99..56215cd 100644
--- a/tools/columnitectl/src/lib.rs
+++ b/tools/columnitectl/src/lib.rs
@@ -789,4 +789,38 @@ mod dump_tests {
             );
         }
     }
+
+    // ---- From the S4 lens B follow-up review ----
+
+    /// `from_str_radix` takes a sign, so `+f` passes as two hex digits.
+    #[test]
+    fn b2_cluster_id_signs_are_not_hex_digits() {
+        assert_eq!(parse_cluster_id(&"+f".repeat(16)), None);
+    }
+
+    /// An intact file of a newer format, read with `--cluster-id`: a page must
+    /// not be called `ok` or corrupt by this release's rules without a word
+    /// about the file format.
+    #[test]
+    fn b2_newer_file_with_cluster_id_is_not_interpreted_silently() {
+        let mut f = file();
+        f[8] = 2;
+        let crc = columnite_base::crc32c::crc32c(&f[..32]);
+        f[32..36].copy_from_slice(&crc.to_le_bytes());
+        f[PAGE_SIZE + 4] = 6; // an overflow page, say, introduced by format 2
+        seal(&mut f[PAGE_SIZE..]);
+        let id = "ab".repeat(16);
+        let (out, _, _) = exec_bytes(&["dump-page", "main.db", "1", "--cluster-id", &id], &f);
+        assert!(out.contains("file format 2"), "{out}");
+    }
+
+    /// Needs no cluster ID: an all-zero slot was never written.
+    #[test]
+    fn b2_never_written_slot_without_a_usable_header() {
+        let mut f = file();
+        f[0] = 0;
+        f.resize(3 * PAGE_SIZE, 0);
+        let (out, _, _) = exec_bytes(&["dump-page", "main.db", "2"], &f);
+        assert!(out.contains("never written"), "{out}");
+    }
 }
```

## 5. Limits

- **Rule 1, one deviation.** My command for extracting the P1-D14 section also printed the rest of `05-phase-1-decisions.md`: the other Phase 1 amendment rows and "Order of work". I had permission only for P1-A13 and P1-A14. No finding rests on the extra text. Otherwise I followed the rule: the allowed diff was the only history I read, and I opened no commit messages, reports or audits. Existing test comments did reveal that earlier lens A and lens B (Gemini) tests were ported.
- **macOS only.** I did not run the Linux Docker command.
- **Not checkable yet:** the opener (manifest and cluster-ID agreement, never-written slot 0), slot exhaustion as `53100`, redo and WAL-before-data, and the reader's error wrapper do not exist. The mapping entry layout and the type layouts have no format document.
- **State of the checkout:** all tests and mutations are reverted, `git status` is clean at b573b3b, and nothing was committed or pushed. The test diff is also saved at `/private/tmp/claude-501/s/926675888846/scratchpad/b2-tests.diff`.
