# S4 review, persistent formats (page file), Lens A: durability and corruption

## 1. Verdict

**reject.** Question 5 gets a "no", which the brief classes as blocking. A correctly sealed page that belongs to another database (another cluster ID) and has the same logical page ID passes `verify`. The test `review_a_page_of_another_database_is_refused` fails on the unchanged code. Nothing in the page or its checksum ties it to the cluster. No code anywhere compares the file header's cluster ID with anything else.

## 2. Findings

### F1 (blocking by the brief, Q5): a page of another database is accepted
- **Where:** `crates/buffer/src/page.rs:269-272` (`seal` = `crc32c(&page[4..])`, no seed), `:279-292`, `:303-313`. The page header (`:209-219`) has no cluster field. `FileHeader::decode` (`:358-384`) returns the cluster ID but never checks it. A grep shows its only user is `dump-page` (`tools/columnitectl/src/lib.rs:151-157`).
- **Scenario:** every database has logical page 1 (the system root), and its mapping and B+tree pages also have small, colliding IDs. Three ways a foreign page can arrive:
  - a misdirected write from database B's file into database A's slot (two instances on the same device);
  - a slot-level or file-level restore taken from the wrong cluster;
  - an operator copying B's `pages/main.db` into A's directory.

  In each case `verify(page_b, PageId(1))` returns `Ok`, and A then uses B's root.
- **Evidence:** `review_a_page_of_another_database_is_refused` fails on the unchanged code: `a page of another database was accepted: Ok(PageHeader { page_type: SystemRoot, ..., page_lsn: Lsn(900), page_id: PageId(1), ... })`.
- **Fix:** seed the page CRC with the cluster ID, `crc32c_append(crc32c(&cluster_id), &page[4..])`. This costs nothing at runtime and no format bytes. Pass the cluster ID to `seal` and `verify`. State the seed in `page.md`. Separately, require the opener to compare `FileHeader.cluster_id` with the manifest. This catches the whole-file case before any page is read.

### F2 (medium, Q4 part 2 / spec overclaim): lost writes and stale versions are invisible to verification
- **Where:** `page.rs:303-313`; `docs/format/page.md`, Verification item 4.
- **Scenario:** the write of page *p* is misdirected to slot *s'*. Slot *s* still holds an older, correctly sealed version of *p* with `page_id` = *p*. Reading *p* returns `Ok` with stale contents. The misdirected copy is only caught if *s'* is ever read as its own page. If *s'* is free, nothing notices. The same happens when a write is lost outright (the device acknowledges a write it never made). The spec's parenthetical ("a different ID means the write for *p* went elsewhere") presents the ID check as catching a misdirected write. It catches only the victim's side, never the lost update.
- **Evidence:** code trace. `verify` compares only `page_id` and never `page_lsn`.
- **Fix:** hold an expected version in the parent: the mapping-tree entry stores the page's `page_lsn` or CRC, as ZFS block pointers do, and `verify` compares it. At minimum, correct the spec so it does not claim lost-write detection.

### F3 (low): bit rot in slot 0 bytes 36..16384 goes unnoticed
- **Where:** `page.rs:358-384`; the spec says these bytes are "zero".
- **Evidence:** `review_a_file_header_padding_must_be_zero` fails on the unchanged code. A single non-zero byte at offset 100 is accepted. No reader interprets those bytes today, so this is not blocking. A later version that puts data there would be read by v1 without any warning, unless the format number changes.
- **Fix:** reject non-zero padding, or extend the checksum over the whole slot.

### F4 (low/medium, depends on the opener): damage to slot 0 can look like "never written"
- **Where:** `page.rs:362-364`.
- **Scenario:** a torn or zeroed first sector of slot 0 in a live database makes bytes 0..36 all zero, and `decode` returns `NeverWritten`. If a future opener reads `NeverWritten` as "create a new database", it will overwrite a damaged but recoverable file.
- **Fix:** document that `NeverWritten` from slot 0 means corruption whenever a manifest exists or the file is longer than one slot, and enforce that in the opener.

