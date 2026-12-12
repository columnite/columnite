# S4 follow-up, page file format, lens B, reserved bytes, at fc11a90

Gemini 4 Carbon, high effort, run by the maintainer. The text is as pasted from the terminal, so
Markdown marks are missing and lines are wrapped; only headings and the code fence were added.

## 1. Verdict

approve with findings
No blocking defect was found in ce45d03..fc11a90 or in any function it touches (crates/buffer/src/page.rs, tools/columnitectl/src/lib.rs, docs/format/page.md). The specification and implementation agree on the 32..16320 body range (BODY), the 64 reserved zero
bytes at 16320..16384, checksum coverage, PageCodec::seal panic preconditions, the six-step PageCodec::verify rejection sequence, and columnitectl dump-page status reporting and forward-version isolation. One non-blocking Lens B specification/error-classification
inconsistency is noted below.

## 2. Findings

F1. Page-type format check (0A000) runs before file-format owner and reserved bytes checks (XX001), contradicting Reserved bytes and misclassifying format = 0 or corrupted-reserve pages
• Location: docs/format/page.md:102-107, docs/format/page.md:161-169, crates/buffer/src/page.rs:244-251, crates/buffer/src/page.rs:408-411, crates/buffer/src/page.rs:584-609 (and test assertion at crates/buffer/src/page.rs:1226-1230).
• Severity: Non-blocking (specification consistency and SQLSTATE classification 0A000 vs XX001; the page is always rejected and never misread as valid data).
• Concrete scenario:
    1. docs/format/page.md:88 and docs/format/page.md:102-107 define both the common 32-byte header and bytes 16320..16384 as invariants of file format 1, not of the page-type format: "no type, and no new format of a type, may use them. A release that gives them a
    meaning raises the file format" and "A reader refuses such a page or image as corrupt: in a file of format 1 it can only come from a defect in the writer."
    2. Suppose a defective writer in a FILE_FORMAT = 1 database writes a page (or WAL full page image, or external tool output) with a matching CRC32C, type = 4, and either:
        • format = 0 at 6..8 (uninitialized zero header bytes where PageHeader::write_to was skipped) and non-zero bytes in 16320..16384; or
        • format = 2 at 6..8 (a newer B+tree leaf layout inside a FILE_FORMAT = 1 file) whose buggy writer overflowed BODY into 16320..16384 in violation of docs/format/page.md:102.
    3. PageCodec::verify runs PageHeader::read_from (format != 1 -> PageError::UnknownFormat) before BadOwner and check_reserved. Because UnknownFormat returns is_unsupported() == true, the reader reports SQLSTATE 0A000 ("open the database with a Columnite release
    that supports this format") rather than SQLSTATE XX001 ("restore from a backup"), even though version 0 can never be a newer release and no valid page of any type format in a FILE_FORMAT = 1 file can ever have non-zero bytes in 16320..16384 (a file using
    16320..16384 must raise FILE_FORMAT in slot 0, which FileHeader::decode already rejects with 0A000 before PageCodec::verify is reached).
• Evidence: Code trace through crates/buffer/src/page.rs:244-251 and crates/buffer/src/page.rs:408-411, plus step 4 of page::tests::seal_and_verify_reserved_boundary_and_clean_room_oracle (crates/buffer/src/page.rs:1762-1779), which demonstrates that fmt = 0 and
fmt = 2 with p[16_320] = 0x01 both yield SqlState::FEATURE_NOT_SUPPORTED (0A000). Note that PageCodec::verify matches the explicit 1–6 numbering in docs/format/page.md:157-166, so an independent reader following Verification agrees with the code; the tension is
internal to docs/format/page.md.
• Suggested fix: Either (a) check all file-format-level corruption invariants (owner != 0x8000_0000, check_reserved(page), and format == 0 as corruption XX001) before checking format > PAGE_FORMAT (0A000) — any intact format >= 2 page in a FILE_FORMAT = 1 file has
zero reserved bytes and a valid owner, so it will still pass those checks and return UnknownFormat (0A000) — or (b) keep the 1–6 order in Verification, treat format == 0 as XX001, and qualify docs/format/page.md:106 to state that an older reader rejects unknown
page-type formats at check 3 (0A000) before reaching check 5.

## 3. Answers

