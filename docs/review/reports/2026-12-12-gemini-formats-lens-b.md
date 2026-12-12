# S4 review, persistent formats (page file), Lens B: specification and compatibility

Saved as pasted by the maintainer from the Gemini CLI session (model version not recorded).
Reviewed commit `9bbc7c1`. The text below is the reviewer's, unchanged apart from Markdown
formatting of the headings and the terminal output. The test diff is replaced by a pointer.

## 1. Verdict

reject
Two blocking defects violate the brief's blocking criteria (Q3, Q4, and Q10 in docs/review/formats-s4.md:44), each demonstrated by a deterministic test that fails on the unchanged code:

1. Wrong-slot writes are not always rejected (Q4, Q10): docs/format/page.md:80-81 claims "A page written to the wrong slot of this file always fails", justifying that claim with 32-bit slot differences, while both the specification (docs/format/page.md:9-10,
docs/format/page.md:72) and the implementation (crates/buffer/src/page.rs:47-49, crates/buffer/src/page.rs:308-373) allow 64-bit slot numbers up to 2⁵⁰ - 1. Any page sealed for slot s passes PageCodec::verify at s ^ 0x1_05EC_76F1 (and 2¹⁸ - 1 other valid 64-bit
file offsets) for every cluster_id and payload.
2. All-zero (never-written) slots pass verify_checksum and violate step-1 verification order when their seeded CRC32C is zero (Q3): crates/buffer/src/page.rs:338-346 checks stored == computed before checking whether the page is all zero. Because slot ->
CRC32C(cluster_id || slot || [0; 16380]) has full 32-bit rank over 𝔽₂, every database has a 32-bit slot (and 2⁹⁶ cluster IDs have slot = 1) where an unwritten all-zero buffer hashes to 0, causing PageCodec::verify_checksum to return Ok(()) and PageCodec::verify /
dump-page to report BadType(0) instead of NeverWritten.

## 2. Findings

### F1. 64-bit slot numbers defeat the stated unconditional wrong-slot CRC32C guarantee (Blocking — Q4, Q10)