### F5 (Q9 "no", non-blocking class): `dump-page` prints `status: ok` for a page the engine refuses
- **Where:** `tools/columnitectl/src/lib.rs:165-192`. The status line reflects only `verify_checksum`. An error from the type or format check is printed as a separate `header:` line, followed by `status: ok`.
- **Evidence:** `review_a_refused_page_is_not_reported_ok` fails on the unchanged code. The output is `header: unknown btree-leaf page format 2\nstatus: ok`, while `verify` returns `Err`. The existing test `reports_damage_without_failing` asserts this very output for type 2 (`lib.rs:503-505`), so the behaviour is intended, but it misreports damage as valid. Slot 0 with damaged padding is also shown as `ok` (F3).
- **Fix:** derive `status` from `verify_checksum` plus `PageHeader::read_from`, and print `ok` only when both succeed. Optionally accept `--expect-page-id` so the ID check can run as well.

## 3. Answers

- Q1: **yes.** `write_to` and `read_from` (`page.rs:209-219`, `:226-245`) put type@4, flags@5, format@6 (u16 LE), lsn@8 (u64), id@16 (u64), owner@24 (u32), count@28 and free@30 (u16), all little-endian. The checksum is at 0..4 over 4..16384 (`:269-272`, `:283-284`). The file header has magic@0, format@8, size@12, cluster@16, crc@32 over 0..32 (`:340-350`, `:365-382`). All match `page.md`. Checked by `header_layout_is_little_endian_at_fixed_offsets`.
- Q2: **no**, though not for any byte the decoder interprets in a damaging way. Slot 0 bytes 36.. are specified as zero but never checked (`:358-384`; F3). The owner value `0x8000_0000` (index 0) is undefined; `kind()` reports `Index(0)` instead of rejecting it (`:142-151`). The spec says "index ID in bits 0..31", which should read bits 0..30. Flags, count, free and bytes 32.. are "type-specific" with no layouts yet. `page.md` defers them on purpose.
- Q3: **yes.** The page order is checksum (`:304`), type (`:230`), format (`:232`), id (`:306`). The header order is zero (`:362`), magic (`:365`), crc (`:370`), format (`:374`), size (`:378`). Both match the spec. No panic: every index is below 36 after the length checks (`:227`, `:280`, `:359`). The proptests over arbitrary 16 KiB inputs, sealed and unsealed, found none.
- Q4: **yes** for any single-bit flip: an exhaustive test over all 131,072 bits, every 32-bit burst and every 512-byte torn or zeroed sector, all rejected (`:283-291`). **Yes** for the slot that receives a misdirected page (`:306`). **No** for detecting the lost or stale version left behind (F2).
- Q5: **no.** An all-zero slot is rejected (`:288-289`). Another page size is rejected by slot 0 (`:378`). A page of another cluster is accepted (F1, failing test), and the cluster ID is never compared (`:381-383`; grep).
- Q6: **yes** for the specification: end LSN, `start >= page_lsn` and WAL-before-data are consistent for half-open [start, end). The code stores the value at 8..16 (`:214`, `:239`). **Unsure** whether WAL-before-data is enforced, because no writer exists in scope.
- Q7: **yes.** Page format ≠ 1 is refused (`:232-234`) and file format ≠ 1 is refused (`:374-376`). Both are under the checksum, so a damaged format byte surfaces as a checksum error, not as a misread.
- Q8: **unsure** whether every P1-D14 field exists, because `docs/design/05-phase-1-decisions.md` is not in this checkout. Reserved types 2 and 6, plus 0 and 8..255, are refused (`:70-78`, `:230`; test `rejections` and my sealed-page proptest).
- Q9: **no.** It reads only the requested slot, read-only (`File::open`, seek, `take(PAGE_SIZE)`, `lib.rs:319-329`), and never writes. But it reports a page with a bad format or type as `status: ok` (`lib.rs:183-192`; F5).

## 4. Tests

All tests are in `crates/buffer/src/page.rs` (mod `tests`) and `tools/columnitectl/src/lib.rs` (mod `dump_tests`). Each mutation was applied with `sed`, run, and then reverted from a backup. After the reverts, `git diff` shows only test insertions.

