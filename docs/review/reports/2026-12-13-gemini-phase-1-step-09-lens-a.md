# Phase 1 review, step 9 (`columnite-types` and the key encoding), lens A, commit 192deb5

- **Reviewer:** Gemini 4 Carbon, high effort, run by the maintainer (`agy`)
- **Author model:** Claude Opus 5.5
- **Brief:** [step-09-types-and-keys.md](../phase-1/step-09-types-and-keys.md), lens A
- **Verdict:** approve with findings. All findings were checked; what was done with each is
  under [Disposition](#disposition).

The report follows as pasted from the terminal, which wrapped its lines, with the `git diff` of the
reviewer's tests that it printed. Spaces at line ends were removed.

````text
  S4 Review Report — Phase 1 Step 9 (columnite-types and Key Encoding, Lens A)

    1. Verdict
    approve with findings
    Under Lens A (correctness of the format, Questions 1–7), the specification in docs/format/key.md and its implementation in crates/types/src/datum.rs and crates/types/src/key.rs contain no blocking defects:
    • memcmp over encoded keys preserves Datum::sql_cmp across all 12 Phase 1 types, multi-column keys, and mixed ASC/DESC directions.
    • The encoding is strictly prefix-free within every column in both directions; Table::conflict's starts_with check cannot false-match a distinct key or RowId suffix.
    • Every SQL equivalence class has a unique canonical byte sequence (-0.0 canonicalised to +0.0, all NaNs canonicalised to explicit IEEE 754 quiet-NaN bit patterns 0x7FC0_0000 and 0x7FF8_0000_0000_0000), and decode rejects every non-canonical input in linear time
    and memory.
    Three non-blocking follow-up findings were found in the existing test suite and error/prefix API surface.
    ──────
    2. Findings
    Finding 1 — Property-test generator misses Date infinities (i32::MIN/i32::MAX), Int2/Int4 bounds, and long shared prefixes
    • Location: crates/types/src/key/tests.rs:143-160, crates/types/src/key/tests.rs:185-188
    • Severity: Medium (non-blocking test-coverage gap; Question 10)
    • Scenario: datum() defines one i64 strategy int containing Just(i64::MIN) and Just(i64::MAX), then casts v as i32 for DataType::Date and DataType::Int4 and v as i16 for DataType::Int2 under #[allow(clippy::cast_possible_truncation)]. Because i64::MIN as i32 == 0
    and i64::MAX as i32 == -1, two_keys() never pins Postgres -infinity/+infinity for Date (i32::MIN/i32::MAX) or Int2/Int4 extremes (uniform draws hit them with probability 2⁻³¹ per value). In addition, Bytea is capped at 0..5 (≤ 4 bytes) and Text at 0..=4 characters,
    so two_keys() shares whole leading columns (b[..same]) rather than long byte prefixes inside a column.
    • Evidence:
        1. Code trace of crates/types/src/key/tests.rs:146-158 (0x8000_0000_0000_0000_u64 as i32 == 0, 0x7FFF_FFFF_FFFF_FFFF_i64 as i32 == -1).
        2. Mutating escape at crates/types/src/key.rs:210 to truncate slices at 16 bytes (bytes[..bytes.len().min(16)]) passed all 10 existing tests (golden_bytes, damaged_keys, and all three 4,000-case proptests), while failing adversarial_order_and_prefix_freedom,
        exhaustive_short_descending_text_and_damaged_keys, and independent_reference_model_differential.
    • Suggested fix: Give Int2 (i16::MIN, i16::MAX) and Int4/Date (i32::MIN, i32::MAX) type-specific boundary strategies instead of truncating i64::MIN/i64::MAX, and include longer Text/Bytea values plus intra-column prefix mutations in two_keys().

    Finding 2 — Existing decoder tests leave descending damaged keys and multi-byte non-canonical descending floats untested
    • Location: crates/types/src/key/tests.rs:101-126, crates/types/src/key/tests.rs:254-267
    • Severity: Medium (non-blocking test-coverage gap; Questions 3, 7, 10)
    • Scenario: damaged_keys only invokes decode(&[asc(data_type)], bytes) and contains no descending (desc) cases and no non-canonical Float8 NaN cases. Meanwhile, only_one_encoding mutates only a single byte (key[at] = to) of a valid key. Because non-canonical -0.0
    ([0xFE, 0x80, 0, ..., 0] in DESC) differs from canonical +0.0 ([0xFE, 0x7F, 0xFF, ..., 0xFF]) in all 4 (Float4) or 8 (Float8) payload bytes, no existing test checks that decode rejects descending -0.0 or truncated descending escapes. Furthermore, changing const
    ESCAPED: u8 = 0xFF to 0x02 at crates/types/src/key.rs:27 passes all three property tests and damaged_keys (caught only by golden_bytes), because any escape byte ≥ 0x01 after 0x00 with terminator 00 00 is order-preserving.
    • Evidence: Mutating crates/types/src/key.rs:293 to (order_f64(v) == bits || (self.flip != 0 && v == 0.0)).then_some(Datum::Float8(v))? passed all 10 existing tests and failed adversarial_float_canonicality_and_bit_sweep.
    • Suggested fix: Test desc(data_type) in damaged_keys (including descending -0.0, signaling/payload/negative NaNs for both Float4 and Float8, and trailing flipped zero 0xFF in desc(Text)), and allow multi-byte / arbitrary-slice inputs in decoder property tests.
    Finding 3 — encode silently accepts short prefixes (contradicting KeyError::Columns docs), and KeyError emits context-free XX001

    • Location: crates/types/src/key.rs:41-47, crates/types/src/key.rs:82-89, crates/types/src/key.rs:123-128
    • Severity: Low (API/documentation sharpness; Questions 8, 9)
    • Scenario:
        1. KeyError::Columns is documented as "The number of values is not the number of columns", yet encode only errors when values.len() > columns.len() and silently accepts values.len() < columns.len() (even &[]). No production caller uses encode for prefixes
        (crates/storage/src/table.rs:102, testing/sim/src/table.rs:281, testing/bench/engine/src/lib.rs:348 all build full keys). If a future caller building a stored entry passes fewer values than index columns, encode will succeed and encode(prefix) || RowId will
        corrupt key ordering and prefix freedom.
        2. KeyError implements SqlError directly, mapping KeyError::Corrupt to SqlState::DATA_CORRUPTED (XX001) with "key column {column} is damaged", lacking the file/page/index context required by P1-D1 (docs/design/05-phase-1-decisions.md:82-83; cf. PageError in
        P1-A14 at docs/design/05-phase-1-decisions.md:439).
    • Evidence: Code trace of crates/types/src/key.rs:41-89 and all callers across crates/, testing/, and tools/.
    • Suggested fix: Require values.len() == columns.len() in encode and move prefix encoding to a separate encode_prefix, and consider removing impl SqlError for KeyError so storage callers must wrap KeyError::Corrupt with index/page identifiers.
    ──────
    3. Answers

    • Q1: yes — Single-column encodings map Null (0x02) above values (0x01), sign-flip big-endian signed integers, apply IEEE 754 total-order transforms after canonicalising -0.0 and NaN, escape 0x00 as 00 FF before 00 00 for Text/Bytea, copy Uuid bytes, and invert
    all bytes for DESC (which strictly reverses memcmp because single-column encodings are prefix-free), so multi-column concatenation compares identically to Datum::sql_cmp (crates/types/src/datum.rs:195-220, crates/types/src/key.rs:140-217).
    • Q2: yes — Null (0x02/0xFD) and value (0x01/0xFE) tags differ at byte 0, fixed-width types have constant byte length per type, and variable-width values where s is a proper prefix of t compare terminator 00 00 (FF FF in DESC) against either t_{|s|} ≥ 0x01 or
    escaped zero 00 FF (FF 00 in DESC), so no distinct column encoding is a prefix of another in either direction and a 1-column key can never be a prefix of a key with a longer first column (crates/types/src/key.rs:150-171, crates/types/src/key.rs:208-217,
    crates/storage/src/table.rs:718-721).
    • Q3: yes — Every SQL-equal value class maps to one byte sequence (-0.0 → +0.0, all NaNs → 0x7FC0_0000 / 0x7FF8_0000_0000_0000), and Reader::value unflips via self.flip then rejects markers ∉ {1, 2}, booleans ∉ {0, 1}, escape bytes ∉ {0, 0xFF}, missing terminators,
    invalid UTF-8 on both Cow branches, and any float failing order_f32(v) == bits / order_f64(v) == bits in both directions (crates/types/src/key.rs:175-206, crates/types/src/key.rs:258-331).
    • Q4: yes — Contrary to the brief's description of an older draft, order_f64 and order_f32 already pin explicit bit patterns 0x7FF8_0000_0000_0000 and 0x7FC0_0000 with explicit big-endian byte conversions (and golden_bytes pins both Float8 and Float4 NaNs);
    hypothetically, if those constants ever changed, stored NaN keys would fail order_f32(v) == bits / order_f64(v) == bits as KeyError::Corrupt and new NaNs would memcmp as distinct keys (crates/types/src/key.rs:176-206, crates/types/src/key.rs:287-293,
    crates/types/src/key/tests.rs:50-59).
    • Q5: yes — NULL = 2 > VALUE = 1 puts nulls last in ASC and out[start..] flips the marker too (0xFD < 0xFE) putting nulls first in DESC; float_cmp orders all NaNs equal and above +Infinity and -0.0 == 0.0, while order_f32/order_f64 give -0.0 and 0.0 identical
    bytes so Table::conflict refuses -0.0 after 0.0 (crates/types/src/datum.rs:197-220, crates/types/src/key.rs:22-24, crates/types/src/key.rs:143-155, crates/storage/src/table.rs:631-634).
    • Q6: yes — Date(i32), Timestamp(i64), and TimestampTz(i64) represent days and microseconds (UTC for TimestampTz) since 2000-01-01 with MIN/MAX sorting as -∞/+∞ via two's-complement cmp and sign-bit-flipped big-endian encoding, and Uuid([u8; 16]) compares and
    encodes unsigned bytes left-to-right, matching Postgres DateADT, Timestamp/TimestampTz, and uuid_internal_cmp (crates/types/src/datum.rs:130-139, crates/types/src/datum.rs:202-210, crates/types/src/key.rs:161-170).
    • Q7: yes — In Reader::unescape, a trailing flipped zero (0xFF) fails *rest.get(1)?, an escaped zero (FF 00) followed by terminator (FF FF) pushes 0 then returns Cow::Owned(out), mid-column truncation fails position or split_first_chunk, and each loop step scans
    zero + 1 bytes once while advancing self.bytes by zero + 2 bytes into a geometrically growing Vec bounded by consumed key length (crates/types/src/key.rs:258-262, crates/types/src/key.rs:313-331).
    • Q8: yes — encode validates values.len() <= columns.len() and every non-null DataType before mutating out; prefixes (values.len() < columns.len()) are accepted on purpose per its doc comment (though contradicting KeyError::Columns's doc at line 41), and all
    current callers map columns and values from the same index-column iterator or fixed 1-element arrays so none can pass a prefix by mistake (crates/types/src/key.rs:41, crates/types/src/key.rs:95-147, crates/storage/src/table.rs:97-102,
    testing/sim/src/table.rs:274-281).
    • Q9: no — No caller currently adds page or index context to KeyError: decode has zero non-test callers in the repository, while Schema::key discards encode's KeyError via .map_err(|_| TableError::Schema) (XX000); XX000 is right for a wrong-typed Datum reaching
    encode because callers check row types beforehand via Schema::value (crates/types/src/key.rs:64-89, crates/storage/src/table.rs:102-120, crates/storage/src/table.rs:564-569).
    • Q10: no — While two_keys reaches \0 in text, both zeros, NaNs (via f32::ANY/f64::ANY and ±NAN), Timestamp infinities, and nulls in every position, and existing tests catch the brief's 00 01 escape and out[start + 1..] descending-flip bugs, datum() truncates
    i64::MIN/i64::MAX to 0/-1 for Date/Int4/Int2, caps Text/Bytea at ≤ 4 chars/bytes (missing long intra-column prefixes), and leaves descending non-canonical -0.0 and >16-byte escape truncation uncaught (crates/types/src/key/tests.rs:101-126,
    crates/types/src/key/tests.rs:143-194, crates/types/src/key/tests.rs:254-267).
    ──────
    4. Tests
    All four adversarial tests were added to crates/types/src/key/tests.rs and executed both natively (cargo test -p columnite-types, exit code 0) and in Linux Docker (COLUMNITE_TARGET_VOLUME=columnite-target-review-09 sh docker/test.sh cargo nextest run -p columnite-
    types, exit code 0):
           Summary [   0.763s] 13 tests run: 13 passed, 0 skipped
      (exit code 0)

    1. adversarial_order_and_prefix_freedom
        • What it tries: Ordered boundary chains across all 12 types in ASC and DESC (including Date/Int4/Int2 MIN/MAX infinities, 64-byte shared Text prefixes with \0/\0\0, UTF-8 scalar boundaries, Uuid 0x7F/0x80 sign boundary, 1-column vs 2-column prefix freedom,
        and 3-column mixed-direction keys with appended RowIds).
        • Mutation that made it fail (reverted): In crates/types/src/key.rs:210, changed bytes.split(|&b| b == 0) to bytes[..bytes.len().min(16)].split(|&b| b == 0) (note: all 10 original tests passed this mutation).
        • Run output (cargo test -p columnite-types, exit code 101):
          failures:
              key::tests::adversarial_order_and_prefix_freedom
          key::tests::exhaustive_short_descending_text_and_damaged_keys
            key::tests::independent_reference_model_differential

      test result: FAILED. 10 passed; 3 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.84s

    2. adversarial_float_canonicality_and_bit_sweep
        • What it tries: Pins canonical bytes of signaling, quiet, payload, and negative NaNs (0x7FC0_0001, 0x7F80_0001, -NAN, NAN, 0xFFFF_FFFF) and ±0.0 in Float4/Float8 (ASC and DESC); checks rejection of non-canonical Float8 patterns in both directions; sweeps 65,
        536 × 4 = 262, 144 Float4 bit patterns across all 16-bit upper halfwords in ASC and DESC for order, round-trip, and strict rejection.
        • Mutation that made it fail (reverted): In crates/types/src/key.rs:293, changed (order_f64(v) == bits) to (order_f64(v) == bits || (self.flip != 0 && v == 0.0)) (note: all 10 original tests passed this mutation).
        • Run output (cargo test -p columnite-types, exit code 101):
          thread 'key::tests::adversarial_float_canonicality_and_bit_sweep' (3417786) panicked at crates/types/src/key/tests.rs:633:9:
          assertion `left == right` failed: desc Float8 0x7fffffffffffffff
          left: Ok(([Float8(-0.0)], []))
       right: Err(Corrupt { column: 0 })

      test result: FAILED. 12 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.72s
    3. exhaustive_short_descending_text_and_damaged_keys
        • What it tries: Decodes all ∑ₖ₌₀⁶ 8ᵏ = 299, 593 strings up to 6 bytes over [0x00, 0x01, 0x3C, 0x5F, 0x9E, 0xFD, 0xFE, 0xFF] in DESC and ASC plus all 65, 536 two-byte desc(Text) payloads, asserting every accepted input re-encodes to its consumed bytes; checks
        Q3/Q7 damaged descending inputs (trailing 0xFF, truncated escapes, surrogates, column-1 reporting, decode_row_id length bounds, and a 32,771-byte descending escaped-zero Bytea payload).
        • Mutation that made it fail (reverted): In crates/types/src/key.rs:328, changed _ => return None, in Reader::unescape to _ => out.push(next),.
        • Run output (cargo test -p columnite-types, exit code 101):
          failures:
              key::tests::damaged_keys
              key::tests::exhaustive_short_descending_text_and_damaged_keys
          key::tests::only_one_encoding

      test result: FAILED. 10 passed; 3 failed; 0 ignored; 0 measured; 0 filtered out; finished in 2.50s
    4. independent_reference_model_differential
        • What it tries: Compares encode, decode, and memcmp against an independent specification-derived encoder over 1,500 deterministic 3-column mixed-direction keys covering infinities, zero bytes, long prefixes, NaNs, ±0.0, and Nulls.
        • Mutation that made it fail (reverted): In crates/types/src/key.rs:144, changed out[start..] to out[start + 1..] (skipping the first byte of a descending column).
        • Run output (cargo test -p columnite-types, exit code 101):
          failures:
              key::tests::adversarial_float_canonicality_and_bit_sweep
              key::tests::adversarial_order_and_prefix_freedom
              key::tests::bytes_compare_as_the_keys_do
          key::tests::decoding_gives_the_key_back
            key::tests::exhaustive_short_descending_text_and_damaged_keys
          key::tests::golden_bytes
          key::tests::independent_reference_model_differential
          key::tests::only_one_encoding

      test result: FAILED. 5 passed; 8 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.49s



    Full Test Diff (git diff)
      diff --git a/crates/types/src/key/tests.rs b/crates/types/src/key/tests.rs
      index f6b65d6..825e79c 100644
      --- a/crates/types/src/key/tests.rs
      +++ b/crates/types/src/key/tests.rs
      @@ -266,3 +266,676 @@ proptest! {
               }
           }
       }
      +
      +fn check_ordered_chain(data_type: DataType, chain: &[Datum<'_>]) {
      +    for col in [asc(data_type), desc(data_type)] {
      +        let encoded: Vec<Vec<u8>> = chain
      +            .iter()
      +            .map(|v| enc(&[col], std::slice::from_ref(v)))
      +            .collect();
      +        for (i, a) in chain.iter().enumerate() {
      +            let mut with_id = encoded[i].clone();
      +            encode_row_id(RowId::new(i as u64 + 1), &mut with_id);
      +            let (decoded, rest) = decode(&[col], &with_id).unwrap();
      +            assert_eq!(
      +                a.sql_cmp(&decoded[0]),
      +                Some(Ordering::Equal),
      +                "{col:?} {a:?}"
      +            );
      +            assert_eq!(enc(&[col], &decoded), encoded[i]);
      +            assert_eq!(decode_row_id(rest), Some(RowId::new(i as u64 + 1)));
      +
      +            for (j, b) in chain.iter().enumerate() {
      +                let expected = compare(&[col], std::slice::from_ref(a), std::slice::from_ref(b));
      +                assert_eq!(
      +                    encoded[i].cmp(&encoded[j]),
      +                    expected,
      +                    "{col:?}: {a:?} vs {b:?}"
      +                );
      +                if expected == Ordering::Equal {
      +                    assert_eq!(encoded[i], encoded[j]);
      +                } else {
      +                    assert!(
      +                        !encoded[j].starts_with(&encoded[i]),
      +                        "{col:?}: {a:?} prefix of {b:?}"
      +                    );
      +                    assert!(
      +                        !with_id.starts_with(&encoded[j]),
      +                        "{col:?}: {b:?} prefix of {a:?}||id"
      +                    );
      +                }
      +            }
      +        }
      +    }
      +}
      +
      +fn check_fixed_chains() {
      +    check_ordered_chain(
      +        DataType::Bool,
      +        &[Datum::Bool(false), Datum::Bool(true), Datum::Null],
      +    );
      +    check_ordered_chain(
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
      +    for mk in [Datum::Int4 as fn(i32) -> Datum<'static>, Datum::Date] {
      +        let dt = mk(0).data_type().unwrap();
      +        check_ordered_chain(
      +            dt,
      +            &[
      +                mk(i32::MIN),
      +                mk(i32::MIN + 1),
      +                mk(-1),
      +                mk(0),
      +                mk(1),
      +                mk(i32::MAX - 1),
      +                mk(i32::MAX),
      +                Datum::Null,
      +            ],
      +        );
      +    }
      +    for mk in [
      +        Datum::Int8 as fn(i64) -> Datum<'static>,
      +        Datum::Timestamp,
      +        Datum::TimestampTz,
      +    ] {
      +        let dt = mk(0).data_type().unwrap();
      +        check_ordered_chain(
      +            dt,
      +            &[
      +                mk(i64::MIN),
      +                mk(i64::MIN + 1),
      +                mk(-1),
      +                mk(0),
      +                mk(1),
      +                mk(i64::MAX - 1),
      +                mk(i64::MAX),
      +                Datum::Null,
      +            ],
      +        );
      +    }
      +    check_ordered_chain(
      +        DataType::Uuid,
      +        &[
      +            Datum::Uuid([0; 16]),
      +            Datum::Uuid([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
      +            Datum::Uuid([
      +                0x7F, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
      +                0xFF, 0xFF,
      +            ]),
      +            Datum::Uuid([0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
      +            Datum::Uuid([0xFF; 16]),
      +            Datum::Null,
      +        ],
      +    );
      +}
      +
      +fn check_variable_chains() {
      +    let long = "x".repeat(64);
      +    let (long_z, long_zz, long_a) = (
      +        format!("{long}\0"),
      +        format!("{long}\0\0"),
      +        format!("{long}a"),
      +    );
      +    let texts = [
      +        "",
      +        "\0",
      +        "\0\0",
      +        "\0\0\0",
      +        "\0a",
      +        "a",
      +        "a\0",
      +        "a\0\0",
      +        "a\0b",
      +        "a\x01",
      +        "aa",
      +        long.as_str(),
      +        long_z.as_str(),
      +        long_zz.as_str(),
      +        long_a.as_str(),
      +        "\u{7F}",
      +        "\u{80}",
      +        "\u{7FF}",
      +        "\u{800}",
      +        "\u{D7FF}",
      +        "\u{E000}",
      +        "\u{FFFF}",
      +        "\u{10000}",
      +        "\u{10FFFF}",
      +    ];
      +    let mut text_chain: Vec<Datum<'_>> = texts.into_iter().map(|s| Datum::Text(s.into())).collect();
      +    text_chain.push(Datum::Null);
      +    check_ordered_chain(DataType::Text, &text_chain);
      +
      +    let bytea_slices: [&[u8]; 12] = [
      +        b"",
      +        b"\0",
      +        b"\0\0",
      +        b"\0\xFF",
      +        b"a",
      +        b"a\0",
      +        b"a\0\xFF",
      +        b"a\x01",
      +        b"\xFE",
      +        b"\xFF",
      +        b"\xFF\0",
      +        b"\xFF\xFF",
      +    ];
      +    let mut bytea_chain: Vec<Datum<'_>> = bytea_slices
      +        .into_iter()
      +        .map(|b| Datum::Bytea(b.into()))
      +        .collect();
      +    bytea_chain.push(Datum::Null);
      +    check_ordered_chain(DataType::Bytea, &bytea_chain);
      +}
      +
      +#[test]
      +fn adversarial_order_and_prefix_freedom() {
      +    check_variable_chains();
      +    check_fixed_chains();
      +
      +    // 1-column key is never a prefix of a 2-column key with a longer first column.
      +    for dir in [asc(DataType::Text), desc(DataType::Text)] {
      +        let one = enc(&[dir], &[Datum::Text("a".into())]);
      +        for longer in ["a\0", "a\0\0", "aa", "a\x01"] {
      +            let two = enc(
      +                &[dir, asc(DataType::Int4)],
      +                &[Datum::Text(longer.into()), Datum::Int4(0)],
      +            );
      +            assert!(!two.starts_with(&one), "{dir:?}: {longer:?}");
      +        }
      +    }
      +
      +    // 3-column mixed-direction composite ordering and RowId suffix isolation.
      +    let cols = [
      +        desc(DataType::Date),
      +        asc(DataType::Text),
      +        desc(DataType::Float4),
      +    ];
      +    let tuples = [
      +        [Datum::Null, Datum::Text("".into()), Datum::Float4(f32::NAN)],
      +        [Datum::Date(i32::MAX), Datum::Text("".into()), Datum::Null],
      +        [
      +            Datum::Date(i32::MAX),
      +            Datum::Text("".into()),
      +            Datum::Float4(f32::NAN),
      +        ],
      +        [
      +            Datum::Date(i32::MAX),
      +            Datum::Text("".into()),
      +            Datum::Float4(0.0),
      +        ],
      +        [
      +            Datum::Date(i32::MAX),
      +            Datum::Text("\0".into()),
      +            Datum::Float4(-0.0),
      +        ],
      +        [Datum::Date(0), Datum::Text("a".into()), Datum::Float4(1.0)],
      +        [
      +            Datum::Date(0),
      +            Datum::Text("a\0".into()),
      +            Datum::Float4(1.0),
      +        ],
      +        [Datum::Date(0), Datum::Null, Datum::Float4(1.0)],
      +        [
      +            Datum::Date(i32::MIN),
      +            Datum::Text("z".into()),
      +            Datum::Float4(f32::NEG_INFINITY),
      +        ],
      +    ];
      +    for (i, a) in tuples.iter().enumerate() {
      +        for (j, b) in tuples.iter().enumerate() {
      +            let (mut ea, mut eb) = (enc(&cols, a), enc(&cols, b));
      +            assert_eq!(ea.cmp(&eb), compare(&cols, a, b), "{i} vs {j}");
      +            if i != j {
      +                assert!(!eb.starts_with(&ea));
      +                encode_row_id(RowId::MAX, &mut ea);
      +                encode_row_id(RowId::ZERO, &mut eb);
      +                assert_eq!(ea.cmp(&eb), compare(&cols, a, b), "{i} vs {j} with RowId");
      +            }
      +        }
      +    }
      +}
      +
      +fn check_float4_bit_sweep() {
      +    let mut prev_asc: Option<(Datum<'static>, [u8; 5])> = None;
      +    let mut buf = Vec::with_capacity(5);
      +    for hi in 0..=u16::MAX {
      +        for lo in [0x0000_u16, 0x0001, 0x7FFF, 0xFFFF] {
      +            let encoded_bits = (u32::from(hi) << 16) | u32::from(lo);
      +            let mut candidate = [1u8, 0, 0, 0, 0];
      +            candidate[1..].copy_from_slice(&encoded_bits.to_be_bytes());
      +            let candidate_desc = candidate.map(|b| !b);
      +            let raw_bits = if encoded_bits >> 31 == 0 {
      +                !encoded_bits
      +            } else {
      +                encoded_bits ^ (1 << 31)
      +            };
      +            let f = f32::from_bits(raw_bits);
      +            let is_canonical = raw_bits != 0x8000_0000 && (!f.is_nan() || raw_bits == 0x7FC0_0000);
      +
      +            match decode(&[asc(DataType::Float4)], &candidate) {
      +                Ok((vals, rest)) => {
      +                    assert!(
      +                        is_canonical,
      +                        "accepted non-canonical asc {encoded_bits:#010x}"
      +                    );
      +                    assert!(rest.is_empty());
      +                    buf.clear();
      +                    encode(&[asc(DataType::Float4)], &vals, &mut buf).unwrap();
      +                    assert_eq!(buf.as_slice(), &candidate[..]);
      +                    if let Some((ref pv, ref pb)) = prev_asc {
      +                        assert_eq!(pb.cmp(&candidate), pv.sql_cmp(&vals[0]).unwrap());
      +                    }
      +                    prev_asc = Some((vals[0].clone().into_owned(), candidate));
      +                }
      +                Err(e) => {
      +                    assert!(!is_canonical, "rejected canonical asc {encoded_bits:#010x}");
      +                    assert_eq!(e, KeyError::Corrupt { column: 0 });
      +                }
      +            }
      +            assert_eq!(
      +                decode(&[desc(DataType::Float4)], &candidate_desc).is_ok(),
      +                is_canonical,
      +                "desc {encoded_bits:#010x}"
      +            );
      +        }
      +    }
      +}
      +
      +#[test]
      +fn adversarial_float_canonicality_and_bit_sweep() {
      +    // Pin explicit NaN and zero bit patterns against docs/format/key.md.
      +    for nan32 in [
      +        f32::NAN,
      +        -f32::NAN,
      +        f32::from_bits(0x7FC0_0000),
      +        f32::from_bits(0x7FC0_0001),
      +        f32::from_bits(0x7FFF_FFFF),
      +        f32::from_bits(0x7F80_0001),
      +        f32::from_bits(0xFF80_0001),
      +        f32::from_bits(0xFFFF_FFFF),
      +    ] {
      +        assert_eq!(
      +            enc(&[asc(DataType::Float4)], &[Datum::Float4(nan32)]),
      +            [1, 0xFF, 0xC0, 0, 0],
      +            "bits={:#010x}",
      +            nan32.to_bits()
      +        );
      +        assert_eq!(
      +            enc(&[desc(DataType::Float4)], &[Datum::Float4(nan32)]),
      +            [0xFE, 0x00, 0x3F, 0xFF, 0xFF],
      +            "desc bits={:#010x}",
      +            nan32.to_bits()
      +        );
      +    }
      +    for nan64 in [
      +        f64::NAN,
      +        -f64::NAN,
      +        f64::from_bits(0x7FF8_0000_0000_0000),
      +        f64::from_bits(0x7FF8_0000_0000_0001),
      +        f64::from_bits(0x7FFF_FFFF_FFFF_FFFF),
      +        f64::from_bits(0x7FF0_0000_0000_0001),
      +        f64::from_bits(0xFFF0_0000_0000_0001),
      +        f64::from_bits(0xFFFF_FFFF_FFFF_FFFF),
      +    ] {
      +        assert_eq!(
      +            enc(&[asc(DataType::Float8)], &[Datum::Float8(nan64)]),
      +            [1, 0xFF, 0xF8, 0, 0, 0, 0, 0, 0],
      +            "bits={:#018x}",
      +            nan64.to_bits()
      +        );
      +        assert_eq!(
      +            enc(&[desc(DataType::Float8)], &[Datum::Float8(nan64)]),
      +            [0xFE, 0x00, 0x07, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF],
      +            "desc bits={:#018x}",
      +            nan64.to_bits()
      +        );
      +    }
      +    assert_eq!(
      +        enc(&[asc(DataType::Float4)], &[Datum::Float4(-0.0)]),
      +        enc(&[asc(DataType::Float4)], &[Datum::Float4(0.0)])
      +    );
      +    assert_eq!(
      +        enc(&[desc(DataType::Float8)], &[Datum::Float8(-0.0)]),
      +        enc(&[desc(DataType::Float8)], &[Datum::Float8(0.0)])
      +    );
      +
      +    // Every non-canonical Float8 pattern (in both ASC and DESC) must be refused.
      +    for bad_bits in [
      +        0x7FFF_FFFF_FFFF_FFFF_u64, // -0.0
      +        0xFFF8_0000_0000_0001,     // +qNaN with payload
      +        0xFFFF_FFFF_FFFF_FFFF,     // +qNaN max payload
      +        0xFFF0_0000_0000_0001,     // +sNaN min payload
      +        0xFFF7_FFFF_FFFF_FFFF,     // +sNaN max payload
      +        0x0000_0000_0000_0000,     // -qNaN max payload
      +        0x0007_FFFF_FFFF_FFFF,     // -qNaN zero payload
      +        0x0008_0000_0000_0000,     // -sNaN max payload
      +        0x000F_FFFF_FFFF_FFFE,     // -sNaN min payload
      +    ] {
      +        let mut asc_bytes = [1u8; 9];
      +        asc_bytes[1..].copy_from_slice(&bad_bits.to_be_bytes());
      +        assert_eq!(
      +            decode(&[asc(DataType::Float8)], &asc_bytes),
      +            Err(KeyError::Corrupt { column: 0 }),
      +            "asc Float8 {bad_bits:#018x}"
      +        );
      +        let desc_bytes = asc_bytes.map(|b| !b);
      +        assert_eq!(
      +            decode(&[desc(DataType::Float8)], &desc_bytes),
      +            Err(KeyError::Corrupt { column: 0 }),
      +            "desc Float8 {bad_bits:#018x}"
      +        );
      +    }
      +    check_float4_bit_sweep();
      +}
      +
      +#[test]
      +fn exhaustive_short_descending_text_and_damaged_keys() {
      +    // Exhaustively decode every byte string of length 0..=6 over an 8-byte critical
      +    // alphabet covering markers, flipped/unflipped 0x00 & 0xFF, bad escapes, ASCII,
      +    // and 2-byte UTF-8 ("à" = C3 A0, flipped = 3C 5F), in both DESC and ASC.
      +    const ALPHABET: [u8; 8] = [0x00, 0x01, 0x3C, 0x5F, 0x9E, 0xFD, 0xFE, 0xFF];
      +    let mut buf = [0u8; 6];
      +    let mut reencoded = Vec::with_capacity(8);
      +    for len in 0..=6 {
      +        let total = 1usize << (3 * len);
      +        for mut code in 0..total {
      +            for slot in &mut buf[..len] {
      +                *slot = ALPHABET[code & 7];
      +                code >>= 3;
      +            }
      +            let input = &buf[..len];
      +            for col in [desc(DataType::Text), asc(DataType::Text)] {
      +                if let Ok((values, rest)) = decode(&[col], input) {
      +                    let consumed = &input[..input.len() - rest.len()];
      +                    reencoded.clear();
      +                    encode(&[col], &values, &mut reencoded).unwrap();
      +                    assert_eq!(reencoded.as_slice(), consumed, "{col:?} {input:?}");
      +                }
      +            }
      +        }
      +    }
      +
      +    // Exhaustively decode all 65,536 two-byte payloads in a descending Text column.
      +    for b0 in 0..=u8::MAX {
      +        for b1 in 0..=u8::MAX {
      +            let input = [0xFE, b0, b1, 0xFF, 0xFF];
      +            if let Ok((values, rest)) = decode(&[desc(DataType::Text)], &input) {
      +                let consumed = &input[..input.len() - rest.len()];
      +                reencoded.clear();
      +                encode(&[desc(DataType::Text)], &values, &mut reencoded).unwrap();
      +                assert_eq!(reencoded.as_slice(), consumed);
      +            }
      +        }
      +    }
      +
      +    // Specific Q3 & Q7 edge cases in DESC and multi-column error reporting.
      +    let (vals, rest) = decode(&[desc(DataType::Text)], &[0xFE, 0xFF, 0x00, 0xFF, 0xFF]).unwrap();
      +    assert_eq!(vals, [Datum::Text("\0".into())]);
      +    assert!(rest.is_empty());
      +
      +    for (col, bad) in [
      +        (desc(DataType::Text), &[][..]),
      +        (desc(DataType::Text), &[0xFF]),
      +        (desc(DataType::Text), &[0xFC]),
      +        (desc(DataType::Text), &[0xFE]),
      +        (desc(DataType::Text), &[0xFE, 0xFF]), // flipped zero at very end
      +        (desc(DataType::Text), &[0xFE, 0x9E, 0xFF]), // payload + flipped zero at end
      +        (desc(DataType::Text), &[0xFE, 0xFF, 0x00]), // escaped zero, missing terminator
      +        (desc(DataType::Text), &[0xFE, 0xFF, 0x00, 0xFF]), // escaped zero + half terminator
      +        (desc(DataType::Text), &[0xFE, 0xFF, 0xFE, 0xFF, 0xFF]), // invalid escape byte
      +        (desc(DataType::Text), &[0xFE, !0xC3, 0xFF, 0xFF]), // invalid UTF-8
      +        (
      +            desc(DataType::Text),
      +            &[0xFE, !0xED, !0xA0, !0x80, 0xFF, 0xFF],
      +        ), // UTF-16 surrogate
      +        (desc(DataType::Bytea), &[0xFE, 0xFF]),
      +        (desc(DataType::Bool), &[0xFE]),
      +        (desc(DataType::Bool), &[0xFE, 0xFD]), // boolean byte 2 flipped
      +        (desc(DataType::Int2), &[0xFE, 0x00]),
      +        (desc(DataType::Int8), &[0xFE, 0, 0, 0, 0, 0, 0, 0]),
      +        (desc(DataType::Uuid), &[0xFE; 16]),
      +    ] {
      +        assert_eq!(
      +            decode(&[col], bad),
      +            Err(KeyError::Corrupt { column: 0 }),
      +            "{col:?} {bad:?}"
      +        );
      +        // Also in column 1 after a valid column 0.
      +        let mut two = vec![2u8]; // column 0 = asc Null
      +        two.extend_from_slice(bad);
      +        assert_eq!(
      +            decode(&[asc(DataType::Int4), col], &two),
      +            Err(KeyError::Corrupt { column: 1 })
      +        );
      +    }
      +
      +    // decode_row_id accepts only exact 8-byte slices.
      +    assert_eq!(decode_row_id(&[]), None);
      +    assert_eq!(decode_row_id(&[0; 7]), None);
      +    assert_eq!(decode_row_id(&[0; 9]), None);
      +
      +    // Large descending escaped-zero payload (16,384 zero bytes -> 32,771 encoded bytes)
      +    // decodes linearly and rejects truncation at the final byte.
      +    let zeros = vec![0u8; 16_384];
      +    let large = enc(
      +        &[desc(DataType::Bytea)],
      +        &[Datum::Bytea(zeros.as_slice().into())],
      +    );
      +    assert_eq!(large.len(), 1 + 16_384 * 2 + 2);
      +    let (decoded_large, rest) = decode(&[desc(DataType::Bytea)], &large).unwrap();
      +    assert!(rest.is_empty());
      +    assert_eq!(decoded_large, [Datum::Bytea(zeros.into())]);
      +    assert_eq!(
      +        decode(&[desc(DataType::Bytea)], &large[..large.len() - 1]),
      +        Err(KeyError::Corrupt { column: 0 })
      +    );
      +}
      +
      +fn ref_encode_col(col: KeyColumn, val: &Datum<'_>) -> Vec<u8> {
      +    let mut b = Vec::new();
      +    match val {
      +        Datum::Null => b.push(0x02),
      +        Datum::Bool(v) => b.extend([0x01, u8::from(*v)]),
      +        Datum::Int2(v) => {
      +            b.push(0x01);
      +            b.extend(u16::try_from(i32::from(*v) + 0x8000).unwrap().to_be_bytes());
      +        }
      +        Datum::Int4(v) | Datum::Date(v) => {
      +            b.push(0x01);
      +            b.extend(
      +                u32::try_from(i64::from(*v) + 0x8000_0000)
      +                    .unwrap()
      +                    .to_be_bytes(),
      +            );
      +        }
      +        Datum::Int8(v) | Datum::Timestamp(v) | Datum::TimestampTz(v) => {
      +            b.push(0x01);
      +            b.extend(
      +                u64::try_from(i128::from(*v) + 0x8000_0000_0000_0000)
      +                    .unwrap()
      +                    .to_be_bytes(),
      +            );
      +        }
      +        Datum::Float4(v) => {
      +            b.push(0x01);
      +            let raw = if v.is_nan() {
      +                0x7FC0_0000_u32
      +            } else if *v == 0.0 {
      +                0
      +            } else {
      +                v.to_bits()
      +            };
      +            let ord = if raw & 0x8000_0000 != 0 {
      +                !raw
      +            } else {
      +                raw | 0x8000_0000
      +            };
      +            b.extend(ord.to_be_bytes());
      +        }
      +        Datum::Float8(v) => {
      +            b.push(0x01);
      +            let raw = if v.is_nan() {
      +                0x7FF8_0000_0000_0000_u64
      +            } else if *v == 0.0 {
      +                0
      +            } else {
      +                v.to_bits()
      +            };
      +            let ord = if raw & (1 << 63) != 0 {
      +                !raw
      +            } else {
      +                raw | (1 << 63)
      +            };
      +            b.extend(ord.to_be_bytes());
      +        }
      +        Datum::Text(s) => {
      +            b.push(0x01);
      +            for &ch in s.as_bytes() {
      +                if ch == 0 {
      +                    b.extend([0x00, 0xFF]);
      +                } else {
      +                    b.push(ch);
      +                }
      +            }
      +            b.extend([0x00, 0x00]);
      +        }
      +        Datum::Bytea(s) => {
      +            b.push(0x01);
      +            for &ch in s.iter() {
      +                if ch == 0 {
      +                    b.extend([0x00, 0xFF]);
      +                } else {
      +                    b.push(ch);
      +                }
      +            }
      +            b.extend([0x00, 0x00]);
      +        }
      +        Datum::Uuid(u) => {
      +            b.push(0x01);
      +            b.extend_from_slice(u);
      +        }
      +    }
      +    if col.descending {
      +        for byte in &mut b {
      +            *byte ^= 0xFF;
      +        }
      +    }
      +    b
      +}
      +
      +fn next_rng(state: &mut u64) -> u64 {
      +    *state ^= *state << 13;
      +    *state ^= *state >> 7;
      +    *state ^= *state << 17;
      +    *state
      +}
      +
      +#[allow(clippy::cast_possible_truncation)]
      +fn draw_ref_datum(state: &mut u64, dt: DataType) -> Datum<'static> {
      +    let r = next_rng(state);
      +    if r.is_multiple_of(7) {
      +        return Datum::Null;
      +    }
      +    let idx = r as usize;
      +    match dt {
      +        DataType::Bool => Datum::Bool(r & 1 == 1),
      +        DataType::Int2 => Datum::Int2([i16::MIN, -1, 0, 1, i16::MAX][idx % 5]),
      +        DataType::Int4 => Datum::Int4([i32::MIN, -1, 0, 1, i32::MAX][idx % 5]),
      +        DataType::Date => Datum::Date([i32::MIN, -1, 0, 1, i32::MAX][idx % 5]),
      +        DataType::Int8 => Datum::Int8([i64::MIN, -1, 0, 1, i64::MAX][idx % 5]),
      +        DataType::Timestamp => Datum::Timestamp([i64::MIN, 0, i64::MAX][idx % 3]),
      +        DataType::TimestampTz => Datum::TimestampTz([i64::MIN, 0, i64::MAX][idx % 3]),
      +        DataType::Float4 => Datum::Float4(
      +            [
      +                f32::NEG_INFINITY,
      +                -1.0,
      +                -0.0,
      +                0.0,
      +                1.0,
      +                f32::INFINITY,
      +                f32::NAN,
      +                -f32::NAN,
      +                f32::from_bits(0x7F80_0001),
      +            ][idx % 9],
      +        ),
      +        DataType::Float8 => Datum::Float8(
      +            [
      +                f64::NEG_INFINITY,
      +                -1.0,
      +                -0.0,
      +                0.0,
      +                1.0,
      +                f64::INFINITY,
      +                f64::NAN,
      +                -f64::NAN,
      +                f64::from_bits(0xFFF0_0000_0000_0001),
      +            ][idx % 9],
      +        ),
      +        DataType::Text => Datum::Text(
      +            ["", "\0", "a", "a\0", "a\0b", "ab", "xxxxxxxxxxxxxxxxxxxx\0"][idx % 7].into(),
      +        ),
      +        DataType::Bytea => Datum::Bytea(
      +            [&b""[..], b"\0", b"\0\xFF", b"\xFF", b"abc\0def"][idx % 5]
      +                .to_vec()
      +                .into(),
      +        ),
      +        DataType::Uuid => Datum::Uuid(u128::from(r).to_be_bytes()),
      +    }
      +}
      +
      +#[test]
      +fn independent_reference_model_differential() {
      +    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
      +    for _ in 0..1500 {
      +        let cols: Vec<KeyColumn> = (0..3)
      +            .map(|_| {
      +                #[allow(clippy::cast_possible_truncation)]
      +                let dt_idx = (next_rng(&mut state) as usize) % DataType::ALL.len();
      +                KeyColumn {
      +                    data_type: DataType::ALL[dt_idx],
      +                    descending: next_rng(&mut state) & 1 == 1,
      +                }
      +            })
      +            .collect();
      +        let a: Vec<Datum<'static>> = cols
      +            .iter()
      +            .map(|c| draw_ref_datum(&mut state, c.data_type))
      +            .collect();
      +        let mut b: Vec<Datum<'static>> = cols
      +            .iter()
      +            .map(|c| draw_ref_datum(&mut state, c.data_type))
      +            .collect();
      +        #[allow(clippy::cast_possible_truncation)]
      +        let shared = (next_rng(&mut state) as usize) % 3;
      +        b[..shared].clone_from_slice(&a[..shared]);
      +
      +        let expected_a: Vec<u8> = cols
      +            .iter()
      +            .zip(&a)
      +            .flat_map(|(&c, v)| ref_encode_col(c, v))
      +            .collect();
      +        let expected_b: Vec<u8> = cols
      +            .iter()
      +            .zip(&b)
      +            .flat_map(|(&c, v)| ref_encode_col(c, v))
      +            .collect();
      +        let (actual_a, actual_b) = (enc(&cols, &a), enc(&cols, &b));
      +        assert_eq!(actual_a, expected_a);
      +        assert_eq!(actual_b, expected_b);
      +        assert_eq!(actual_a.cmp(&actual_b), compare(&cols, &a, &b));
      +        let (decoded, rest) = decode(&cols, &actual_a).unwrap();
      +        assert!(rest.is_empty());
      +        assert_eq!(compare(&cols, &a, &decoded), Ordering::Equal);
      +    }
      +}
    ──────
    5. Limits

    • Calendar/text parsing for Date, Timestamp, and TimestampTz: Phase 1 has no SQL literal parser or formatter in columnite-types; I verified that the integer order, signed-infinity bounds (i32::MIN/i32::MAX, i64::MIN/i64::MAX), and OIDs match Postgres DateADT and
    Timestamp/TimestampTz, but could not check text-to-datum epoch conversion (2000-01-01 ↔ 0) because that code does not exist yet.
    • Exhaustive domain bounds in debug test runs: To keep cargo test -p columnite-types under 1 second in debug mode, check_float4_bit_sweep tests 262, 144 structured Float4 bit patterns across all 2¹⁶ upper halfwords rather than all 2³² patterns (complemented by an
    exact algebraic proof over all seven disjoint u32 intervals), and exhaustive_short_descending_text_and_damaged_keys tests all 299, 593 strings of length 0..=6 over the 8-byte critical alphabet plus all 65, 536 two-byte payloads rather than all 256⁶ = 2⁴⁸ 6-byte
    strings.
    • Big-endian hardware: Tested on macOS (aarch64 little-endian) and Linux Docker (aarch64 little-endian); big-endian targets were verified by code inspection (to_be_bytes / from_be_bytes throughout crates/types/src/key.rs).
    • Rule 1 confirmation: I confirm that I followed Rule 1 strictly — I read only the brief, the documents named in the brief (docs/review/s4-review-prompt.md, docs/design/05-phase-1-decisions.md, docs/format/key.md), and the repository's source/test/config files,
    and did not read docs/review/reports/, docs/review/audits/, commit messages, or historical git diffs (git log, git show).
````

## Disposition

All three findings were confirmed by reading the code and by running the reviewer's mutations
against the tests that existed before. None is a fault of the format: the reviewer found the
encoding order-preserving, prefix-free and canonical, and no stored byte changes. The decision on
whole keys and errors is in P1-D9 under "Keys and prefixes".

| Finding | Outcome | Commit |
| --- | --- | --- |
| F1 the generator misses the extremes of `int2`, `int4` and `date`, and long shared prefixes | Fixed: each width draws its own minimum and maximum (a date's infinities are `i32::MIN` and `i32::MAX`); text and bytes also draw values of over 40 bytes that begin with a long run of the same byte. The property tests now catch an escape that stops after 16 bytes. | `d951cfe` |
| F2 no descending damaged keys, mutations of one byte only | Fixed: every damaged key is also refused flipped in a descending column, with signaling, payload and negative NaNs of both widths and escapes without an end added; `only_one_encoding` replaces or flips up to nine bytes in a row. A descending minus zero that the decoder accepted is now caught by `damaged_keys`. An escape byte of 0x02 instead of 0xFF still keeps the order and is caught only by `golden_bytes`, which is what fixes the format's bytes. | `d951cfe` |
| F3.1 `encode` accepts fewer values than columns | Fixed as suggested: `encode` takes exactly one value per column, as a stored key needs; `encode_prefix` takes the first columns, for searches, and has no caller yet. | `d951cfe` |
| F3.2 a damaged key reports `XX001` without its index or page | Fixed as suggested: `KeyError` no longer implements `SqlError`, so a caller has to report it with what it knows. No code decodes stored keys yet; that caller comes with index scans. | `d951cfe` |

The reviewer's four tests are kept unchanged (`caadb12`); they passed before the fixes, as the
report says, and pass after them.
