# Phase 1 review, step 2 (page format), lens B, commit e581ecb

- **Reviewer:** Gemini 4 Carbon, high effort, run by the maintainer (`agy`)
- **Author model:** Claude Opus 5.5
- **Brief:** [step-02-page-format.md](../phase-1/step-02-page-format.md), lens B
- **Verdict:** reject. All findings were checked; what was done with each is under
  [Disposition](#disposition).

The report follows as pasted from the terminal, which wrapped its lines. The `git diff` of the
reviewer's tests, which the report printed, is reproduced from the checkout the review ran in.

````text
Phase 1 Step 2 Review — Page Format (Lens B) 
  1. Verdict
  reject

  FileHeader::decode and docs/format/page.md contradict each other on alternate power-of-two page sizes (4096..=65536) under FILE_FORMAT = 1: every actual multi-slot 4 KiB or 8 KiB Format 1 database (and any full 32 KiB or 64 KiB slot-0 buffer) fails with SQLSTATE
  XX001 (DATA_CORRUPTED) and the destructive "restore from a backup" hint instead of 0A000 (FEATURE_NOT_SUPPORTED) as promised by docs/format/page.md:173-175 (blocking under Q8 wrong SQLSTATE and Q10 disagreement on interpreted bytes). Two non-blocking tool/hint
  defects and four minor spec/enum gaps follow.
  ──────
  2. Findings
  F1 (Blocking — Q5, Q8, Q9, Q10): Intact Format 1 files with page_size in {4096, 8192, 32768, 65536} are misclassified as XX001 (DATA_CORRUPTED) instead of 0A000
  • Location: crates/buffer/src/page.rs:504-515, crates/buffer/src/page.rs:531-539, crates/buffer/src/page.rs:634-639; tools/columnitectl/src/lib.rs:252-265, tools/columnitectl/src/lib.rs:447-464; docs/format/page.md:40-43, docs/format/page.md:173-176.
  • Scenario: docs/format/page.md:173-175 specifies that format = 1 in slot 0 with another power-of-two page_size in 4096..=65536 is an intact unsupported file (0A000, never "restore from a backup"), and docs/format/page.md:9-26 places the non-zero space page in
  slot 1 (offset 1 * page_size) and mapping root in slot 2 (2 * page_size).
      1. On any 8,192-byte-page database (3 slots = 24,576 bytes at creation) or 4,096-byte-page database with ≥ 4 slots, Manifests::open (crates/storage/src/manifests.rs:585) and dump-page (tools/columnitectl/src/lib.rs:447) read 0..16384. Bytes 8192..16384 (or
      4096..8192) contain slot 1's non-zero space page, not slot-0 padding. FileHeader::decode checks slot[36..16384] all-zero before reading page_size at 12..16, returning PageError::FileHeaderPadding (XX001, hint "restore from a backup"). Furthermore, dump-page
      main.db 1 --cluster-id HEX treats slot 0 as damaged (is_unsupported() == false) and runs Format 1 16 KiB verification across concatenated 8 KiB slots 2–3, violating docs/format/page.md:193-195. (Existing test unsupported_header_never_yields_a_page_verdict at
      tools/columnitectl/src/lib.rs:1178 missed this because it patched 8192 into a 16 KiB-slot buffer whose slot 1 sat at 16384.)
      2. On a newly created 3-slot 4,096-byte database (12,288 bytes) or a full 32 KiB/64 KiB slot-0 slice, slot.len() != PAGE_SIZE (crates/buffer/src/page.rs:504-514) only excuses format != 1, returning PageError::WrongSize (XX001).
  • Evidence: Test page::tests::lens_b_format_one_alternate_page_size_database_is_not_corruption fails on unchanged code (left: SqlState(XX001), right: SqlState(0A000)).
  • Suggested fix: Either (a, recommended) require any release that changes page_size to raise FILE_FORMAT >= 2 (matching P1-D1, docs/format/page.md:47-50, new page types, and reserved bytes), remove PageSize from PageError::is_unsupported, and update
  docs/format/page.md:173-176; or (b) in FileHeader::decode, once slot.len() >= 36, FILE_MAGIC, crc32c(&slot[..32]), and format == 1 hold, read size = u32_at(slot, 12): for a power-of-two size in 4096..=65536 with size != 16384, verify slot.len() >= (size as usize).
  min(PAGE_SIZE) and slot[36..slot.len().min(size as usize)].iter().all(|&b| b == 0) before returning Err(PageError::PageSize(size)), and check e.is_unsupported() in tools/columnitectl/src/lib.rs:255.
  F2 (Major, non-blocking — Q9): dump-page on slot >= 1 of a smaller-page Format >= 2 file drops slot 0's unsupported-format diagnosis and reports truncated
  • Location: tools/columnitectl/src/lib.rs:252-265 (compare lines 282-289 and 453-458).
  • Scenario: On an intact Format 2 file of five 4,096-byte pages (20,480 bytes), running columnitectl dump-page main.db 1 decodes slot 0 into codec = Err("unknown page file format 2; fields shown as in page file format 1"), reads 16384..20480 (4,096 bytes), enters
  if bytes.len() != PAGE_SIZE, ignores codec, and prints slot: 1\nstatus: truncated: 4096 of 16384 bytes\n (or past the end of the file on a 12,288-byte Format 2 file) without mentioning Format 2 — violating docs/format/page.md:193-194.
  • Evidence: Test dump_tests::lens_b_dump_page_newer_smaller_page_file_does_not_claim_truncation fails on unchanged code.
  • Suggested fix: When bytes.len() != PAGE_SIZE and slot.is_some(), emit if let Err(why) = codec { let _ = writeln!(out, "note: {why}"); } (just as the all_zero branch does at tools/columnitectl/src/lib.rs:284-286).
  F3 (Moderate, non-blocking — Q8, Q10): PageError::hint() falsely states columnitectl check lists every damaged page and omits "do not delete WAL or manifest files"
  • Location: crates/buffer/src/page.rs:654-660, forwarded by PoolError::Page (crates/buffer/src/pool/error.rs:138-140).
  • Scenario: When a query hits bit rot in one page of pages/main.db after transactions were committed since the last backup, PoolError::Page advises: "restore from a backup; `columnitectl check` lists every damaged page".
      1. columnitectl check aborts on the first fault (tools/columnitectl/src/check.rs:56-57, crates/storage/src/verify.rs:111-129, docs/design/05-phase-1-decisions.md:1505 P1-A23); it never lists every damaged page.
      2. Every sibling corruption hint (PoolError at crates/buffer/src/pool/error.rs:142, ManifestError at crates/storage/src/manifests.rs:276, ScanError at crates/wal/src/scan.rs:551) warns "do not delete WAL or manifest files" so operators restoring a backup do
      not wipe unbacked-up WAL segments; PageError::hint() omits this warning.
  • Evidence: Direct code trace across page.rs:658, pool/error.rs:140-143, check.rs:56-57, and verify.rs:111-129.
  • Suggested fix: Change crates/buffer/src/page.rs:658 to "restore from a backup; do not delete WAL or manifest files (`columnitectl check` checks the stopped database)".

  F4 (Minor, non-blocking — Q1, Q8, Q9, Q10): CLI exit-code/hex documentation, is_unsupported boundary patterns, and WAL image reserve prose

  • Location: tools/columnitectl/src/lib.rs:60-67, tools/columnitectl/src/lib.rs:391-395; docs/format/page.md:106-108, docs/format/page.md:150-152, docs/format/page.md:190; crates/buffer/src/page.rs:634-639.
  • Details & fixes:
      1. dump-page intentionally returns exit code 0 on damaged pages (tools/columnitectl/src/lib.rs:468-469, tools/columnitectl/src/lib.rs:763), but neither USAGE nor docs/format/page.md:188-199 documents exit codes (run_with doc at line 394 says "3 if a database
      is damaged" without scoping 3 to check). Document exit codes 0/1/2 in USAGE and page.md.
      2. docs/format/page.md:190 leaves --cluster-id HEX unspecified (must be 32 hex digits in file byte order slot0[16..32], no hyphens/0x, tools/columnitectl/src/lib.rs:115-125), and the test vector at docs/format/page.md:150-152 uses palindromic [0x5A; 16].
      Document the hex byte order and add an asymmetric vector.
      3. On the public PageError enum, PageError::is_unsupported (crates/buffer/src/page.rs:634-639) matches format: 1.., UnknownFileFormat(1..), and PageSize(16_384) — tighten to 2.. and *n != PAGE_SIZE as u32.
      4. docs/format/page.md:106-108 states that a reader refuses a WAL full page image with set reserved bytes, whereas crates/buffer/src/change.rs:13-14 (IMAGE = BODY.end = 16320) omits bytes 16320..16384 from WAL images altogether and PageMut::restore
      (crates/buffer/src/access.rs:150-153) zero-fills them.

  ──────
  3. Answers
  • Q1: yes — PageHeader::write_to/read_from, PageCodec::checksum/seal/verify_checksum, FileHeader::encode/decode, and Page/PageMut read and write every header and slot-0 field at the exact little-endian offsets and sizes in page.md, and every byte of a 16,384-byte
  page (0..32 header, 32..16320 type body delegated at page.md:95, 16320..16384 zero reserve) and of slot 0 (0..36 header+CRC, 36..16384 zero padding) is specified, save --cluster-id HEX byte format at page.md:190 (crates/buffer/src/page.rs:236-295,
  crates/buffer/src/page.rs:349-543, crates/buffer/src/access.rs:75-225).
  • Q2: yes — verify enforces page.md's exact 6-step rejection order (verify_checksum: WrongSize -> NeverWritten -> Checksum; check_reserved: ReservedBytes; read_from: BadType -> BadOwner -> UnknownFormat; WrongPage) and accepts all valid pages; PageType::from_u8
  matches both page.md tables ({1..=5, 7} valid; 0, 6, 8..=255 rejected); and no input length can panic verify, verify_checksum, read_from, check_reserved, or FileHeader::decode because every function checks slice bounds before indexing
  (crates/buffer/src/page.rs:83-93, crates/buffer/src/page.rs:254-295, crates/buffer/src/page.rs:410-455, crates/buffer/src/page.rs:503-543).
  • Q3: yes — every 1-bit flip and every error confined to 4 consecutive bytes (including windows 1..5, 2..6, 3..7 straddling stored CRC 0..4 and message 4..16384) is always rejected, every wrong-slot pair in 1..=2^32-1 differs in a <=32-bit CRC32C burst and is
  always rejected, and no slot outside 1..=2^32-1 can reach PageCodec because Slot wraps private NonZeroU32 under #![forbid(unsafe_code)] (crates/buffer/src/page.rs:349-354, crates/buffer/src/page.rs:1508-1528, crates/buffer/src/page.rs:1652-1671,
  crates/buffer/src/page.rs:1721-1741, crates/base/src/id.rs:126-151).
  • Q4: no (and NeverWritten is sound, hiding no damage) — all-zero slots return NeverWritten (XX001) even on the zero-CRC slot, slot 0 overwritten by a page fails BadMagic/FileHeaderPadding, a file header over a page slot fails Checksum or BadType(0x50), a foreign
  database's page fails verify_checksum except at the documented 2^-32 affine collision slot s ^ (crc(a) ^ crc(b)), and stored == 0 && page[4..].iter().all(|&b| b == 0) checks all 16,384 bytes so any single non-zero bit falls through to Checksum
  (crates/buffer/src/page.rs:258, crates/buffer/src/page.rs:414-425, crates/buffer/src/page.rs:516-535, crates/storage/src/manifests.rs:592-597).
  • Q5: no (damage is not reported as 0A000 modulo 2^-32 CRC collision; format 0 is always XX001; FileHeader::decode checks magic and CRC32C before interpreting format/padding/size/cluster_id), except no on the fourth question for Format 1 alternate page sizes — a
  later format that raises FILE_FORMAT >= 2 is cleanly rejected as 0A000 via the 36 frozen bytes, but a Format 1 file using page_size 4096 or 8192 (or a full 32768/65536-byte slot 0) as promised in page.md:173-175 is misread as XX001 WrongSize or FileHeaderPadding
  (crates/buffer/src/page.rs:504-539, crates/buffer/src/page.rs:634-650).
  • Q6: yes (verify refuses set reserved bytes after checksum; seal panics before writing bytes 0..4), and no caller in the engine can reach seal with non-zero reserved bytes from disk or WAL — Pool::read discards pages failing check_reserved, WAL images store only
  IMAGE = BODY.end (16,320 bytes) with PageMut::restore/clear zeroing 16320..16384, and PageMut::body restricts writes to 32..16320 (crates/buffer/src/page.rs:391-402, crates/buffer/src/page.rs:445-446, crates/buffer/src/change.rs:14,
  crates/buffer/src/access.rs:142-172, crates/buffer/src/pool.rs:787, crates/buffer/src/pool.rs:912-949).
  • Q7: yes — page.md and README.md alone reproduce 0x2C4CB751 ([0x51, 0xB7, 0x4C, 0x2C]), and both live writes (ends.of(last)) and redo (record.end()) store page_lsn as the record's end LSN at bytes 8..16 (crates/buffer/src/page.rs:241,
  crates/buffer/src/page.rs:1200-1215, crates/buffer/src/pool.rs:664-669, crates/buffer/src/pool.rs:1066).
  • Q8: no — although PoolError::Page names the file (pages/main.db), slot, and page ID, FileHeader::decode produces WrongSize/FileHeaderPadding (SQLSTATE XX001 instead of 0A000, with the "restore from a backup" hint) on intact Format 1 4 KiB/8 KiB files and 32
  KiB/64 KiB slot-0 buffers (F1), PageError::is_unsupported misclassifies public enum values with format 1 or PageSize(16384) as 0A000 (F4), and PageError::hint() omits "do not delete WAL or manifest files" while falsely claiming columnitectl check lists every
  damaged page (F3) (crates/buffer/src/page.rs:504-539, crates/buffer/src/page.rs:634-660, crates/buffer/src/pool/error.rs:70-75, crates/buffer/src/pool/error.rs:138-143).
  • Q9: no — dump-page reads only the requested slot and slot 0 via read-only File::open, never writes, handles slot 0, 2^32-1, and 2^32 (exit 2), and never prints status: ok for a slot PageCodec::verify refuses, but on slot >= 1 of a smaller-page Format >= 2 file
  it drops slot 0's unsupported-format warning and prints truncated (F2), mis-verifies Format 1 4 KiB/8 KiB files under --cluster-id (F1), and its intended exit code 0 on damaged pages is undocumented in USAGE and page.md (F4) (tools/columnitectl/src/lib.rs:60-67,
  tools/columnitectl/src/lib.rs:194-206, tools/columnitectl/src/lib.rs:252-351, tools/columnitectl/src/lib.rs:438-475, tools/columnitectl/src/lib.rs:545-555).
  • Q10: no — P1-D2, P1-D14, ADR 0020, page.md, and page.rs agree on Format 1 16 KiB header offsets, valid page types {1..=5, 7}, owner 0x8000_0000 rejection, and the 64-byte reserve 16320..16384, but disagree on Format 1 alternate page sizes vs 36..16384 slot-0
  padding (F1), on whether columnitectl check lists every damaged page vs stopping at the first fault in P1-A23 (F3), and on WAL full-page images carrying reserved bytes vs omitting them via IMAGE = 16320 (F4) (crates/buffer/src/page.rs:46-93,
  crates/buffer/src/page.rs:531-539, crates/buffer/src/page.rs:658, crates/buffer/src/change.rs:13-14).
  • Q11: yes — while testing/sim/src/pages.rs injects only crashes/kills/torn/I/O/full-disk faults and testing/fuzz/fuzz_targets/pages.rs fuzzes only PageMut::apply, the storage scenario in testing/sim/src/table.rs injects bit_rot_ppm and misdirected_write_ppm into
  pages/main.db and checks XX001 plus the rotten slot number (for bit rot, though not slot naming for misdirected writes), and testing/fuzz/fuzz_targets/page_decode.rs fuzzes PageCodec::verify, FileHeader::decode, and sealed_for (testing/sim/src/pages.rs:346-359,
  testing/sim/src/table.rs:318-345, testing/sim/src/table.rs:714-726, testing/fuzz/fuzz_targets/page_decode.rs:34-81).
  • Q12: no (no page is scanned more than needed on the hot path), and yes (the all-zero scan is O(1)-bounded on every valid page) — Pool cache hits skip verification, disk misses run one pre-seeded CRC32C pass over 8 slot bytes + 16,380 page bytes and one 64-byte
  reserve check, and stored == 0 && page[4..].iter().all(|&b| b == 0) inspects 4 bytes when stored != 0 or stops at page[4] (a non-zero PageType) on the 5th byte when stored == 0 (crates/buffer/src/page.rs:287-295, crates/buffer/src/page.rs:335-354,
  crates/buffer/src/page.rs:414-426, crates/buffer/src/pool.rs:912-915, crates/buffer/src/pool.rs:1186-1198).
  ──────
  4. Tests
  All tests were run both directly with cargo test and on Linux via COLUMNITE_TARGET_VOLUME=columnite-target-review-02 sh docker/test.sh cargo nextest run ....
  1. page::tests::lens_b_clean_room_reader_error_contract_and_zero_scan_bound (crates/buffer/src/page.rs:2333-2433)
      • Tries: Clean-room slot-0 and page reader from page.md + README.md alone; asymmetric 16-byte cluster ID byte order; 4-byte bursts across slot 0's CRC boundary (0..=32); all valid PageTypes at slots 1 and 2^32 - 1; 512-byte torn writes; PoolError::Page naming
      pages/main.db, slot, and page ID, and mapping SQLSTATE/hints.
      • Unchanged code (exit code 0):
        test page::tests::lens_b_clean_room_reader_error_contract_and_zero_scan_bound ... ok
        test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 80 filtered out; finished in 0.48s

      • One-line mutation (reverted): in crates/buffer/src/page.rs:637, Self::UnknownFormat { format: 1.., .. } → Self::UnknownFormat { .. } (maps format 0 to 0A000). Exit code 101:
        thread 'page::tests::lens_b_clean_room_reader_error_contract_and_zero_scan_bound' panicked at crates/buffer/src/page.rs:2423:13:
        assertion `left == right` failed: page 4242 in slot 4294967295 of pages/main.db: unknown hot-row page format 0
      left: SqlState(0A000)
     right: SqlState(XX001)
    test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 80 filtered out; finished in 0.50s
  2. page::tests::lens_b_format_one_alternate_page_size_database_is_not_corruption (crates/buffer/src/page.rs:2442-2496)
      • Tries: Reproduces F1 on intact 3-slot 8 KiB (24,576 B) and 4 KiB (12,288 B) Format 1 databases (with non-zero slot-1 space page and slot-2 mapping root, read via len.min(PAGE_SIZE) as Manifests::open does) and a full 32 KiB slot-0 slice, asserting 0A000.
      • Fails on unchanged code (exit code 101; Linux nextest exit code 100):
        thread 'page::tests::lens_b_format_one_alternate_page_size_database_is_not_corruption' panicked at crates/buffer/src/page.rs:2465:9:
        assertion `left == right` failed: intact 8 KiB page file misclassified as corruption: file header padding is not zero (hint: restore from a backup; `columnitectl check` lists every damaged page)
          left: SqlState(XX001)
       right: SqlState(0A000)
      test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 80 filtered out; finished in 0.00s
  3. dump_tests::lens_b_dump_page_verdict_equivalence_and_cluster_id_byte_order (tools/columnitectl/src/lib.rs:1520-1625)
      • Tries: Asymmetric --cluster-id hex byte order on slot 0 and slot 1; foreign slot 0 with/without --cluster-id; sparse Slot::MAX (4294967295) read isolation and 4294967296 exit code 2; refusal of sealed pages with a set reserved byte or newer page-type format
      (while still showing common header fields).
      • Unchanged code (exit code 0):
        test dump_tests::lens_b_dump_page_verdict_equivalence_and_cluster_id_byte_order ... ok
    test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 35 filtered out; finished in 0.00s
      • One-line mutation (reverted): in tools/columnitectl/src/lib.rs:345, reserved.and(header.map(|_| ())) → header.map(|_| ()) (prints ok when reserved bytes are set). Exit code 101:
        thread 'dump_tests::lens_b_dump_page_verdict_equivalence_and_cluster_id_byte_order' panicked at tools/columnitectl/src/lib.rs:1615:9:
    ...
    status: ok
    test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 35 filtered out; finished in 0.00s
  4. dump_tests::lens_b_dump_page_newer_smaller_page_file_does_not_claim_truncation (tools/columnitectl/src/lib.rs:1633-1656)
      • Tries: Reproduces F2 by running dump-page main.db 1 (with and without --cluster-id) on an intact 5-page 4 KiB Format 2 file (20,480 B).
      • Fails on unchanged code (exit code 101; Linux nextest exit code 100):
        thread 'dump_tests::lens_b_dump_page_newer_smaller_page_file_does_not_claim_truncation' panicked at tools/columnitectl/src/lib.rs:1650:13:
        slot 0 Format 2 diagnosis dropped for ["dump-page", "main.db", "1"]:
    slot: 1
    status: truncated: 4096 of 16384 bytes
    test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 35 filtered out; finished in 0.00s


  Test git diff
    diff --git a/crates/buffer/src/page.rs b/crates/buffer/src/page.rs
    index 2eaa579..3861c24 100644
    --- a/crates/buffer/src/page.rs
    +++ b/crates/buffer/src/page.rs
    @@ -2255,4 +2255,236 @@ mod tests {
                 }
             }
         }
    +
    +    // ---- Tests from the review of step 2 (lens B, 2B) ----
    +
    +    /// Clean-room slot-0 decoder derived strictly from `docs/format/page.md`,
    +    /// "File header" and "Verification".
    +    fn spec_decode_slot0(buf: &[u8]) -> Result<[u8; 16], SqlState> {
    +        if buf.len() != 16_384 {
    +            if buf.len() >= 36 && &buf[..8] == b"CLMNPAGE" {
    +                let stored = u32::from_le_bytes([buf[32], buf[33], buf[34], buf[35]]);
    +                let fmt = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
    +                if stored == spec_crc32c(&buf[..32]) && fmt >= 2 {
    +                    return Err(SqlState::FEATURE_NOT_SUPPORTED);
    +                }
    +            }
    +            return Err(SqlState::DATA_CORRUPTED);
    +        }
    +        if buf.iter().all(|&b| b == 0) || &buf[..8] != b"CLMNPAGE" {
    +            return Err(SqlState::DATA_CORRUPTED);
    +        }
    +        let stored = u32::from_le_bytes([buf[32], buf[33], buf[34], buf[35]]);
    +        if stored != spec_crc32c(&buf[..32]) {
    +            return Err(SqlState::DATA_CORRUPTED);
    +        }
    +        match u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]) {
    +            0 => return Err(SqlState::DATA_CORRUPTED),
    +            1 => {}
    +            _ => return Err(SqlState::FEATURE_NOT_SUPPORTED),
    +        }
    +        if buf[36..16_384].iter().any(|&b| b != 0) {
    +            return Err(SqlState::DATA_CORRUPTED);
    +        }
    +        let sz = u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]);
    +        if sz == 16_384 {
    +            let mut cid = [0u8; 16];
    +            cid.copy_from_slice(&buf[16..32]);
    +            Ok(cid)
    +        } else if sz.is_power_of_two() && (4_096..=65_536).contains(&sz) {
    +            Err(SqlState::FEATURE_NOT_SUPPORTED)
    +        } else {
    +            Err(SqlState::DATA_CORRUPTED)
    +        }
    +    }
    +
    +    /// Clean-room page builder derived strictly from `docs/format/page.md`,
    +    /// "Page header" and "Checksum".
    +    fn spec_build_raw_page(cluster: [u8; 16], raw_slot: u64, raw_type: u8) -> Vec<u8> {
    +        let mut raw_page = vec![0u8; 16_384];
    +        raw_page[4] = raw_type;
    +        raw_page[5] = 0x5C;
    +        raw_page[6..8].copy_from_slice(&1u16.to_le_bytes());
    +        raw_page[8..16].copy_from_slice(&0xFEDC_BA98_7654_3210u64.to_le_bytes());
    +        raw_page[16..24].copy_from_slice(&0x0123_4567_89AB_CDEFu64.to_le_bytes());
    +        raw_page[24..28].copy_from_slice(&0x8000_0007u32.to_le_bytes());
    +        raw_page[28..30].copy_from_slice(&0x1357u16.to_le_bytes());
    +        raw_page[30..32].copy_from_slice(&0x2468u16.to_le_bytes());
    +        raw_page[32] = 0xDE;
    +        raw_page[16_319] = 0xAD;
    +        spec_seal_page(cluster, raw_slot, &mut raw_page);
    +        raw_page
    +    }
    +
    +    /// Independent clean-room slot-0 and page reader built solely from
    +    /// `docs/format/page.md` and `docs/format/README.md`, checked against
    +    /// `FileHeader::decode`, `PageCodec::verify` and `PoolError::Page`:
    +    /// non-palindromic cluster IDs, slot boundaries `1` and `2^32 - 1`, 512-byte
    +    /// torn writes, 4-byte bursts across slot 0's CRC boundary, verification
    +    /// order, and `PoolError::Page` naming file, slot and page ID.
    +    #[test]
    +    fn lens_b_clean_room_reader_error_contract_and_zero_scan_bound() {
    +        use crate::pool::PoolError;
    +        use columnite_base::error::SqlError;
    +
    +        let asym_id: [u8; 16] = std::array::from_fn(|i| u8::try_from(i + 1).unwrap());
    +        let flipped_id: [u8; 16] = std::array::from_fn(|i| u8::try_from(16 - i).unwrap());
    +        let slot0 = FileHeader {
    +            cluster_id: asym_id,
    +        }
    +        .encode();
    +        assert_eq!(&slot0[16..32], &asym_id);
    +        assert_eq!(spec_decode_slot0(&slot0), Ok(asym_id));
    +        assert_eq!(FileHeader::decode(&slot0).unwrap().cluster_id, asym_id);
    +
    +        for start in 0..=32usize {
    +            let mut damaged = slot0.clone();
    +            damaged[start..start + 4]
    +                .iter_mut()
    +                .for_each(|b| *b ^= 0xA5);
    +            let err = FileHeader::decode(&damaged).unwrap_err();
    +            assert_eq!(err.sqlstate(), SqlState::DATA_CORRUPTED, "offset {start}");
    +            assert_eq!(spec_decode_slot0(&damaged), Err(SqlState::DATA_CORRUPTED));
    +        }
    +
    +        let asym_codec = PageCodec::new(asym_id);
    +        let flipped_codec = PageCodec::new(flipped_id);
    +        for raw_slot in [1u64, u64::from(u32::MAX)] {
    +            let s = slot(raw_slot);
    +            for raw_type in [1u8, 2, 3, 4, 5, 7] {
    +                let raw_page = spec_build_raw_page(asym_id, raw_slot, raw_type);
    +                assert_eq!(
    +                    spec_verify_page(asym_id, raw_slot, &raw_page, 0x0123_4567_89AB_CDEF),
    +                    Ok(())
    +                );
    +                let decoded = asym_codec
    +                    .verify(s, &raw_page, PageId::new(0x0123_4567_89AB_CDEF))
    +                    .unwrap();
    +                assert_eq!(
    +                    (decoded.page_type as u8, decoded.flags, decoded.format),
    +                    (raw_type, 0x5C, 1)
    +                );
    +                assert_eq!(decoded.page_lsn.get(), 0xFEDC_BA98_7654_3210);
    +                assert_eq!(decoded.owner.kind(), OwnerKind::Index(IndexId::new(7)));
    +                assert_eq!((decoded.count, decoded.free), (0x1357, 0x2468));
    +                assert!(matches!(
    +                    flipped_codec.verify(s, &raw_page, decoded.page_id),
    +                    Err(PageError::Checksum { .. })
    +                ));
    +
    +                let mut newer = raw_page.clone();
    +                newer[8..16].copy_from_slice(&0xFFFF_FFFF_FFFF_FFF0u64.to_le_bytes());
    +                newer[16_319] ^= 0x55;
    +                asym_codec.seal(s, &mut newer);
    +                for cut in (512..16_384).step_by(512) {
    +                    let mut torn = raw_page.clone();
    +                    torn[cut..].copy_from_slice(&newer[cut..]);
    +                    let code_res = asym_codec.verify(s, &torn, decoded.page_id);
    +                    let spec_res =
    +                        spec_verify_page(asym_id, raw_slot, &torn, decoded.page_id.get());
    +                    assert!(code_res.is_err() && spec_res.is_err(), "cut {cut}");
    +                }
    +            }
    +        }
    +
    +        let (target_page, target_slot, page_type) =
    +            (PageId::new(4242), Slot::MAX, PageType::HotRow);
    +        for (error, want_state, want_backup_hint) in [
    +            (PageError::NeverWritten, SqlState::DATA_CORRUPTED, true),
    +            (PageError::ReservedBytes, SqlState::DATA_CORRUPTED, true),
    +            (
    +                PageError::UnknownFormat {
    +                    page_type,
    +                    format: 0,
    +                },
    +                SqlState::DATA_CORRUPTED,
    +                true,
    +            ),
    +            (
    +                PageError::UnknownFormat {
    +                    page_type,
    +                    format: 2,
    +                },
    +                SqlState::FEATURE_NOT_SUPPORTED,
    +                false,
    +            ),
    +        ] {
    +            let pe = PoolError::Page {
    +                id: target_page,
    +                slot: target_slot,
    +                error,
    +            };
    +            let msg = pe.to_string();
    +            assert!(
    +                msg.contains("pages/main.db")
    +                    && msg.contains("4242")
    +                    && msg.contains(&target_slot.to_string())
    +            );
    +            assert_eq!(pe.sqlstate(), want_state, "{pe}");
    +            assert_eq!(pe.hint().unwrap().contains("backup"), want_backup_hint);
    +        }
    +    }
    +
    +    /// Reproduces Finding 1 (`docs/format/page.md`, Verification, lines 173-175):
    +    /// an intact Format 1 database created with another power-of-two page size
    +    /// in `4096..=65536` (where slot 1 = space page at `1 * page_size` and
    +    /// slot 2 = mapping root at `2 * page_size`) must yield SQLSTATE `0A000`
    +    /// (`FEATURE_NOT_SUPPORTED`), never `XX001` (`DATA_CORRUPTED`) with the
    +    /// `"restore from a backup"` hint.
    +    #[test]
    +    fn lens_b_format_one_alternate_page_size_database_is_not_corruption() {
    +        let build_db = |page_size: usize, slots: usize| -> Vec<u8> {
    +            let mut db = vec![0u8; page_size * slots];
    +            // Slot 0 (`0..page_size`): intact Format 1 header, zeros in `36..page_size`.
    +            db[..8].copy_from_slice(b"CLMNPAGE");
    +            db[8..12].copy_from_slice(&1u32.to_le_bytes());
    +            #[allow(clippy::cast_possible_truncation)]
    +            db[12..16].copy_from_slice(&(page_size as u32).to_le_bytes());
    +            db[16..32].copy_from_slice(&CLUSTER);
    +            let crc = spec_crc32c(&db[..32]);
    +            db[32..36].copy_from_slice(&crc.to_le_bytes());
    +            // Slot 1 (`page_size..2*page_size`): non-zero space page (`page.md`, File).
    +            if slots >= 2 {
    +                db[page_size + 4] = PageType::Space as u8;
    +                db[page_size + 6..page_size + 8].copy_from_slice(&1u16.to_le_bytes());
    +                db[page_size + 32..page_size + 40].copy_from_slice(&1u64.to_le_bytes());
    +                db[page_size + 40..page_size + 48].copy_from_slice(&3u64.to_le_bytes());
    +            }
    +            // Slot 2 (`2*page_size..3*page_size`): non-zero mapping root.
    +            if slots >= 3 {
    +                db[2 * page_size + 4] = PageType::Mapping as u8;
    +                db[2 * page_size + 6..2 * page_size + 8].copy_from_slice(&1u16.to_le_bytes());
    +            }
    +            db
    +        };
    +
    +        // 1. 3-slot 8 KiB database (24,576 bytes): `Manifests::open` and `dump-page`
    +        //    read `&db[..db.len().min(PAGE_SIZE)]` = 16,384 bytes (spanning slot 0 + slot 1).
    +        let db_8k = build_db(8_192, 3);
    +        let err_8k = FileHeader::decode(&db_8k[..db_8k.len().min(PAGE_SIZE)]).unwrap_err();
    +        assert_eq!(
    +            err_8k.sqlstate(),
    +            SqlState::FEATURE_NOT_SUPPORTED,
    +            "intact 8 KiB page file misclassified as corruption: {err_8k} (hint: {})",
    +            err_8k.hint()
    +        );
    +
    +        // 2. 3-slot 4 KiB database (12,288 bytes): `Manifests::open` reads 12,288 bytes.
    +        let db_4k = build_db(4_096, 3);
    +        let err_4k = FileHeader::decode(&db_4k[..db_4k.len().min(PAGE_SIZE)]).unwrap_err();
    +        assert_eq!(
    +            err_4k.sqlstate(),
    +            SqlState::FEATURE_NOT_SUPPORTED,
    +            "intact 4 KiB page file misclassified as corruption: {err_4k}"
    +        );
    +
    +        // 3. Full 32 KiB slot 0 buffer (`0..32768`, padding `36..32768` all zero).
    +        let slot0_32k = build_db(32_768, 1);
    +        let err_32k = FileHeader::decode(&slot0_32k).unwrap_err();
    +        assert_eq!(
    +            err_32k.sqlstate(),
    +            SqlState::FEATURE_NOT_SUPPORTED,
    +            "intact 32 KiB slot 0 misclassified as corruption: {err_32k}"
    +        );
    +    }
     }
    diff --git a/tools/columnitectl/src/lib.rs b/tools/columnitectl/src/lib.rs
    index b3344db..c5d57b8 100644
    --- a/tools/columnitectl/src/lib.rs
    +++ b/tools/columnitectl/src/lib.rs
    @@ -1509,4 +1509,148 @@ mod dump_tests {
             );
             assert!(parse_args(["dump-page", "main.db", "4294967296"]).is_err());
         }
    +
    +    // ---- Tests from the review of step 2 (lens B, 2B) ----
    +
    +    /// Verifies `dump-page` with a non-palindromic cluster ID, foreign/damaged/newer
    +    /// slot 0 with and without `--cluster-id`, slot boundaries `0`, `2^32 - 1` and
    +    /// `2^32`, common-header rendering on newer page-type formats, and exact refusal
    +    /// agreement with `PageCodec::verify` (including set reserved bytes).
    +    #[test]
    +    fn lens_b_dump_page_verdict_equivalence_and_cluster_id_byte_order() {
    +        use std::cell::RefCell;
    +
    +        let asym_id: [u8; 16] = std::array::from_fn(|i| u8::try_from(i + 1).unwrap());
    +        let asym_hex = "0102030405060708090a0b0c0d0e0f10";
    +        let rev_hex = "100f0e0d0c0b0a090807060504030201";
    +
    +        let mut db = FileHeader {
    +            cluster_id: asym_id,
    +        }
    +        .encode();
    +        let mut p1 = vec![0u8; PAGE_SIZE];
    +        let mut h1 = PageHeader::new(PageType::Space, PageId::new(1 << 63), Owner::SYSTEM);
    +        (h1.flags, h1.page_lsn, h1.count, h1.free) = (0x7E, Lsn::new(8192), 11, 48);
    +        h1.write_to(&mut p1);
    +        let codec = PageCodec::new(asym_id);
    +        codec.seal(Slot::MIN, &mut p1);
    +        db.extend_from_slice(&p1);
    +
    +        // 1. Asymmetric `--cluster-id` byte order matches file bytes `16..32` on slot 0 and slot 1.
    +        let (out0_ok, _, c0) = exec_bytes(
    +            &["dump-page", "main.db", "0", "--cluster-id", asym_hex],
    +            &db,
    +        );
    +        assert_eq!(c0, ExitCode::SUCCESS);
    +        assert!(out0_ok.contains(asym_hex) && out0_ok.ends_with("status: ok\n"));
    +        let (out0_rev, _, _) =
    +            exec_bytes(&["dump-page", "main.db", "0", "--cluster-id", rev_hex], &db);
    +        assert!(out0_rev.ends_with("status: file header of another database\n"));
    +        let (out1_ok, _, _) = exec_bytes(
    +            &["dump-page", "main.db", "1", "--cluster-id", asym_hex],
    +            &db,
    +        );
    +        assert!(out1_ok.contains("type: space (2)\n") && out1_ok.ends_with("status: ok\n"));
    +        let (out1_rev, _, _) =
    +            exec_bytes(&["dump-page", "main.db", "1", "--cluster-id", rev_hex], &db);
    +        assert!(out1_rev.contains("status: checksum mismatch"));
    +
    +        // 2. Foreign slot 0 overwritten onto database `asym_id`: `--cluster-id` recovers slot 1.
    +        let mut foreign_s0 = db.clone();
    +        foreign_s0[..PAGE_SIZE].copy_from_slice(
    +            &FileHeader {
    +                cluster_id: [9; 16],
    +            }
    +            .encode(),
    +        );
    +        let (out_no_flag, _, _) = exec_bytes(&["dump-page", "main.db", "1"], &foreign_s0);
    +        assert!(out_no_flag.contains("status: checksum mismatch"));
    +        let (out_with_flag, _, _) = exec_bytes(
    +            &["dump-page", "main.db", "1", "--cluster-id", asym_hex],
    +            &foreign_s0,
    +        );
    +        assert!(out_with_flag.ends_with("status: ok\n"));
    +
    +        // 3. Slot `2^32 - 1` reads only `(Slot::MAX * 16384, 16384)` and `(0, 16384)`; `2^32` exits 2.
    +        let mut p_max = vec![0u8; PAGE_SIZE];
    +        h1.write_to(&mut p_max);
    +        codec.seal(Slot::MAX, &mut p_max);
    +        let max_off = slot_offset(Slot::MAX);
    +        let calls = RefCell::new(Vec::new());
    +        let (mut out, mut err) = (Vec::new(), Vec::new());
    +        let sparse_read = |_: &str, range: Option<(u64, usize)>| {
    +            calls.borrow_mut().push(range);
    +            match range {
    +                Some((0, PAGE_SIZE)) => Ok(db[..PAGE_SIZE].to_vec()),
    +                Some((off, PAGE_SIZE)) if off == max_off => Ok(p_max.clone()),
    +                _ => Ok(Vec::new()),
    +            }
    +        };
    +        let code = run_with(
    +            ["dump-page", "main.db", "4294967295"],
    +            &sparse_read,
    +            &mut out,
    +            &mut err,
    +        );
    +        assert_eq!((code, err.is_empty()), (ExitCode::SUCCESS, true));
    +        assert_eq!(
    +            calls.into_inner(),
    +            vec![Some((max_off, PAGE_SIZE)), Some((0, PAGE_SIZE))]
    +        );
    +        let out_max = String::from_utf8(out).unwrap();
    +        assert!(out_max.starts_with("slot: 4294967295\n") && out_max.ends_with("status: ok\n"));
    +        let (_, err_oob, code_oob) = exec_bytes(&["dump-page", "main.db", "4294967296"], &db);
    +        assert_eq!(code_oob, ExitCode::from(2));
    +        assert!(err_oob.contains("beyond the last slot"));
    +
    +        // 4. Sealed page with reserved byte set or newer page-type format: never `status: ok`.
    +        let mut res_set = p1.clone();
    +        res_set[16_320] = 0x01;
    +        let mut crc_input = asym_id.to_vec();
    +        crc_input.extend_from_slice(&1u64.to_le_bytes());
    +        crc_input.extend_from_slice(&res_set[4..]);
    +        let crc = columnite_base::crc32c::crc32c(&crc_input);
    +        res_set[..4].copy_from_slice(&crc.to_le_bytes());
    +        let out_res = dump_page(Some(Slot::MIN), &res_set, &Ok(codec));
    +        assert!(
    +            out_res.ends_with("status: reserved bytes at the end of the page are not zero\n"),
    +            "{out_res}"
    +        );
    +
    +        let mut v2_type = p1;
    +        v2_type[6..8].copy_from_slice(&2u16.to_le_bytes());
    +        codec.seal(Slot::MIN, &mut v2_type);
    +        let out_v2 = dump_page(Some(Slot::MIN), &v2_type, &Ok(codec));
    +        assert!(!out_v2.ends_with("status: ok\n") && out_v2.contains("page_lsn: 8192\n"));
    +    }
    +
    +    /// Reproduces Finding 2 (`docs/format/page.md`, Inspecting a file, lines 193-195):
    +    /// when slot 0 is intact with `format > 1` (e.g. a 5-page 4 KiB Format 2 file of
    +    /// 20,480 bytes), `dump-page` on `slot >= 1` must always report the unsupported
    +    /// file format / `"checksum not checked"` rather than silently dropping slot 0's
    +    /// Format 2 diagnosis and claiming `status: truncated: 4096 of 16384 bytes`.
    +    #[test]
    +    fn lens_b_dump_page_newer_smaller_page_file_does_not_claim_truncation() {
    +        let mut v2_4k = vec![0xCCu8; 5 * 4_096]; // 5 intact 4 KiB pages = 20,480 bytes
    +        v2_4k[..8].copy_from_slice(b"CLMNPAGE");
    +        v2_4k[8..12].copy_from_slice(&2u32.to_le_bytes());
    +        v2_4k[12..16].copy_from_slice(&4_096u32.to_le_bytes());
    +        v2_4k[16..32].copy_from_slice(&ID);
    +        let crc = columnite_base::crc32c::crc32c(&v2_4k[..32]);
    +        v2_4k[32..36].copy_from_slice(&crc.to_le_bytes());
    +
    +        let hex_id = "ab".repeat(16);
    +        for args in [
    +            &["dump-page", "main.db", "1"][..],
    +            &["dump-page", "main.db", "1", "--cluster-id", &hex_id][..],
    +        ] {
    +            let (out, err, code) = exec_bytes(args, &v2_4k);
    +            assert_eq!(code, ExitCode::SUCCESS);
    +            assert!(err.is_empty());
    +            assert!(
    +                out.contains("unknown page file format 2"),
    +                "slot 0 Format 2 diagnosis dropped for {args:?}:\n{out}"
    +            );
    +        }
    +    }
     }
  ──────
  5. Limits

  • Long soak / nightly fuzzing not run: I ran the full 157-test cargo nextest suite in Linux Docker (columnite-buffer, columnitectl, columnite-sim, including 300-seed pages and 150-seed table/storage), but did not run the 100,000-seed --profile sim soak or 600-
  second cargo +nightly fuzz run (page_decode / pages). Notice also that dump_page itself has no dedicated fuzz target (page_decode fuzzes PageCodec and FileHeader only).
  • Out-of-scope steps: Per-type page body layouts (mapping, B+tree, hot row, system root) and WAL record formats were not audited beyond the PageCodec/PageMut/PoolError contract boundary (docs/format/wal.md was not read).
  • Rule 1 confirmation: Confirmed. Before writing these findings, I read only the code, the brief (docs/review/phase-1/step-02-page-format.md), and the documents named in the brief (docs/format/page.md, docs/format/README.md, docs/design/05-phase-1-decisions.md,
  docs/adr/0020-cryptography-policy.md). I did not read docs/review/reports/, docs/review/audits/, commit messages, git log, or git show.