| Test | What it tries | One-line mutation that made it fail | Result |
| --- | --- | --- | --- |
| `review_a_exhaustive_flips_bursts_and_torn_sectors` | every bit, every 32-bit burst at a 4-byte stride, each 512 B sector zeroed or taken from an older version | `page.rs:283` `let stored = crc32c(&page[4..]);` | FAILED at `:681` (`bit 0 undetected`) |
| `review_a_misdirected_write_is_refused` | sealed for id A, read as B, including 0 and `u64::MAX` | `:306` `if h.page_id != expected && false {` | FAILED at `:714` |
| `review_a_arbitrary_pages_are_refused_by_checksum` (proptest) | arbitrary 16 KiB pages: no panic, always a checksum or never-written error; also `FileHeader::decode` | `:285` `if stored == computed \|\| true {` | FAILED (minimal failing input shown) |
| `review_a_arbitrary_sealed_pages` (proptest) | arbitrary content, sealed, type and format at the edges, id matching or not; Ok iff valid | `:232` `... != PAGE_FORMAT && false`; also `:230` `.or(Some(PageType::Mapping))` | FAILED for both |
| `review_a_file_header_every_bit_flip` | every bit of slot 0 bytes 0..36 | `:370` `if stored != computed && false {` | FAILED at `:756` |
| `review_a_page_of_another_database_is_refused` | system root of cluster B read by cluster A | none needed | **fails on unchanged code** (`page.rs:742`) |
| `review_a_file_header_padding_must_be_zero` | non-zero byte at offset 100 of slot 0 | none needed | **fails on unchanged code** |
| `review_a_refused_page_is_not_reported_ok` | dump of a sealed page with format 2 | none needed | **fails on unchanged code** (`lib.rs:550`; output `header: unknown btree-leaf page format 2\nstatus: ok`) |

Runs on the unchanged code under review, with my tests added:

```
$ cargo test -p columnite-buffer -p columnitectl --no-fail-fast
test result: FAILED. 15 passed; 2 failed; ... (columnite-buffer)
test result: FAILED. 8 passed; 1 failed; ... (columnitectl)
exit 101

$ COLUMNITE_TARGET_VOLUME=columnite-target-fmt-a sh docker/test.sh cargo nextest run -p columnite-buffer -p columnitectl --no-fail-fast
FAIL columnite-buffer page::tests::review_a_file_header_padding_must_be_zero
FAIL columnite-buffer page::tests::review_a_page_of_another_database_is_refused
FAIL columnitectl dump_tests::review_a_refused_page_is_not_reported_ok
PASS [6.070s] columnite-buffer page::tests::review_a_exhaustive_flips_bursts_and_torn_sectors
Summary [6.232s] 26 tests run: 23 passed, 3 failed, 0 skipped
exit 100
```

My first version of the torn-sector test failed for a reason in the test itself: the old and new versions differed only in sector 0, so the "torn" page was simply the valid old page. I fixed the test, not the code. The first version of the sealed-page proptest survived the `:232` mutation, so I strengthened it to hit valid IDs and format values.

The full test source, as a `git diff`, is in `/private/tmp/claude-501/s/926675888846/scratchpad/fmt-a.diff` (181 lines). It adds 139 lines to `page.rs` and 13 to `lib.rs`, and changes no code under review.

## 5. Limits

