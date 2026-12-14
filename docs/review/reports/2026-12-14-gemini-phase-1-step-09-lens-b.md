# Phase 1 review, step 9 (`columnite-types` and the key encoding), lens B, commit 192deb5

- **Reviewer:** Gemini 4 Carbon, high effort, run by the maintainer (`agy`)
- **Author model:** Claude Opus 5.5
- **Brief:** [step-09-types-and-keys.md](../phase-1/step-09-types-and-keys.md), lens B
- **Verdict:** reject, only under the brief's rule for question 10. The reviewer found the format
  and its code correct on questions 1 to 7. All findings were checked; what was done with each is
  under [Disposition](#disposition).

The report follows as pasted from the terminal, which wrapped its lines, with the `git diff` of the
reviewer's tests that it printed. Spaces at line ends were removed.

````text
  1. Verdict
    reject
    The production key format and implementation in crates/types/src/datum.rs and crates/types/src/key.rs are correct on Questions 1–7 (verified by code trace, 137,257+ descending text boundary inputs, and an exhaustive sweep of all 2³² f32 bit patterns and 2³²
    encoded 5-byte payloads). The verdict is reject strictly under the brief's Question 10 blocking rule ("for 10, a deliberate bug of 1 to 3 that all tests pass"): multiple realistic 1-line defects violating Questions 1–3 pass all 10 existing tests (exit code 0),
    alongside non-blocking findings on KeyError's SqlError contract (Question 9) and encode's prefix interface (Question 8).
    ──────
    2. Findings
    F1 (Blocking — Q10): Test-suite blind spots allow deliberate Q1–Q3 bugs to pass all 10 tests
    • Location: crates/types/src/key/tests.rs:101-126, crates/types/src/key/tests.rs:140-219, crates/types/src/key/tests.rs:254-267, crates/types/src/key/tests.rs:80-81.
    • Severity: Blocking (triggers "for 10, a deliberate bug of 1 to 3 that all tests pass").
    • Concrete scenarios & evidence:
        1. No value > 12 bytes and no intra-column long shared prefixes: datum() limits Bytea to 0..5 (max 4 bytes) and Text to [\x00-\x02a-b]{0,4} or \PC{0,3} (max 12 UTF-8 bytes, never combining \0 with multi-byte UTF-8), and two_keys() caps key width at 1..4 (max 3
        columns). Mutating escape at crates/types/src/key.rs:210 to truncate at 12 bytes (bytes[..bytes.len().min(12)].split(...)) silently collides every >12-byte key (violating Q1, Q2, and Q3) and passes all 10 existing tests deterministically (exit code 0).
        2. 1-byte mutation neighborhood in only_one_encoding and asc-only damaged_keys: damaged_keys tests only asc(data_type) and omits non-canonical Float8 NaNs; only_one_encoding mutates only a single byte (key[at] = to) of a valid key. Non-canonical -0.0 in
        descending Float8 ([0xFE, 0x80, 0, 0, 0, 0, 0, 0, 0]) is 8 bytes from canonical +0.0 ([0xFE, 0x7F, 0xFF..0xFF]) and ≥ 2 bytes from -1.0 and -INFINITY. Mutating crates/types/src/key.rs:293 to (order_f64(v) == bits || (self.flip != 0 && v == 0.0)) makes decode
        accept non-canonical descending -0.0 (violating Q3) and passes all 10 existing tests deterministically (exit code 0).
        3. i64::MIN/i64::MAX truncation hides Date, Int4, and Int2 extremes: datum() puts Just(i64::MIN) and Just(i64::MAX) in int and casts v as i32 / v as i16 under #[allow(clippy::cast_possible_truncation)] (crates/types/src/key/tests.rs:147-158). Because i64::MIN
        as i32 == 0 and i64::MAX as i32 == -1, two_keys() never draws Date -infinity/+infinity (i32::MIN/i32::MAX), Int4::MIN/MAX, or Int2::MIN/MAX. Mutating Datum::Date(v) at crates/types/src/key.rs:161 to -(v.saturating_neg()) ^ i32::MIN (collapsing Date(-infinity)
        onto Date(i32::MIN + 1)) is missed 100% of the time by bytes_compare_as_the_keys_do and decoding_gives_the_key_back, and ~10% of proptest runs by only_one_encoding (observed full 10-test pass, exit code 0).
        4. Property tests alone do not pin ESCAPED = 0xFF, and decode_row_id lacks a > 8-byte test: Changing const ESCAPED: u8 = 0x01 (crates/types/src/key.rs:27) passes all three property tests (caught only by golden_bytes and damaged_keys), and decode_row_id is only
        checked on 8 and 7 bytes (crates/types/src/key/tests.rs:80-81), so replacing bytes.try_into().ok()? with *bytes.first_chunk()? passes all 10 tests.
    • Suggested fix: Generate per-width extremes (i16::MIN/MAX, i32::MIN/MAX, i64::MIN/MAX) without i64 truncation; generate arbitrary signaling/payload NaNs (from_bits), long strings/byte slices sharing prefixes with embedded \0 + multi-byte UTF-8, and keys >3
    columns; feed arbitrary multi-byte corrupted inputs and both asc and desc columns into damaged_keys and only_one_encoding; test decode_row_id on > 8 bytes.

    F2 (Major / Non-blocking — Q9): KeyError implements SqlError without page/index context or backup hint

    • Location: crates/types/src/key.rs:64-89, crates/storage/src/table.rs:102, crates/storage/src/table.rs:629.
    • Severity: Major (non-blocking).
    • Concrete scenario & evidence: P1-D1 (docs/design/05-phase-1-decisions.md:82-83) requires XX001 corruption errors to name the file, offset, or page and the failed check. Following P1-A14 (docs/design/05-phase-1-decisions.md:439), PageError
    (crates/buffer/src/page.rs:533-536) deliberately omits SqlError so callers cannot report corruption without wrapping it with page/slot context and a backup hint(). By contrast, KeyError implements SqlError directly, producing "key column {column} is damaged"
    (XX001, hint() == None) with no page ID or index ID. Today zero production callers invoke key::decode or decode_row_id; when Phase 2 index scans/checkers call decode, impl SqlError for KeyError lets bare context-free XX001 errors propagate silently. Furthermore,
    in Table::update (crates/storage/src/table.rs:629) and Table::delete (crates/storage/src/table.rs:692), old rows read from non-last hot pages (whose column directories Table::find_end did not validate against t.schema, crates/storage/src/table.rs:370-376) are
    passed to Schema::key, which maps any KeyError::Type from disk corruption to TableError::Schema (XX000 INTERNAL_ERROR) instead of TableError::Damaged(page) (XX001).
    • Suggested fix: Remove impl SqlError for KeyError (matching PageError), forcing storage/index readers to wrap KeyError::Corrupt with index ID, PageId, and Some("restore from a backup"), and check hot-page column types against t.schema on read so disk corruption
    never surfaces as XX000.
    F3 (Minor / Non-blocking — Q8): encode silently accepts prefixes while KeyError::Columns documents exact equality

    • Location: crates/types/src/key.rs:41-47, crates/types/src/key.rs:118-128.
    • Severity: Minor (non-blocking).
    • Concrete scenario & evidence: KeyError::Columns is documented as "The number of values is not the number of columns", yet encode only rejects values.len() > columns.len(). Although all current callers (crates/storage/src/table.rs:97-102,
    testing/sim/src/table.rs:274-281, testing/bench/engine/src/lib.rs:348) pass equal lengths, any future caller that accidentally passes a short values slice when building a stored entry encode(key) || RowId will receive Ok(()); decode will then either report Corrupt
    or misparse the trailing 8-byte RowId (e.g., if RowId begins with 0x01 or 0x02) as the missing column value.
    • Suggested fix: Require values.len() == columns.len() in encode and provide a separate encode_prefix for range-scan bounds.
    F4 (Minor / Non-blocking — Q3 / Q7): No cargo-fuzz target for columnite_types::key::decode
    • Location: testing/fuzz/fuzz_targets.
    • Severity: Minor (non-blocking).
    • Concrete scenario & evidence: Persistent decoders for manifest, pages, wal_scan, and config_parser have dedicated fuzz targets under testing/fuzz/fuzz_targets/, whereas key::decode has none despite parsing persistent variable-length index bytes.
    • Suggested fix: Add a testing/fuzz/fuzz_targets/key.rs fuzz target asserting decode never panics and every accepted (values, rest) satisfies encode(columns, &values) == &bytes[..bytes.len() - rest.len()].
    ──────
    3. Answers
    • Q1: yes — Null markers (0x01 < 0x02), sign-flipped big-endian integers/dates/timestamps, IEEE total-order floats with canonical +0.0 and NaN (0xFFC0_0000 / 0xFFF8_0000_0000_0000 > +inf), 0x00->0x00 0xFF escaped 0x00 0x00-terminated UTF-8/bytea, raw 16-byte UUIDs,
    and full bytewise inversion on prefix-free columns preserve Datum::sql_cmp across multi-column mixed-direction keys (crates/types/src/datum.rs:195-220, crates/types/src/key.rs:140-217).
    • Q2: yes — For any fixed KeyColumn, Null is 1 byte (0x02/0xFD) disjoint from VALUE (0x01/0xFE), fixed-width types have constant length, and variable-width types end with [0, 0] ([0xFF, 0xFF] desc) whereas any continuation byte at that offset is [0, 0xFF] ([0xFF,
    0] desc) or non-zero, so no column or single-column key can be a prefix of another key of the same index (crates/types/src/key.rs:150-171, crates/types/src/key.rs:208-217, crates/storage/src/table.rs:718-721).
    • Q3: yes — Every SQL equivalence class has one encoding, and Reader::value / Reader::unescape reject markers outside {1, 2}, booleans outside {0, 1}, escape bytes outside {0x00, 0xFF}, missing terminators, invalid UTF-8 on both Cow::Borrowed and Cow::Owned, and
    every non-canonical float via the exact image check order_f32(v) == bits / order_f64(v) == bits after unflipping (crates/types/src/key.rs:258-331).
    • Q4: yes — The reviewed code does not use NAN.abs(); order_f64 and order_f32 pin explicit bit patterns 0x7FF8_0000_0000_0000 and 0x7FC0_0000 via from_bits/to_bits and golden_bytes pins both Float8 and Float4 NaNs; hypothetically, had the constant changed across
    builds, old on-disk NaN keys would fail order_f*(v) == bits as KeyError::Corrupt and new NaNs would sort at a different byte sequence (crates/types/src/key.rs:175-206, crates/types/src/key.rs:287-293, crates/types/src/key/tests.rs:50-59).
    • Q5: yes — VALUE=1 and NULL=2 sort nulls last ascending and inverting out[start..] produces 0xFE and 0xFD so nulls sort first descending; float_cmp equates all NaNs above +infinity and equates -0.0 with 0.0, while order_f32/order_f64 encode both zeros identically
    so Table::conflict rejects -0.0 after 0.0 in a unique index (crates/types/src/datum.rs:197-220, crates/types/src/key.rs:21-25, crates/types/src/key.rs:143-145, crates/storage/src/table.rs:714-721).
    • Q6: yes — Date(i32) and Timestamp/TimestampTz(i64) represent days and microseconds (UTC for TimestampTz) since 2000-01-01 with i32::MIN/MAX and i64::MIN/MAX sorting as -/+infinity via signed comparison and sign-bit XOR, and Uuid([u8; 16]) compares and encodes
    raw bytes (crates/types/src/datum.rs:130-139, crates/types/src/datum.rs:202-210, crates/types/src/key.rs:161-170).
    • Q7: yes — In descending columns (flip = 0xFF), a trailing 0xFF fails *rest.get(1)? with None, an escaped zero (0xFF 0x00) followed by terminator (0xFF 0xFF) pushes 0 and returns Cow::Owned because out.is_empty() is false, mid-column truncation returns None, and
    unescape advances self.bytes by zero + 2 >= 2 bytes per iteration into one geometric Vec, bounding time and memory at O(bytes.len()) (crates/types/src/key.rs:313-331).
    • Q8: yes — encode validates column count and every value's DataType before mutating out, accepts prefixes (values.len() < columns.len()) intentionally for range-scan bounds, and no existing caller can pass a prefix by mistake because Schema::key, World::key, and
    bench::look_up construct columns and values from the same slice/array (crates/types/src/key.rs:95-97, crates/types/src/key.rs:123-147, crates/storage/src/table.rs:97-102, testing/sim/src/table.rs:274-281).
    • Q9: no — P1-D1 requires XX001 errors to name the page/file, yet KeyError implements SqlError directly without page/index context or backup hint, no production caller calls key::decode yet, Schema::key discards KeyError into TableError::Schema (XX000), and while
    XX000 is appropriate if a binder/table layer pre-validates user types (as Table::insert does via Schema::value, though Table::value itself also returns XX000 today and Table::update/delete can feed unvalidated on-disk hot-page types into Schema::key), direct
    public callers of encode receive XX000 (crates/types/src/key.rs:64-89, crates/buffer/src/page.rs:533-536, crates/storage/src/table.rs:102-120, crates/storage/src/table.rs:629).
    • Q10: no — two_keys reaches zeros, nulls, Timestamp infinities, and ASCII zero-bytes, and unit+property tests together catch the brief's two suggested bugs (though ESCAPED=0x01 passes all three property tests alone), but i64::MIN/MAX as i32/i16 truncates to 0/-1
    (missing Date/Int4/Int2 extremes), Text/Bytea lengths are capped at <=12/<=4 bytes (no long shared prefixes), and only_one_encoding mutates only 1 byte while damaged_keys only tests asc, allowing 1-line Q1-Q3 bugs in key.rs to pass all 10 tests
    (crates/types/src/key/tests.rs:101-126, crates/types/src/key/tests.rs:142-219, crates/types/src/key/tests.rs:255-267).
    ──────
    4. Tests
    Baseline runs with all 5 added tests on unchanged production code:
    • cargo test -p columnite-types -> test result: ok. 13 passed; 0 failed; 1 ignored + 1 passed doctest (exit code 0).
    • COLUMNITE_TARGET_VOLUME=columnite-target-review-09 sh docker/test.sh cargo nextest run -p columnite-types -> Summary [   0.513s] 13 tests run: 13 passed, 1 skipped (exit code 0).
    • cargo test --profile sim -p columnite-types adversarial_exhaustive_f32_all_bits -- --ignored -> test result: ok. 1 passed; 0 failed; finished in 86.44s (exit code 0).

    1. adversarial_integer_and_date_infinities
        • What it tries: Encodes, compares (memcmp vs sql_cmp), checks prefix-freedom, and round-trip decodes MIN, MIN + 1, -1, 0, 1, MAX - 1, MAX, and Null for Int2, Int4, Date (±infinity), Int8, Timestamp, and TimestampTz in both asc and desc.
        • Mutation: At crates/types/src/key.rs:161, encode Datum::Date(v) with (-(v.saturating_neg()) ^ i32::MIN).to_be_bytes() (which previously passed all 10 original tests on an unseeded run, exit code 0).
        • Failure output (exit code 101):
          thread 'key::tests::adversarial_integer_and_date_infinities' panicked at crates/types/src/key/tests.rs:280:13:
          assertion `left == right` failed
            left: Less
           right: Equal
          test result: FAILED. 10 passed; 3 failed; 1 ignored; 0 measured; 0 filtered out; finished in 1.28s
    2. adversarial_float_nans_and_descending_noncanonical
        • What it tries: Verifies 9 f32 and 9 f64 NaN bit patterns (±quiet, ±signaling, payloads 0, 1, max) all encode to key.md's exact canonical bytes in asc and desc, and checks decode refuses 7 non-canonical Float4 and 7 non-canonical Float8 patterns (-0.0, ±qNaN
        payloads, ±sNaN) in both asc and desc.
        • Mutation: At crates/types/src/key.rs:293, change (order_f64(v) == bits) to (order_f64(v) == bits || (self.flip != 0 && v == 0.0)) (all 10 original tests pass, exit code 0).
        • Failure output (exit code 101):
          thread 'key::tests::adversarial_float_nans_and_descending_noncanonical' panicked at crates/types/src/key/tests.rs:447:9:
          assertion `left == right` failed
            left: Ok(([Float8(-0.0)], []))
           right: Err(Corrupt { column: 0 })
      failures:
            key::tests::adversarial_float_nans_and_descending_noncanonical
        test result: FAILED. 12 passed; 1 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.49s
    3. adversarial_descending_text_up_to_6_bytes
        • What it tries: Decodes all 65, 793 byte strings of length 0..=2 over 0x00..=0xFF and all 137, 257 byte strings of length 0..=6 over the 7-byte boundary alphabet [0x00, 0x3C, 0x56, 0x9E, 0xFD, 0xFE, 0xFF] for desc(DataType::Text), verifying every accepted
        prefix re-encodes to itself and all accepted full keys sort in strict reverse sql_cmp order with no prefix collisions.
        • Mutation: At crates/types/src/key.rs:327, change ESCAPED => out.push(0), to ESCAPED | 2 => out.push(0),.
        • Failure output (exit code 101):
          thread 'key::tests::adversarial_descending_text_up_to_6_bytes' panicked at crates/types/src/key/tests.rs:460:13:
          assertion `left == right` failed: non-canonical accepted: [254, 255, 253, 255, 255]
            left: [254, 255, 0, 255, 255]
           right: [254, 255, 253, 255, 255]
      test result: FAILED. 11 passed; 2 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.78s
    4. adversarial_long_shared_prefixes_and_row_id_bounds
        • What it tries: Tests 1,600-byte Text and Bytea values mixing multi-byte UTF-8 ("é", "🦀") and \0 with 1,600-byte shared prefixes, 5-column mixed-direction keys, 32,768 escaped zero bytes in asc/desc plus truncated trailing 0x00/0xFF, error atomicity on
        column 4, and decode_row_id exact-length rejection for 0..=16 bytes.
        • Mutation: At crates/types/src/key.rs:210, change bytes.split(|&b| b == 0) to bytes[..bytes.len().min(12)].split(|&b| b == 0) (all 10 original tests pass, exit code 0).
        • Failure output (exit code 101):
      thread 'key::tests::adversarial_long_shared_prefixes_and_row_id_bounds' panicked at crates/types/src/key/tests.rs:278:62:
      called `Result::unwrap()` on an `Err` value: Corrupt { column: 0 }
      failures:
          key::tests::adversarial_long_shared_prefixes_and_row_id_bounds
      test result: FAILED. 12 passed; 1 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.48s

    5. adversarial_exhaustive_f32_all_bits (#[ignore])
        • What it tries: Sweeps all 2³² f32 bit patterns and all 2³² encoded 4-byte Float4 payloads in asc and desc, verifying canonical zero/NaN mapping, strict neighbor sql_cmp monotonicity, and exact canonical acceptance count (4, 278, 190, 082).
        • Mutation: At crates/types/src/key.rs:194, change f32::from_bits(0x7FC0_0000) to f32::from_bits(0x7FC0_0001).
        • Failure output (exit code 101):
      thread 'key::tests::adversarial_exhaustive_f32_all_bits' panicked at crates/types/src/key/tests.rs:613:13:
      assertion `left == right` failed: raw NaN 0x7f800001
            left: 4290772993
       right: 4290772992
      test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 13 filtered out; finished in 1.56s
      diff --git a/crates/types/src/key/tests.rs b/crates/types/src/key/tests.rs
      index f6b65d6..6d5e94f 100644
      --- a/crates/types/src/key/tests.rs
      +++ b/crates/types/src/key/tests.rs
      @@ -266,3 +266,409 @@ proptest! {
               }
           }
       }
      +
      +fn check_ordered_domain(data_type: DataType, ordered: &[Datum<'static>]) {
      +    for column in [asc(data_type), desc(data_type)] {
      +        let cols = [column];
      +        let encoded: Vec<Vec<u8>> = ordered
      +            .iter()
      +            .map(|v| enc(&cols, std::slice::from_ref(v)))
      +            .collect();
      +        for (i, a) in ordered.iter().enumerate() {
      +            let (decoded, rest) = decode(&cols, &encoded[i]).unwrap();
      +            assert!(rest.is_empty());
      +            assert_eq!(
      +                compare(&cols, std::slice::from_ref(a), &decoded),
      +                Ordering::Equal
      +            );
      +            assert_eq!(enc(&cols, &decoded), encoded[i]);
      +            for (j, b) in ordered.iter().enumerate() {
      +                let expected = compare(&cols, std::slice::from_ref(a), std::slice::from_ref(b));
      +                assert_eq!(
      +                    encoded[i].cmp(&encoded[j]),
      +                    expected,
      +                    "{column:?}: {a:?} vs {b:?}"
      +                );
      +                assert!(
      +                    encoded[i] == encoded[j] || !encoded[j].starts_with(&encoded[i]),
      +                    "prefix collision for {column:?}: {a:?} vs {b:?}"
      +                );
      +            }
      +        }
      +    }
      +}
      +
      +#[test]
      +fn adversarial_integer_and_date_infinities() {
      +    check_ordered_domain(
      +        DataType::Int2,
      +        &[
      +            Datum::Int2(i16::MIN),
      +            Datum::Int2(i16::MIN + 1),
      +            Datum::Int2(-1),
      +            Datum::Int2(0),
      +            Datum::Int2(1),
      +            Datum::Int2(i16::MAX - 1),
      +            Datum::Int2(i16::MAX),
      +            Datum::Null,
      +        ],
      +    );
      +    check_ordered_domain(
      +        DataType::Int4,
      +        &[
      +            Datum::Int4(i32::MIN),
      +            Datum::Int4(i32::MIN + 1),
      +            Datum::Int4(-1),
      +            Datum::Int4(0),
      +            Datum::Int4(1),
      +            Datum::Int4(i32::MAX - 1),
      +            Datum::Int4(i32::MAX),
      +            Datum::Null,
      +        ],
      +    );
      +    check_ordered_domain(
      +        DataType::Date,
      +        &[
      +            Datum::Date(i32::MIN),
      +            Datum::Date(i32::MIN + 1),
      +            Datum::Date(-1),
      +            Datum::Date(0),
      +            Datum::Date(1),
      +            Datum::Date(i32::MAX - 1),
      +            Datum::Date(i32::MAX),
      +            Datum::Null,
      +        ],
      +    );
      +    for (dt, wrap) in [
      +        (DataType::Int8, Datum::Int8 as fn(i64) -> Datum<'static>),
      +        (DataType::Timestamp, Datum::Timestamp),
      +        (DataType::TimestampTz, Datum::TimestampTz),
      +    ] {
      +        check_ordered_domain(
      +            dt,
      +            &[
      +                wrap(i64::MIN),
      +                wrap(i64::MIN + 1),
      +                wrap(-1),
      +                wrap(0),
      +                wrap(1),
      +                wrap(i64::MAX - 1),
      +                wrap(i64::MAX),
      +                Datum::Null,
      +            ],
      +        );
      +    }
      +}
      +
      +#[test]
      +fn adversarial_float_nans_and_descending_noncanonical() {
      +    let f32_nans = [
      +        f32::NAN,
      +        -f32::NAN,
      +        f32::from_bits(0x7FC0_0000),
      +        f32::from_bits(0x7FC0_0001),
      +        f32::from_bits(0x7FFF_FFFF),
      +        f32::from_bits(0xFFC0_0001),
      +        f32::from_bits(0xFFFF_FFFF),
      +        f32::from_bits(0x7F80_0001),
      +        f32::from_bits(0xFF80_0001),
      +    ];
      +    for nan in f32_nans {
      +        assert_eq!(
      +            enc(&[asc(DataType::Float4)], &[Datum::Float4(nan)]),
      +            [1, 0xFF, 0xC0, 0, 0]
      +        );
      +        assert_eq!(
      +            enc(&[desc(DataType::Float4)], &[Datum::Float4(nan)]),
      +            [0xFE, 0x00, 0x3F, 0xFF, 0xFF]
      +        );
      +    }
      +
      +    let f64_nans = [
      +        f64::NAN,
      +        -f64::NAN,
      +        f64::from_bits(0x7FF8_0000_0000_0000),
      +        f64::from_bits(0x7FF8_0000_0000_0001),
      +        f64::from_bits(0x7FFF_FFFF_FFFF_FFFF),
      +        f64::from_bits(0xFFF8_0000_0000_0001),
      +        f64::from_bits(0xFFFF_FFFF_FFFF_FFFF),
      +        f64::from_bits(0x7FF0_0000_0000_0001),
      +        f64::from_bits(0xFFF0_0000_0000_0001),
      +    ];
      +    for nan in f64_nans {
      +        assert_eq!(
      +            enc(&[asc(DataType::Float8)], &[Datum::Float8(nan)]),
      +            [1, 0xFF, 0xF8, 0, 0, 0, 0, 0, 0]
      +        );
      +        assert_eq!(
      +            enc(&[desc(DataType::Float8)], &[Datum::Float8(nan)]),
      +            [0xFE, 0x00, 0x07, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]
      +        );
      +    }
      +
      +    // Non-canonical float bit patterns (ascending encodings) must be rejected
      +    // in both ascending and descending columns.
      +    let bad_f32: &[[u8; 5]] = &[
      +        [1, 0x7F, 0xFF, 0xFF, 0xFF], // -0.0
      +        [1, 0xFF, 0xC0, 0x00, 0x01], // +qNaN payload 1
      +        [1, 0xFF, 0xFF, 0xFF, 0xFF], // +qNaN max payload
      +        [1, 0xFF, 0x80, 0x00, 0x01], // +sNaN
      +        [1, 0x00, 0x3F, 0xFF, 0xFF], // -qNaN
      +        [1, 0x00, 0x00, 0x00, 0x00], // -qNaN max payload
      +        [1, 0x00, 0x7F, 0xFF, 0xFE], // -sNaN
      +    ];
      +    for asc_bytes in bad_f32 {
      +        assert_eq!(
      +            decode(&[asc(DataType::Float4)], asc_bytes),
      +            Err(KeyError::Corrupt { column: 0 })
      +        );
      +        let desc_bytes = asc_bytes.map(|b| !b);
      +        assert_eq!(
      +            decode(&[desc(DataType::Float4)], &desc_bytes),
      +            Err(KeyError::Corrupt { column: 0 })
      +        );
      +    }
      +
      +    let bad_f64: &[[u8; 9]] = &[
      +        [1, 0x7F, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF], // -0.0
      +        [1, 0xFF, 0xF8, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01], // +qNaN payload 1
      +        [1, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF], // +qNaN max payload
      +        [1, 0xFF, 0xF0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01], // +sNaN
      +        [1, 0x00, 0x07, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF], // -qNaN
      +        [1, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // -qNaN max payload
      +        [1, 0x00, 0x0F, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFE], // -sNaN
      +    ];
      +    for asc_bytes in bad_f64 {
      +        assert_eq!(
      +            decode(&[asc(DataType::Float8)], asc_bytes),
      +            Err(KeyError::Corrupt { column: 0 })
      +        );
      +        let desc_bytes = asc_bytes.map(|b| !b);
      +        assert_eq!(
      +            decode(&[desc(DataType::Float8)], &desc_bytes),
      +            Err(KeyError::Corrupt { column: 0 })
      +        );
      +    }
      +}
      +
      +#[test]
      +fn adversarial_descending_text_up_to_6_bytes() {
      +    let col = [desc(DataType::Text)];
      +    let verify = |bytes: &[u8], full_keys: &mut Vec<(Vec<u8>, Datum<'static>)>| {
      +        if let Ok((values, rest)) = decode(&col, bytes) {
      +            let consumed = &bytes[..bytes.len() - rest.len()];
      +            assert_eq!(
      +                enc(&col, &values),
      +                consumed,
      +                "non-canonical accepted: {bytes:?}"
      +            );
      +            if rest.is_empty() {
      +                full_keys.push((
      +                    consumed.to_vec(),
      +                    values.into_iter().next().unwrap().into_owned(),
      +                ));
      +            }
      +        }
      +    };
      +
      +    let mut full_keys = Vec::new();
      +    // All byte strings of length 0..=2 over all 256 byte values.
      +    verify(&[], &mut full_keys);
      +    for b0 in 0..=u8::MAX {
      +        verify(&[b0], &mut full_keys);
      +        for b1 in 0..=u8::MAX {
      +            verify(&[b0, b1], &mut full_keys);
      +        }
      +    }
      +
      +    // All byte strings of length 0..=6 over the critical boundary alphabet:
      +    // !0xFF (0x00), !0xC3 UTF-8 lead (0x3C), !0xA9 UTF-8 cont (0x56),
      +    // !b'a' (0x9E), !NULL (0xFD), !VALUE (0xFE), !0x00 (0xFF).
      +    let alpha = [0x00_u8, 0x3C, 0x56, 0x9E, 0xFD, 0xFE, 0xFF];
      +    let mut buf = [0_u8; 6];
      +    for len in 3..=6 {
      +        let total = alpha.len().pow(u32::try_from(len).unwrap());
      +        for mut n in 0..total {
      +            for slot in &mut buf[..len] {
      +                *slot = alpha[n % alpha.len()];
      +                n /= alpha.len();
      +            }
      +            verify(&buf[..len], &mut full_keys);
      +        }
      +    }
      +
      +    full_keys.sort_by(|(a, _), (b, _)| a.cmp(b));
      +    full_keys.dedup_by(|(a, _), (b, _)| a == b);
      +    for pair in full_keys.windows(2) {
      +        let ((ka, va), (kb, vb)) = (&pair[0], &pair[1]);
      +        assert!(!kb.starts_with(ka), "prefix collision: {ka:?} vs {kb:?}");
      +        assert_eq!(va.sql_cmp(vb), Some(Ordering::Greater), "{va:?} vs {vb:?}");
      +    }
      +}
      +
      +#[test]
      +fn adversarial_long_shared_prefixes_and_row_id_bounds() {
      +    let base = "é\0🦀a".repeat(200); // 1,600 UTF-8 bytes with zero bytes and multi-byte chars
      +    let variants: Vec<String> = vec![
      +        base.clone(),
      +        format!("{base}\0"),
      +        format!("{base}\0\0"),
      +        format!("{base}\u{0001}"),
      +        format!("{base}a"),
      +        format!("{base}é"),
      +        format!("{base}🦀"),
      +    ];
      +    let datums: Vec<Datum<'static>> = variants
      +        .iter()
      +        .map(|s| Datum::Text(Cow::Owned(s.clone())))
      +        .chain(std::iter::once(Datum::Null))
      +        .collect();
      +    check_ordered_domain(DataType::Text, &datums);
      +
      +    let bytea_datums: Vec<Datum<'static>> = variants
      +        .iter()
      +        .map(|s| Datum::Bytea(Cow::Owned(s.as_bytes().to_vec())))
      +        .chain(std::iter::once(Datum::Bytea(Cow::Owned({
      +            let mut v = base.as_bytes().to_vec();
      +            v.push(0xFF);
      +            v
      +        }))))
      +        .chain(std::iter::once(Datum::Null))
      +        .collect();
      +    check_ordered_domain(DataType::Bytea, &bytea_datums);
      +
      +    // 5-column key (> 3 columns) with mixed directions and shared long prefixes.
      +    let cols = [
      +        asc(DataType::Text),
      +        desc(DataType::Bytea),
      +        asc(DataType::Date),
      +        desc(DataType::Float4),
      +        asc(DataType::Uuid),
      +    ];
      +    let k1 = [
      +        Datum::Text(base.as_str().into()),
      +        Datum::Bytea(base.as_bytes().into()),
      +        Datum::Date(i32::MIN),
      +        Datum::Float4(-0.0),
      +        Datum::Uuid([0xAA; 16]),
      +    ];
      +    let k2 = [
      +        Datum::Text(base.as_str().into()),
      +        Datum::Bytea(base.as_bytes().into()),
      +        Datum::Date(i32::MAX),
      +        Datum::Float4(f32::from_bits(0x7FC0_0001)),
      +        Datum::Uuid([0xAA; 16]),
      +    ];
      +    let (e1, e2) = (enc(&cols, &k1), enc(&cols, &k2));
      +    assert_eq!(e1.cmp(&e2), compare(&cols, &k1, &k2));
      +    assert_eq!(decode(&cols, &e1).unwrap().0, k1);
      +
      +    // Linear unescape on 32,768 escaped zero bytes (asc and desc) and missing terminator.
      +    let zeros = vec![0_u8; 32_768];
      +    for column in [asc(DataType::Bytea), desc(DataType::Bytea)] {
      +        let mut encoded = enc(&[column], &[Datum::Bytea(zeros.as_slice().into())]);
      +        let (decoded, rest) = decode(&[column], &encoded).unwrap();
      +        assert!(rest.is_empty());
      +        assert_eq!(decoded, [Datum::Bytea(zeros.as_slice().into())]);
      +        encoded.pop(); // drop final byte of terminator -> ends on single 0x00 / 0xFF
      +        assert_eq!(
      +            decode(&[column], &encoded),
      +            Err(KeyError::Corrupt { column: 0 })
      +        );
      +    }
      +
      +    // Error atomicity on column 4 and `decode_row_id` exact-length check (both < 8 and > 8).
      +    let mut out = vec![0x42];
      +    let bad = [
      +        Datum::Null,
      +        Datum::Bytea(b"ok".as_slice().into()),
      +        Datum::Date(0),
      +        Datum::Float4(1.0),
      +        Datum::Int8(1),
      +    ];
      +    assert_eq!(
      +        encode(&cols, &bad, &mut out),
      +        Err(KeyError::Type {
      +            column: 4,
      +            expected: DataType::Uuid,
      +            found: DataType::Int8,
      +        })
      +    );
      +    assert_eq!(out, [0x42]);
      +
      +    for len in 0..=16 {
      +        let slice = vec![0_u8; len];
      +        assert_eq!(decode_row_id(&slice).is_some(), len == 8, "len = {len}");
      +    }
      +}
      +
      +#[test]
      +#[ignore = "exhaustive 2^32 f32 sweep; run with --profile sim -- --ignored"]
      +fn adversarial_exhaustive_f32_all_bits() {
      +    // Pass 1: every raw IEEE-754 f32 bit pattern encodes to canonical order_f32 bits.
      +    for raw in 0..=u32::MAX {
      +        let v = f32::from_bits(raw);
      +        let mapped = order_f32(v);
      +        if v.is_nan() {
      +            assert_eq!(mapped, 0xFFC0_0000, "raw NaN {raw:#010x}");
      +        } else if v == 0.0 {
      +            assert_eq!(mapped, 0x8000_0000, "raw zero {raw:#010x}");
      +        }
      +    }
      +
      +    // Pass 2: sweep all 2^32 encoded 4-byte payloads in memcmp order (0..=u32::MAX),
      +    // checking both ascending and descending decode, canonical rejection, and neighbor order.
      +    let mut prev: Option<f32> = None;
      +    let mut accepted: u64 = 0;
      +    for encoded_u32 in 0..=u32::MAX {
      +        let be = encoded_u32.to_be_bytes();
      +        let asc_buf = [VALUE, be[0], be[1], be[2], be[3]];
      +        let desc_buf = asc_buf.map(|b| !b);
      +
      +        let mut asc_reader = Reader {
      +            bytes: &asc_buf,
      +            flip: 0,
      +        };
      +        let mut desc_reader = Reader {
      +            bytes: &desc_buf,
      +            flip: 0xFF,
      +        };
      +        let asc_val = asc_reader.value(DataType::Float4);
      +        let desc_val = desc_reader.value(DataType::Float4);
      +
      +        let is_canonical = encoded_u32 != 0x7FFF_FFFF
      +            && (0x007F_FFFF..=0xFF80_0000).contains(&encoded_u32)
      +            || encoded_u32 == 0xFFC0_0000;
      +
      +        if is_canonical {
      +            accepted += 1;
      +            let Some(Datum::Float4(v_asc)) = asc_val else {
      +                panic!("canonical rejected (asc): {encoded_u32:#010x}");
      +            };
      +            let Some(Datum::Float4(v_desc)) = desc_val else {
      +                panic!("canonical rejected (desc): {encoded_u32:#010x}");
      +            };
      +            assert_eq!(v_asc.to_bits(), v_desc.to_bits());
      +            assert_eq!(order_f32(v_asc), encoded_u32);
      +            if let Some(p) = prev {
      +                assert_eq!(
      +                    Datum::Float4(p).sql_cmp(&Datum::Float4(v_asc)),
      +                    Some(Ordering::Less),
      +                    "order broken between {p:?} and {v_asc:?} at {encoded_u32:#010x}"
      +                );
      +            }
      +            prev = Some(v_asc);
      +        } else {
      +            assert!(
      +                asc_val.is_none(),
      +                "non-canonical accepted (asc): {encoded_u32:#010x}"
      +            );
      +            assert!(
      +                desc_val.is_none(),
      +                "non-canonical accepted (desc): {encoded_u32:#010x}"
      +            );
      +        }
      +    }
      +    // 2^32 total - 1 (-0.0) - (2^24 - 2 - 1 non-canonical NaNs) = 4,278,190,082.
      +    assert_eq!(accepted, 4_278_190_082);
      +}
    ──────
    5. Limits

    • Exhaustive domain limits: All 2³² f32 bit patterns were tested exhaustively, whereas 2⁶⁴ f64 bit patterns and 256⁶ = 2⁴⁸ arbitrary 6-byte strings cannot be enumerated in finite time; f64 is verified by algebraic proof + targeted boundary patterns, and 6-byte
    descending text is verified over all 0..=2-byte strings (0x00..=0xFF) plus all 3..=6-byte strings over the 7-byte equivalence-class alphabet (137,257 strings).
    • Missing Phase 2 callers: key::decode and decode_row_id have zero production callers in the current workspace, and no SQL parser/binder exists yet in Phase 1, so I could not verify whether future callers will wrap KeyError::Corrupt with page/index context or
    guarantee binder type-checking before key::encode.
    • Rule 1 confirmation: Confirmed. Before writing these findings, I read only the brief, the documents named by the brief (docs/review/s4-review-prompt.md, docs/format/key.md, docs/design/05-phase-1-decisions.md), and the workspace source/configuration files. I did
    not read docs/review/reports/, docs/review/audits/, commit messages, git log, or git show.

  ─────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────
````

## Disposition

The review read `192deb5`. Review 9A had reported the same blind spots of the tests and the same two points about the
interface, and they were fixed on `phase1-close` before this round (`d951cfe`). No stored byte changes.

| Finding | Outcome | Commit |
| --- | --- | --- |
| F1 deliberate bugs that all tests pass | Already fixed by review 9A: each width draws its own extremes, text and bytes draw long values with long shared prefixes, damaged keys are also refused in descending columns with every kind of NaN, and `only_one_encoding` changes up to nine bytes. The truncated escape, the date infinity and the descending minus zero are caught. `ESCAPED = 0x01` keeps the order and is caught by `golden_bytes`, whose purpose that is. A row ID of more than eight bytes is now tested by the reviewer's test. | `d951cfe` (9A), `3dd8c53` |
| F2 `KeyError` reports XX001 without its index or page; types from disk give XX000 | Already fixed: `KeyError` no longer implements `SqlError` (review 9A). Every read of a row checks the page's columns against the table's schema and refuses a page that does not match as damaged (XX001), so `Schema::key` gets only values of the right types; its XX000 is left for a bug. | `d951cfe` (9A), `ed86c7b` |
| F3 `encode` accepts fewer values than columns | Already fixed by review 9A: `encode` takes one value per column, `encode_prefix` the first columns. | `d951cfe` (9A) |
| F4 no fuzz target for `key::decode` | Fixed: the target `key` decodes any bytes for one to five columns of any type and direction, and checks that what is accepted encodes to the same bytes and leaves a row ID of exactly eight bytes. The nightly run gives it five minutes. With the reviewer's descending minus zero mutation it fails within seconds; the real decoder ran 65 million inputs without a finding. | `ed9c822` |

The reviewer's five tests are kept unchanged (`3dd8c53`). They pass on `841c42c`, before this round, as they did on
`192deb5`; the exhaustive one of every `f32` is ignored and passes in 84 s with `--profile sim`.
