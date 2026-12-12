# S4 review, WAL format and reader, lens B (specification and compatibility), commit a34b258

- **Reviewer:** Gemini (version not recorded), run by the maintainer
- **Author model:** Claude Opus 5.5

The report follows as pasted from the terminal, which wrapped its lines.

````text
S4 Review — WAL Format and Reader (Lens B: Specification and Compatibility)

  1. Verdict

  reject — Blocking defects were found in SQLSTATE error classification and header verification order (Q9), specification completeness for transaction fields (Q1, Q10), Opening step 7 writer rules at 24 bytes before segment end and missing 4 KiB padding (Q4, Q6,
  Q10, Q11), segment-end normalization of durable claims / LogEnd.durable (Q6, Q8), acceptance of nonexistent segment 0 / LSN 0 (Q9), and unaligned redo handling in LogScanner::look_ahead (Q5, Q8). Five adversarial tests fail directly on the unchanged code.
  ──────
  2. Findings
  F1. Foreign, mismatched, invalid, or truncated segment files are misclassified as 0A000 (FEATURE_NOT_SUPPORTED) instead of XX001, and verification violates the specified check order
  • Location: crates/wal/src/segment.rs:202-264, crates/wal/src/segment.rs:306-308, crates/wal/src/scan.rs:321-328, docs/format/wal.md:49-54.
  • Severity: Blocking (Q9).
  • Scenario:
      1. A Format-1 .wal segment from another database (cluster_id differs) with a different segment size (e.g., a 256 KiB or 64 MiB segment placed into a 128 KiB log, or vice versa) is scanned. Because SegmentHeader::verify checks h.log.geometry != log.geometry
      before file.len() and before h.log.cluster_id != log.cluster_id, and SegmentError::is_unsupported marks SegmentSize(_) as unsupported, LogScanner fails with SqlState::FEATURE_NOT_SUPPORTED (0A000, "open the database with the Columnite version that wrote it, or
      a newer one") instead of SqlState::DATA_CORRUPTED (XX001).
      2. Within the same database, a second segment whose header claims another segment size than the manifest, or a Format-1 header with invalid segment_size = 0 or 4096, likewise yields 0A000 instead of XX001, despite docs/format/wal.md:53-54 reserving 0A000
      solely for an intact header of an unknown format.
      3. Because verify checks file.len() != log.geometry.segment_size() at step 9 instead of step 1 (docs/format/wal.md:49-50), a truncated 4 KiB .wal file whose header carries format = 2 is refused as 0A000 instead of WrongLength (XX001), and FirstLsn is checked
      inside decode before OtherDatabase and WrongNumber (crates/wal/src/segment.rs:227).
  • Evidence: Test scan::tests::foreign_or_truncated_segment_with_different_size_is_corruption_not_unsupported (fails on unchanged code: returns SqlState(0A000) instead of SqlState(XX001)).
  • Suggested fix: Change SegmentError::is_unsupported to matches!(self, Self::UnknownFormat(_)). In SegmentHeader::verify, check file.len() != log.geometry.segment_size() first, and follow the exact order of docs/format/wal.md:49-51 (WrongLength, BadMagic, Checksum,
  UnknownFormat, SegmentSize, Padding, OtherDatabase, WrongNumber, FirstLsn, WrongTimeline). Also document Geometry::new's 1 GiB upper bound (crates/wal/src/segment.rs:59) in docs/format/wal.md:10.

  F2. Opening step 7 contradicts segment-end rules when *E* has 24 bytes left (causing false XX001 after a second crash) and omits 4 KiB filler padding
  • Location: docs/format/wal.md:155-158, docs/format/wal.md:29-31, docs/format/wal.md:88, docs/format/wal.md:123-125, crates/wal/src/testlog.rs:141-203.
  • Severity: Blocking (Q4, Q6, Q10, Q11).
  • Scenario:
      1. 24 bytes left at *E*: A position with 24 bytes left in segment k (offset = S - 24) is a normal position (crates/wal/src/segment.rs:105-112). Crash 1 can leave *E* = (k + 1)D - 24 (e.g., a complete group ends at S - 24, followed by the 24-byte first record
      of an incomplete cross-segment group whose second record in segment k + 1 was lost). Opening step 7 instructs: "Append an open record at E, claiming E (durable_back is 0, as E is a normal position)..." Because an open record is 32 bytes
      (crates/wal/src/record.rs:97-103) and records cannot cross segment ends, it cannot be placed at *E*; segment k must be closed with a 24-byte filler at *E* and the open record written at (k + 1)D (*E* + 24) in segment k + 1 with durable_back = 3, not 0. If an
      independent writer follows the spec's durable_back = 0 on the open record and Crash 2 happens after segment k + 1's block reaches disk but before segment k's rewritten block does, Run 3 stops at *E* in segment k, finds the open record at *E* + 24 claiming *E* +
      24 > *E* in look_ahead (crates/wal/src/scan.rs:225), and rejects a healthy log as XX001 (LogError::Lost).
      2. Missing 4 KiB padding: Step 7 never specifies padding the open record to a 4 KiB boundary with a filler (TestLog in crates/wal/src/scan.rs:510-511 silently calls flush(), hiding the omission). Without that filler, the first regular batch after Opening must
      rewrite the 4 KiB block holding *E* and the durable open record after dirty pages and durable LSNs have been published, violating docs/format/wal.md:124-125.
  • Evidence: Test scan::tests::independent_spec_writer_cross_segment_sector_tears_and_open_at_24_bytes_left (reproduces Err(LogError::Lost) at left == 24 when durable_back = 0).
  • Suggested fix: Specify in docs/format/wal.md:155-158 that Step 7 appends an open record (closing segment k with a 24-byte filler first if only 24 bytes remain, creating segment k + 1 if needed), pads with a filler to a 4 KiB boundary (or the next boundary if <
  24 bytes remain), stamps every record written in Step 7 with durable = *E* (durable_back = (record_start - *E*) / 8), and fsyncs every segment touched.
  F3. Transaction fields txn, prev (bytes 24..40) are not specified byte-by-byte, and reserved-field checks (space, flags::TXN) disagree with the specification
  • Location: docs/format/wal.md:66-68, crates/wal/src/record.rs:70-75, crates/wal/src/record.rs:138-141, crates/wal/src/record.rs:325-328, crates/wal/src/record.rs:354-368.
  • Severity: Blocking (Q1, Q10; Lens B compatibility).
  • Scenario:
      1. docs/format/wal.md:68 collapses two fields into | 24 | 16 | txn, prev | only with flag bit 1 (Phase 2) |, never stating individual offsets, widths, or encodings (24..32 little-endian u64 transaction ID and 32..40 little-endian u64 LSN — as opposed to e.g.
      an 8-byte-scaled back-distance like durable_back). Nor does wal.md state that len < 40 with flag bit 1 is a corrupt rule violation (RuleError::NoRoomForTxn, crates/wal/src/record.rs:354-356) rather than end-of-log.
      2. docs/format/wal.md:67 specifies space as 0, yet Record::check (crates/wal/src/record.rs:357-358) enforces space == 0 only for rm == 0 and accepts arbitrary u32 values for rm != 0 (and already accepts flags::TXN in Phase 1). An independent reader enforcing
      space == 0 rejects logs accepted by columnite-wal; conversely, if Phase 2 (undo) or Phase 6 (branch page spaces) writes flags::TXN or space != 0 without bumping FORMAT, a Phase 1 reader silently accepts and replays those records without undo or branch
      isolation instead of refusing with 0A000.
  • Evidence: Code trace of docs/format/wal.md:66-69 vs crates/wal/src/record.rs:138-141 and crates/wal/src/record.rs:354-368.
  • Suggested fix: Split row 24 in docs/format/wal.md:68 into 24 | 8 | txn | transaction ID and 32 | 8 | prev | LSN of the transaction's previous record (0 if none), document len >= 40 when flag bit 1 is set, align wal.md and Record::check on whether space != 0 and
  flags::TXN are rejected in Phase 1 or gated by a manifest/WAL format bump, and document flags == 1, space == 0, len == 32 for open records.

  F4. Durable claims and LogEnd.durable are not normalized at segment ends (8 or 16 bytes left)
  • Location: crates/wal/src/record.rs:290-293, crates/wal/src/record.rs:188-202, crates/wal/src/scan.rs:182, crates/wal/src/scan.rs:213, crates/wal/src/record.rs:271.
  • Severity: Blocking (Q6, Q8).
  • Scenario: docs/format/wal.md:29-32 requires every position stored or compared — explicitly including durable LSN — to be in normal form (8 or 16 bytes left in segment k is (k + 1)D). LogScanner normalizes redo, minimum, at, and LogEnd.end, but never normalizes
  record.durable_claim(). If a record at (k + 1)D has durable_back of 1 or 2 (e.g. from a writer using the raw end (k + 1)D - 16 of the previous record, which stamp accepts), LogScanner::finish returns LogEnd.durable = (k + 1)D - 16. Calling geometry.locate(end.
  durable) then points to (k, S - 16) in segment k, causing Opening step 6 to rewrite the last 4 KiB block of already-durable segment k. (Record::end() also returns unnormalized positions to visit callers.)
  • Evidence: Test scan::tests::durable_claim_in_segment_end_gap_must_normalize_in_log_end (fails on unchanged code: end.durable is Lsn(253936) instead of Lsn(253952)).
  • Suggested fix: Normalize record.durable_claim() with self.log.geometry.normalize(...) in LogScanner::accept (and look_ahead), and assert/normalize positions in stamp (or pass Geometry).
  F5. Nonexistent segment 0 (0000000000000000.wal, first_lsn = 0) and timeline = 0 are accepted
  • Location: crates/wal/src/segment.rs:21, crates/wal/src/segment.rs:83-88, crates/wal/src/segment.rs:126-129, crates/wal/src/segment.rs:170-179, crates/wal/src/segment.rs:225-238.
  • Severity: Blocking (Q9).
  • Scenario: docs/format/wal.md:11-12 and docs/format/wal.md:26-27 state that segment numbers start at 1 and "LSN 0 is never a position, because segment 0 does not exist; it means 'none'." FIRST_SEGMENT = 1 is defined at crates/wal/src/segment.rs:21 but unused in
  non-test code: parse_file_name("0000000000000000.wal") returns Some(0), and Geometry::segment_start(0), SegmentHeader::new(log, 0), SegmentHeader::decode, SegmentHeader::verify(file, log, 0), dump_wal, and LogScanner::new(log, Lsn::ZERO, Lsn::ZERO) all accept
  segment 0 and records at Lsn::ZERO. SegmentHeader::decode (crates/wal/src/segment.rs:233) also accepts timeline == 0.
  • Evidence: Test segment::tests::segment_zero_and_lsn_zero_are_rejected (fails on unchanged code).
  • Suggested fix: Require number >= FIRST_SEGMENT in Geometry::segment_start and parse_file_name, and reject timeline == 0 in SegmentHeader::decode.
  F6. Unaligned redo (redo % 8 != 0) blinds LogScanner::look_ahead and yields invalid LogEnd; redo >= minimum > start(1) yields bogus prev_crc: 0
  • Location: crates/wal/src/scan.rs:67-86, crates/wal/src/scan.rs:151-163, crates/wal/src/scan.rs:221-228, crates/wal/src/scan.rs:249-256.
  • Severity: Blocking (Q5, Q8).
  • Scenario:
      1. If LogScanner::new receives an unaligned redo (e.g., start + 1 from a damaged caller/manifest), read_chain fails at offset = 4097 and passes 4097 to look_ahead, which iterates (4097..file.len()).step_by(8) — testing only unaligned offsets (4097, 4105, ...)
      in that segment, missing every 8-byte-aligned durable record in subsequent batches of that segment, and returning Ok(LogEnd { end: Lsn(start + 1), prev_crc: 0, durable: Lsn(start + 1) }).
      2. Whenever redo > segment_start(1) and zero complete groups follow redo (possible whenever minimum <= redo, as in crates/wal/src/scan.rs:449 and crates/wal/src/scan.rs:712), LogScanner::finish returns prev_crc: 0 (contradicting crates/wal/src/scan.rs:24-25
      and breaking the CRC chain if a writer resumes there); if minimum < redo, end.durable is also initialized to redo without proof that redo is durable.
  • Evidence: Test scan::tests::unaligned_redo_does_not_blind_look_ahead (fails on unchanged code: returns Ok((LogEnd { end: Lsn(126977), prev_crc: 0, durable: Lsn(126977) }, []))).
  • Suggested fix: Validate in LogScanner (or return a LogError) when redo or minimum is below segment_start(1) or not a multiple of RECORD_ALIGN, align offset down/up to RECORD_ALIGN in look_ahead, initialize end.durable from minimum (requiring redo <= minimum, and
  redo < minimum whenever redo > segment_start(1)), and document in docs/format/wal.md:130-134 that *R* must sit at an atomic-group boundary with *R* < *M* after any checkpoint.
  F7. LogError::Lost.proof always blames the first record of an incomplete group, which can never claim above end

  • Location: crates/wal/src/scan.rs:156-160, crates/wal/src/scan.rs:182, crates/wal/src/scan.rs:242-247.
  • Severity: Minor / Non-blocking diagnostic defect.
  • Scenario: The first record self.group[0] of an incomplete group starts at self.end.end, and durable_claim() <= start(), so self.group[0]'s claim is never > self.end.end. When a later record (or segment-ending filler) in the incomplete group claims > self.end.end,
  LogScanner reports proof: self.group[0].0 (== end), printing "the WAL is damaged at or after LSN X: the record at LSN X shows that it was durable beyond that".
  • Evidence: Test scan::tests::incomplete_group_high_claim_names_the_proving_record (fails on unchanged code: proof is Lsn(127008) instead of Lsn(127040)).
  • Suggested fix: Track group_claim: (Lsn, Lsn) pairing the highest durable claim with the record.start() that produced it.

  F8. dump_wal documents O(file size) complexity without noting 4,096× amplification on damaged/hostile files
  • Location: tools/columnitectl/src/wal.rs:26-28, tools/columnitectl/src/wal.rs:50-56.
  • Severity: Minor / Non-blocking (Q2).
  • Scenario: Unlike LogScanner (which documents O(segment size · record size) at crates/wal/src/scan.rs:106-108 and skips CRC hashing when durable_claim <= end), dump_wal calls Record::decode at every 8-byte offset after damage. A 1 GiB hostile file filled with
  32_768u32 words hashes 4 TiB of CRC32C (~200–400 s); even an engine-written 64 MiB segment with a torn record whose user payload repeats 32_768u32 hashes up to 256 GiB.
  • Evidence: Code trace of tools/columnitectl/src/wal.rs:50-56 and crates/wal/src/segment.rs:59.
  • Suggested fix: Document O(min(file size, segment size) · MAX_RECORD) worst-case complexity on dump_wal when scanning damaged or hostile bytes.
  ──────
  3. Answers
  • Q1: no — All explicitly specified fields match in offset, size, and little-endian byte order (crates/wal/src/segment.rs:183-239, crates/wal/src/record.rs:124-202), but bytes 24..40 (txn, prev) are not specified individually in docs/format/wal.md:68, existing
  only as 24..32 txn: u64 and 32..40 prev: Lsn in crates/wal/src/record.rs:138-141 and crates/wal/src/record.rs:325-328.
  • Q2: yes — No input makes SegmentHeader::decode, SegmentHeader::verify, Record::decode, LogScanner, or dump_wal panic, overflow, or loop endlessly (crates/wal/src/segment.rs:83-88, crates/wal/src/record.rs:290-293, crates/wal/src/record.rs:373-383,
  tools/columnitectl/src/wal.rs:46-64), but a hostile file (or torn record containing 32_768u32 user data) makes dump_wal take O(min(file size, segment size) · MAX_RECORD) time (up to 4 TiB hashed), beyond the O(file size) documented at
  tools/columnitectl/src/wal.rs:28.
  • Q3: yes — Given valid 8-byte-aligned (redo, minimum) from a checkpoint/new DB, a single crash after the last successful fsync leaves post-fsync records claiming at most the last fsynced batch end, so read_chain and look_ahead succeed with end >=
  last_acknowledged_end (crates/wal/src/scan.rs:151-165, crates/wal/src/scan.rs:221-256).
  • Q4: no — When Crash 1 leaves *E* with 24 bytes left in segment k (crates/wal/src/segment.rs:105-112), the 32-byte open record (crates/wal/src/record.rs:97-103) must go at segment k + 1 start (*E* + 24); if Opening followed docs/format/wal.md:155 (durable_back =
  0) and Crash 2 persisted segment k + 1 without segment k's filler, look_ahead (crates/wal/src/scan.rs:225) falsely fails the healthy log with LogError::Lost.
  • Q5: no — An unaligned redo causes look_ahead (crates/wal/src/scan.rs:221) to step only over unaligned offsets and miss every aligned intact record in that segment; also docs/format/wal.md:170 says "any damage" without naming the 2⁻³² CRC32C collision probability
  (crates/wal/src/record.rs:62-65).
  • Q6: no — redo, minimum, record starts, and LogEnd.end are normalized (crates/wal/src/scan.rs:68-72, crates/wal/src/scan.rs:143, crates/wal/src/scan.rs:211), whereas Record::durable_claim, stamp, LogEnd.durable, and Record::end are not
  (crates/wal/src/record.rs:188-202, crates/wal/src/record.rs:271, crates/wal/src/record.rs:290-293, crates/wal/src/scan.rs:182), and docs/format/wal.md:155 wrongly assumes a 32-byte open record fits when 24 bytes are left.
  • Q7: yes — Multi-record groups are buffered across segments and emitted to visit in FIFO order once flags::GROUP_END is accepted, while incomplete groups and fillers are never emitted (crates/wal/src/scan.rs:183-206), assuming redo is at a group boundary and
  callers wait for finish() (crates/wal/src/scan.rs:36-38).
  • Q8: no — LogEnd.durable can be unnormalized with 8 or 16 bytes left in a segment (crates/wal/src/scan.rs:182, crates/wal/src/scan.rs:213), LogEnd.durable is too high if called with minimum < redo (crates/wal/src/scan.rs:79), LogEnd.prev_crc is wrongly 0 when
  redo > segment_start(1) and no group follows redo (crates/wal/src/scan.rs:78, crates/wal/src/scan.rs:249), and unaligned redo returns unaligned LogEnd.end (crates/wal/src/scan.rs:68).
  • Q9: no — A foreign database's segment with a different segment size (or truncated/invalid-size header) is refused with 0A000 (FEATURE_NOT_SUPPORTED) instead of XX001 (crates/wal/src/segment.rs:248, crates/wal/src/segment.rs:306-308,
  crates/wal/src/scan.rs:321-328), and segment 0 (0000000000000000.wal, first_lsn = 0) is accepted instead of refused (crates/wal/src/segment.rs:83-88, crates/wal/src/segment.rs:126-129, crates/wal/src/segment.rs:202-264).
  • Q10: no — Although the test vector (0x5fdcb0d5 and the 32-byte open record at LSN 67104768, crates/wal/src/record.rs:488-511) follows from the formulas, docs/format/wal.md omits the split/encoding of txn, prev (crates/wal/src/record.rs:138-141), contradicts
  Record::check on space != 0 (crates/wal/src/record.rs:357-358), contradicts itself in Opening step 7 at 24 bytes left, omits Step 7 4 KiB filler padding (crates/wal/src/testlog.rs:181-196), and omits the 1 GiB segment-size cap (crates/wal/src/segment.rs:59).
  • Q11: no — Following docs/format/wal.md:155-158 literally at *E* with 24 bytes left (durable_back = 0 on the open record in the next segment) causes LogScanner::look_ahead (crates/wal/src/scan.rs:225) to report XX001 corruption on a healthy log after a crash
  during Step 7, and omitting Step 7's 4 KiB filler forces the next batch to rewrite durable bytes after pages/LSNs are published.
  ──────
  4. Tests
  Command used: cargo test -p columnite-wal -p columnitectl.

  1. scan::tests::foreign_or_truncated_segment_with_different_size_is_corruption_not_unsupported
      • Tries: Feeds a Format-1 segment from another database (cluster_id = [0xEE; 16], 256 KiB) into LogScanner for LOG (128 KiB), asserting SqlState::DATA_CORRUPTED (XX001).
      • Mutation: None — fails on unchanged code.
      • Output (exit code 101):
        assertion `left == right` failed: foreign database segment reported as unsupported feature: wal/0000000000000001.wal: unsupported segment size 262144 (SqlState(0A000))
          left: SqlState(0A000)
         right: SqlState(XX001)
  2. scan::tests::durable_claim_in_segment_end_gap_must_normalize_in_log_end
      • Tries: Fills segment 1 leaving 16 bytes, stamps a segment 2 record claiming 2 * DATA - 16, and asserts end.durable == SMALL.normalize(end.durable).
      • Mutation: None — fails on unchanged code.
      • Output (exit code 101):
        assertion `left == right` failed: LogEnd.durable is not in normal form (16 bytes left in segment 1)
          left: Lsn(253936)
         right: Lsn(253952)
  3. segment::tests::segment_zero_and_lsn_zero_are_rejected
      • Tries: Verifies SegmentHeader::decode, SegmentHeader::verify, and parse_file_name reject segment 0 (0000000000000000.wal, first_lsn = 0).
      • Mutation: None — fails on unchanged code.
      • Output (exit code 101):
        SegmentHeader::decode accepted segment 0: Ok(SegmentHeader { log: LogId { cluster_id: [192, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 207], timeline: 1, geometry: Geometry { segment_size: 131072 } }, number: 0, first_lsn: Lsn(0) })

  4. scan::tests::unaligned_redo_does_not_blind_look_ahead
      • Tries: Scans a multi-batch durable log starting at unaligned redo = start + 1, asserting look_ahead does not skip aligned durable records and return Ok.
      • Mutation: None — fails on unchanged code.
      • Output (exit code 101):
        unaligned redo skipped every aligned durable record in look_ahead: Ok((LogEnd { end: Lsn(126977), prev_crc: 0, durable: Lsn(126977) }, []))
  5. scan::tests::incomplete_group_high_claim_names_the_proving_record
      • Tries: Appends a 2-record incomplete group whose second record claims > end, asserting LogError::Lost.proof names that second record rather than group[0].
      • Mutation: None — fails on unchanged code.
      • Output (exit code 101):
        assertion `left == right` failed
          left: Lost { end: Lsn(127008), proof: Lsn(127008) }
         right: Lost { end: Lsn(127008), proof: Lsn(127040) }
      • Combined run tail on unchanged code (exit code 101):
        failures:
            scan::tests::durable_claim_in_segment_end_gap_must_normalize_in_log_end
            scan::tests::foreign_or_truncated_segment_with_different_size_is_corruption_not_unsupported
            scan::tests::incomplete_group_high_claim_names_the_proving_record
            scan::tests::unaligned_redo_does_not_blind_look_ahead
        segment::tests::segment_zero_and_lsn_zero_are_rejected

    test result: FAILED. 33 passed; 5 failed; 0 ignored; 0 measured; 0 filtered out; finished in 5.82s
  6. scan::tests::independent_spec_writer_cross_segment_sector_tears_and_open_at_24_bytes_left
      • Tries: Clean-room writer built solely from docs/format/wal.md byte tables; tests timeline/space/txn fields, cross-segment groups at 0, 8, 16, 24, 32 bytes left, 512-byte sector tears, and Opening step 7's durable_back = 0 failure at 24 bytes left.
      • Unchanged run (exit code 0): test scan::tests::independent_spec_writer_cross_segment_sector_tears_and_open_at_24_bytes_left ... ok
      • Mutation (reverted): crates/wal/src/scan.rs:194 if !record.header().group_end { → if false {.
      • Mutated run (exit code 101):
        thread 'scan::tests::independent_spec_writer_cross_segment_sector_tears_and_open_at_24_bytes_left' panicked at crates/wal/src/scan.rs:878:13:
        assertion `left == right` failed
          left: (Lsn(253952), 6)
         right: (Lsn(253928), 5)
        test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 37 filtered out; finished in 0.01s
  7. scan::tests::same_cluster_forged_records_inside_user_data_and_broken_chains
      • Tries: Embeds forged records sealed with the same cluster_id, timeline, and internal LSN inside user data and unchained tail records; verifies prev_crc rejection when durable_claim <= E and LogError::Lost when durable_claim > E.
      • Unchanged run (exit code 0): test scan::tests::same_cluster_forged_records_inside_user_data_and_broken_chains ... ok
      • Mutation (reverted): crates/wal/src/scan.rs:152 .filter(|r| self.prev_crc.is_none_or(|crc| crc == r.prev_crc())); → .filter(|_| true);.
      • Mutated run (exit code 101):
        thread 'scan::tests::same_cluster_forged_records_inside_user_data_and_broken_chains' panicked at crates/wal/src/scan.rs:925:9:
        assertion `left == right` failed
          left: Lsn(131160)
         right: Lsn(131128)
        test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 37 filtered out; finished in 0.00s

  8. wal::tests::dump_wal_handles_hostile_lengths_reserved_fields_and_max_segment_lsn
      • Tries: Exercises dump_wal at the maximum valid segment number (u64::MAX / data_len - 1), with a 24-byte flags::TXN record (NoRoomForTxn), unknown log kind 99, trailing valid record bytes past segment_size, and a non-8-byte-aligned 4,101-byte truncation.
      • Unchanged run (exit code 0): test wal::tests::dump_wal_handles_hostile_lengths_reserved_fields_and_max_segment_lsn ... ok
      • Mutation (reverted): tools/columnitectl/src/wal.rs:46 let file = &file[..file.len().min(size)]; → let file = &file[..];.
      • Mutated run (exit code 101):
        thread 'wal::tests::dump_wal_handles_hostile_lengths_reserved_fields_and_max_segment_lsn' panicked at tools/columnitectl/src/wal.rs:281:9:
        trailing bytes past segment_size must not be decoded: ...
        records: 3
        test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 19 filtered out; finished in 0.00s
  Test diff
    diff --git a/crates/wal/src/scan.rs b/crates/wal/src/scan.rs
    index 9110742..baf30a9 100644
    --- a/crates/wal/src/scan.rs
    +++ b/crates/wal/src/scan.rs
    @@ -713,4 +713,327 @@ mod tests {
             );
             assert_eq!(s.next_segment(), 5);
         }
    +
    +    mod spec_model {
    +        use columnite_base::crc32c::crc32c;
    +
    +        pub const SEG_SIZE: usize = 128 << 10;
    +        pub const SEG_DATA: u64 = (SEG_SIZE - 4096) as u64;
    +        pub const CLUSTER: [u8; 16] = [
    +            0x10, 0x21, 0x32, 0x43, 0x54, 0x65, 0x76, 0x87, 1, 2, 3, 4, 5, 6, 7, 8,
    +        ];
    +        pub const TIMELINE: u64 = 7;
    +
    +        pub const fn norm(lsn: u64) -> u64 {
    +            let left = SEG_DATA - (lsn % SEG_DATA);
    +            if left < 24 { lsn + left } else { lsn }
    +        }
    +
    +        pub fn make_seg(num: u64) -> Vec<u8> {
    +            let mut buf = vec![0u8; SEG_SIZE];
    +            buf[0..8].copy_from_slice(b"CLMNWLOG");
    +            buf[8..12].copy_from_slice(&1u32.to_le_bytes());
    +            buf[12..16].copy_from_slice(&u32::try_from(SEG_SIZE).unwrap().to_le_bytes());
    +            buf[16..32].copy_from_slice(&CLUSTER);
    +            buf[32..40].copy_from_slice(&num.to_le_bytes());
    +            buf[40..48].copy_from_slice(&(num * SEG_DATA).to_le_bytes());
    +            buf[48..56].copy_from_slice(&TIMELINE.to_le_bytes());
    +            let crc = crc32c(&buf[0..56]);
    +            buf[56..60].copy_from_slice(&crc.to_le_bytes());
    +            buf
    +        }
    +
    +        #[allow(clippy::too_many_arguments)]
    +        pub fn encode_rec(
    +            start_lsn: u64,
    +            prev_crc: u32,
    +            durable_back: u32,
    +            rm: u8,
    +            kind: u8,
    +            flags: u16,
    +            space: u32,
    +            txn: Option<(u64, u64)>,
    +            body: &[u8],
    +            padded_len: Option<usize>,
    +        ) -> (Vec<u8>, u32) {
    +            let fixed = 24 + if txn.is_some() { 16 } else { 0 };
    +            let len = padded_len.unwrap_or_else(|| (fixed + body.len()).next_multiple_of(8));
    +            let mut r = vec![0u8; len];
    +            r[0..4].copy_from_slice(&u32::try_from(len).unwrap().to_le_bytes());
    +            r[8..12].copy_from_slice(&prev_crc.to_le_bytes());
    +            r[12..16].copy_from_slice(&durable_back.to_le_bytes());
    +            r[16] = rm;
    +            r[17] = kind;
    +            r[18..20].copy_from_slice(&flags.to_le_bytes());
    +            r[20..24].copy_from_slice(&space.to_le_bytes());
    +            if let Some((t, p)) = txn {
    +                r[24..32].copy_from_slice(&t.to_le_bytes());
    +                r[32..40].copy_from_slice(&p.to_le_bytes());
    +            }
    +            r[fixed..fixed + body.len()].copy_from_slice(body);
    +            let mut crc_in = Vec::with_capacity(32 + len);
    +            crc_in.extend_from_slice(&CLUSTER);
    +            crc_in.extend_from_slice(&TIMELINE.to_le_bytes());
    +            crc_in.extend_from_slice(&start_lsn.to_le_bytes());
    +            crc_in.extend_from_slice(&r[0..4]);
    +            crc_in.extend_from_slice(&r[8..]);
    +            let crc = crc32c(&crc_in);
    +            r[4..8].copy_from_slice(&crc.to_le_bytes());
    +            (r, crc)
    +        }
    +
    +        pub fn put(segs: &mut Vec<Vec<u8>>, lsn: u64, bytes: &[u8]) {
    +            let seg = usize::try_from(lsn / SEG_DATA).unwrap();
    +            let off = 4096 + usize::try_from(lsn % SEG_DATA).unwrap();
    +            while segs.len() < seg {
    +                let next_num = (segs.len() + 1) as u64;
    +                segs.push(make_seg(next_num));
    +            }
    +            segs[seg - 1][off..off + bytes.len()].copy_from_slice(bytes);
    +        }
    +    }
    +
    +    /// Clean-room writer built strictly from the byte tables and formulas in
    +    /// `docs/format/wal.md` (without calling `SegmentHeader::encode`,
    +    /// `RecordHeader::append_to`, `append_filler`, `stamp`, or `TestLog`).
    +    /// Exercises reserved fields (`timeline`, `space`, `txn`/`prev`), groups
    +    /// crossing segments at 0/8/16/24/32 bytes left, 512-byte sector-tear
    +    /// crashes, and Opening step 7 when `*E*` has 24 bytes left in a segment.
    +    #[test]
    +    fn independent_spec_writer_cross_segment_sector_tears_and_open_at_24_bytes_left() {
    +        use spec_model::{CLUSTER, SEG_DATA, TIMELINE, encode_rec, make_seg, norm, put};
    +
    +        let log_id = LogId {
    +            cluster_id: CLUSTER,
    +            timeline: TIMELINE,
    +            geometry: SMALL,
    +        };
    +
    +        for left in [0usize, 8, 16, 24, 32] {
    +            let mut segs = vec![make_seg(1), make_seg(2)];
    +            let mut at = SEG_DATA;
    +            let mut prev = 0u32;
    +            let (open, c) = encode_rec(at, prev, 0, 0, 1, 1, 0, None, &[9; 8], None);
    +            put(&mut segs, at, &open);
    +            prev = c;
    +            at += open.len() as u64;
    +            let pad = 8192 - (4096 + usize::try_from(at % SEG_DATA).unwrap());
    +            let back = u32::try_from((at - SEG_DATA) / 8).unwrap();
    +            let (fil, c) = encode_rec(at, prev, back, 0, 0, 0, 0, None, &[], Some(pad));
    +            put(&mut segs, at, &fil);
    +            prev = c;
    +            at = norm(at + fil.len() as u64);
    +            let b1 = at;
    +
    +            let target = 2 * SEG_DATA - left as u64;
    +            while at < target {
    +                let rem = usize::try_from(target - at).unwrap();
    +                let mut chunk = rem.min(32 * 1024);
    +                if rem - chunk > 0 && rem - chunk < 24 {
    +                    chunk -= 24;
    +                }
    +                let back = u32::try_from((at - b1) / 8).unwrap();
    +                let (r, c) = encode_rec(at, prev, back, 4, 2, 5, 99, None, &vec![0xAB; chunk - 24], None);
    +                put(&mut segs, at, &r);
    +                prev = c;
    +                at = norm(at + r.len() as u64);
    +            }
    +            let pre_end = at;
    +            assert_eq!(pre_end, if left < 24 { 2 * SEG_DATA } else { target });
    +
    +            let back1 = u32::try_from((at - b1) / 8).unwrap();
    +            let (r1, c) = if left >= 24 {
    +                encode_rec(at, prev, back1, 5, 1, 0, 7, None, &vec![0xCC; left - 24], None)
    +            } else {
    +                encode_rec(at, prev, back1, 5, 1, 2, 7, Some((42, SEG_DATA)), b"part1", None)
    +            };
    +            put(&mut segs, at, &r1);
    +            prev = c;
    +            at = norm(at + r1.len() as u64);
    +            assert_eq!(at, if left >= 24 { 2 * SEG_DATA } else { 2 * SEG_DATA + 48 });
    +
    +            let back2 = u32::try_from((at - b1) / 8).unwrap();
    +            let (r2, _) = encode_rec(at, prev, back2, 5, 2, 3, 7, Some((42, pre_end)), b"part2", None);
    +            put(&mut segs, at, &r2);
    +            let final_end = norm(at + r2.len() as u64);
    +
    +            let mut sc = LogScanner::new(log_id, Lsn::new(SEG_DATA), Lsn::new(b1));
    +            let mut seen = Vec::new();
    +            sc.segment(1, &segs[0], &mut |r| seen.push((r.header(), r.body().to_vec()))).unwrap();
    +            sc.segment(2, &segs[1], &mut |r| seen.push((r.header(), r.body().to_vec()))).unwrap();
    +            assert_eq!(sc.finish().unwrap().end, Lsn::new(final_end));
    +            let (last_hdr, last_body) = seen.last().unwrap();
    +            assert_eq!(last_hdr.space, 7);
    +            assert_eq!(last_hdr.txn, Some(crate::record::TxnFields { txn: 42, prev: Lsn::new(pre_end) }));
    +            assert_eq!(&last_body[..5], b"part2");
    +
    +            // 512-byte sector tear in segment 2 drops the whole cross-segment group.
    +            let mut torn = segs.clone();
    +            torn[1][4096..4608].fill(0);
    +            let mut s2 = LogScanner::new(log_id, Lsn::new(SEG_DATA), Lsn::new(b1));
    +            let mut count = 0usize;
    +            s2.segment(1, &torn[0], &mut |_| count += 1).unwrap();
    +            s2.segment(2, &torn[1], &mut |_| count += 1).unwrap();
    +            let rec_end = s2.finish().unwrap();
    +            assert_eq!((rec_end.end, count), (Lsn::new(pre_end), seen.len() - 2));
    +
    +            // Opening step 7 at `*E*` with 24 bytes left (`2 * SEG_DATA - 24`):
    +            if left == 24 {
    +                let (_, fil_crc) = encode_rec(rec_end.end.get(), rec_end.prev_crc, 0, 0, 0, 0, 0, None, &[], Some(24));
    +                let (open_bad, _) = encode_rec(2 * SEG_DATA, fil_crc, 0, 0, 1, 1, 0, None, &[0xAA; 8], None);
    +                put(&mut torn, 2 * SEG_DATA, &open_bad);
    +                let mut sb = LogScanner::new(log_id, Lsn::new(SEG_DATA), Lsn::new(b1));
    +                sb.segment(1, &torn[0], &mut |_| {}).unwrap();
    +                assert_eq!(
    +                    sb.segment(2, &torn[1], &mut |_| {}),
    +                    Err(LogError::Lost { end: rec_end.end, proof: Lsn::new(2 * SEG_DATA) })
    +                );
    +            }
    +        }
    +    }
    +
    +    /// User data inside a torn record forged with the *same* `cluster_id`,
    +    /// `timeline`, and internal 8-byte-aligned LSN:
    +    /// - if its `durable_claim <= E`, `prev_crc` / outer framing prevents it
    +    ///   from extending the log or causing false corruption;
    +    /// - if its `durable_claim > E`, `look_ahead` treats it as proof of lost
    +    ///   durable data (documenting the non-cryptographic boundary of `Seed`).
    +    #[test]
    +    fn same_cluster_forged_records_inside_user_data_and_broken_chains() {
    +        let mut log = TestLog::new();
    +        log.open(1);
    +        let a = log.flush();
    +
    +        // Forge a record inside user payload at `a + 24` with the SAME `LOG` seed,
    +        // claiming `a` (`<= a`, so harmless in look-ahead), plus a second batch
    +        // record right after the outer record with a wrong `prev_crc` claiming `a`.
    +        let inner_lsn = Lsn::new(a.get() + RECORD_HEADER as u64);
    +        let mut forged = rec(b"same-db!", true);
    +        stamp(Seed::new(&LOG), &mut forged, inner_lsn, 0, a);
    +
    +        log.group(&[&forged]);
    +        let after_outer = log.position();
    +        // Append an unchained record at `after_outer` with wrong `prev_crc` claiming `a`.
    +        let mut unchained = rec(b"bad-prev", true);
    +        stamp(Seed::new(&LOG), &mut unchained, after_outer, 0xDEAD_BEEF, a);
    +        log.write(after_outer.get(), &unchained);
    +
    +        // Tear the outer record at `a` so `look_ahead` scans across `forged` and
    +        // `read_chain` rejects `unchained` if the outer record were intact.
    +        let mut intact_outer = log.clone();
    +        let (end_intact, bodies_intact) = scan(&intact_outer, TestLog::start(), a).unwrap();
    +        assert_eq!(end_intact.end, after_outer);
    +        assert_eq!(bodies_intact.len(), 2); // `unchained` rejected by `prev_crc`
    +
    +        intact_outer.flip(a.get() + 20, 1); // tear outer header
    +        let (end_torn, bodies_torn) = scan(&intact_outer, TestLog::start(), a).unwrap();
    +        assert_eq!(end_torn.end, a);
    +        assert_eq!(bodies_torn.len(), 1); // `forged` not accepted, no false corruption
    +
    +        // Conversely, if a same-cluster forged payload claims `inner_lsn > a`,
    +        // tearing the outer record DOES trigger `LogError::Lost`.
    +        let mut high_claim_log = TestLog::new();
    +        high_claim_log.open(1);
    +        let a2 = high_claim_log.flush();
    +        let inner2 = Lsn::new(a2.get() + RECORD_HEADER as u64);
    +        let mut forged_high = rec(b"claims!!", true);
    +        stamp(Seed::new(&LOG), &mut forged_high, inner2, 0, inner2);
    +        high_claim_log.group(&[&forged_high]);
    +        high_claim_log.flip(a2.get() + 20, 1);
    +        assert_eq!(
    +            scan(&high_claim_log, TestLog::start(), a2),
    +            Err(LogError::Lost {
    +                end: a2,
    +                proof: inner2,
    +            })
    +        );
    +    }
    +
    +    /// Q9 & `docs/format/wal.md` check order / error class:
    +    /// A format-1 segment belonging to another database (`cluster_id` differs)
    +    /// that uses another segment size (or is truncated, or has an invalid
    +    /// format-1 segment size) is corruption (`XX001`), never `0A000`
    +    /// (`FEATURE_NOT_SUPPORTED`).
    +    #[test]
    +    fn foreign_or_truncated_segment_with_different_size_is_corruption_not_unsupported() {
    +        let foreign_db = LogId {
    +            cluster_id: [0xEE; 16],
    +            timeline: 1,
    +            geometry: Geometry::new(256 << 10).unwrap(),
    +        };
    +        let mut foreign_seg = SegmentHeader::new(foreign_db, 1).unwrap().encode();
    +        foreign_seg.resize(foreign_db.geometry.segment_size(), 0);
    +
    +        let mut scanner = LogScanner::new(LOG, TestLog::start(), TestLog::start());
    +        let err = scanner.segment(1, &foreign_seg, &mut |_| {}).unwrap_err();
    +        assert_eq!(
    +            err.sqlstate(),
    +            SqlState::DATA_CORRUPTED,
    +            "foreign database segment reported as unsupported feature: {err} ({:?})",
    +            err.sqlstate()
    +        );
    +    }
    +
    +    /// Q6 & Q8 (`docs/format/wal.md`, Normal positions):
    +    /// "When 8 or 16 bytes are left in a segment, they stay unused (zero), and
    +    /// that position *is* the start of the next segment. Every position that is
    +    /// stored or compared (record starts, durable LSN, redo LSN, end of log) is
    +    /// in this normal form."
    +    #[test]
    +    fn durable_claim_in_segment_end_gap_must_normalize_in_log_end() {
    +        let mut log = TestLog::new();
    +        log.open(1);
    +        log.fill_segment_leaving(16);
    +        let raw_before_gap = Lsn::new(2 * DATA - 16);
    +        assert_eq!(SMALL.normalize(raw_before_gap), Lsn::new(2 * DATA));
    +
    +        // Next record at start of segment 2 (`2 * DATA`) claims `2 * DATA - 16`
    +        // (`durable_back = 2`, 16 bytes left in segment 1).
    +        log.raw(rec(b"seg2", true), Some(raw_before_gap));
    +        let (end, _) = scan(&log, TestLog::start(), TestLog::start()).unwrap();
    +        assert_eq!(
    +            end.durable,
    +            SMALL.normalize(end.durable),
    +            "LogEnd.durable is not in normal form (16 bytes left in segment 1)"
    +        );
    +    }
    +
    +    /// Q2 / Q5 / Q8: An unaligned `redo` LSN (not a multiple of 8) must not
    +    /// cause `look_ahead` to step only across unaligned offsets (`4097, 4105,
    +    /// ...`), silently missing all aligned durable records in the segment and
    +    /// returning `Ok` with an unaligned `LogEnd.end` and `prev_crc = 0`.
    +    #[test]
    +    fn unaligned_redo_does_not_blind_look_ahead() {
    +        let (log, _, b, _) = three_batches();
    +        assert!(b > TestLog::start());
    +        let unaligned_redo = Lsn::new(TestLog::start().get() + 1);
    +        let res = scan(&log, unaligned_redo, unaligned_redo);
    +        assert!(
    +            res.is_err(),
    +            "unaligned redo skipped every aligned durable record in look_ahead: {res:?}"
    +        );
    +    }
    +
    +    /// When an incomplete group contains a later record whose durable claim
    +    /// exceeds `end`, `LogError::Lost.proof` must name a record that actually
    +    /// claims above `end` (the first record of the group starts at `end` and
    +    /// therefore can never claim above `end`).
    +    #[test]
    +    fn incomplete_group_high_claim_names_the_proving_record() {
    +        let mut log = TestLog::new();
    +        log.open(1);
    +        let e = log.position();
    +        log.raw(rec(b"first", false), Some(TestLog::start())); // at `e`, claims `start <= e`
    +        let second_at = log.position();
    +        log.raw(rec(b"second", false), Some(second_at)); // at `second_at`, claims `second_at > e`
    +
    +        let err = scan(&log, TestLog::start(), TestLog::start()).unwrap_err();
    +        assert_eq!(
    +            err,
    +            LogError::Lost {
    +                end: e,
    +                proof: second_at,
    +            }
    +        );
    +    }
     }
    diff --git a/crates/wal/src/segment.rs b/crates/wal/src/segment.rs
    index 72c9240..84522d5 100644
    --- a/crates/wal/src/segment.rs
    +++ b/crates/wal/src/segment.rs
    @@ -495,4 +495,29 @@ mod tests {
                 assert!(!e.to_string().is_empty());
             }
         }
    +
    +    /// `docs/format/wal.md`: "Segment numbers start at 1 and have no gaps" and
    +    /// "LSN 0 is never a position, because segment 0 does not exist; it means
    +    /// 'none'." Segment 0 (`0000000000000000.wal`, `first_lsn = 0`) must not be
    +    /// accepted by `parse_file_name`, `SegmentHeader::decode`, or `verify`.
    +    #[test]
    +    fn segment_zero_and_lsn_zero_are_rejected() {
    +        let mut seg0 = vec![0u8; SMALL.segment_size()];
    +        seg0[..8].copy_from_slice(&MAGIC);
    +        seg0[8..12].copy_from_slice(&FORMAT.to_le_bytes());
    +        seg0[12..16].copy_from_slice(&u32::try_from(SMALL.segment_size()).unwrap().to_le_bytes());
    +        seg0[16..32].copy_from_slice(&LOG.cluster_id);
    +        seg0[32..40].copy_from_slice(&0u64.to_le_bytes()); // number = 0
    +        seg0[40..48].copy_from_slice(&0u64.to_le_bytes()); // first_lsn = 0
    +        seg0[48..56].copy_from_slice(&LOG.timeline.to_le_bytes());
    +        reseal(&mut seg0);
    +
    +        assert!(
    +            SegmentHeader::decode(&seg0).is_err(),
    +            "SegmentHeader::decode accepted segment 0: {:?}",
    +            SegmentHeader::decode(&seg0)
    +        );
    +        assert!(SegmentHeader::verify(&seg0, &LOG, 0).is_err());
    +        assert_eq!(parse_file_name("0000000000000000.wal"), None);
    +    }
     }
    diff --git a/tools/columnitectl/src/wal.rs b/tools/columnitectl/src/wal.rs
    index 66800f2..fdb6671 100644
    --- a/tools/columnitectl/src/wal.rs
    +++ b/tools/columnitectl/src/wal.rs
    @@ -228,4 +228,61 @@ mod tests {
             f[20] ^= 1;
             assert!(dump(&f).starts_with("status: header checksum mismatch"));
         }
    +
    +    #[test]
    +    fn dump_wal_handles_hostile_lengths_reserved_fields_and_max_segment_lsn() {
    +        let size = LOG.geometry.segment_size();
    +        let data_len = (size - SEGMENT_HEADER) as u64;
    +        let max_seg = u64::MAX / data_len - 1;
    +        let header = SegmentHeader::new(LOG, max_seg).unwrap();
    +        let first = header.first_lsn;
    +        let seed = Seed::new(&LOG);
    +
    +        let mut f = header.encode();
    +        // 1. A 24-byte record with flag bit 1 (`TXN`) set -> NoRoomForTxn, no panic.
    +        let mut short_txn = vec![0u8; 24];
    +        short_txn[..4].copy_from_slice(&24u32.to_le_bytes());
    +        short_txn[16] = 7;
    +        short_txn[17] = 1;
    +        short_txn[18..20].copy_from_slice(&2u16.to_le_bytes()); // flags::TXN
    +        let c1 = stamp(seed, &mut short_txn, first, 0, first);
    +        f.extend_from_slice(&short_txn);
    +
    +        // 2. Unknown log kind (`rm = 0, kind = 99`) at `first + 24`.
    +        let at2 = Lsn::new(first.get() + 24);
    +        let mut bad_kind = vec![0u8; 24];
    +        bad_kind[..4].copy_from_slice(&24u32.to_le_bytes());
    +        bad_kind[16] = 0;
    +        bad_kind[17] = 99;
    +        let _c2 = stamp(seed, &mut bad_kind, at2, c1, first);
    +        f.extend_from_slice(&bad_kind);
    +
    +        f.resize(size, 0);
    +
    +        // Append extra trailing record bytes beyond `segment_size`: `dump_wal`
    +        // must note the oversized file and NOT decode records past `segment_size`
    +        // (which at `max_seg + 1` could overflow `u64` LSN arithmetic).
    +        let past_end_lsn = Lsn::new(first.get() + data_len);
    +        let mut trailing = Vec::new();
    +        RecordHeader::OPEN.append_to(&[5; 8], &mut trailing).unwrap();
    +        stamp(seed, &mut trailing, past_end_lsn, 0, first);
    +        f.extend_from_slice(&trailing);
    +
    +        let out = dump(&f);
    +        assert!(
    +            out.contains(&format!("note: the file has {} bytes\n", size + 32)),
    +            "{out}"
    +        );
    +        assert!(
    +            out.contains("[record too short for its transaction fields]"),
    +            "{out}"
    +        );
    +        assert!(out.contains("[unknown log record kind 99]"), "{out}");
    +        assert!(out.ends_with("records: 2\n"), "trailing bytes past segment_size must not be decoded: {out}");
    +
    +        // Non-8-byte-aligned truncated file (`4101` bytes) must not panic or loop.
    +        let short_unaligned = dump(&f[..4101]);
    +        assert!(short_unaligned.contains("offset 4096..4101: no intact record\n"), "{short_unaligned}");
    +        assert!(short_unaligned.ends_with("records: 0\n"), "{short_unaligned}");
    +    }
     }
  ──────
  5. Limits

  • Actual writer, directory opener, and manifest integration (step 3b / step 4): Because LogScanner is a pure byte-slice state machine, I could not verify directory enumeration (.tmp cleanup, sync_dir("wal"), sorting of wal/*.wal, or rejection of unparseable
  filenames before feeding LogScanner::segment) or the real writer's implementation of Opening steps 6–7; those live in step 3b.
  • Resource-manager payload encodings (rm != 0): Resource-manager record bodies and checkpoint record layouts are not yet specified (docs/format/README.md), so zero-padding verification of rm != 0 bodies could not be checked at the WAL layer.
  • Linux Docker runner: Tests were executed natively on macOS with cargo test -p columnite-wal -p columnitectl and cargo clippy --tests; sh docker/test.sh was not run because this host is macOS and columnite-wal contains pure #![forbid(unsafe_code)] platform-
  independent Rust.
  • Rule 1 confirmation: I followed Rule 1 strictly: I read only the brief (docs/review/wal-s4.md), the documents it names (docs/format/wal.md, docs/format/README.md, docs/design/05-phase-1-decisions.md), and the workspace source code. I did not read
  docs/review/reports/, docs/review/audits/, commit messages (git log), or commit diffs (git show).
````
