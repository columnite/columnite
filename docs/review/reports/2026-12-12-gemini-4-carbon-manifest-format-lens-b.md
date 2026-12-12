# S4 review of the manifest format, lens B (specification and compatibility)

- **Reviewer:** Gemini 4 Carbon, high effort, run by the maintainer
- **Author model:** Claude Opus 5.5
- **Reviewed commit:** `627b247`, in its own worktree

The report follows as pasted from the terminal, which wrapped its lines.

````text
S4 Review Report — Manifest Format (Lens B: Specification and Compatibility)

  1. Verdict

  approve with findings
  No defect in the brief's blocking class was found. Before reading any Rust source code, an independent Python encoder/decoder was written strictly from docs/format/manifest.md, docs/format/README.md and docs/format/wal.md; it reproduced the published test vector
  (0x8B7BF95C, 0xCFAFD239, MANIFEST.b) and agreed with crates/storage/src/manifest.rs on every field offset, width, endianness, check order and classification. Five non-blocking follow-up findings were identified.
  ──────
  2. Findings
  F1 — dump-manifest omits refused on parity mismatch, contradicts its own contract and allows newline status spoofing
  • Location: tools/columnitectl/src/manifest.rs:21-24, tools/columnitectl/src/manifest.rs:54-63, docs/format/manifest.md:64-73, docs/format/manifest.md:91-93.
  • Severity: Medium (non-blocking; operator diagnostics, CLI robustness against hostile files, internal spec consistency).
  • Scenario & Evidence:
      1. In docs/format/manifest.md:64-73, check 8 ("the parity of the sequence against the name of the file") produces refused (never valid). Yet docs/format/manifest.md:91-93 calls any copy passing checks 1–7 "a valid copy", and
      tools/columnitectl/src/manifest.rs:58-62 prints:
      status: intact, but this copy belongs in MANIFEST.b, not in MANIFEST.a
      even though dump_manifest's docstring (tools/columnitectl/src/manifest.rs:21-23) promises status: is ok, unusable or refused. An operator inspecting data/MANIFEST.a holding an even sequence is not told that this copy is refused and blocks opening regardless of
      MANIFEST.b.
      2. In tools/columnitectl/src/manifest.rs:60, {name} is formatted raw (Display). When inspecting files in an untrusted backup directory, a legal POSIX filename containing a newline ("MANIFEST.b\nstatus: ok") injects a final line status: ok, spoofing line-
      oriented checks (out.ends_with("status: ok\n")).
  • Suggested fix: Escape control characters in name (e.g., name.escape_debug()) and report status: refused: intact, but this copy belongs in {}, not in {} (or include (refused at open) when name is "MANIFEST.a" or "MANIFEST.b"), and change "a valid copy" in
  docs/format/manifest.md:91 to "an intact copy of format 1".
  F2 — Impossible page and segment sizes report SQLSTATE 0A000 with an upgrade hint; UnknownFormat(0) message says "is not supported"
  • Location: crates/storage/src/manifest.rs:257-263, crates/storage/src/manifest.rs:285-287, crates/storage/src/manifest.rs:302-318, docs/format/manifest.md:77-78.
  • Severity: Low–Medium (non-blocking; diagnostic accuracy).
  • Scenario & Evidence: CopyError::is_unsupported (crates/storage/src/manifest.rs:257-263) returns true for every PageSize(_) and SegmentSize(_), including values no release could ever write (PageSize(0), PageSize(16385), SegmentSize(0), SegmentSize(9) at line 502,
  SegmentSize(131_073) at line 442, or SegmentSize > u32::MAX which cannot fit in the 4-byte WAL segment-header field at docs/format/wal.md:42). Clients receive 0A000 (FEATURE_NOT_SUPPORTED) and hint "open the database with the Columnite version that wrote it, or a
  newer one" (crates/storage/src/manifest.rs:313) instead of XX001 (DATA_CORRUPTED), in contrast to UnknownFormat(0) (crates/storage/src/manifest.rs:259) and SegmentError::SegmentSize (crates/wal/src/segment.rs:319-321). Conversely, UnknownFormat(0) properly yields
  XX001 and the backup hint, but its Display text (crates/storage/src/manifest.rs:285) says "manifest format 0 is not supported". Also, docs/format/manifest.md:32 and docs/format/manifest.md:77 do not distinguish impossible segment sizes in decode from valid non-64-
  MiB simulator sizes rejected by a production opener.
  • Suggested fix: Restrict 0A000 (in both spec and is_unsupported) to plausible power-of-two/block-aligned sizes (or carve out 0 and non-4-KiB multiples as XX001), render UnknownFormat(0) as "invalid manifest format 0", and clarify in docs/format/manifest.md:32,77
  that decode accepts any 4-KiB multiple in 128 KiB..=1 GiB while real openers require 64 MiB.
  F3 — Manifest::encode seals invalid fields without asserting invariants
  • Location: crates/storage/src/manifest.rs:77-99.
  • Severity: Low–Medium (non-blocking; defense-in-depth).
  • Scenario & Evidence: Unlike PageCodec::seal (crates/buffer/src/page.rs:348-365) and wal::record::stamp (crates/wal/src/record.rs:198-206), Manifest::encode seals any Manifest even when sequence == 0, log.timeline != TIMELINE, or !anchor.is_possible(log.geometry).
  If an engine bug ever encodes and writes such a struct to one manifest file, its valid CRCs cause Manifest::decode to return a refused error (is_refused() == true), preventing open from falling back to the intact sibling copy (docs/format/manifest.md:72-75).
  • Suggested fix: Assert self.sequence != 0 && self.log.timeline == TIMELINE && self.anchor.is_possible(self.log.geometry) in Manifest::encode (providing a #[cfg(test)] raw helper for negative tests such as tools/columnitectl/src/manifest.rs:124-125).

  F4 — Fuzz target leaves Checks 4 (non-4096 length), 5 and 6 effectively unreachable
  • Location: testing/fuzz/fuzz_targets/manifest.rs:38-60.
  • Severity: Low (non-blocking; test coverage).
  • Scenario & Evidence: data.split_first() consumes 1 byte from libFuzzer's default 4096-byte -max_len, so mode & 1 == 1 (raw) never tests file.len() >= 4096 and faces a 2^-32 CRC32C barrier at byte 32. Meanwhile, mode & 1 == 0 always fixes file.len() == 4096 and
  reseals both 32..36 and 4092..4096. Thus Check 4 (UnknownFormat) with len != 4096, Check 5 (WrongLength at crates/storage/src/manifest.rs:126-128), and Check 6 (CopyError::Checksum at crates/storage/src/manifest.rs:129-130) are never exercised, nor are
  SqlError::{sqlstate, hint} or Manifest::file_name.
  • Suggested fix: Add a mode (mode & 0b11 == 2) that XORs/resizes file to arbitrary lengths (0..8192) while sealing only the 36-byte header CRC (32..36), and assert on e.sqlstate(), e.hint(), and m.file_name().
  F5 — Minor specification omissions across manifest.md and wal.md

  • Location: docs/format/manifest.md:5, docs/format/manifest.md:39-40, docs/format/manifest.md:85, docs/format/wal.md:160-162.
  • Severity: Low (non-blocking; specification clarity).
  • Scenario & Evidence:
      1. docs/format/manifest.md:5,40 states "Every integer is little-endian" and references "the largest LSN" without explicitly stating that all integer fields are unsigned or defining the largest LSN as 2^64 − 1 (relevant for independent readers in signed-64-bit
      languages such as Java or SQL).
      2. The test vector (docs/format/manifest.md:85) uses a palindromic cluster ID ([0x5A; 16]), which does not catch an implementer reversing bytes 16..32 as a 128-bit little-endian integer.
      3. docs/format/wal.md:160-162 summarizes manifest validity as normal multiples of 8 "at or above the start of segment 1; anything else is a corrupt manifest", omitting the upper segment bound enforced by docs/format/manifest.md:39-40 and Anchor::is_possible
      (crates/wal/src/scan.rs:71).
  • Suggested fix: State "Every integer is unsigned and little-endian", write "the largest LSN (2^64 − 1)" in docs/format/manifest.md:5,40, update docs/format/wal.md:161 to "in segments that can exist", and note that cluster ID is raw 16 bytes in address order.
  ──────
  3. Answers

  • Q1: yes — Manifest::encode and Manifest::decode write and read every field at the exact offsets, widths and little-endian byte order of the table, and all 4096 bytes (0..80 fields, 80..4092 zero padding, 4092..4096 CRC32C) are specified
  (crates/storage/src/manifest.rs:20-36,83-99,113-198; docs/format/manifest.md:23-37).
  • Q2: no / yes — all slice accesses, integer narrowings and LSN normalizations are bounds-checked or checked/saturating so decode, dump_manifest and CopyError::fmt cannot panic or overflow, and dump-manifest caps reads at MANIFEST_SIZE + 1 (4097) bytes
  (crates/storage/src/manifest.rs:113-168,266-318; crates/wal/src/segment.rs:64-73,92-124; tools/columnitectl/src/manifest.rs:32-65; tools/columnitectl/src/lib.rs:437,488-498).
  • Q3: no — all fields (0..80) and header_crc (32..36) lie in sector 0 (0..512) while full checksum (4092..4096) lies in sector 7 (3584..4096) with zeros between, SimDisk misdirection is intra-file (1 sector), and torn/short/foreign-block writes fail WrongLength,
  BadMagic, HeaderChecksum or Checksum (is_refused() == false), with 0 CRC32C collisions for +2/+4 sequence repairs and the standard 2^-32 random CRC bound across distinct checkpoints (crates/storage/src/manifest.rs:114-130,244-252; crates/sys/src/sim/disk.rs:81-83,
  657-686,1002-1018).
  • Q4: yes / no — UnknownFormat (both 0 and >1) is checked after header_crc and before length/checksum, all Check-7 failures and parity mismatches are refused, and an older release refuses any intact newer-format copy at Check 4 instead of falling back to the other
  copy (crates/storage/src/manifest.rs:67-73,120-156,244-252; docs/format/manifest.md:57-75).
  • Q5: yes — bytes 0..12 (magic, format) and 32..36 (CRC32C of 0..32) are verified in Checks 1–4 before file length (Check 5), full checksum (Check 6), or bytes 12..32 (page_size, cluster_id), so any newer format (necessitating len >= 36) is refused regardless of
  its length or redefinition of 12..32 and 36.. (crates/storage/src/manifest.rs:114-128; docs/format/manifest.md:46-48,57-61).
  • Q6: yes / unsure — creation leaves redo == end == segment_start(1) with crc == 0 and Wal::checkpoint leaves normal 8-byte-aligned positions >= 32 KiB below the end of k_max with redo < end (all accepted by Anchor::is_possible, and none can panic or misdirect
  LogScanner or Opening::start), while pre-extraction equivalence of LogScanner::new is unsure only because Rule 1 forbids git diff/log (it matches docs/format/wal.md:160-162 and existing tests except rejecting segments > k_max) (crates/wal/src/scan.rs:67-80,154-
  179,309-353,1049-1062; crates/wal/src/credit.rs:58-67,196-213; crates/wal/src/open.rs:380-385).
  • Q7: yes — odd sequence numbers map to MANIFEST.a and even sequence numbers map to MANIFEST.b consistently in the specification, Manifest::file_name, and dump_manifest (docs/format/manifest.md:15-16,85-87; crates/storage/src/manifest.rs:67-73;
  tools/columnitectl/src/manifest.rs:54-63).
  • Q8: no — impossible corrupt sizes such as PageSize(0), SegmentSize(0), SegmentSize(9) or SegmentSize > u32::MAX return 0A000 with the version-upgrade hint instead of XX001 with the backup-restore hint (unlike UnknownFormat(0)), and UnknownFormat(0) formats as
  "manifest format 0 is not supported" (crates/storage/src/manifest.rs:257-263,285-287,302-318).
  • Q9: yes / no — an independent clean-room encoder/decoder written from manifest.md, README.md and wal.md alone reproduced the published test vector (0x8B7BF95C, 0xCFAFD239, MANIFEST.b) and full decoder behavior, and manifest.md does not contradict P1-A18, wal.md
  or page.md (minor spec omissions noted in F1, F2, F5) (docs/format/manifest.md:23-87; crates/storage/src/manifest.rs:83-168,359-379).
  • Q10: yes / no — LogId (cluster_id, timeline, geometry), sequence and Anchor (redo, end, crc) supply everything P1-A18 opening needs (with mapping root, next page ID and high-water mark in the checkpoint record at M), and nothing requires near-term format churn
  given 4012 zeroed bytes and explicit format-bump rules (crates/storage/src/manifest.rs:55-62; crates/wal/src/open.rs:31-40,218-225; docs/design/05-phase-1-decisions.md:833-838,944-959).
  ──────
  4. Tests
  In addition to cargo test -p columnite-storage -p columnite-wal -p columnitectl, COLUMNITE_TARGET_VOLUME=columnite-target-manifest-b sh docker/test.sh cargo nextest run -p columnite-storage -p columnite-wal -p columnitectl (184/184 passed, exit code 0), and cd
  testing/fuzz && cargo +nightly fuzz run --fuzz-dir . manifest -- -runs=100000 (exit code 0), four adversarial tests were added and mutation-tested:
  1. manifest::tests::s4_independent_codec_precedence_and_limits (crates/storage/src/manifest.rs)
      • Tries: Clean-room byte-level spec encoder with non-palindromic cluster_id (0x00..=0x0f), extreme segment sizes (128 KiB, 33 * 4096 where data_len = 2^17 | 2^64, 1 GiB), sequence = u64::MAX, crc = 0 when redo < end, anchors at the last normal position of
      k_max, and the full Check 1..7f precedence ladder when all subsequent checks also fail.
      • Mutation: crates/storage/src/manifest.rs:154 if !anchor.is_possible(geometry) || (anchor.crc == 0 && anchor.redo < anchor.end) {.
      • Mutated run (exit code 101):
        thread 'manifest::tests::s4_independent_codec_precedence_and_limits' (2327675) panicked at crates/storage/src/manifest.rs:605:50:
        valid limit copy: BadAnchor(Anchor { redo: Lsn(126976), end: Lsn(127008), crc: 0 })
        test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 10 filtered out; finished in 0.00s
      • Reverted run (exit code 0):
        test manifest::tests::s4_independent_codec_precedence_and_limits ... ok
        test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 10 filtered out; finished in 0.00s
  2. manifest::tests::s4_every_512_byte_tear_of_three_consecutive_copies (crates/storage/src/manifest.rs)
      • Tries: Exhaustively mixes all 3^8 = 6,561 combinations of 512-byte sectors of three consecutive copies, both across distinct checkpoints (seq 1, 3, 5) and across open-time same-anchor repairs spanning the 32-bit carry boundary (u32::MAX, +2, +4), asserting
      no tear is ever refused and every Ok matches a whole copy.
      • Mutation: Remove | Self::Checksum { .. } from CopyError::is_refused at crates/storage/src/manifest.rs:250.
      • Mutated run (exit code 101):
        thread 'manifest::tests::s4_every_512_byte_tear_of_three_consecutive_copies' (2328207) panicked at crates/storage/src/manifest.rs:751:25:
        torn sector copy refused: checksum mismatch: stored 0x0d95162a, computed 0xdc66220b (mask 1)
        test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 10 filtered out; finished in 0.00s
      • Reverted run (exit code 0):
        test manifest::tests::s4_every_512_byte_tear_of_three_consecutive_copies ... ok
        test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 10 filtered out; finished in 0.09s
  3. scan::tests::s4_anchors_at_last_possible_segment_end_and_largest_lsn (crates/wal/src/scan.rs)
      • Tries: Tests Anchor::is_possible and LogScanner at segment-end gaps (-24, -16, -8), the last normal position of k_max ((k_max + 1) * D - 32), the unaddressable boundary (k_max + 1) * D (including S = 33 * 4096 where D = 2^17), and u64::MAX, then scans a real
      k_max segment whose final 32 bytes are occupied by a record ending at (k_max + 1) * D.
      • Mutation: Replace && geometry.segment_start(geometry.locate(at).0).is_some() with && geometry.locate(at).0 >= FIRST_SEGMENT at crates/wal/src/scan.rs:71.
      • Mutated run (exit code 101):
        thread 'scan::tests::s4_anchors_at_last_possible_segment_end_and_largest_lsn' (2329018) panicked at crates/wal/src/scan.rs:1648:17:
        accepted bad anchor Geometry { segment_size: 131072 } Anchor { redo: Lsn(18446744073709535168), end: Lsn(18446744073709535232), crc: 1 }
        test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 144 filtered out; finished in 0.00s
      • Reverted run (exit code 0):
        test scan::tests::s4_anchors_at_last_possible_segment_end_and_largest_lsn ... ok
        test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 144 filtered out; finished in 0.00s
  4. dump_tests::s4_dump_manifest_bounded_read_future_format_and_readonly (tools/columnitectl/src/lib.rs)
      • Tries: Spies on ReadFn for 2 MiB Format-1 and Format-2 files (with redefined bytes 12..32 and 36..) and 36-byte Format-2 files to verify Some((0, 4097)) bounded reads and refused classification, tests u64::MAX / u64::MAX - 1 parity and %s{0} / empty file
      names, and verifies a 0o444 read-only file on disk is untouched.
      • Mutation: Replace Some((0, MANIFEST_SIZE + 1)) with Some((0, MANIFEST_SIZE)) at tools/columnitectl/src/lib.rs:437.
      • Mutated run (exit code 101):
        thread 'dump_tests::s4_dump_manifest_bounded_read_future_format_and_readonly' (2330065) panicked at tools/columnitectl/src/lib.rs:907:13:
        assertion `left == right` failed
          left: [Some((0, 4096))]
         right: [Some((0, 4097))]
        test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 28 filtered out; finished in 0.02s
      • Reverted run (exit code 0):
        test dump_tests::s4_dump_manifest_bounded_read_future_format_and_readonly ... ok
        test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 28 filtered out; finished in 0.01s
  Test git diff
    diff --git a/crates/storage/src/manifest.rs b/crates/storage/src/manifest.rs
    index e46a551..4300a04 100644
    --- a/crates/storage/src/manifest.rs
    +++ b/crates/storage/src/manifest.rs
    @@ -552,4 +552,207 @@ mod tests {
                 }
             }
         }
    +
    +    /// Independent encoder/decoder written strictly from `docs/format/manifest.md`
    +    /// and `docs/format/wal.md`, tested at field limits and across the full
    +    /// check-precedence ladder (checks 1..7).
    +    #[test]
    +    fn s4_independent_codec_precedence_and_limits() {
    +        fn spec_encode(
    +            cluster_id: [u8; 16],
    +            ckpt_crc: u32,
    +            seq: u64,
    +            seg_size: u64,
    +            timeline: u64,
    +            redo: u64,
    +            end: u64,
    +        ) -> [u8; 4096] {
    +            let mut buf = [0u8; 4096];
    +            buf[0..8].copy_from_slice(b"CLMNMNFT");
    +            buf[8..12].copy_from_slice(&1u32.to_le_bytes());
    +            buf[12..16].copy_from_slice(&16384u32.to_le_bytes());
    +            buf[16..32].copy_from_slice(&cluster_id);
    +            let hcrc = crc32c(&buf[0..32]);
    +            buf[32..36].copy_from_slice(&hcrc.to_le_bytes());
    +            buf[36..40].copy_from_slice(&ckpt_crc.to_le_bytes());
    +            buf[40..48].copy_from_slice(&seq.to_le_bytes());
    +            buf[48..56].copy_from_slice(&seg_size.to_le_bytes());
    +            buf[56..64].copy_from_slice(&timeline.to_le_bytes());
    +            buf[64..72].copy_from_slice(&redo.to_le_bytes());
    +            buf[72..80].copy_from_slice(&end.to_le_bytes());
    +            let fcrc = crc32c(&buf[0..4092]);
    +            buf[4092..4096].copy_from_slice(&fcrc.to_le_bytes());
    +            buf
    +        }
    +
    +        // Non-palindromic cluster ID catches any byte-reversal of bytes 16..32.
    +        let cid: [u8; 16] = std::array::from_fn(|i| u8::try_from(i).unwrap());
    +        // Include S = 33 * 4096 (data_len = 2^17, which divides 2^64 evenly),
    +        // plus the minimum (128 KiB) and maximum (1 GiB) segment sizes.
    +        for seg_size in [128u32 << 10, 33 * 4096, 1u32 << 30] {
    +            let g = Geometry::new(seg_size).unwrap();
    +            let d = u64::from(seg_size) - 4096;
    +            let k_max = (u64::MAX / d) - 1;
    +            let last_end = (k_max + 1) * d - 32;
    +            for (seq, redo, end, crc, want_file) in [
    +                (1u64, d, d, 0u32, "MANIFEST.a"),
    +                // Checkpoint CRC 0 is valid whenever R < M.
    +                (2, d, d + 32, 0, "MANIFEST.b"),
    +                (u64::MAX - 1, d, 2 * d - 32, u32::MAX, "MANIFEST.b"),
    +                (u64::MAX, last_end - 32, last_end, 0xDEAD_BEEF, "MANIFEST.a"),
    +            ] {
    +                let raw = spec_encode(cid, crc, seq, u64::from(seg_size), 1, redo, end);
    +                let got = Manifest::decode(&raw).expect("valid limit copy");
    +                assert_eq!(got.encode(), raw);
    +                assert_eq!(got.file_name(), want_file);
    +                assert_eq!(got.log.cluster_id, cid);
    +                assert_eq!(got.sequence, seq);
    +                assert_eq!(got.log.geometry, g);
    +                assert_eq!(got.anchor.redo.get(), redo);
    +                assert_eq!(got.anchor.end.get(), end);
    +                assert_eq!(got.anchor.crc, crc);
    +            }
    +        }
    +
    +        // Check-order precedence ladder (checks 1..7) when all later checks also fail.
    +        // 1 before 2: < 36 bytes with wrong magic is WrongLength, not BadMagic.
    +        assert_eq!(Manifest::decode(&[0xFF; 20]), Err(CopyError::WrongLength(20)));
    +
    +        // 2 before 3 & 4: wrong magic with format=2 and valid header CRC is BadMagic (unusable).
    +        let mut b = [0u8; 36];
    +        b[0..8].copy_from_slice(b"CLMNPAGE");
    +        b[8..12].copy_from_slice(&2u32.to_le_bytes());
    +        let hcrc = crc32c(&b[..32]);
    +        b[32..36].copy_from_slice(&hcrc.to_le_bytes());
    +        let e = Manifest::decode(&b).unwrap_err();
    +        assert_eq!(e, CopyError::BadMagic);
    +        assert!(!e.is_refused());
    +
    +        // 3 before 4: right magic with format=2 and bad header CRC is HeaderChecksum (unusable).
    +        b[0..8].copy_from_slice(&MAGIC);
    +        let e = Manifest::decode(&b).unwrap_err();
    +        assert!(matches!(e, CopyError::HeaderChecksum { .. }));
    +        assert!(!e.is_refused());
    +
    +        // 4 before 5: both format=0 (XX001) and format=u32::MAX (0A000) refuse at len 36 and 8192.
    +        for (fmt, state) in [(0u32, "XX001"), (u32::MAX, "0A000")] {
    +            let mut v = vec![0xAA; 8192];
    +            v[0..8].copy_from_slice(&MAGIC);
    +            v[8..12].copy_from_slice(&fmt.to_le_bytes());
    +            let crc = crc32c(&v[..32]);
    +            v[32..36].copy_from_slice(&crc.to_le_bytes());
    +            for slice in [&v[..36], &v[..]] {
    +                let err = Manifest::decode(slice).unwrap_err();
    +                assert_eq!(err, CopyError::UnknownFormat(fmt));
    +                assert!(err.is_refused());
    +                assert_eq!(err.sqlstate().as_str(), state);
    +            }
    +        }
    +
    +        // 5 before 6 & 7: format=1 with valid header CRC and bad page_size, at wrong lengths.
    +        let mut bad7 = sample().encode();
    +        bad7[12..16].copy_from_slice(&8192u32.to_le_bytes()); // bad page_size
    +        bad7[48..56].copy_from_slice(&0u64.to_le_bytes()); // bad segment_size
    +        bad7[56..64].copy_from_slice(&9u64.to_le_bytes()); // bad timeline
    +        bad7[40..48].copy_from_slice(&0u64.to_le_bytes()); // bad sequence
    +        bad7[80] = 1; // bad padding
    +        bad7[64..72].copy_from_slice(&3u64.to_le_bytes()); // bad anchor
    +        let hcrc = crc32c(&bad7[..32]);
    +        bad7[32..36].copy_from_slice(&hcrc.to_le_bytes());
    +        for len in [36usize, 4095] {
    +            let err = Manifest::decode(&bad7[..len]).unwrap_err();
    +            assert_eq!(err, CopyError::WrongLength(len));
    +            assert!(!err.is_refused());
    +        }
    +        let mut longer = bad7.clone();
    +        longer.push(0);
    +        let err = Manifest::decode(&longer).unwrap_err();
    +        assert_eq!(err, CopyError::WrongLength(4097));
    +        assert!(!err.is_refused());
    +
    +        // 6 before 7: valid header CRC, len 4096, bad full CRC -> Checksum (unusable), never refused.
    +        let err = Manifest::decode(&bad7).unwrap_err();
    +        assert!(matches!(err, CopyError::Checksum { .. }));
    +        assert!(!err.is_refused());
    +
    +        // 7a..7f internal order: page_size -> segment_size -> timeline -> sequence -> padding -> anchor.
    +        seal(&mut bad7);
    +        assert_eq!(Manifest::decode(&bad7), Err(CopyError::PageSize(8192)));
    +        bad7[12..16].copy_from_slice(&(PAGE_SIZE as u32).to_le_bytes());
    +        seal(&mut bad7);
    +        assert_eq!(Manifest::decode(&bad7), Err(CopyError::SegmentSize(0)));
    +        bad7[48..56].copy_from_slice(&131_072u64.to_le_bytes());
    +        seal(&mut bad7);
    +        assert_eq!(Manifest::decode(&bad7), Err(CopyError::Timeline(9)));
    +        bad7[56..64].copy_from_slice(&1u64.to_le_bytes());
    +        seal(&mut bad7);
    +        assert_eq!(Manifest::decode(&bad7), Err(CopyError::Sequence));
    +        bad7[40..48].copy_from_slice(&2u64.to_le_bytes());
    +        seal(&mut bad7);
    +        assert_eq!(Manifest::decode(&bad7), Err(CopyError::Padding));
    +        bad7[80] = 0;
    +        seal(&mut bad7);
    +        assert!(matches!(
    +            Manifest::decode(&bad7),
    +            Err(CopyError::BadAnchor(_))
    +        ));
    +    }
    +
    +    /// Exhaustively mixes all `3^8` (6,561) combinations of 512-byte sectors of
    +    /// three consecutive copies written to the same file — both across distinct
    +    /// checkpoints and across open-time repairs that only advance `sequence` by
    +    /// 2 over the 32-bit carry boundary (`u32::MAX` -> `+2` -> `+4`). No tear is
    +    /// ever classified as `refused`, and any `Ok` equals a whole copy.
    +    #[test]
    +    fn s4_every_512_byte_tear_of_three_consecutive_copies() {
    +        let copy = |sequence: u64, redo: u64, end: u64, crc: u32| {
    +            let mut m = sample();
    +            m.sequence = sequence;
    +            m.anchor = Anchor {
    +                redo: Lsn::new(redo),
    +                end: Lsn::new(end),
    +                crc,
    +            };
    +            m.encode()
    +        };
    +        let checkpoint_triple = [
    +            copy(1, START, START, 0),
    +            copy(3, START + 64, START + 512, 0x1111_2222),
    +            copy(5, START + 512, START + 4096, 0x3333_4444),
    +        ];
    +        // Open-time repairs (`P1-A18`) write n + 1 with the *same* anchor, so
    +        // two repairs to `.a` differ only by +2/+4 in `sequence` across bit 32.
    +        let carry = u64::from(u32::MAX);
    +        let repair_triple = [
    +            copy(carry, START + 64, START + 512, 0xCAFE_BABE),
    +            copy(carry + 2, START + 64, START + 512, 0xCAFE_BABE),
    +            copy(carry + 4, START + 64, START + 512, 0xCAFE_BABE),
    +        ];
    +
    +        for triple in [&checkpoint_triple, &repair_triple] {
    +            let mut mixed = [0u8; MANIFEST_SIZE];
    +            for mask in 0..3u32.pow(8) {
    +                let mut pick = mask;
    +                for sector in 0..8 {
    +                    let src = &triple[(pick % 3) as usize];
    +                    pick /= 3;
    +                    let range = sector * 512..(sector + 1) * 512;
    +                    mixed[range.clone()].copy_from_slice(&src[range]);
    +                }
    +                match Manifest::decode(&mixed) {
    +                    Ok(got) => {
    +                        let enc = got.encode();
    +                        assert_eq!(enc.as_slice(), &mixed[..]);
    +                        assert!(
    +                            triple.iter().any(|whole| whole.as_slice() == &mixed[..]),
    +                            "hybrid copy accepted for mask {mask}"
    +                        );
    +                    }
    +                    Err(e) => {
    +                        assert!(!e.is_refused(), "torn sector copy refused: {e} (mask {mask})");
    +                    }
    +                }
    +            }
    +        }
    +    }
     }
    diff --git a/crates/wal/src/scan.rs b/crates/wal/src/scan.rs
    index adbe6e8..80754c8 100644
    --- a/crates/wal/src/scan.rs
    +++ b/crates/wal/src/scan.rs
    @@ -1576,6 +1576,122 @@ mod tests {
             assert_eq!(s.finish().unwrap().end, next);
         }

    +    /// Anchors at a segment's end and at the largest LSN, for both standard
    +    /// non-power-of-two `data_len` (`SMALL`, 128 KiB) and `S = 33 * 4096` where
    +    /// `data_len = 2^17` divides `2^64` evenly: the last normal position of
    +    /// `k_max` scans without panic or overflow, while the start of `k_max + 1`
    +    /// (even though `<= u64::MAX`, normal, and 8-byte aligned) is rejected.
    +    #[test]
    +    fn s4_anchors_at_last_possible_segment_end_and_largest_lsn() {
    +        let pow2_data = Geometry::new(33 * 4096).unwrap(); // data_len = 131_072 = 2^17
    +        for g in [SMALL, pow2_data, Geometry::DEFAULT] {
    +            let d = g.data_len();
    +            let start1 = g.segment_start(1).unwrap();
    +            let k_max = (u64::MAX / d) - 1;
    +            let k_max_start = g.segment_start(k_max).unwrap().get();
    +            assert!(g.segment_start(k_max + 1).is_none());
    +            let unaddressable_start = (k_max + 1) * d;
    +            let last_normal = unaddressable_start - 32;
    +
    +            // Valid extremes: creation, CRC=0 checkpoint, segment-1 end-32, and k_max end-32.
    +            for good in [
    +                Anchor::new_log(start1),
    +                Anchor {
    +                    redo: start1,
    +                    end: Lsn::new(start1.get() + 32),
    +                    crc: 0,
    +                },
    +                Anchor {
    +                    redo: Lsn::new(2 * d - 32),
    +                    end: Lsn::new(2 * d),
    +                    crc: 7,
    +                },
    +                Anchor {
    +                    redo: Lsn::new(k_max_start),
    +                    end: Lsn::new(last_normal),
    +                    crc: 0,
    +                },
    +                Anchor {
    +                    redo: Lsn::new(last_normal - 32),
    +                    end: Lsn::new(last_normal),
    +                    crc: u32::MAX,
    +                },
    +            ] {
    +                assert!(good.is_possible(g), "{g:?} {good:?}");
    +                let log = LogId { geometry: g, ..LOG };
    +                assert!(LogScanner::new(log, good).is_ok(), "{g:?} {good:?}");
    +            }
    +
    +            // Invalid extremes near segment boundaries and u64::MAX.
    +            for (r, m, c) in [
    +                (0, start1.get() + 32, 1),
    +                (d - 32, start1.get() + 32, 1),
    +                (start1.get(), 2 * d - 24, 1),
    +                (start1.get(), 2 * d - 16, 1),
    +                (start1.get(), 2 * d - 8, 1),
    +                (last_normal, last_normal, 0),
    +                (last_normal - 32, unaddressable_start - 24, 1),
    +                (last_normal - 32, unaddressable_start - 16, 1),
    +                (last_normal - 32, unaddressable_start - 8, 1),
    +                // Normal and 8-byte aligned, yet in segment k_max + 1, which cannot exist.
    +                (last_normal - 32, unaddressable_start, 1),
    +                (unaddressable_start, unaddressable_start + 32, 1),
    +                (start1.get(), u64::MAX & !7, 1),
    +                (start1.get(), u64::MAX, 1),
    +                (u64::MAX, u64::MAX, 0),
    +            ] {
    +                let bad = Anchor {
    +                    redo: Lsn::new(r),
    +                    end: Lsn::new(m),
    +                    crc: c,
    +                };
    +                assert!(!bad.is_possible(g), "accepted bad anchor {g:?} {bad:?}");
    +                let log = LogId { geometry: g, ..LOG };
    +                assert_eq!(LogScanner::new(log, bad).unwrap_err(), LogError::BadAnchor(bad));
    +            }
    +        }
    +
    +        // Actually scan segment `k_max` when a checkpoint ends at `last_normal`
    +        // and one final 32-byte record fills `[last_normal, (k_max + 1) * D)`.
    +        for g in [SMALL, pow2_data] {
    +            let log = LogId { geometry: g, ..LOG };
    +            let seed = Seed::new(&log);
    +            let d = g.data_len();
    +            let k_max = (u64::MAX / d) - 1;
    +            let last_normal = (k_max + 1) * d - 32;
    +            let ckpt_at = last_normal - 32;
    +
    +            let mut file = SegmentHeader::new(log, k_max).unwrap().encode();
    +            file.resize(g.segment_size(), 0);
    +
    +            let mut r1 = Vec::new();
    +            RecordHeader::CHECKPOINT.append_to(&[0xAA; 8], &mut r1).unwrap();
    +            let c1 = stamp(seed, &mut r1, Lsn::new(ckpt_at), 0, Lsn::new(ckpt_at));
    +            let off1 = g.locate(Lsn::new(ckpt_at)).1;
    +            file[off1..off1 + 32].copy_from_slice(&r1);
    +
    +            let mut r2 = Vec::new();
    +            RecordHeader::OPEN.append_to(&[0xBB; 8], &mut r2).unwrap();
    +            let c2 = stamp(seed, &mut r2, Lsn::new(last_normal), c1, Lsn::new(last_normal));
    +            let off2 = g.locate(Lsn::new(last_normal)).1;
    +            file[off2..off2 + 32].copy_from_slice(&r2);
    +
    +            let anchor = Anchor {
    +                redo: Lsn::new(ckpt_at),
    +                end: Lsn::new(last_normal),
    +                crc: c1,
    +            };
    +            let mut scanner = LogScanner::new(log, anchor).unwrap();
    +            assert_eq!(scanner.next_segment(), k_max);
    +            let mut seen = 0usize;
    +            scanner.segment(k_max, &file, &mut |_| seen += 1).unwrap();
    +            let end = scanner.finish().unwrap();
    +            assert_eq!(seen, 2);
    +            assert_eq!(end.end, Lsn::new((k_max + 1) * d));
    +            assert_eq!(end.prev_crc, c2);
    +        }
    +    }
    +
         /// The complete groups of an undamaged log, read by the tables of
         /// `docs/format/wal.md` alone: start, resource manager and body of each
         /// record.
    diff --git a/tools/columnitectl/src/lib.rs b/tools/columnitectl/src/lib.rs
    index e8adb15..0bb2247 100644
    --- a/tools/columnitectl/src/lib.rs
    +++ b/tools/columnitectl/src/lib.rs
    @@ -837,6 +837,118 @@ mod dump_tests {
             assert_eq!(code, ExitCode::from(1));
         }

    +    /// Verifies that `dump-manifest` reads at most `MANIFEST_SIZE + 1` bytes
    +    /// even on huge files, still refuses a newer format of arbitrary length
    +    /// whose bytes `12..32` and `36..` were redefined, and never modifies a
    +    /// read-only file on disk.
    +    #[test]
    +    #[expect(clippy::disallowed_methods, reason = "tests of a tool use real files")]
    +    fn s4_dump_manifest_bounded_read_future_format_and_readonly() {
    +        use columnite_base::crc32c::crc32c;
    +        use columnite_storage::manifest::Manifest;
    +        use columnite_wal::scan::Anchor;
    +        use columnite_wal::segment::{Geometry, LogId};
    +        use std::cell::RefCell;
    +
    +        let geometry = Geometry::new(128 << 10).unwrap();
    +        let start = geometry.segment_start(1).unwrap();
    +        let make = |sequence: u64| Manifest {
    +            log: LogId {
    +                cluster_id: ID,
    +                timeline: 1,
    +                geometry,
    +            },
    +            sequence,
    +            anchor: Anchor::new_log(start),
    +        };
    +
    +        // 1. Spy on the exact byte range requested for a huge Format 1 file
    +        //    and a huge Format 2 file (whose bytes 12..32 and 36.. are non-v1).
    +        let mut huge_v1 = make(1).encode();
    +        huge_v1.resize(2 << 20, 0xEE);
    +
    +        let mut huge_v2 = vec![0xCC; 2 << 20];
    +        huge_v2[..8].copy_from_slice(b"CLMNMNFT");
    +        huge_v2[8..12].copy_from_slice(&2u32.to_le_bytes());
    +        huge_v2[12..32].fill(0x99); // redefined in format 2
    +        let hcrc = crc32c(&huge_v2[..32]);
    +        huge_v2[32..36].copy_from_slice(&hcrc.to_le_bytes());
    +
    +        for (blob, expected) in [
    +            (
    +                &huge_v1[..],
    +                "status: unusable: wrong length: more than 4096 bytes\n",
    +            ),
    +            (
    +                &huge_v2[..],
    +                "status: refused: manifest format 2 is not supported\n",
    +            ),
    +            (
    +                &huge_v2[..36],
    +                "status: refused: manifest format 2 is not supported\n",
    +            ),
    +        ] {
    +            let calls = RefCell::new(Vec::new());
    +            let (mut out, mut err) = (Vec::new(), Vec::new());
    +            let read = |_: &str, range: Option<(u64, usize)>| {
    +                calls.borrow_mut().push(range);
    +                let (off, len) = range.unwrap();
    +                let s = usize::try_from(off).unwrap().min(blob.len());
    +                Ok(blob[s..(s + len).min(blob.len())].to_vec())
    +            };
    +            let code = run_with(
    +                ["dump-manifest", "dir/MANIFEST.a"],
    +                &read,
    +                &mut out,
    +                &mut err,
    +            );
    +            assert_eq!(code, ExitCode::SUCCESS);
    +            assert!(err.is_empty());
    +            assert_eq!(calls.into_inner(), vec![Some((0, MANIFEST_SIZE + 1))]);
    +            assert_eq!(String::from_utf8(out).unwrap(), expected);
    +        }
    +
    +        // 2. Parity at u64 limits and unusual file names (`%s{0}`, empty base).
    +        let max_odd = make(u64::MAX).encode();
    +        let max_even = make(u64::MAX - 1).encode();
    +        let (out_a, _, _) = exec_bytes(&["dump-manifest", "sub/MANIFEST.a"], &max_odd);
    +        assert!(out_a.ends_with("status: ok\n"), "{out_a}");
    +        let (out_b, _, _) = exec_bytes(&["dump-manifest", "sub/MANIFEST.b"], &max_even);
    +        assert!(out_b.ends_with("status: ok\n"), "{out_b}");
    +        let (out_wrong, _, _) = exec_bytes(&["dump-manifest", "sub/%s{0}"], &max_even);
    +        assert!(
    +            out_wrong.ends_with("status: intact, but this copy belongs in MANIFEST.b, not in %s{0}\n"),
    +            "{out_wrong}"
    +        );
    +        let out_empty_name = dump_manifest("", &max_odd);
    +        assert!(
    +            out_empty_name.ends_with("status: intact, but this copy belongs in MANIFEST.a, not in \n"),
    +            "{out_empty_name}"
    +        );
    +
    +        // 3. Read-only (0o444) real file on disk is inspected without modification.
    +        let dir =
    +            std::env::temp_dir().join(format!("columnitectl-mnft-ro-{}", std::process::id()));
    +        std::fs::create_dir_all(&dir).unwrap();
    +        let path = dir.join("MANIFEST.a");
    +        let _ = std::fs::remove_file(&path);
    +        let bytes = make(1).encode();
    +        std::fs::write(&path, &bytes).unwrap();
    +        let mut perms = std::fs::metadata(&path).unwrap().permissions();
    +        perms.set_readonly(true);
    +        std::fs::set_permissions(&path, perms.clone()).unwrap();
    +        let code = run(["dump-manifest", path.to_str().unwrap()]);
    +        let after = std::fs::read(&path).unwrap();
    +        #[allow(clippy::permissions_set_readonly_false)]
    +        {
    +            perms.set_readonly(false);
    +        }
    +        let _ = std::fs::set_permissions(&path, perms);
    +        let _ = std::fs::remove_dir_all(&dir);
    +        assert_eq!(code, ExitCode::SUCCESS);
    +        assert_eq!(after, bytes);
    +    }
    +
         // From the S4 lens B review (Gemini).
         #[test]
         #[expect(clippy::disallowed_methods, reason = "tests of a tool use real files")]
  ──────
  5. Limits

  • Pre-PR LogScanner::new diff (Q6 second sub-question): I could not directly compare Anchor::is_possible against the prior implementation of LogScanner::new because Rule 1 forbids running git log or git show; equivalence was checked instead against
  docs/format/wal.md:160-162 and the existing rejection tests in crates/wal/src/scan.rs:1049-1062.
  • Two-copy opening, repair and update I/O (Manifests::open, Manifests::update, create): As stated in docs/review/manifest-format-s4.md:4-5, reading/updating the two files and database creation belong to the next pull request and do not exist in code yet; multi-
  copy fallback behavior in Q3–Q5 was evaluated from the single-copy classifier CopyError::is_refused (crates/storage/src/manifest.rs:244-252) and the rules of P1-A18 (docs/design/05-phase-1-decisions.md:840-906). Note for that next PR and future Format 2: if an in-
  place format upgrade ever writes Format 2 to one copy while leaving Format 1 in the other, both copies must be upgraded before open-time rewrites so bit rot or a torn rewrite of the sole Format-2 copy cannot expose the stale Format-1 sibling.
  • Rule 1 confirmation: Confirmed. I did not read docs/review/reports/, docs/review/audits/, commit messages, git log, git show, or any design/ADR document outside the brief, the codebase, P1-A18 in docs/design/05-phase-1-decisions.md:800-1117,
  docs/format/manifest.md, docs/format/README.md, docs/format/wal.md, and docs/format/page.md.
````