(Scoped to the files changed by ce45d03..fc11a90: crates/buffer/src/page.rs, tools/columnitectl/src/lib.rs, and docs/format/page.md; crates/base/src/id.rs was unchanged.)
• Q1: yes — FileHeader, PageHeader, PageCodec::seal, and check_reserved read and write every field in little-endian at the exact specified offsets and sizes, including BODY = 32..16320 and reserved bytes 16320..16384 (crates/buffer/src/page.rs:40-48, 221-279, 354-
365, 447-495; docs/format/page.md:31-38, 59-71, 98).
• Q2: yes — every byte of slot 0 (0..36 header + 36..16384 zero padding) and every byte interpreted by the page-file reader (0..32 common header and 16320..16384 required-zero reserve) is specified, while type-specific fields (flags, count, free) and body bytes
32..16320 are explicitly assigned to per-type specs in later steps (docs/format/page.md:31-38, 59-71, 94, 98; crates/buffer/src/page.rs:46, 239-279, 489-491).
• Q3: yes — PageCodec::verify and FileHeader::decode enforce the exact 1..6 and slot-0 rejection orders from page.md, guard page.len() != PAGE_SIZE before any indexing so no input can panic verification, and PageCodec::seal panics on wrong size or any non-zero
byte in 16320..16384 before writing bytes 0..4 so it cannot produce a page refused for size or reserved bytes (crates/buffer/src/page.rs:239-279, 354-390, 402-418, 466-495).
• Q4: yes — CRC32C over cluster_id || slot (8B LE) || page[4..16384] covers the header, BODY (32..16320), and all 64 reserved bytes (16320..16384), rejecting every single-bit flip in 0..131072 and every wrong slot across 1..=2^32-1 (crates/buffer/src/page.rs:333-
338, 373-390, 906-917, 1441-1479).
• Q5: no — (passes requirement: none is mistaken for valid data) all-zero slots fail first with NeverWritten (crates/buffer/src/page.rs:382-384, 470-472), other page sizes fail with PageSize (crates/buffer/src/page.rs:485-488), foreign page slots fail the cluster-
ID-seeded CRC32C except at the documented 2^-32 affine collision slot s ^ (crc(a) ^ crc(b)) (crates/buffer/src/page.rs:322, 333-338; docs/format/page.md:120-125), and dump-page flags a mismatched --cluster-id on slot 0 while FileHeader::decode leaves manifest
comparison to the opener (tools/columnitectl/src/lib.rs:232-235; crates/buffer/src/page.rs:466-495).
• Q6: yes — page.md states without contradiction that page_lsn is the exclusive end LSN of the last applied record [start, end), redo applies records with record.start >= page_lsn, and pages flush only when durable_lsn >= page_lsn; PageHeader stores and reads the
64-bit LE Lsn at bytes 8..16 (docs/format/page.md:65, 175-178; crates/buffer/src/page.rs:188-189, 208, 226, 256).
• Q7: yes — FileHeader::decode checks frozen magic and CRC32C before rejecting format != 1 with UnknownFileFormat (0A000), PageHeader::read_from rejects format != 1 with UnknownFormat (0A000), and dump-page refuses to verify page checksums or reserved bytes when
slot 0 has an unsupported format or page size even if --cluster-id is passed (crates/buffer/src/page.rs:244-247, 473-488, 584-599; tools/columnitectl/src/lib.rs:388-399).
• Q8: yes — the 64-byte Phase 7 encryption reserve from P1-D14 exists at bytes 16320..16384 (outside BODY = 32..16320) and is enforced to be zero by check_reserved and PageCodec::seal, and reserved page types 2 and 6 are rejected by PageType::from_u8 with BadType
(crates/buffer/src/page.rs:46, 81-90, 243, 271-279, 356-362, 410).
• Q9: yes — dump-page opens files read-only via File::open, reads only the target slot (plus slot 0 when slot != 0), and reports status: ok only when checksum, PageHeader::read_from, and check_reserved(bytes) all succeed while still displaying decoded header
fields when reserved bytes fail (tools/columnitectl/src/lib.rs:216-295, 379-410, 457-467).
• Q10: yes — page.md and README.md specify reflected RFC 3720 CRC32C over cluster_id (16B) || slot (8B LE, upper 4B zero) || page[4..16384] (where reserved bytes 16320..16384 are zero), reproducing 0x2C4CB751 (51 B7 4C 2C) from the spec alone and satisfying all
stated 1-bit, 2-bit, 4-consecutive-byte, wrong-slot, and foreign-cluster detection properties (docs/format/page.md:111-151; crates/buffer/src/page.rs:333-338, 1126-1161, 1441-1500, 1585-1604).