- `docs/design/05-phase-1-decisions.md` (P1-D1, P1-D2, P1-D12, P1-D14) does not exist in this checkout, so I could not check the author's claims or the reserved fields of P1-D14 (Q8 is "unsure").
- There is no engine reader or writer in scope: no buffer pool writeback, no opener, no recovery. So I could not check WAL-before-data, how the opener handles `NeverWritten` (F4), or whether the mapping holds expected versions (F2).
- CRC32C collision resistance against multi-bit damage beyond 32-bit bursts is probabilistic (2^-32). It was not tested exhaustively.
- Rule 1: I read only the brief, `docs/format/page.md`, `docs/format/README.md`, `page.rs`, `columnitectl/src/lib.rs`, and a grep of callers plus `crc32c.rs`. I did not read `docs/review/reports/`, `docs/review/audits/`, commit messages or diffs (`git log`, `git show`). I did not fix or commit anything.
```diff
diff --git a/crates/buffer/src/page.rs b/crates/buffer/src/page.rs
index daf0f45..d40417e 100644
--- a/crates/buffer/src/page.rs
+++ b/crates/buffer/src/page.rs
@@ -664,6 +664,108 @@ mod tests {
         }
     }
 
+    // ---- Review lens A (adversarial) ----
+
+    /// Every single-bit flip of a sealed page, exhaustively (not sampled),
+    /// plus every 32-bit burst at a 4-byte stride and every 512-byte sector
+    /// replaced by zeros or by the matching sector of an older version (a
+    /// torn write).
+    #[test]
+    fn review_a_exhaustive_flips_bursts_and_torn_sectors() {
+        let h = sample();
+        let p = sealed(&h);
+        assert_eq!(verify(&p, h.page_id), Ok(h));
+        for bit in 0..PAGE_SIZE * 8 {
+            let mut q = p.clone();
+            q[bit / 8] ^= 1 << (bit % 8);
+            assert!(verify(&q, h.page_id).is_err(), "bit {bit} undetected");
+        }
+        for at in (0..PAGE_SIZE - 4).step_by(4) {
+            let mut q = p.clone();
+            q[at..at + 4].iter_mut().for_each(|b| *b ^= 0xFF);
+            assert!(verify(&q, h.page_id).is_err(), "burst at {at}");
+        }
+        let mut old_h = h;
+        old_h.page_lsn = Lsn::new(1);
+        let mut old = sealed(&old_h);
+        old[HEADER_SIZE..].iter_mut().for_each(|b| *b = b.wrapping_add(1));
+        seal(&mut old);
+        for sector in 0..PAGE_SIZE / 512 {
+            let r = sector * 512..(sector + 1) * 512;
+            let mut zero = p.clone();
+            zero[r.clone()].fill(0);
+            assert!(verify(&zero, h.page_id).is_err(), "zero sector {sector}");
+            if old[r.clone()] != p[r.clone()] {
+                let mut torn = p.clone();
+                torn[r.clone()].copy_from_slice(&old[r]);
+                assert!(verify(&torn, h.page_id).is_err(), "torn {sector}");
+            }
+        }
+    }
+
+    /// A page sealed for one logical ID and found in the slot of another is
+    /// refused, for neighbouring and far IDs.
+    #[test]
+    fn review_a_misdirected_write_is_refused() {
+        for (written, read) in [(1u64, 2u64), (2, 1), (7, 7 | 1 << 63), (0, 1), (u64::MAX, 0)] {
+            let mut h = sample();
+            h.page_id = PageId::new(written);
+            let p = sealed(&h);
+            assert_eq!(
+                verify(&p, PageId::new(read)),
+                Err(PageError::WrongPage {
+                    expected: PageId::new(read),
+                    found: PageId::new(written)
+                })
+            );
+        }
+    }
+
+    /// Question 5: a page of another database (another cluster ID) with the
+    /// same logical page ID, e.g. the system root (logical page 1) that every
+    /// database has, landing in this database's slot through a misdirected
+    /// write or a mixed-up restore. Nothing in the page or its checksum ties
+    /// it to the cluster, so it is accepted as this database's page.
+    #[test]
+    fn review_a_page_of_another_database_is_refused() {
+        // Database A and database B each have a system root, logical page 1,
+        // with different contents.
+        let mut root_a = PageHeader::new(PageType::SystemRoot, PageId::new(1), Owner::SYSTEM);
+        root_a.page_lsn = Lsn::new(100);
+        let mut root_b = root_a;
+        root_b.page_lsn = Lsn::new(900);
+        let mut page_b = vec![0u8; PAGE_SIZE];
+        root_b.write_to(&mut page_b);
+        page_b[HEADER_SIZE..HEADER_SIZE + 8].copy_from_slice(b"B's data");
+        seal(&mut page_b);
+        // Database A reads logical page 1 and finds B's page in the slot.
+        assert!(
+            verify(&page_b, root_a.page_id).is_err(),
+            "a page of another database was accepted: {:?}",
+            verify(&page_b, root_a.page_id)
+        );
+    }
+
+    /// Every bit flip in the file header's 36 covered bytes is refused.
+    #[test]
+    fn review_a_file_header_every_bit_flip() {
+        let slot = FileHeader { cluster_id: [0x5A; 16] }.encode();
+        for bit in 0..FILE_HEADER_LEN * 8 {
+            let mut bad = slot.clone();
+            bad[bit / 8] ^= 1 << (bit % 8);
+            assert!(FileHeader::decode(&bad).is_err(), "bit {bit}");
+        }
+    }
+
+    /// The specification says bytes 36..16384 of slot 0 are zero; bit rot
+    /// there is neither covered by the checksum nor checked.
+    #[test]
+    fn review_a_file_header_padding_must_be_zero() {
+        let mut slot = FileHeader { cluster_id: [0x5A; 16] }.encode();
+        slot[100] = 1;
+        assert!(FileHeader::decode(&slot).is_err());
+    }
+
     proptest! {
         /// Any single-bit flip anywhere in a sealed page is detected
         /// (gate item 2 at the page level).
@@ -674,6 +776,43 @@ mod tests {
             prop_assert!(verify(&p, sample().page_id).is_err());
         }
 
+        /// Arbitrary 16 KiB input: no panic, and never accepted unless its
+        /// checksum holds (here it holds with probability 2^-32).
+        #[test]
+        fn review_a_arbitrary_pages_are_refused_by_checksum(
+            bytes in prop::collection::vec(any::<u8>(), PAGE_SIZE),
+            id: u64,
+        ) {
+            let r = verify(&bytes, PageId::new(id));
+            prop_assert!(
+                matches!(r, Err(PageError::Checksum { .. } | PageError::NeverWritten)),
+                "{r:?}"
+            );
+            let _ = FileHeader::decode(&bytes);
+        }
+
+        /// Arbitrary content, correctly sealed: accepted only with a valid
+        /// type, format 1 and the expected ID; never panics.
+        #[test]
+        fn review_a_arbitrary_sealed_pages(
+            mut bytes in prop::collection::vec(any::<u8>(), PAGE_SIZE),
+            t: u8, fmt_lo in 0u8..4, fmt_hi in prop::sample::select(vec![0u8, 1, 255]),
+            id: u64, same_id: bool,
+        ) {
+            bytes[4] = t;
+            bytes[6] = fmt_lo;
+            bytes[7] = fmt_hi;
+            if same_id {
+                bytes[16..24].copy_from_slice(&id.to_le_bytes());
+            }
+            seal(&mut bytes);
+            let r = verify(&bytes, PageId::new(id));
+            let ok = PageType::from_u8(t).is_some()
+                && u16_at(&bytes, 6) == PAGE_FORMAT
+                && u64_at(&bytes, 16) == id;
+            prop_assert_eq!(r.is_ok(), ok);
+        }
+
         #[test]
         fn headers_roundtrip(
             t in prop::sample::select(vec![1u8, 3, 4, 5, 7]),
diff --git a/tools/columnitectl/src/lib.rs b/tools/columnitectl/src/lib.rs
index 8231772..698ad4a 100644
--- a/tools/columnitectl/src/lib.rs
+++ b/tools/columnitectl/src/lib.rs
@@ -537,6 +537,19 @@ mod dump_tests {
         assert_eq!(code, ExitCode::from(1));
     }
 
+    /// Question 9: a slot the engine refuses must not be reported as `ok`.
+    /// A correctly sealed page with an unknown format (or a reserved type)
+    /// fails `verify`, yet `dump-page` ends with `status: ok`.
+    #[test]
+    fn review_a_refused_page_is_not_reported_ok() {
+        let mut f = file();
+        f[PAGE_SIZE + 6] = 2; // format 2
+        seal(&mut f[PAGE_SIZE..]);
+        assert!(columnite_buffer::page::verify(&f[PAGE_SIZE..], PageId::new(9)).is_err());
+        let (out, _, _) = exec_bytes(&["dump-page", "main.db", "1"], &f);
+        assert!(!out.contains("status: ok"), "{out}");
+    }
+
     #[test]
     #[expect(clippy::disallowed_methods, reason = "tests of a tool use real files")]
     fn real_files() {
```