• Location: docs/format/page.md:9-10, docs/format/page.md:72-81, crates/buffer/src/page.rs:47-49, crates/buffer/src/page.rs:276-277, crates/buffer/src/page.rs:308-310, crates/buffer/src/page.rs:358-373.
• Scenario: Under reflected CRC32C (POLY = 0x82F6_3B78), the 8-byte little-endian slot: u64 feeds bits 0..64 in order. Flipping slot by DELTA = 1 | (0x82F6_3B78u64 << 1) = 0x1_05EC_76F1 injects the exact degree-32 Castagnoli generator polynomial G(x) into the CRC
register and cancels it back to 0 after 33 bits. By linearity over 𝔽₂, for every cluster_id, every PageHeader / page body, and every slot s, checksum(s, page) == checksum(s ^ 0x1_05EC_76F1, page). Both s = 3 (49,152 bytes) and s ^ 0x1_05EC_76F1 = 0x1_05EC_76F2
(71,997,035,675,648 bytes, ≈ 65.5 TiB) have valid 64-bit offsets via slot_offset. A copy-on-write or misdirected write placing slot 3's page into slot 0x1_05EC_76F2 (or any of the 2¹⁸ - 1 non-zero multiples of G(x) below 2⁵⁰) is accepted as valid by
PageCodec::verify and reported as status: ok by dump-page. In addition, PageCodec::seal and PageCodec::verify do not reject slot == 0, even though page.md:20,37 reserves slot 0 for the file header.
• Evidence: Test page::tests::wrong_slot_across_valid_64bit_offsets_must_be_rejected fails on the unchanged code (codec.verify(0x1_05EC_76F2, &p, PageId::new(7)) returns Ok(...) on the spec's own test vector). Notice also that the existing proptest at
crates/buffer/src/page.rs:940 restricted its slot range to 0..u64::from(u32::MAX) (even excluding u32::MAX), masking collisions at ≥ 2³².
• Suggested fix: Either (a) bound page-file data slots to 1..=u32::MAX (64 TiB max per file) in docs/format/page.md (## File and ## Verification) and enforce 1 <= slot && slot <= u64::from(u32::MAX) in PageCodec / slot_offset (returning a PageError on out-of-range
slots), which makes the 32-bit burst proof and "always rejected" guarantee hold unconditionally; or (b) if files > 64 TiB are intended in version 1, amend docs/format/page.md:80 and crates/buffer/src/page.rs:276 to state that wrong-slot detection is 100% only when
the two slot numbers differ in < 32 bit span (e.g. both < 2^32) and collides across multiples of G_{CRC32C}(x) above 2³².

### F2. PageCodec::verify_checksum accepts an all-zero slot when its seeded CRC32C is 0, breaking verify step-1 ordering and dump-page diagnosis (Blocking — Q3)

• Location: crates/buffer/src/page.rs:334-347, crates/buffer/src/page.rs:358-373, tools/columnitectl/src/lib.rs:207-245, docs/format/page.md:100-103.
• Scenario: pages/main.db grows in 64 MiB steps, so unwritten trailing slots read as 16,384 zero bytes (docs/format/page.md:10). In PageCodec::verify_checksum, stored (u32_at(page, 0) == 0) is compared to computed (self.checksum(slot, page)) at line 340 before
page.iter().all(|&b| b == 0) at line 343. Whenever CRC32C(cluster_id || slot || [0; 16380]) == 0 — which happens at a unique 32-bit slot in every database (e.g. slot = 0xAA7E_96D5 for b"columnite-test-1") and at slot = 1 for 2⁹⁶ cluster IDs (e.g. *b"columnite-
db\x36\x41\x01\x9b"):
    1. pub fn verify_checksum returns Ok(()) on &[0u8; 16384], violating its documented contract (PageError::NeverWritten (all zero)).
    2. PageCodec::verify passes step 1 and fails step 2 with Err(PageError::BadType(0)), violating docs/format/page.md:100-103 ("in this order: 1. its checksum matches ... (an all-zero slot is reported as 'never written' ...); 2. its type is one of 1, 3, 4, 5, 7").
    3. columnitectl dump-page receives Ok(()) from verify_checksum and prints header: invalid page type 0 / status: invalid page type 0 instead of status: page was never written (all zero).
• Evidence: Test page::tests::all_zero_slot_with_zero_crc_must_be_never_written fails on the unchanged code at both (slot = 1, *b"columnite-db\x36\x41\x01\x9b") and (slot = 0xAA7E_96D5, CLUSTER).
• Suggested fix: In crates/buffer/src/page.rs:338-346, test stored == 0 && page[4..].iter().all(|&b| b == 0) before comparing stored == computed:
  let stored = u32_at(page, 0);
  if stored == 0 && page[4..].iter().all(|&b| b == 0) {
      return Err(PageError::NeverWritten);
  }
  let computed = self.checksum(slot, page);
  if stored == computed {
      return Ok(());
  }
  Err(PageError::Checksum { stored, computed })
This adds only a stored == 0 check on the fast path, short-circuits on page[4] != 0 for valid pages whose CRC happens to be 0, avoids scanning 16 KiB on non-zero checksum mismatches, and always reports all-zero slots as NeverWritten.

### F3. Slot 0 checks only bytes 0..36 for NeverWritten, misclassifying non-zero data in bytes 36..16384 as "all zero" (Medium — Lens B, Q2, Q9)

• Location: docs/format/page.md:31-35, crates/buffer/src/page.rs:424-426, crates/buffer/src/page.rs:458, crates/buffer/src/page.rs:499, tools/columnitectl/src/lib.rs:193-200.
• Scenario: FileHeader::decode returns Err(PageError::NeverWritten) ("page was never written (all zero)") whenever slot[..36] is zero, ignoring slot[36..16384] (following docs/format/page.md:31 "all-zero bytes 0..36 (never written)"). If a torn initial write or
corruption leaves bytes 0..512 zeroed and bytes 512..16384 non-zero (or if Columnite is pointed at a foreign binary file with 36 leading zero bytes before a manifest exists), dump-page falsely reports status: page was never written (all zero), and an opener
implementing docs/format/page.md:34 ("A never-written slot 0 means a new file only when no manifest exists") will treat the file as empty and overwrite it.
• Evidence: Test page::tests::file_header_nonzero_tail_with_zero_prefix_is_not_never_written fails on the unchanged code (FileHeader::decode returns Err(NeverWritten) when slot[36..16384] is filled with 0xFF).
• Suggested fix: Change docs/format/page.md:31 to "all-zero bytes 0..16384 (never written)" and crates/buffer/src/page.rs:424 to if slot.iter().all(|&b| b == 0), so any non-zero byte in 36..16384 with zeroed 0..36 falls through to Err(PageError::BadMagic).

### F4. Undocumented v2 file-header compatibility constraint on bytes 0..36, and misleading corruption hint() on version/size mismatches (Medium — Lens B, Q7)

• Location: docs/format/page.md:22-32, crates/buffer/src/page.rs:430-438, crates/buffer/src/page.rs:522-530.
• Scenario: FileHeader::decode verifies CRC32C(slot[..32]) == u32_at(slot, 32) (lines 430–434) before checking format != FILE_FORMAT (lines 435–438). If a future format = 2 adds fields at 36.. and extends or relocates the checksum at 32..36 instead of keeping 0..
36 (including the unseeded CRC32C of 0..32 at 32..36) frozen and adding a separate v2 extension CRC in 36.., a v1 reader will reject the v2 file with PageError::Checksum rather than PageError::UnknownFileFormat(2). Furthermore, PageError::hint() advises "restore
from a backup; columnitectl check lists every damaged page" even for UnknownFileFormat, UnknownFormat, PageSize, and BadMagic.
• Evidence: Code trace of crates/buffer/src/page.rs:430-445 and crates/buffer/src/page.rs:527-529; test verification_precedence_and_future_version_refusal demonstrates that keeping 0..36 frozen lets v1 report UnknownFileFormat(2) even when v2 changes page_size and
writes extension bytes in 36...
• Suggested fix: Document in docs/format/page.md that bytes 0..36 of slot 0 (including CRC32C(0..32) at 32..36) form an immutable version-identification prefix across future file format versions, and tailor PageError::hint() for UnknownFileFormat / UnknownFormat /
PageSize / BadMagic.

### F5. PageError (XX001) omits the page ID and slot on 4 of the 5 verification checks (Low — Lens B, Q3)

• Location: docs/format/page.md:108, crates/buffer/src/page.rs:358-373, crates/buffer/src/page.rs:495-526.
• Scenario: docs/format/page.md:108 states: "Any failure is a corruption error, SQLSTATE XX001, naming the page and the check." PageCodec::verify(slot, page, expected) knows both slot and expected: PageId, and PageError implements SqlError (XX001) directly, yet
NeverWritten, Checksum, BadType, UnknownFormat, and BadOwner format without naming expected or slot (only WrongPage names expected).
• Evidence: Code trace of Display for PageError at crates/buffer/src/page.rs:496-517.
• Suggested fix: Either wrap/attach (slot, expected) in a VerifyError returned by PageCodec::verify (implementing SqlError), or state in page.md:108 that the buffer-pool caller attaches the page ID and slot context to PageError.

### F6. Stale unseeded-checksum rustdoc on PageHeader and missing owner != INDEX_BIT precondition in headers_roundtrip proptest (Low)

• Location: crates/buffer/src/page.rs:163, crates/buffer/src/page.rs:996-1011.
• Scenario: PageHeader's public rustdoc table still reads 0 | checksum: CRC32C of bytes 4..16384 | 4, contradicting the seeded CRC32C in docs/format/page.md:69-73 and crates/buffer/src/page.rs:308-310. Separately, tests::headers_roundtrip draws owner: u32 without
prop_assume!(owner != INDEX_BIT) and constructs private Owner(owner), which will spuriously fail whenever 0x8000_0000 is sampled.
• Suggested fix: Update crates/buffer/src/page.rs:163 to CRC32C of cluster ID, slot and bytes 4..16384, and add prop_assume!(owner != INDEX_BIT); in headers_roundtrip.

## 3. Answers

• Q1: yes — Every field of slot 0 and of the 32-byte page header is encoded and decoded at the exact offset, byte width, and little-endian byte order specified in docs/format/page.md:4,9,22-29,39-50,69-73 (crates/buffer/src/page.rs:47-49,213-253,308-346,401-449).
• Q2: yes — Every byte of slot 0 (0..36 header/CRC, 36..16384 zero) and of the common header (0..32, zero padding holes, all 2^32 owner values defined) is specified in docs/format/page.md:22-29,39-65, while type-specific fields (flags, count, free) and body bytes
32..16384 are explicitly delegated to per-type specs (docs/format/README.md:12) and are not interpreted by crates/buffer/src/page.rs:230-253 or tools/columnitectl/src/lib.rs:180-248 (note F3: docs/format/page.md:31 and crates/buffer/src/page.rs:424 leave slot 0
bytes 36..16384 unchecked when 0..36 are zero).
• Q3: no — Decoders cannot panic on any slice length or byte pattern (crates/buffer/src/page.rs:231,335,421, tools/columnitectl/src/lib.rs:71,183) and accept every valid page, but PageCodec::verify_checksum checks stored == computed (crates/buffer/src/page.rs:340-
342) before page.iter().all(|&b| b == 0) (crates/buffer/src/page.rs:343-345), accepting all-zero slots as Ok(()) when their seeded CRC32C is 0 and causing PageCodec::verify (crates/buffer/src/page.rs:364-365) to fail step 2 with BadType(0) rather than step 1 with
NeverWritten.
• Q4: no — Every single-bit flip in a sealed page is always rejected because POLY = 0x82F6_3B78 has non-zero x³² and 1 terms (crates/base/src/crc32c.rs:27, crates/buffer/src/page.rs:338-346), and wrong-slot writes below 2^32 are always rejected, but 64-bit slots
are unbounded (crates/buffer/src/page.rs:47-49,308-310,358-373) so any page sealed for s is accepted at s ^ 0x1_05EC_76F1 (and slot == 0 is not refused).
• Q5: no — Neither FileHeader::decode (crates/buffer/src/page.rs:424-441) nor full PageCodec::verify (crates/buffer/src/page.rs:234-238,358-373) can mistake an all-zero slot or another page_size for valid data, and another database's cluster_id is rejected except
at the documented 2⁻³² crc32c(cluster_id) collision probability (crates/buffer/src/page.rs:297,309); however, checksum-only PageCodec::verify_checksum (crates/buffer/src/page.rs:340-341) does return Ok(()) on an all-zero slot when its seeded CRC32C is 0, and
FileHeader::decode (crates/buffer/src/page.rs:424-426) reports NeverWritten when 0..36 are zero even if 36..16384 contain data.
• Q6: yes — The [start, end) WAL record interval, page_lsn = end, redo rule record.start >= page_lsn, and flush rule durable_lsn >= page_lsn are consistent across docs/format/page.md:45,113-116 and docs/design/05-phase-1-decisions.md:97,103-106, and PageHeader
reads and writes page_lsn as an 8-byte little-endian Lsn at bytes 8..16 (crates/buffer/src/page.rs:181,200,218,247).
• Q7: yes — FileHeader::decode rejects any file format != 1 with UnknownFileFormat before checking page_size or padding (crates/buffer/src/page.rs:379,435-438), and PageHeader::read_from rejects any page format != 1 with UnknownFormat (crates/buffer/src/page.
rs:41,235-238), so future versions are refused rather than misread (subject to F4 on preserving 0..36 in slot 0).
• Q8: yes — Every field in P1-D14 (docs/design/05-phase-1-decisions.md:390-403) belongs to later Phase 1/2/3 formats (mapping entries, WAL headers/checkpoints, hot-row pages, B+tree values) rather than slot 0 or the 32-byte common header (which carries flags at
byte 5 and seeded cluster_id/slot checksums at crates/buffer/src/page.rs:216,308-310), and reserved page types 2 and 6 (plus 0 and 8..=255) are refused with PageError::BadType (crates/buffer/src/page.rs:73-82,234).
• Q9: yes — dump-page reads only (slot * 16384, 16384) and, when slot != 0 and --cluster-id is omitted, (0, 16384) (tools/columnitectl/src/lib.rs:331-345,386-396), opens files read-only (tools/columnitectl/src/lib.rs:391), and prints status: ok only when both
verify_checksum and PageHeader::read_from (or FileHeader::decode on slot 0) succeed (tools/columnitectl/src/lib.rs:193-202,241-246), modulo inheriting F1–F3 from columnite_buffer::page.
• Q10: no — The specification alone (docs/format/page.md:4-5,69-73,92-94 and docs/format/README.md:9) is precise enough to reproduce 0x2C4CB751 (51 B7 4C 2C) from scratch (crates/buffer/src/page.rs:1018-1054), and the 2⁻³² cross-database bound holds
(crates/buffer/src/page.md / crates/buffer/src/page.rs:297), but the unconditional wrong-slot guarantee in docs/format/page.md:80 fails for 64-bit slots (crates/buffer/src/page.rs:47-49,308-310).

## 4. Tests

```text
 Test                                                            │ What it tries                                                                             │ Mutation to code under review                    │ Outcome
─────────────────────────────────────────────────────────────────┼───────────────────────────────────────────────────────────────────────────────────────────┼──────────────────────────────────────────────────┼───────────────────────────────────────────────────────
 page::tests::all_zero_slot_with_zero_crc_must_be_never_written  │ Passes &[0u8; 16384] to verify_checksum and verify at (slot = 1, *b"columnite-            │ None (unchanged code)                            │ FAILS on unchanged code (exit 101 / nextest exit
                                                                 │ db\x36\x41\x01\x9b") and (slot = 0xAA7E_96D5, CLUSTER) where CRC32C == 0, asserting       │                                                  │ 100): verify_checksum returns Ok(()).
                                                                 │ Err(NeverWritten).                                                                        │                                                  │
 page::tests::wrong_slot_across_valid_64bit_offsets_must_be_reje │ Seals the page.md test vector at slot = 3 and calls verify at wrong_slot = 3 ^            │ None (unchanged code)                            │ FAILS on unchanged code (exit 101 / nextest exit
 cted                                                            │ 0x1_05EC_76F1 (0x1_05EC_76F2, valid slot_offset), asserting is_err().                     │                                                  │ 100): verify returns Ok(PageHeader).
 page::tests::file_header_nonzero_tail_with_zero_prefix_is_not_n │ Decodes a slot 0 with 0..36 zeroed and 36..16384 set to 0xFF, asserting                   │ None (unchanged code)                            │ FAILS on unchanged code (exit 101 / nextest exit
 ever_written                                                    │ FileHeader::decode does not report Err(NeverWritten) ("all zero").                        │                                                  │ 100): decode returns Err(NeverWritten).
 page::tests::independent_spec_oracle_and_type_owner_edges       │ Reproduces 0x2C4CB751 from raw spec offsets + bit-by-bit RFC 3720 CRC32C without engine   │ crates/buffer/src/page.rs:75: 1 => Self::Mapping │ Unchanged: PASS (exit 0). Mutated: FAIL (exit 101).
                                                                 │ helpers; checks all 256 type bytes and owner bit-31 boundaries.                           │ → 1 | 2 => Self::Mapping (reverted)              │
 page::tests::verification_precedence_and_future_version_refusal │ Tests multi-fault rejection order (Checksum → BadType → UnknownFormat → BadOwner →        │ crates/buffer/src/page.rs:236: if format !=      │ Unchanged: PASS (exit 0). Mutated: FAIL (exit 101).
                                                                 │ WrongPage), future page/file format refusal (v2 file header with 64 KiB page size +       │ PAGE_FORMAT → if format < PAGE_FORMAT (reverted) │
                                                                 │ extension bytes), and wrong-size slices.                                                  │                                                  │
 dump_tests::dump_page_io_isolation_readonly_and_damage_status   │ Spies on ReadFn ranges to prove only slot and (when needed) slot 0 are read; runs against │ tools/columnitectl/src/lib.rs:244: (Ok(()),      │ Unchanged: PASS (exit 0). Mutated: FAIL (exit 101).
                                                                 │ a 0o444 read-only file on disk; checks damaged/reserved/v2 pages never emit status: ok.   │ Err(e)) => e.to_string() → (Ok(()), Err(_)) =>   │
                                                                 │                                                                                           │ "ok".to_owned() (reverted)                       │
Run outputs and exit codes
1. Unchanged code — macOS (cargo test -p columnite-buffer -p columnitectl, exit code 101):
  ---- page::tests::all_zero_slot_with_zero_crc_must_be_never_written stdout ----
  thread 'page::tests::all_zero_slot_with_zero_crc_must_be_never_written' (974388) panicked at crates/buffer/src/page.rs:1202:13:
  assertion `left == right` failed: all-zero slot 1 accepted by verify_checksum
    left: Ok(())
   right: Err(NeverWritten)

  ---- page::tests::file_header_nonzero_tail_with_zero_prefix_is_not_never_written stdout ----
  thread 'page::tests::file_header_nonzero_tail_with_zero_prefix_is_not_never_written' (974398) panicked at crates/buffer/src/page.rs:1241:9:
  assertion `left != right` failed: slot 0 with 16,348 non-zero bytes reported as NeverWritten (all zero)
    left: Err(NeverWritten)
   right: Err(NeverWritten)

  ---- page::tests::wrong_slot_across_valid_64bit_offsets_must_be_rejected stdout ----
  thread 'page::tests::wrong_slot_across_valid_64bit_offsets_must_be_rejected' (974413) panicked at crates/buffer/src/page.rs:1228:9:
  page sealed for slot 3 was accepted at wrong_slot 0x105ec76f2

  test result: FAILED. 23 passed; 3 failed; 0 ignored; 0 measured; 0 filtered out; finished in 3.95s
2. Unchanged code — Linux Docker (COLUMNITE_TARGET_VOLUME=columnite-target-fmt-b sh docker/test.sh cargo nextest run --no-fail-fast -p columnite-buffer -p columnitectl, exit code 100):
       Summary [   6.565s] 36 tests run: 33 passed, 3 failed, 0 skipped
          FAIL [   0.003s] ( 2/36) columnite-buffer page::tests::all_zero_slot_with_zero_crc_must_be_never_written
          FAIL [   0.003s] ( 5/36) columnite-buffer page::tests::file_header_nonzero_tail_with_zero_prefix_is_not_never_written
          FAIL [   0.003s] (17/36) columnite-buffer page::tests::wrong_slot_across_valid_64bit_offsets_must_be_rejected
  error: test run failed

3. Passing tests on unchanged code (cargo test targeted runs, exit code 0) and under 1-line mutations (each exit code 101, then reverted):
    • independent_spec_oracle_and_type_owner_edges: unchanged test result: ok. 1 passed; 0 failed (exit 0); with 1 | 2 => Self::Mapping:
      assertion `left == right` failed: type 2
        left: Ok(PageHeader { page_type: Mapping, ... })
       right: Err(BadType(2))
      test result: FAILED. 0 passed; 1 failed; ... (exit 101)
    • verification_precedence_and_future_version_refusal: unchanged test result: ok. 1 passed; 0 failed (exit 0); with if format < PAGE_FORMAT:
      assertion `left == right` failed
        left: Err(BadOwner(2147483648))
       right: Err(UnknownFormat { page_type: HotRow, format: 9 })
      test result: FAILED. 0 passed; 1 failed; ... (exit 101)
    • dump_page_io_isolation_readonly_and_damage_status: unchanged test result: ok. 1 passed; 0 failed (exit 0); with (Ok(()), Err(_)) => "ok".to_owned():
      damaged page reported as ok:
      slot: 1
      cluster_id: abababababababababababababababab
      header: invalid page type 6
      status: ok
    test result: FAILED. 0 passed; 1 failed; ... (exit 101)
```

Test diff: the six tests are kept in the `tests` module of `crates/buffer/src/page.rs` and the
`dump_tests` module of `tools/columnitectl/src/lib.rs`, under "From the S4 lens B review (Gemini)",
ported to the fixed code.

## 5. Limits

• Unimplemented callers and per-type layouts: Only columnite_buffer::page exists in crates/buffer today; the file opener (manifest vs never-written slot 0 check in docs/format/page.md:34-35), WAL redo (record.start >= page_lsn), WAL-before-data writeback
(durable_lsn >= page_lsn), and the body layouts of page types 1, 3, 4, 5, 7 (bytes 32..16384 and type-specific meanings of flags, count, free) are not yet implemented or specified (docs/format/README.md:10-12), so runtime enforcement of those cross-module
contracts could not be verified in code.
• Mapping-layer slot width: Because Rule 1 permits reading only P1-D1, P1-D2, P1-D12, and P1-D14 of docs/design/05-phase-1-decisions.md, I did not read P1-D3 (mapping layer) and therefore could not check whether mapping entries intend to store 32-bit or 64-bit
slot numbers; either way, docs/format/page.md and columnite_buffer::page neither state nor enforce a < 2^32 slot bound.
• Rule 1 confirmation: Confirmed. Before writing these findings, I read only the brief (docs/review/formats-s4.md), the named format documents (docs/format/page.md, docs/format/README.md), the four named sections (P1-D1, P1-D2, P1-D12, P1-D14) of
docs/design/05-phase-1-decisions.md, and the workspace source/build files (crates/buffer, crates/base, tools/columnitectl, Cargo.toml, docker/test.sh). I did not read docs/review/reports/, docs/review/audits/, commit messages, git log, or git show.