## 4. Tests

Test 1: page::tests::seal_and_verify_reserved_boundary_and_clean_room_oracle (crates/buffer/src/page.rs:1671-1782)
• What it tries: Verifies BODY == 32..16_320 (1,018 * 16 mapping-page geometry) and that byte 16_319 (BODY.end - 1) accepts 0x00..=0xFF; tests undersized and oversized buffers (0..=PAGE_SIZE + 64) to confirm seal panics without mutating buf[0..4] and
check_reserved/verify return WrongSize without panicking; exhaustively flips all 512 bits in 16_320..16_384 to verify (a) unsealed flips fail Checksum, (b) seal panics on every single reserved bit while leaving sentinel page[0..4] untouched, and (c) pages sealed
by a clean-room RFC 3720 oracle fail verify with PageError::ReservedBytes (XX001); checks clean-room oracle equivalence on multi-fault pages (format = 0, format = 2, BadOwner, WrongPage combined with p[16_320] = 1).
• One-line mutation that made it fail: In crates/buffer/src/page.rs:357 (PageCodec::seal), changed check_reserved(page).is_ok(), to page[BODY.end + 1..].iter().all(|&b| b == 0), (off-by-one skipping byte 16_320 in seal; all 39 pre-existing tests passed, and only
this test failed).
• Mutated run (cargo test -p columnite-buffer -p columnitectl, exit code 101):
  thread 'page::tests::seal_and_verify_reserved_boundary_and_clean_room_oracle' (1527800) panicked at crates/buffer/src/page.rs:1751:13:
  seal accepted non-zero reserved bit 130560

  failures:
      page::tests::seal_and_verify_reserved_boundary_and_clean_room_oracle

  test result: FAILED. 39 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.88s
  error: test failed, to rerun pass `-p columnite-buffer --lib`
• Reverted run (cargo test -p columnite-buffer -p columnitectl, exit code 0):
  test page::tests::seal_and_verify_reserved_boundary_and_clean_room_oracle ... ok
  test result: ok. 40 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.97s
