# Phase 1 review, step 2 (page format), lens A, commit 192deb5

- **Reviewer:** Gemini 4 Carbon, high effort, run by the maintainer (`agy`)
- **Author model:** Claude Opus 5.5
- **Brief:** [step-02-page-format.md](../phase-1/step-02-page-format.md), lens A
- **Verdict:** reject. All findings were checked; what was done with each is under
  [Disposition](#disposition).

The report follows as pasted from the terminal, which wrapped its lines. The `git diff` of the
reviewer's tests is reproduced from the checkout the review ran in.

````text
 1. Verdict
  reject — Two defects in slot-0 decoding and PageError classification (crates/buffer/src/page.rs:500-525, crates/buffer/src/page.rs:618-635) fall in the brief's blocking class ("a 'yes' to the first question of 5" and "a wrong SQLSTATE ... in 8"), reproduced by
  tests that fail on the unchanged code. Three non-blocking defects (PageCodec::sealed_for on all-zero pages, missing fuzz/misdirected-write coverage, and stale PageType::Space = 2 documentation) are also reported.
  ──────
  2. Findings

  F1 (Blocking — Q5, Q8, Q9): FileHeader::decode and PageError::is_unsupported report damaged Format 1 headers and impossible page sizes as 0A000 (FEATURE_NOT_SUPPORTED) instead of XX001 (DATA_CORRUPTED)

  • Location: crates/buffer/src/page.rs:518-524, crates/buffer/src/page.rs:618-635; downstream impact in tools/columnitectl/src/lib.rs:444-453 and crates/storage/src/manifests.rs:212.
  • Scenario:
      1. Single-bit rot in unchecksummed Format 1 slot-0 padding: docs/format/page.md:172-173 keeps page_size as a Format 1 header field so a future release can write another page size (e.g., 32_768 or 65_536) without raising FILE_FORMAT. In Format 1, the header CRC
      at 32..36 covers only 0..32; bytes 36..page_size of slot 0 have no checksum and must be zero (docs/format/page.md:38, docs/format/page.md:48-50). If a Format 1 file with page_size = 32_768 suffers a deterministic 1-bit flip at byte 100 of slot 0 (or a torn
      write in sectors 1..=31), crc32c(&slot[..32]) still holds with probability 1, and FileHeader::decode returns Err(PageError::PageSize(32768)) at line 519 before checking slot[36..] at line 522 — reporting damaged data as 0A000 instead of XX001.
      2. Impossible PageSize(0) (and non-page sizes such as 1..=95, non-powers of two, or > 65_536): PageError::is_unsupported() excludes format 0 in UnknownFormat { format: 1.., .. } and UnknownFileFormat(1..) because format 0 can never be issued, yet matches
      Self::PageSize(_) unconditionally — including PageSize(0) (0-byte pages). A defective writer that leaves page_size zeroed before computing the header CRC (or a 2⁻³² CRC collision on 12..36) produces 0A000 ("open with a newer release") instead of XX001, and
      causes columnitectl dump-page main.db 1 --cluster-id <HEX> (tools/columnitectl/src/lib.rs:451) to reject --cluster-id.
  • Evidence: Test lens_a_impossible_page_size_and_damaged_padding_must_be_xx001 fails on the unchanged code (left: SqlState(0A000), right: SqlState(XX001)).
  • Suggested fix: In PageError::is_unsupported, accept only plausible page sizes (e.g., Self::PageSize(n) if n.is_power_of_two() && (4096..=65_536).contains(n)). In FileHeader::decode, for format == FILE_FORMAT, check slot[FILE_HEADER_LEN..slot.len().min(size as
  usize)].iter().any(|&b| b != 0) (returning FileHeaderPadding, XX001) before returning PageSize(size).
  F2 (Blocking / Medium — Q5, Q8, Q9): FileHeader::decode checks slot.len() != PAGE_SIZE before the frozen 36-byte header, misreporting intact non-16 KiB future-format files as XX001 (DATA_CORRUPTED)
  • Location: crates/buffer/src/page.rs:500-517; callers crates/storage/src/manifests.rs:585-592 and tools/columnitectl/src/lib.rs:252-260.
  • Scenario: docs/format/page.md:46-50 freezes only bytes 0..8 (CLMNPAGE), 8..12 (format), and 32..36 (CRC32C(0..32)), not a minimum 16 KiB file size. If a later release introduces Format 2 with 4 KiB pages, a newly created 3-slot database (header, space page,
  mapping root) is 12,288 bytes. On open, check_page_file (crates/storage/src/manifests.rs:585) reads len.min(PAGE_SIZE) = 12_288 bytes and calls FileHeader::decode(&slot), which hits if slot.len() != PAGE_SIZE at line 500 and returns PageError::WrongSize(12288)
  (XX001, hint "restore the database from a backup") instead of UnknownFileFormat(2) (0A000). Passing a full 64 KiB Format 2 slot-0 buffer to FileHeader::decode fails identically with WrongSize(65536) (XX001), and dump-page main.db 0 prints truncated: 12288 of 16384
  bytes. Compare Manifest::decode (crates/storage/src/manifest.rs:113-127), which checks the frozen 36-byte prefix before checking file.len() != MANIFEST_SIZE.
  • Evidence: Test lens_a_future_file_format_non_16k_buffer_is_unsupported_not_corrupt fails on the unchanged code (left: WrongSize(12288), right: UnknownFileFormat(2)).
  • Suggested fix: If slot.len() >= FILE_HEADER_LEN and slot[..8] == FILE_MAGIC and u32_at(slot, 32) == crc32c(&slot[..32]) and u32_at(slot, 8) != FILE_FORMAT, return Err(PageError::UnknownFileFormat(u32_at(slot, 8))) before requiring slot.len() == PAGE_SIZE (and
  likewise in dump_page for slot == None).
  F3 (Non-blocking — Q4): PageCodec::sealed_for has no unit tests and falsely matches an unwritten all-zero buffer to a valid Slot
  • Location: crates/buffer/src/page.rs:363-371.
  • Scenario: For 1 - 2⁻³² of cluster IDs, one valid Slot s^* ∈ [1, 2³² - 1] satisfies CRC32C(cluster_id || s* || [0; 16380]) == 0 (e.g., s^* = Slot(1) for *b"columnite-db\x36\x41\x01\x9b"). verify_checksum guards against this at crates/buffer/src/page.rs:415, but
  pub fn sealed_for omits the all-zero check and returns Some(Slot(1)) on &[0u8; PAGE_SIZE]. The current engine caller (crates/storage/src/verify.rs:113-118) only invokes sealed_for after verify returns Err(PageError::Checksum { .. }), so an all-zero slot is not
  accepted as data, but any direct caller of sealed_for gets a false misdirected-write attribution.
  • Evidence: Test lens_a_sealed_for_rejects_never_written_all_zero_slot fails on the unchanged code (left: Some(Slot(1)), right: None).
  • Suggested fix: Return None in sealed_for when stored == 0 && page[4..].iter().all(|&b| b == 0) (or check self.verify_checksum(slot, page).is_ok()).

  F4 (Non-blocking — Q11): No fuzz target reaches PageCodec::verify, FileHeader::decode, or dump_page, and no simulator scenario checks the error of a misdirected write in pages/main.db

  • Location: testing/fuzz/fuzz_targets/pages.rs:54-97, testing/sim/src/pages.rs:346-359, testing/sim/src/table.rs:310-339, testing/sim/src/oracle.rs:263-266.
  • Scenario: (1) fuzz_targets/pages.rs mutates an in-memory PageMut and calls Node::open, HotPage::open, and System::read; none of the four fuzz targets in testing/fuzz/fuzz_targets/ invokes PageCodec::verify, FileHeader::decode, or dump_page, and proptests in
  page.rs:1101-1139 test only fixed PAGE_SIZE buffers without resealing FileHeader. (2) sim::pages injects neither bit rot nor misdirected writes. sim::table (storage mode, silent = true) checks XX001 + "slot {slot}" + "checksum" when bit rot hits pages/main.db
  alone (testing/sim/src/table.rs:328-338), but when a misdirected write hits pages/main.db, oracle::expect sets StateCheck::Skip and explain sets others = true and excuses any Trouble::Wrong(_) (testing/sim/src/table.rs:310-313) — including non-XX001 TableErrors —
  without checking that the overwritten destination slot fails with XX001.
  • Suggested fix: Add a page_decode fuzz target (arbitrary lengths + XOR-mutated-and-resealed inputs into verify, FileHeader::decode, and dump_page, modeled on testing/fuzz/fuzz_targets/manifest.rs:40-74), and do not let StateCheck::Skip excuse non-XX001 errors in
  table.rs:169, 310.

  F5 (Non-blocking — Q2, Q10): Stale documentation and test lists still treat PageType::Space = 2 as reserved
  • Location: crates/buffer/src/page.rs:57-58, docs/design/05-phase-1-decisions.md:96, docs/design/05-phase-1-decisions.md:1305, docs/format/page.md:94, crates/buffer/src/page.rs:774, crates/buffer/src/page.rs:1119, crates/buffer/src/page.rs:1143,
  crates/buffer/src/page.rs:1579.
  • Scenario: page.md:77, 162 and PageType::from_u8 (page.rs:86) agree that 2 is Space (added by P1-A20), so readers agree on disk bytes, but PageType's rustdoc (page.rs:57-58) and P1-D2 (05-phase-1-decisions.md:96) still state 2 is reserved (free-space), page.md:94
  omits 2 from layout cross-references, and four tests in page.rs omit 2 from valid-type lists.
  • Suggested fix: Update page.rs:57-58, page.md:94, P1-A20's header (05-phase-1-decisions.md:1305), and the four test lists to include PageType::Space (2).
  ──────
  3. Answers
  • Q1: yes — Every field in PageHeader (write_to/read_from) and FileHeader (encode/decode) is written and read little-endian at the exact offsets and widths of page.md, and all 16,384 bytes of both slot 0 (0..36 header + 36..16384 zero) and page slots (0..32 header +
  32..16320 BODY + 16320..16384 zero reserve) are specified (crates/buffer/src/page.rs:40-48, crates/buffer/src/page.rs:236-278, crates/buffer/src/page.rs:480-528).
  • Q2: yes — verify rejects in page.md's exact order (NeverWritten -> Checksum -> ReservedBytes -> BadType -> BadOwner -> UnknownFormat -> WrongPage) and accepts every valid page; PageType::from_u8 matches page.md's type table and Verification list (1..=5 and 7,
  though PageType's doc comment at page.rs:57 is stale); and no input of any length can panic verify, verify_checksum, read_from, check_reserved, or FileHeader::decode because each checks len != PAGE_SIZE before indexing (crates/buffer/src/page.rs:83-93,
  crates/buffer/src/page.rs:254-295, crates/buffer/src/page.rs:406-451, crates/buffer/src/page.rs:499-528).
  • Q3: yes — Every 1-bit flip and every error confined to 4 consecutive bytes (including 1..5, 2..6, 3..7 across the stored checksum, proven by GF(2) linear independence of all 32-bit byte-aligned windows) is always rejected; every wrong-slot write in 1..=2^32 - 1
  differs only in a ≤ 32-bit burst and is always rejected; and no slot outside 1..=2^32 - 1 can reach PageCodec because Slot wraps a private NonZeroU32 with Slot::new rejecting 0 and > u32::MAX under #![forbid(unsafe_code)] (crates/base/src/id.rs:126-158,
  crates/buffer/src/lib.rs:15, crates/buffer/src/page.rs:349-354, crates/buffer/src/page.rs:1491-1529, crates/buffer/src/page.rs:1635-1654).
  • Q4: no — All-zero slots (NeverWritten) and slot-0/page cross-overwrites (BadMagic when a page overwrites slot 0 since type ∈ {1.. = 5, 7} ≠ 'P'; BadType(0x50) when slot 0 overwrites a page) are deterministically rejected, foreign pages fail except in the
  unavoidable 2⁻³² affine slot s ^ (crc(a) ^ crc(b)) when page_id also matches (and foreign slot 0 is rejected by the opener at crates/storage/src/manifests.rs:593-597), and NeverWritten before CRC is sound (yes) and hides no damage (no: stored == 0 && page[4..].
  iter().all(|&b| b == 0) requires all 16,384 bytes to be zero, though diagnostic helper PageCodec::sealed_for at crates/buffer/src/page.rs:363-371 omits that check; see crates/buffer/src/page.rs:415-421, crates/buffer/src/page.rs:503-508).
  • Q5: yes — Damage can be reported as 0A000 (1-bit rot in unchecksummed 36..16384 of a Format 1 page_size = 32768 header, or an impossible PageSize(0), returns PageSize(_) -> 0A000 at crates/buffer/src/page.rs:518-524, crates/buffer/src/page.rs:618-625); format 0
  is always XX001 (yes, lines 621-622); FileHeader::decode checks only buffer length, all-zero, and FILE_MAGIC before the CRC (no other header fields, lines 500-513); and a later format < 16 KiB (or passed as a non-16 KiB slice) is misread as XX001 WrongSize because
  line 500 checks slot.len() != PAGE_SIZE before the frozen 36-byte prefix (no).
  • Q6: yes — verify refuses any non-zero reserved byte with ReservedBytes (XX001) right after a passing checksum (crates/buffer/src/page.rs:441-442), seal asserts check_reserved before mutating page[..4] (crates/buffer/src/page.rs:388-397), and no caller in the
  engine can reach seal with set reserved bytes from disk or the log: disk reads reject them in Pool::read -> verify (crates/buffer/src/pool.rs:914), WAL images carry only IMAGE = BODY.end = 16,320 bytes and PageMut::restore fills 16320..16384 with 0
  (crates/buffer/src/change.rs:14, crates/buffer/src/access.rs:150-153), and PageMut::body panics on any write past 16,320 before WalGroup::finish (crates/buffer/src/access.rs:166-172, crates/buffer/src/pool.rs:664).
  • Q7: yes — An independent RFC 3720 CRC32C implementation from page.md and README.md alone reproduces 0x2C4CB751 (51 B7 4C 2C), and the engine stores page_lsn as the record's end LSN both on live commits (ends.of(last) at crates/buffer/src/pool.rs:668, normalized
  end from crates/wal/src/buffer.rs:258, crates/wal/src/buffer.rs:339-341) and in redo (record.end() at crates/buffer/src/pool.rs:1066, start + len from crates/wal/src/record.rs:282-284).
  • Q8: no — PageError::PageSize(0) (and impossible non-page sizes) maps to 0A000 instead of XX001 (crates/buffer/src/page.rs:618-635); PoolError::Page does name the file (pages/main.db), slot, and page ID (crates/buffer/src/pool/error.rs:70-75); and hints do not
  advise deleting WAL/manifest files, except that Finding F2 causes < 16 KiB future-format files to hit WrongSize (XX001) with the "restore from a backup" hint (crates/buffer/src/page.rs:640-645, crates/storage/src/manifests.rs:273-276).
  • Q9: yes — dump-page opens read-only, reads only the requested slot (once for slot 0) plus slot 0 for slots ≥ 1, never prints status: ok when verify would fail (apart from page_id, modulo F1's PageSize(0) effect on --cluster-id), handles damaged/newer/foreign
  slot 0, --cluster-id, truncated files, and slots 0, 2^32 - 1, 2^32 (usage exit code 2), and intentionally returns exit code 0 on damaged pages as documented in run_with's rustdoc (tools/columnitectl/src/lib.rs:194-206, tools/columnitectl/src/lib.rs:249-347,
  tools/columnitectl/src/lib.rs:387-390, tools/columnitectl/src/lib.rs:428-471, tools/columnitectl/src/lib.rs:540-550).
  • Q10: no — page.md's type table/Verification list and PageType::from_u8 agree on valid types (1..=5, 7) and P1-D14's 64-byte reserve (16320..16384), so no reader disagrees on interpreted bytes, but P1-D2 (docs/design/05-phase-1-decisions.md:96) and PageType's doc
  comment (crates/buffer/src/page.rs:57-58) still claim type 2 is reserved (free-space), and docs/format/page.md:94 omits type 2.
  • Q11: no — sim::pages injects neither bit rot nor misdirected writes (testing/sim/src/pages.rs:350-358); sim::table (storage mode) checks XX001 + "slot {slot}" + "checksum" for bit rot in pages/main.db, but skips error and state checks (StateCheck::Skip, others =
  true) when a misdirected write hits pages/main.db (testing/sim/src/table.rs:310-338, testing/sim/src/oracle.rs:263-266); and no fuzz target reaches PageCodec::verify or FileHeader::decode (testing/fuzz/fuzz_targets/pages.rs:54-97), leaving only fixed-length
  proptests in page.rs:1101-1139.
  • Q12: no — No page is scanned more than needed on the hot path (PageCodec::new precomputes crc32c(&cluster_id), verify runs one CRC32C pass over page[4..16384] plus a 64-byte reserve check, and Pin::read serves cached frames with zero checks), and the all-zero
  scan is O(1) bounded on every valid page because stored == 0 short-circuits (1 - 2⁻³²) and otherwise page[4..].iter().all(|&b| b == 0) stops at byte 4 (page_type != 0) (crates/buffer/src/page.rs:338, crates/buffer/src/page.rs:415-418, crates/buffer/src/pool.rs:914,
  crates/buffer/src/pool.rs:1316-1320).
  ──────
  4. Tests
  1. page::tests::lens_a_impossible_page_size_and_damaged_padding_must_be_xx001 (crates/buffer/src/page.rs:2077)
      • Tries: Constructs a Format 1 FileHeader with page_size = 32_768, valid header CRC, and a 1-bit flip at byte 100 (unchecksummed Format 1 zero padding), plus a Format 1 FileHeader with page_size = 0; asserts both decode as XX001 (DATA_CORRUPTED).
      • Mutation: None needed — fails on the unchanged code (Finding F1).
      • Output (unchanged code, exit code 101):
        thread 'page::tests::lens_a_impossible_page_size_and_damaged_padding_must_be_xx001' panicked at crates/buffer/src/page.rs:2091:9:
        assertion `left == right` failed: 1-bit rot in Format 1 slot-0 padding reported as 0A000
          left: SqlState(0A000)
     right: SqlState(XX001)
      test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 78 filtered out; finished in 0.00s
  2. page::tests::lens_a_future_file_format_non_16k_buffer_is_unsupported_not_corrupt (crates/buffer/src/page.rs:2055)
      • Tries: Builds intact Format 2 headers (using only the frozen 36-byte prefix from page.md:46-50) in 12,288-byte (3 × 4 KiB slots, matching check_page_file's len.min(PAGE_SIZE) read), 8,192-byte, and 65,536-byte buffers; asserts UnknownFileFormat(2) (0A000).
      • Mutation: None needed — fails on the unchanged code (Finding F2).
      • Output (unchanged code, exit code 101):
        thread 'page::tests::lens_a_future_file_format_non_16k_buffer_is_unsupported_not_corrupt' panicked at crates/buffer/src/page.rs:2070:13:
        assertion `left == right` failed: len 12288
          left: WrongSize(12288)
     right: UnknownFileFormat(2)
    test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 78 filtered out; finished in 0.00s
  3. page::tests::lens_a_sealed_for_rejects_never_written_all_zero_slot (crates/buffer/src/page.rs:2109)
      • Tries: Calls codec.sealed_for(&[0u8; PAGE_SIZE], [s]) on the zero-CRC (cluster_id, slot) pairs where verify_checksum returns Err(PageError::NeverWritten).
      • Mutation: None needed — fails on the unchanged code (Finding F3).
      • Output (unchanged code, exit code 101):
        thread 'page::tests::lens_a_sealed_for_rejects_never_written_all_zero_slot' panicked at crates/buffer/src/page.rs:2122:13:
        assertion `left == right` failed: unwritten all-zero buffer matched slot 1
          left: Some(Slot(1))
     right: None
    test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 78 filtered out; finished in 0.00s
  4. page::tests::lens_a_zero_except_one_byte_arbitrary_lengths_and_all_types (crates/buffer/src/page.rs:2142)
      • Tries: Probes every single-byte non-zero offset 0..16384 over an otherwise all-zero page (including on the zero-CRC slot and in FileHeader::decode) to verify NeverWritten never hides damage; checks arbitrary lengths 0..=96 and 16310..=16400 across all
      decoders for panics; tests all 6 valid PageTypes (1..=5, 7, including Space = 2) at Slot::MIN and Slot::MAX against all 32 single-bit wrong-slot moves and slot-0 cross-overwrites.
      • Output (unchanged code, macOS and COLUMNITE_TARGET_VOLUME=columnite-target-review-02 sh docker/test.sh, exit code 0):
        test page::tests::lens_a_zero_except_one_byte_arbitrary_lengths_and_all_types ... ok
        test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 78 filtered out; finished in 6.36s
      • Mutation (reverted): In crates/buffer/src/page.rs:415, changed page[4..].iter().all(|&b| b == 0) to page[4..HEADER_SIZE].iter().all(|&b| b == 0).
      • Output (mutated, exit code 101):
        assertion `left != right` failed: damage at byte 32 (0x1) hidden as NeverWritten
          left: NeverWritten
         right: NeverWritten
        test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 78 filtered out; finished in 0.00s
  5. dump_tests::lens_a_dump_page_verdict_matches_verify_across_types_reserves_and_slots (tools/columnitectl/src/lib.rs:1416)
      • Tries: Checks dump_page for panic-freedom and absence of status: ok across wrong buffer lengths, all 256 type bytes (including Space = 2) sealed at Slot::MAX, resealed reserved-bit flips in 16320..16384, and parse_args at slots 0, 2^32 - 1, and 2^32.
      • Output (unchanged code, exit code 0):
        test dump_tests::lens_a_dump_page_verdict_matches_verify_across_types_reserves_and_slots ... ok
        test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 33 filtered out; finished in 0.01s
      • Mutation (reverted): In tools/columnitectl/src/lib.rs:340, changed (checksum, reserved.and(header.map(|_| ()))) to (checksum, header.map(|_| ())).
      • Output (mutated, exit code 101):
        thread 'dump_tests::lens_a_dump_page_verdict_matches_verify_across_types_reserves_and_slots' panicked at tools/columnitectl/src/lib.rs:1460:13:
        bit 130560: slot: 1 ... status: ok
        test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 33 filtered out; finished in 0.01s
  Full test diff (git diff)
    diff --git a/crates/buffer/src/page.rs b/crates/buffer/src/page.rs
    index 3692390..37ee90c 100644
    --- a/crates/buffer/src/page.rs
    +++ b/crates/buffer/src/page.rs
    @@ -2047,4 +2047,197 @@ mod tests {
                 }
             }
         }
    +
    +    // ---- ADR 0021 Phase 1 step 2 review (Lens A, durability and corruption) ----
    +
    +    /// Finding 1 (Q5): `page.md` freezes only bytes `0..8` (magic), `8..12`
    +    /// (format) and `32..36` (CRC32C of `0..32`) across all file formats. A
    +    /// valid Format 2 file whose total length is below 16 KiB (e.g. a newly
    +    /// created 3-slot 4 KiB database = 12,288 bytes, as `Manifests::open` reads
    +    /// via `len.min(PAGE_SIZE)`) or a full 64 KiB Format 2 slot-0 slice must be
    +    /// reported as `UnknownFileFormat(2)` (`0A000`), not `WrongSize` (`XX001`).
    +    #[test]
    +    fn lens_a_future_file_format_non_16k_buffer_is_unsupported_not_corrupt() {
    +        for (len, page_size) in [(12_288usize, 4_096u32), (8_192, 8_192), (65_536, 65_536)] {
    +            let mut s = vec![0u8; len];
    +            s[..8].copy_from_slice(b"CLMNPAGE");
    +            s[8..12].copy_from_slice(&2u32.to_le_bytes());
    +            s[12..16].copy_from_slice(&page_size.to_le_bytes());
    +            s[16..32].copy_from_slice(&CLUSTER);
    +            let crc = spec_crc32c(&s[..32]);
    +            s[32..36].copy_from_slice(&crc.to_le_bytes());
    +            let err = FileHeader::decode(&s).unwrap_err();
    +            assert_eq!(err, PageError::UnknownFileFormat(2), "len {len}");
    +            assert_eq!(err.sqlstate(), SqlState::FEATURE_NOT_SUPPORTED, "len {len}");
    +        }
    +    }
    +
    +    /// Finding 2 (Q5, Q8): `page_size == 0` (or `< HEADER_SIZE + 64` / non-power
    +    /// of two) in a Format 1 file header can never be issued by any release
    +    /// (analogous to `format == 0`), and a Format 1 header with `size == 32_768`
    +    /// whose unchecksummed Format 1 zero padding `36..16384` has a 1-bit flip
    +    /// (`s[100] = 1`) is damaged, not intact. Both must map to `XX001`
    +    /// (`DATA_CORRUPTED`), never `0A000` (`FEATURE_NOT_SUPPORTED`).
    +    #[test]
    +    fn lens_a_impossible_page_size_and_damaged_padding_must_be_xx001() {
    +        let mut damaged_32k = FileHeader {
    +            cluster_id: CLUSTER,
    +        }
    +        .encode();
    +        damaged_32k[12..16].copy_from_slice(&32_768u32.to_le_bytes());
    +        let crc = spec_crc32c(&damaged_32k[..32]);
    +        damaged_32k[32..36].copy_from_slice(&crc.to_le_bytes());
    +        damaged_32k[100] ^= 1; // 1-bit rot in unchecksummed Format 1 slot-0 padding
    +        assert_eq!(
    +            FileHeader::decode(&damaged_32k).unwrap_err().sqlstate(),
    +            SqlState::DATA_CORRUPTED,
    +            "1-bit rot in Format 1 slot-0 padding reported as 0A000"
    +        );
    +
    +        let mut zero_sz = FileHeader {
    +            cluster_id: CLUSTER,
    +        }
    +        .encode();
    +        zero_sz[12..16].copy_from_slice(&0u32.to_le_bytes());
    +        let crc = spec_crc32c(&zero_sz[..32]);
    +        zero_sz[32..36].copy_from_slice(&crc.to_le_bytes());
    +        let err = FileHeader::decode(&zero_sz).unwrap_err();
    +        assert_eq!(err, PageError::PageSize(0));
    +        assert!(!err.is_unsupported(), "0-byte page size treated as newer");
    +        assert_eq!(err.sqlstate(), SqlState::DATA_CORRUPTED);
    +    }
    +
    +    /// Finding 3 (Q4): for the unique 32-bit slot per cluster ID where an
    +    /// all-zero page has `CRC32C == 0`, `verify_checksum` rejects the buffer as
    +    /// `NeverWritten`, so `sealed_for` must not claim it was sealed for that slot.
    +    #[test]
    +    fn lens_a_sealed_for_rejects_never_written_all_zero_slot() {
    +        let zero = vec![0u8; PAGE_SIZE];
    +        for (cluster_id, raw) in [
    +            (*b"columnite-db\x36\x41\x01\x9b", 1u64),
    +            (CLUSTER, 0xAA7E_96D5u64),
    +        ] {
    +            let c = PageCodec::new(cluster_id);
    +            let s = slot(raw);
    +            let mut real = vec![0u8; PAGE_SIZE];
    +            sample().write_to(&mut real);
    +            c.seal(s, &mut real);
    +            assert_eq!(c.sealed_for(&real, [Slot::MIN, s, Slot::MAX]), Some(s));
    +            assert_eq!(c.verify_checksum(s, &zero), Err(PageError::NeverWritten));
    +            assert_eq!(
    +                c.sealed_for(&zero, [s]),
    +                None,
    +                "unwritten all-zero buffer matched slot {s}"
    +            );
    +        }
    +    }
    +
    +    /// Adversarial check of Q2, Q3, Q4 and Q6:
    +    /// 1. A zero checksum (`stored == 0`) over a page that is zero except for a
    +    ///    single bit anywhere in `0..16384` (including on the zero-CRC slot!)
    +    ///    is never hidden as `NeverWritten` and never accepted; likewise for
    +    ///    slot 0 (`FileHeader::decode`).
    +    /// 2. All five decoders (`verify`, `verify_checksum`, `read_from`,
    +    ///    `check_reserved`, `FileHeader::decode`) and `sealed_for` never panic
    +    ///    on arbitrary lengths around header, reserve and page boundaries.
    +    /// 3. All six valid `PageType`s (`1..=5` and `7`, including `Space = 2`) at
    +    ///    `Slot::MIN` and `Slot::MAX` reject every single-bit wrong-slot move
    +    ///    and every slot-0/page cross-overwrite.
    +    #[test]
    +    fn lens_a_zero_except_one_byte_arbitrary_lengths_and_all_types() {
    +        // 1. Zero except for one bit/byte at every offset 0..16384, tested on
    +        //    both `CLUSTER` and the zero-CRC `(cluster_id, slot(1))` pair.
    +        let zero_crc_codec = PageCodec::new(*b"columnite-db\x36\x41\x01\x9b");
    +        assert_eq!(zero_crc_codec.checksum(Slot::MIN, &[0u8; PAGE_SIZE]), 0);
    +        for (c, s) in [(codec(), SLOT), (zero_crc_codec, Slot::MIN)] {
    +            let mut page = vec![0u8; PAGE_SIZE];
    +            for at in 0..PAGE_SIZE {
    +                for mask in [0x01u8, 0x80] {
    +                    page[at] = mask;
    +                    let cs_err = c.verify_checksum(s, &page).unwrap_err();
    +                    assert_ne!(
    +                        cs_err,
    +                        PageError::NeverWritten,
    +                        "damage at byte {at} ({mask:#x}) hidden as NeverWritten"
    +                    );
    +                    assert!(matches!(cs_err, PageError::Checksum { .. }));
    +                    let v_err = c.verify(s, &page, PageId::new(1)).unwrap_err();
    +                    assert_ne!(v_err, PageError::NeverWritten);
    +                    let fh_err = FileHeader::decode(&page).unwrap_err();
    +                    assert_ne!(
    +                        fh_err,
    +                        PageError::NeverWritten,
    +                        "slot 0 damage at byte {at} hidden as NeverWritten"
    +                    );
    +                    assert_eq!(fh_err, PageError::BadMagic);
    +                    page[at] = 0;
    +                }
    +            }
    +        }
    +
    +        // 2. Arbitrary buffer lengths: never panic, always `WrongSize` / `None`.
    +        for len in (0..=96)
    +            .chain(16_310..=16_400)
    +            .filter(|&n| n != PAGE_SIZE)
    +        {
    +            for fill in [0x00u8, 0xFF] {
    +                let mut buf = vec![fill; len];
    +                if len >= 8 && fill == 0xFF {
    +                    buf[..8].copy_from_slice(&FILE_MAGIC);
    +                }
    +                assert_eq!(
    +                    codec().verify(SLOT, &buf, PageId::new(1)),
    +                    Err(PageError::WrongSize(len))
    +                );
    +                assert_eq!(
    +                    codec().verify_checksum(SLOT, &buf),
    +                    Err(PageError::WrongSize(len))
    +                );
    +                assert_eq!(PageHeader::read_from(&buf), Err(PageError::WrongSize(len)));
    +                assert_eq!(check_reserved(&buf), Err(PageError::WrongSize(len)));
    +                assert_eq!(FileHeader::decode(&buf), Err(PageError::WrongSize(len)));
    +                assert_eq!(codec().sealed_for(&buf, [SLOT]), None);
    +            }
    +        }
    +
    +        // 3. Every valid `PageType` (1, 2 = Space, 3, 4, 5, 7) at `Slot::MIN`
    +        //    and `Slot::MAX`: wrong-slot bit flips and slot-0 cross-overwrites.
    +        let fh = FileHeader {
    +            cluster_id: CLUSTER,
    +        }
    +        .encode();
    +        for raw_type in [1u8, 2, 3, 4, 5, 7] {
    +            let pt = PageType::from_u8(raw_type).unwrap();
    +            for s in [Slot::MIN, Slot::MAX] {
    +                let mut h = sample();
    +                h.page_type = pt;
    +                let mut p = vec![0u8; PAGE_SIZE];
    +                h.write_to(&mut p);
    +                p[BODY.end - 1] = raw_type;
    +                codec().seal(s, &mut p);
    +                assert_eq!(codec().verify(s, &p, h.page_id), Ok(h));
    +
    +                for bit in 0..32u32 {
    +                    if let Some(other) = Slot::new(s.get() ^ (1u64 << bit)) {
    +                        assert!(
    +                            matches!(
    +                                codec().verify(other, &p, h.page_id),
    +                                Err(PageError::Checksum { .. })
    +                            ),
    +                            "type {raw_type} from {s} accepted in {other}"
    +                        );
    +                    }
    +                }
    +
    +                // Page written over slot 0 (full or torn at sector 1).
    +                assert_eq!(FileHeader::decode(&p), Err(PageError::BadMagic));
    +                let mut torn_fh = fh.clone();
    +                torn_fh[512..].copy_from_slice(&p[512..]);
    +                assert_eq!(
    +                    FileHeader::decode(&torn_fh),
    +                    Err(PageError::FileHeaderPadding)
    +                );
    +            }
    +        }
    +    }
     }
    diff --git a/tools/columnitectl/src/lib.rs b/tools/columnitectl/src/lib.rs
    index 325a9a4..554beb5 100644
    --- a/tools/columnitectl/src/lib.rs
    +++ b/tools/columnitectl/src/lib.rs
    @@ -1404,4 +1404,82 @@ mod dump_tests {
                 );
             }
         }
    +
    +    // ---- ADR 0021 Phase 1 step 2 review (Lens A, durability and corruption) ----
    +
    +    /// Adversarial check that `dump_page` never panics across arbitrary slice
    +    /// lengths and never prints `status: ok` for any slot that `PageCodec::verify`
    +    /// refuses (apart from `page_id`), including all 256 type bytes (covering
    +    /// `Space = 2`), set reserved bits with a valid checksum, format 0 vs 2,
    +    /// invalid owner `0x8000_0000`, and slot boundaries `0`, `2^32 - 1`, `2^32`.
    +    #[test]
    +    fn lens_a_dump_page_verdict_matches_verify_across_types_reserves_and_slots() {
    +        let codec = PageCodec::new(ID);
    +        let ok_codec = Ok(codec);
    +
    +        // 1. Arbitrary lengths never panic and never report `status: ok`.
    +        for len in [0usize, 1, 31, 32, 35, 36, 16_320, PAGE_SIZE - 1, PAGE_SIZE + 1] {
    +            let buf = vec![0x5Au8; len];
    +            for slot in [None, Some(Slot::MIN), Some(Slot::MAX)] {
    +                let out = dump_page(slot, &buf, &ok_codec);
    +                assert!(!out.ends_with("status: ok\n"), "len {len}: {out}");
    +            }
    +        }
    +
    +        // 2. All 256 type bytes (including type 2 = `space`) sealed in `Slot::MAX`:
    +        //    `status: ok` iff `codec.verify` succeeds.
    +        let base_page = file()[PAGE_SIZE..].to_vec();
    +        for t in 0u8..=255 {
    +            let mut p = base_page.clone();
    +            p[4] = t;
    +            let mut msg = ID.to_vec();
    +            msg.extend_from_slice(&Slot::MAX.get().to_le_bytes());
    +            msg.extend_from_slice(&p[4..]);
    +            let crc = columnite_base::crc32c::crc32c(&msg);
    +            p[..4].copy_from_slice(&crc.to_le_bytes());
    +
    +            let out = dump_page(Some(Slot::MAX), &p, &ok_codec);
    +            let engine_ok = codec.verify(Slot::MAX, &p, PageId::new(9)).is_ok();
    +            assert_eq!(out.ends_with("status: ok\n"), engine_ok, "type {t}: {out}");
    +            if t == 2 {
    +                assert!(out.contains("type: space (2)\n"), "{out}");
    +            }
    +        }
    +
    +        // 3. Every single reserved bit (16320..16384) resealed with a matching
    +        //    CRC must still be refused by `dump_page` (never `status: ok`).
    +        for bit in [16_320 * 8, 16_320 * 8 + 7, 16_351 * 8 + 3, PAGE_SIZE * 8 - 1] {
    +            let mut p = base_page.clone();
    +            p[bit / 8] |= 1 << (bit % 8);
    +            force_seal(&mut p);
    +            assert_eq!(
    +                codec.verify(Slot::MIN, &p, PageId::new(9)),
    +                Err(PageError::ReservedBytes)
    +            );
    +            let out = dump_page(Some(Slot::MIN), &p, &ok_codec);
    +            assert!(
    +                out.ends_with("status: reserved bytes at the end of the page are not zero\n"),
    +                "bit {bit}: {out}"
    +            );
    +        }
    +
    +        // 4. Slot boundaries in `parse_args`: 0, 2^32 - 1, 2^32.
    +        assert_eq!(
    +            parse_args(["dump-page", "main.db", "0"]),
    +            Ok(Command::DumpPage {
    +                path: "main.db".to_owned(),
    +                slot: None,
    +                cluster_id: None,
    +            })
    +        );
    +        assert_eq!(
    +            parse_args(["dump-page", "main.db", "4294967295"]),
    +            Ok(Command::DumpPage {
    +                path: "main.db".to_owned(),
    +                slot: Some(Slot::MAX),
    +                cluster_id: None,
    +            })
    +        );
    +        assert!(parse_args(["dump-page", "main.db", "4294967296"]).is_err());
    +    }
     }
  ──────
  5. Limits

  • Not checked: I ran the 300-seed columnite-sim pages unit suite (10.9s), unit/property tests in columnite-buffer and columnitectl, and a Linux container run via docker/test.sh, but did not run the 100,000-seed pages campaign or a 10-minute cargo +nightly fuzz run
  (which, as noted in Finding F4, would not reach PageCodec::verify or FileHeader::decode anyway).
  • Out-of-scope boundaries: Type-specific body layouts (mapping, btree, hot, system), Manifests::open cluster-ID reconciliation, and columnitectl check were read only to verify the contracts with PageCodec, FileHeader, and Slot (such as Q6's seal reachability and
  Q7's page_lsn end-LSN semantics; note that in Pool::redo at crates/buffer/src/pool.rs:1066 record.end() is unnormalized start + len, whereas live write_group at crates/buffer/src/pool.rs:668 stores normalized ends.of(last), which differs by 8–24 bytes at a segment
  tail < 32 bytes but preserves record.start >= page_lsn because subsequent records start at the normalized next-segment LSN).
  • Rule 1 confirmation: Confirmed. I did not read docs/review/reports/, docs/review/audits/, commit messages, or git history (git log, git show), and read only the brief, the documents it names, and the codebase. Production code remains unmodified and uncommitted.
````

## Disposition

The three failing tests failed again on the latest code before the fix. The fixes are on
`phase1-close` in `00d5f26`.

| Finding | Outcome |
| --- | --- |
| F1 padding before size; impossible sizes | Fixed: format 1 padding is checked before the page size, and only a power of two from 4096 to 65536 counts as a newer page size. `docs/format/page.md` gives the new order. |
| F2 slot 0 of another length | Fixed: an intact frozen prefix that names another format is `UnknownFileFormat`, whatever the length; `dump-page` reports it for a short file too. |
| F3 `sealed_for` on a zero page | Fixed. |
| F4 fuzzing | Fixed: new fuzz target `page_decode` (verify, file header, `sealed_for`; raw, overlaid and resealed inputs), run nightly; 2.3 million inputs in two minutes without a failure. The simulator part is accepted: a misdirected write is also a lost write of the page it was meant for, which P1-A7 leaves out of scope, so `Skip` must excuse a stale read there. |
| F5 type 2 | Fixed in the rustdoc, `page.md`, P1-D2 and the test lists. |
| Limits: `page_lsn` after redo | Accepted: the difference at a segment tail keeps every record start at or after the `page_lsn`, as the reviewer notes. |

The reviewer's tests are kept under plain names.