````

## Disposition

The reviewer's two failing tests failed again on `28ade33`. All fixes are in `bb1c713`.

| Finding | Outcome |
| --- | --- |
| F1 another page size in format 1 | Fixed with the reviewer's option (a), after an EGM review (P1-A28): format 1 has 16384-byte pages, any other size is damage, and a new size raises the format, which the frozen bytes already report as newer for a slot 0 of any length. The reviewers found that the manifest made the same promise for any page or segment size; it follows. They also corrected the premise: 32 and 64 KiB worked, since readers take at most 16384 bytes, and are now damage on purpose. The reviewer's test now pins the rule, for format 1 and 2, read whole and as the opening reads it. This supersedes F5 of the lens A follow-up 5 of 2026-12-12. |
| F2 a short slot of a newer file | Fixed: slot 0's verdict is printed first, also past the end of the file. |
| F3 the page hint | Fixed: "restore from a backup; do not delete WAL or manifest files", as its siblings say. |
| F4.1 exit codes | Fixed in the usage text, `run_with`'s doc and `page.md`. |
| F4.2 the cluster ID and a second vector | Fixed: `page.md` gives the byte order and a vector with ID `00 01 … 0F`, checksum `0xC9B204FE`, pinned by a test against the specification and `seal`. |
| F4.3 `is_unsupported` patterns | Fixed with F1: only formats from 2 on. |
| F4.4 reserved bytes in WAL images | Fixed in `page.md`: images end at byte 16320 and restoring one zeroes the rest. |
| Limits: no fuzz target for `dump-page` | Not added: it reads through `FileHeader::decode` and `PageCodec::verify`, which `page_decode` fuzzes. |

The reviewer's tests are kept under plain names.