Test 2: dump_tests::dump_page_reserved_precedence_and_future_encrypted_file (tools/columnitectl/src/lib.rs:990-1077)
• What it tries: Verifies dump-page at the 16_319 (status: ok) vs 16_320 / 16_383 (status: reserved bytes at the end of the page are not zero with all 8 header lines preserved) boundary; checks that corrupting slot 0 and supplying --cluster-id restores reserved-
byte corruption detection; checks that a simulated Format 2 encrypted file (with format = 2 in slot 0 and non-zero encryption metadata in 16_320..16_384) inspected with --cluster-id reports checksum not checked: unknown page file format 2 rather than ok or Format
1 reserved-byte corruption; and verifies multi-fault status precedence (BadType, UnknownFormat, BadOwner over ReservedBytes).
• One-line mutation that made it fail: In tools/columnitectl/src/lib.rs:289 (dump_page), changed let status = match (checksum, header.and_then(|_| check_reserved(bytes))) { to let status = match (checksum, check_reserved(bytes).and(header.map(|_| ()))) {
(inverting header vs reserved-bytes status precedence; all 20 pre-existing columnitectl tests passed, and only this test failed).
• Mutated run (cargo test -p columnite-buffer -p columnitectl, exit code 101):
  thread 'dump_tests::dump_page_reserved_precedence_and_future_encrypted_file' (1528988) panicked at tools/columnitectl/src/lib.rs:1075:13:
  slot: 1
  cluster_id: abababababababababababababababab
  header: invalid page type 6
  status: reserved bytes at the end of the page are not zero

  failures:
      dump_tests::dump_page_reserved_precedence_and_future_encrypted_file

  test result: FAILED. 20 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
  error: test failed, to rerun pass `-p columnitectl --lib`
• Reverted run (cargo test -p columnite-buffer -p columnitectl, exit code 0, and sh docker/test.sh cargo nextest run -p columnite-buffer -p columnitectl, exit code 0):
  test dump_tests::dump_page_reserved_precedence_and_future_encrypted_file ... ok
  test result: ok. 21 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s

  Summary [   2.210s] 61 tests run: 61 passed, 0 skipped
Full Test Diff (git diff)

```diff
  diff --git a/crates/buffer/src/page.rs b/crates/buffer/src/page.rs
  index f02427b..7647e1b 100644
  --- a/crates/buffer/src/page.rs
  +++ b/crates/buffer/src/page.rs
  @@ -1618,4 +1618,170 @@ mod tests {
               assert!(codec().verify(SLOT, &p, sample().page_id).is_ok());
           }
       }
  +
  +    /// Clean-room page sealer derived strictly from `docs/format/page.md`
  +    /// without `PageCodec`'s reserve assertion.
  +    fn spec_seal_page(cluster: [u8; 16], s: u64, page: &mut [u8]) {
  +        let mut msg = Vec::with_capacity(16 + 8 + (16_384 - 4));
  +        msg.extend_from_slice(&cluster);
  +        msg.extend_from_slice(&s.to_le_bytes());
  +        msg.extend_from_slice(&page[4..16_384]);
  +        let crc = spec_crc32c(&msg);
  +        page[0..4].copy_from_slice(&crc.to_le_bytes());
  +    }
  +
  +    /// Clean-room page verifier derived strictly from `docs/format/page.md`
  +    /// Verification steps 1..6 and SQLSTATE rules (`0A000` vs `XX001`).
  +    fn spec_verify_page(
  +        cluster: [u8; 16],
  +        s: u64,
  +        page: &[u8],
  +        expected_id: u64,
  +    ) -> Result<(), (&'static str, SqlState)> {
  +        if page.len() != 16_384 {
  +            return Err(("WrongSize", SqlState::DATA_CORRUPTED));
  +        }
  +        if page.iter().all(|&b| b == 0) {
  +            return Err(("NeverWritten", SqlState::DATA_CORRUPTED));
  +        }
  +        let mut msg = Vec::with_capacity(16 + 8 + (16_384 - 4));
  +        msg.extend_from_slice(&cluster);
  +        msg.extend_from_slice(&s.to_le_bytes());
  +        msg.extend_from_slice(&page[4..16_384]);
  +        let stored = u32::from_le_bytes([page[0], page[1], page[2], page[3]]);
  +        if stored != spec_crc32c(&msg) {
  +            return Err(("Checksum", SqlState::DATA_CORRUPTED));
  +        }
  +        if !matches!(page[4], 1 | 3 | 4 | 5 | 7) {
  +            return Err(("BadType", SqlState::DATA_CORRUPTED));
  +        }
  +        if u16::from_le_bytes([page[6], page[7]]) != 1 {
  +            return Err(("UnknownFormat", SqlState::FEATURE_NOT_SUPPORTED));
  +        }
  +        if u32::from_le_bytes([page[24], page[25], page[26], page[27]]) == 0x8000_0000 {
  +            return Err(("BadOwner", SqlState::DATA_CORRUPTED));
  +        }
  +        if page[16_320..16_384].iter().any(|&b| b != 0) {
  +            return Err(("ReservedBytes", SqlState::DATA_CORRUPTED));
  +        }
  +        let found_id = u64::from_le_bytes(page[16..24].try_into().unwrap());
  +        if found_id != expected_id {
  +            return Err(("WrongPage", SqlState::DATA_CORRUPTED));
  +        }
  +        Ok(())
  +    }
  +
  +    /// Adversarial Lens B check of `ce45d03..fc11a90`: exact `BODY`/reserve
  +    /// byte boundary (16319 vs 16320..16384), `seal` panic atomicity across all
  +    /// 512 reserved bits and wrong buffer sizes, and equivalence with a
  +    /// clean-room verifier derived strictly from `docs/format/page.md`.
  +    #[test]
  +    fn seal_and_verify_reserved_boundary_and_clean_room_oracle() {
  +        use std::panic::{AssertUnwindSafe, catch_unwind};
  +
  +        // 1. Mapping fan-out geometry and last `BODY` byte (16319) freedom.
  +        assert_eq!(BODY, 32..16_320);
  +        assert_eq!(BODY.len(), 1_018 * 16);
  +        let h = sample();
  +        for last_body_byte in [0x00u8, 0x01, 0x7F, 0x80, 0xFF] {
  +            let mut p = sealed(&h);
  +            p[16_319] = last_body_byte;
  +            codec().seal(SLOT, &mut p);
  +            assert_eq!(codec().verify(SLOT, &p, h.page_id), Ok(h));
  +            assert_eq!(
  +                spec_verify_page(CLUSTER, SLOT.get(), &p, h.page_id.get()),
  +                Ok(())
  +            );
  +        }
  +
  +        // 2. Wrong buffer sizes (both undersized and oversized): `seal` panics
  +        //    without writing a checksum, and `check_reserved`/`verify` return
  +        //    `WrongSize` without panicking.
  +        for bad_len in [
  +            0usize,
  +            31,
  +            32,
  +            16_319,
  +            16_320,
  +            PAGE_SIZE - 1,
  +            PAGE_SIZE + 1,
  +            PAGE_SIZE + 64,
  +        ] {
  +            let mut buf = vec![0u8; bad_len];
  +            if bad_len >= 4 {
  +                buf[..4].copy_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
  +            }
  +            let panicked = catch_unwind(AssertUnwindSafe(|| {
  +                codec().seal(SLOT, &mut buf);
  +            }))
  +            .is_err();
  +            assert!(panicked, "seal did not panic on length {bad_len}");
  +            if bad_len >= 4 {
  +                assert_eq!(&buf[..4], &0xDEAD_BEEFu32.to_le_bytes());
  +            }
  +            assert_eq!(check_reserved(&buf), Err(PageError::WrongSize(bad_len)));
  +            assert_eq!(
  +                codec().verify(SLOT, &buf, h.page_id),
  +                Err(PageError::WrongSize(bad_len))
  +            );
  +        }
  +
  +        // 3. All 512 bits of the 64 reserved bytes (16320..16384):
  +        //    (a) unsealed flip is caught by CRC32C;
  +        //    (b) `seal` panics and leaves `page[0..4]` untouched;
  +        //    (c) externally sealed page is rejected with `ReservedBytes` (`XX001`).
  +        let base = sealed(&h);
  +        for bit in 16_320 * 8..PAGE_SIZE * 8 {
  +            let mut p = base.clone();
  +            p[bit / 8] ^= 1 << (bit % 8);
  +            assert!(matches!(
  +                codec().verify(SLOT, &p, h.page_id),
  +                Err(PageError::Checksum { .. })
  +            ));
  +            assert_eq!(
  +                spec_verify_page(CLUSTER, SLOT.get(), &p, h.page_id.get()),
  +                Err(("Checksum", SqlState::DATA_CORRUPTED))
  +            );
  +
  +            p[..4].copy_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
  +            let panicked = catch_unwind(AssertUnwindSafe(|| {
  +                codec().seal(SLOT, &mut p);
  +            }))
  +            .is_err();
  +            assert!(panicked, "seal accepted non-zero reserved bit {bit}");
  +            assert_eq!(
  +                &p[..4],
  +                &0xDEAD_BEEFu32.to_le_bytes(),
  +                "seal mutated checksum before panicking on bit {bit}"
  +            );
  +
  +            spec_seal_page(CLUSTER, SLOT.get(), &mut p);
  +            let err = codec().verify(SLOT, &p, h.page_id).unwrap_err();
  +            assert_eq!(err, PageError::ReservedBytes, "bit {bit}");
  +            assert_eq!(err.sqlstate(), SqlState::DATA_CORRUPTED);
  +            assert_eq!(
  +                spec_verify_page(CLUSTER, SLOT.get(), &p, h.page_id.get()),
  +                Err(("ReservedBytes", err.sqlstate()))
  +            );
  +        }
  +
  +        // 4. Clean-room oracle agreement on multi-fault pages involving
  +        //    non-zero reserved bytes (including `format = 0` and `format = 2`).
  +        for (fmt, owner, req_id, expected_tag) in [
  +            (0u16, 42u32, h.page_id.get(), "UnknownFormat"),
  +            (2u16, 42u32, h.page_id.get(), "UnknownFormat"),
  +            (1u16, INDEX_BIT, h.page_id.get(), "BadOwner"),
  +            (1u16, 42u32, 1u64, "ReservedBytes"),
  +        ] {
  +            let mut p = base.clone();
  +            p[6..8].copy_from_slice(&fmt.to_le_bytes());
  +            p[24..28].copy_from_slice(&owner.to_le_bytes());
  +            p[16_320] = 0x01;
  +            spec_seal_page(CLUSTER, SLOT.get(), &mut p);
  +            let code_err = codec().verify(SLOT, &p, PageId::new(req_id)).unwrap_err();
  +            let (tag, spec_state) = spec_verify_page(CLUSTER, SLOT.get(), &p, req_id).unwrap_err();
  +            assert_eq!(tag, expected_tag);
  +            assert_eq!(code_err.sqlstate(), spec_state);
  +        }
  +    }
   }
  diff --git a/tools/columnitectl/src/lib.rs b/tools/columnitectl/src/lib.rs
  index 98d9c9e..2dc7b25 100644
  --- a/tools/columnitectl/src/lib.rs
  +++ b/tools/columnitectl/src/lib.rs
  @@ -981,4 +981,98 @@ mod dump_tests {
           assert!(out.contains("file format 2"), "{out}");
           assert!(out.contains("never written"), "{out}");
       }
  +
  +    /// Adversarial Lens B check of `ce45d03..fc11a90` in `dump-page`: exact
  +    /// 16319/16320/16383 boundary, header-error precedence over reserved bytes,
  +    /// recovery with `--cluster-id` on a damaged slot 0, and forward
  +    /// compatibility when `--cluster-id` is passed on a Format 2 file that uses
  +    /// bytes 16320..16384 for encryption metadata.
  +    #[test]
  +    fn dump_page_reserved_precedence_and_future_encrypted_file() {
  +        let raw_seal_slot1 = |f: &mut [u8]| {
  +            let mut msg = ID.to_vec();
  +            msg.extend_from_slice(&1u64.to_le_bytes());
  +            msg.extend_from_slice(&f[PAGE_SIZE + 4..2 * PAGE_SIZE]);
  +            let crc = columnite_base::crc32c::crc32c(&msg);
  +            f[PAGE_SIZE..PAGE_SIZE + 4].copy_from_slice(&crc.to_le_bytes());
  +        };
  +        let hex_id = "ab".repeat(16);
  +
  +        // 1. Last body byte (16319) set to 0xFF is `status: ok`.
  +        let mut body_edge = file();
  +        body_edge[PAGE_SIZE + 16_319] = 0xFF;
  +        seal(&mut body_edge[PAGE_SIZE..]);
  +        let (out, _, _) = exec_bytes(&["dump-page", "f", "1"], &body_edge);
  +        assert!(out.ends_with("status: ok\n"), "{out}");
  +
  +        // 2. First (16320) and last (16383) reserved bytes: header fields still
  +        //    printed, status reports reserved-bytes corruption, including when
  +        //    slot 0 is damaged and `--cluster-id` supplies the cluster ID.
  +        for (idx, mask) in [(16_320usize, 0x01u8), (PAGE_SIZE - 1, 0x80u8)] {
  +            let mut f = file();
  +            f[PAGE_SIZE + idx] = mask;
  +            raw_seal_slot1(&mut f);
  +            let (out, _, _) = exec_bytes(&["dump-page", "f", "1"], &f);
  +            assert!(out.contains("type: btree-leaf (4)\n"), "{out}");
  +            assert!(out.contains("free: 0\n"), "{out}");
  +            assert!(
  +                out.ends_with("status: reserved bytes at the end of the page are not zero\n"),
  +                "{out}"
  +            );
  +
  +            // Corrupt slot 0, supply `--cluster-id`: still detects reserved byte.
  +            f[0] ^= 0xFF;
  +            let (out_cid, _, _) = exec_bytes(&["dump-page", "f", "1", "--cluster-id", &hex_id], &f);
  +            assert!(out_cid.contains("type: btree-leaf (4)\n"), "{out_cid}");
  +            assert!(
  +                out_cid.ends_with("status: reserved bytes at the end of the page are not zero\n"),
  +                "{out_cid}"
  +            );
  +        }
  +
  +        // 3. Future Format 2 file (using 16320..16384 for AEAD nonce/tag/key_id)
  +        //    inspected WITH `--cluster-id`: never `ok` and never misreported as
  +        //    Format 1 reserved-bytes corruption.
  +        let mut v2 = file();
  +        v2[8..12].copy_from_slice(&2u32.to_le_bytes());
  +        let fh_crc = columnite_base::crc32c::crc32c(&v2[..32]);
  +        v2[32..36].copy_from_slice(&fh_crc.to_le_bytes());
  +        v2[PAGE_SIZE + 16_320..2 * PAGE_SIZE].fill(0xEE);
  +        raw_seal_slot1(&mut v2);
  +        let (out_v2, _, _) = exec_bytes(&["dump-page", "f", "1", "--cluster-id", &hex_id], &v2);
  +        assert!(
  +            out_v2.contains(
  +                "status: checksum not checked: unknown page file format 2; \
  +                 fields shown as in page file format 1\n"
  +            ),
  +            "{out_v2}"
  +        );
  +        assert!(!out_v2.contains("reserved bytes"), "{out_v2}");
  +        assert!(!out_v2.ends_with("status: ok\n"), "{out_v2}");
  +
  +        // 4. Multi-fault precedence: BadType, UnknownFormat and BadOwner take
  +        //    precedence over non-zero reserved bytes in `dump-page`.
  +        for (mutate, expected) in [
  +            (
  +                (|p: &mut [u8]| p[4] = 6) as fn(&mut [u8]),
  +                "invalid page type 6",
  +            ),
  +            (
  +                |p: &mut [u8]| p[6..8].copy_from_slice(&2u16.to_le_bytes()),
  +                "unknown btree-leaf page format 2",
  +            ),
  +            (
  +                |p: &mut [u8]| p[24..28].copy_from_slice(&0x8000_0000u32.to_le_bytes()),
  +                "invalid owner 0x80000000",
  +            ),
  +        ] {
  +            let mut f = file();
  +            mutate(&mut f[PAGE_SIZE..2 * PAGE_SIZE]);
  +            f[PAGE_SIZE + 16_320] = 0xFF;
  +            raw_seal_slot1(&mut f);
  +            let (out, _, _) = exec_bytes(&["dump-page", "f", "1"], &f);
  +            assert!(out.contains(&format!("header: {expected}\n")), "{out}");
  +            assert!(out.ends_with(&format!("status: {expected}\n")), "{out}");
  +        }
  +    }
   }
```

## 5. Limits

• Deferred cross-component invariants: I could not verify that page mutators stay within BODY (PageMut), that WAL full-page-image writers and redo check 16320..16384 (docs/format/page.md:105-106), that WAL flushing waits for write closures to return before
persisting records (docs/design/05-phase-1-decisions.md:519-528), or that the database opener rejects a slot 0 whose cluster_id mismatches the manifest (docs/format/page.md:52-55), because those components belong to later Phase 1 steps and are not yet implemented
(columnite-wal currently frames generic flags::PAGE_IMAGES records in crates/wal/src/record.rs:34 without decoding image payloads).
• Phase 7 encryption frame layout: Whether 64 bytes suffices for a future AEAD scheme is verified arithmetically against docs/adr/0020-cryptography-policy.md:79-83 (~44 bytes for nonce, tag, and key ID), while the exact Phase 7 decrypted-frame convention remains
deferred (docs/design/05-phase-1-decisions.md:530-532).
• Rule 1 compliance: Confirmed. Before writing these findings, I read only the allowed diff ce45d03..fc11a90 (git diff ce45d03..fc11a90), the code (crates/buffer/src/page.rs, crates/buffer/src/lib.rs, tools/columnitectl/src/lib.rs, tools/columnitectl/src/main.rs,
crates/base/src/id.rs, crates/wal/src/record.rs, Cargo.toml, clippy.toml), the brief (docs/review/formats-s4.md), and the exact documents/sections named by the brief (docs/format/page.md, docs/format/README.md, sections P1-D1, P1-D2, P1-D12, P1-D14, and P1-A16 of
docs/design/05-phase-1-decisions.md, and lines 77–90 of docs/adr/0020-cryptography-policy.md:77-90). I did not read docs/review/reports/, docs/review/audits/, commit messages, git log, git show, or any other diffs.
