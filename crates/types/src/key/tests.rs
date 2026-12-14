// SPDX-License-Identifier: AGPL-3.0-only

use std::cmp::Ordering;

use proptest::prelude::*;

use super::*;

const fn asc(data_type: DataType) -> KeyColumn {
    KeyColumn {
        data_type,
        descending: false,
    }
}

const fn desc(data_type: DataType) -> KeyColumn {
    KeyColumn {
        data_type,
        descending: true,
    }
}

fn enc(columns: &[KeyColumn], values: &[Datum<'_>]) -> Vec<u8> {
    let mut out = Vec::new();
    encode(columns, values, &mut out).unwrap();
    out
}

fn enc_prefix(columns: &[KeyColumn], values: &[Datum<'_>]) -> Vec<u8> {
    let mut out = Vec::new();
    encode_prefix(columns, values, &mut out).unwrap();
    out
}

/// The bytes of `docs/format/key.md`. A change here breaks every index.
#[test]
fn golden_bytes() {
    use DataType as T;
    let text = |s: &'static str| Datum::Text(s.into());
    for (column, value, bytes) in [
        (asc(T::Bool), Datum::Bool(true), &[1, 1][..]),
        (asc(T::Int2), Datum::Int2(-2), &[1, 0x7F, 0xFE]),
        (asc(T::Int4), Datum::Int4(1), &[1, 0x80, 0, 0, 1]),
        (asc(T::Date), Datum::Date(-1), &[1, 0x7F, 0xFF, 0xFF, 0xFF]),
        (
            asc(T::Int8),
            Datum::Int8(258),
            &[1, 0x80, 0, 0, 0, 0, 0, 1, 2],
        ),
        (asc(T::Float4), Datum::Float4(1.0), &[1, 0xBF, 0x80, 0, 0]),
        (
            asc(T::Float4),
            Datum::Float4(-1.0),
            &[1, 0x40, 0x7F, 0xFF, 0xFF],
        ),
        (
            asc(T::Float8),
            Datum::Float8(f64::NAN),
            &[1, 0xFF, 0xF8, 0, 0, 0, 0, 0, 0],
        ),
        (
            asc(T::Float4),
            Datum::Float4(-f32::NAN),
            &[1, 0xFF, 0xC0, 0, 0],
        ),
        (
            asc(T::Float8),
            Datum::Float8(-0.0),
            &[1, 0x80, 0, 0, 0, 0, 0, 0, 0],
        ),
        (asc(T::Text), text("a\0b"), &[1, 97, 0, 0xFF, 98, 0, 0]),
        (asc(T::Text), text(""), &[1, 0, 0]),
        (desc(T::Text), text("a"), &[0xFE, !97, 0xFF, 0xFF]),
        (asc(T::Text), Datum::Null, &[2]),
        (desc(T::Int4), Datum::Null, &[0xFD]),
    ] {
        assert_eq!(
            enc(&[column], std::slice::from_ref(&value)),
            bytes,
            "{value:?}"
        );
    }
    let mut id = Vec::new();
    encode_row_id(RowId::new(258), &mut id);
    assert_eq!(id, [0, 0, 0, 0, 0, 0, 1, 2]);
    assert_eq!(decode_row_id(&id), Some(RowId::new(258)));
    assert_eq!(decode_row_id(&id[1..]), None);
}

#[test]
fn wrong_values_change_nothing() {
    let columns = [asc(DataType::Int4), asc(DataType::Text)];
    let mut out = vec![7];
    let error = encode(&columns, &[Datum::Int4(1), Datum::Int8(1)], &mut out).unwrap_err();
    assert_eq!(
        error.to_string(),
        "key column 1 is text, the value is bigint"
    );
    let error = encode(&columns[..1], &[Datum::Null, Datum::Null], &mut out).unwrap_err();
    assert_eq!(error.to_string(), "a key with 2 values for 1 columns");
    // A key to store has every column; only a search may give fewer.
    let error = encode(&columns, &[Datum::Int4(1)], &mut out).unwrap_err();
    assert_eq!(
        error,
        KeyError::Columns {
            expected: 2,
            found: 1
        }
    );
    assert!(encode(&columns, &[], &mut out).is_err());
    let error = encode_prefix(&columns[..1], &[Datum::Null, Datum::Null], &mut out);
    assert_eq!(
        error.unwrap_err().to_string(),
        "a key with 2 values for 1 columns"
    );
    let error = encode_prefix(&columns, &[Datum::Int4(1), Datum::Int8(1)], &mut out);
    assert!(matches!(error, Err(KeyError::Type { column: 1, .. })));
    assert_eq!(out, [7]);
    encode_prefix(&columns, &[], &mut out).unwrap();
    assert_eq!(out, [7]);
}

/// Everything that `encode` does not produce is refused.
#[test]
fn damaged_keys() {
    for (data_type, bytes) in [
        (DataType::Int4, &[][..]),
        (DataType::Int4, &[0, 0, 0, 0, 0]),
        (DataType::Int4, &[3, 0, 0, 0, 0]),
        (DataType::Int4, &[1, 0, 0, 0]),
        (DataType::Bool, &[1, 2]),
        (DataType::Text, &[1, 97]),
        (DataType::Text, &[1, 97, 0]),
        (DataType::Text, &[1, 97, 0, 1, 0, 0]),
        (DataType::Text, &[1, 0xC3, 0, 0]),
        (DataType::Text, &[1, 0, 0xFF, 0xC3, 0, 0]),
        // Minus zero and another NaN.
        (DataType::Float4, &[1, 0x7F, 0xFF, 0xFF, 0xFF]),
        (DataType::Float4, &[1, 0xFF, 0xC0, 0, 1]),
        (
            DataType::Float8,
            &[1, 0x7F, 255, 255, 255, 255, 255, 255, 255],
        ),
        // A signaling NaN, a NaN with a payload, a negative NaN.
        (DataType::Float8, &[1, 0xFF, 0xF0, 0, 0, 0, 0, 0, 1]),
        (DataType::Float8, &[1, 0xFF, 0xF8, 0, 0, 0, 0, 0, 1]),
        (
            DataType::Float8,
            &[1, 0, 0x07, 255, 255, 255, 255, 255, 255],
        ),
        (DataType::Float4, &[1, 0xFF, 0x80, 0, 1]),
        (DataType::Float4, &[1, 0, 0x3F, 0xFF, 0xFF]),
        // A zero at the very end, or an escape without the end.
        (DataType::Text, &[1, 0]),
        (DataType::Bytea, &[1, 0, 0xFF]),
        (DataType::Bytea, &[1, 0, 0xFF, 0]),
    ] {
        let error = decode(&[asc(data_type)], bytes).unwrap_err();
        assert_eq!(error, KeyError::Corrupt { column: 0 }, "{bytes:?}");
        assert_eq!(error.to_string(), "key column 0 is damaged");
        // The same bytes flipped are refused in a descending column.
        let flipped: Vec<u8> = bytes.iter().map(|b| !b).collect();
        let error = decode(&[desc(data_type)], &flipped).unwrap_err();
        assert_eq!(error, KeyError::Corrupt { column: 0 }, "desc {bytes:?}");
    }
}

#[test]
fn plain_text_is_borrowed() {
    let key = enc(&[asc(DataType::Text)], &[Datum::Text("abc".into())]);
    let (values, rest) = decode(&[asc(DataType::Text)], &key).unwrap();
    assert!(matches!(values[0], Datum::Text(Cow::Borrowed("abc"))));
    assert!(rest.is_empty());
    let owned = values[0].clone().into_owned();
    drop(values);
    assert_eq!(owned, Datum::Text("abc".into()));
}

/// Few different values, so that equal ones and common prefixes are frequent.
fn datum(data_type: DataType) -> BoxedStrategy<Datum<'static>> {
    // Short values, and long ones that share a long first part: the end of
    // a column must count however far into it two values differ.
    let bytes = || {
        let byte = prop_oneof![Just(0u8), Just(1), Just(0xFE), Just(0xFF), any::<u8>()];
        let short = prop::collection::vec(byte.clone(), 0..5);
        let long = (0..40usize, prop::collection::vec(byte, 0..4))
            .prop_map(|(n, tail)| [vec![b'x'; n], tail].concat());
        prop_oneof![short, long]
    };
    // The extremes of each width: the infinities of a date are i32::MIN
    // and i32::MAX.
    let i16s = prop_oneof![-2i16..3, Just(i16::MIN), Just(i16::MAX), any::<i16>()];
    let i32s = || prop_oneof![-2i32..3, Just(i32::MIN), Just(i32::MAX), any::<i32>()];
    let int = prop_oneof![
        -2i64..3,
        Just(i64::MIN),
        Just(i64::MAX),
        any::<i64>(),
        any::<i32>().prop_map(i64::from)
    ];
    let value = match data_type {
        DataType::Bool => any::<bool>().prop_map(Datum::Bool).boxed(),
        DataType::Int2 => i16s.prop_map(Datum::Int2).boxed(),
        DataType::Int4 => i32s().prop_map(Datum::Int4).boxed(),
        DataType::Int8 => int.prop_map(Datum::Int8).boxed(),
        DataType::Date => i32s().prop_map(Datum::Date).boxed(),
        DataType::Timestamp => int.prop_map(Datum::Timestamp).boxed(),
        DataType::TimestampTz => int.prop_map(Datum::TimestampTz).boxed(),
        DataType::Float4 => prop_oneof![
            prop::num::f32::ANY,
            Just(0.0),
            Just(-0.0),
            Just(f32::NAN),
            Just(-f32::NAN),
            Just(f32::INFINITY),
            Just(f32::NEG_INFINITY),
            Just(1.0)
        ]
        .prop_map(Datum::Float4)
        .boxed(),
        DataType::Float8 => prop_oneof![
            prop::num::f64::ANY,
            Just(0.0),
            Just(-0.0),
            Just(f64::NAN),
            Just(-f64::NAN),
            Just(f64::INFINITY),
            Just(f64::NEG_INFINITY),
            Just(1.0)
        ]
        .prop_map(Datum::Float8)
        .boxed(),
        DataType::Text => prop_oneof![
            "[\\x00-\\x02a-b]{0,4}",
            "\\PC{0,3}",
            "x{0,40}[\\x00-\\x02a-b]{0,3}"
        ]
        .prop_map(|v| Datum::Text(v.into()))
        .boxed(),
        DataType::Bytea => bytes().prop_map(|v| Datum::Bytea(v.into())).boxed(),
        DataType::Uuid => prop_oneof![Just([0; 16]), any::<[u8; 16]>()]
            .prop_map(Datum::Uuid)
            .boxed(),
    };
    prop_oneof![1 => Just(Datum::Null), 6 => value].boxed()
}

/// Columns and two keys for them.
fn two_keys() -> impl Strategy<Value = (Vec<KeyColumn>, [Vec<Datum<'static>>; 2])> {
    let column = (prop::sample::select(&DataType::ALL[..]), any::<bool>());
    prop::collection::vec(column, 1..4).prop_flat_map(|columns| {
        let key = || {
            let values: Vec<_> = columns.iter().map(|c| datum(c.0)).collect();
            values
        };
        let pair = (key(), key(), any::<prop::sample::Index>());
        let columns: Vec<_> = columns
            .iter()
            .map(|&(data_type, descending)| KeyColumn {
                data_type,
                descending,
            })
            .collect();
        pair.prop_map(move |(a, mut b, same)| {
            // A common first part, or the later columns would rarely count.
            let same = same.index(a.len() + 1);
            b[..same].clone_from_slice(&a[..same]);
            (columns.clone(), [a, b])
        })
    })
}

fn compare(columns: &[KeyColumn], a: &[Datum<'_>], b: &[Datum<'_>]) -> Ordering {
    for (c, (a, b)) in columns.iter().zip(a.iter().zip(b)) {
        let order = a.sql_cmp(b).unwrap();
        if order != Ordering::Equal {
            return if c.descending { order.reverse() } else { order };
        }
    }
    Ordering::Equal
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4000))]

    #[test]
    fn bytes_compare_as_the_keys_do((columns, [a, b]) in two_keys()) {
        let (x, y) = (enc(&columns, &a), enc(&columns, &b));
        prop_assert_eq!(x.cmp(&y), compare(&columns, &a, &b));
        // Also with a row ID behind them: no key is a prefix of another.
        prop_assert!(x == y || !y.starts_with(&x));
        prop_assert!(x.starts_with(&enc_prefix(&columns, &a[..a.len() - 1])));
    }

    #[test]
    fn decoding_gives_the_key_back((columns, [a, _]) in two_keys(), tail: Vec<u8>) {
        let mut key = enc(&columns, &a);
        let len = key.len();
        key.extend(&tail);
        let (values, rest) = decode(&columns, &key).unwrap();
        prop_assert_eq!(rest, &tail[..]);
        prop_assert_eq!(compare(&columns, &a, &values), Ordering::Equal);
        prop_assert_eq!(enc(&columns, &values), &key[..len]);
    }

    /// Whatever the decoder accepts is the one encoding of what it returns.
    #[test]
    fn only_one_encoding(
        (columns, [a, _]) in two_keys(),
        at: prop::sample::Index,
        to in prop::collection::vec(
            prop_oneof![Just(0u8), Just(1), Just(2), Just(0xFE), Just(0xFF), any::<u8>()],
            1..10,
        ),
        flip: bool,
    ) {
        // Several bytes in a row, or all of them flipped: a minus zero
        // differs from the zero in every byte.
        let mut key = enc(&columns, &a);
        let at = at.index(key.len());
        let end = key.len().min(at + to.len());
        if flip {
            key[at..end].iter_mut().for_each(|b| *b = !*b);
        } else {
            key[at..end].copy_from_slice(&to[..end - at]);
        }
        if let Ok((values, rest)) = decode(&columns, &key) {
            prop_assert_eq!(&enc(&columns, &values), &key[..key.len() - rest.len()]);
        }
    }
}

fn check_ordered_chain(data_type: DataType, chain: &[Datum<'_>]) {
    for col in [asc(data_type), desc(data_type)] {
        let encoded: Vec<Vec<u8>> = chain
            .iter()
            .map(|v| enc(&[col], std::slice::from_ref(v)))
            .collect();
        for (i, a) in chain.iter().enumerate() {
            let mut with_id = encoded[i].clone();
            encode_row_id(RowId::new(i as u64 + 1), &mut with_id);
            let (decoded, rest) = decode(&[col], &with_id).unwrap();
            assert_eq!(
                a.sql_cmp(&decoded[0]),
                Some(Ordering::Equal),
                "{col:?} {a:?}"
            );
            assert_eq!(enc(&[col], &decoded), encoded[i]);
            assert_eq!(decode_row_id(rest), Some(RowId::new(i as u64 + 1)));

            for (j, b) in chain.iter().enumerate() {
                let expected = compare(&[col], std::slice::from_ref(a), std::slice::from_ref(b));
                assert_eq!(
                    encoded[i].cmp(&encoded[j]),
                    expected,
                    "{col:?}: {a:?} vs {b:?}"
                );
                if expected == Ordering::Equal {
                    assert_eq!(encoded[i], encoded[j]);
                } else {
                    assert!(
                        !encoded[j].starts_with(&encoded[i]),
                        "{col:?}: {a:?} prefix of {b:?}"
                    );
                    assert!(
                        !with_id.starts_with(&encoded[j]),
                        "{col:?}: {b:?} prefix of {a:?}||id"
                    );
                }
            }
        }
    }
}

fn check_fixed_chains() {
    check_ordered_chain(
        DataType::Bool,
        &[Datum::Bool(false), Datum::Bool(true), Datum::Null],
    );
    check_ordered_chain(
        DataType::Int2,
        &[
            Datum::Int2(i16::MIN),
            Datum::Int2(i16::MIN + 1),
            Datum::Int2(-1),
            Datum::Int2(0),
            Datum::Int2(1),
            Datum::Int2(i16::MAX - 1),
            Datum::Int2(i16::MAX),
            Datum::Null,
        ],
    );
    for mk in [Datum::Int4 as fn(i32) -> Datum<'static>, Datum::Date] {
        let dt = mk(0).data_type().unwrap();
        check_ordered_chain(
            dt,
            &[
                mk(i32::MIN),
                mk(i32::MIN + 1),
                mk(-1),
                mk(0),
                mk(1),
                mk(i32::MAX - 1),
                mk(i32::MAX),
                Datum::Null,
            ],
        );
    }
    for mk in [
        Datum::Int8 as fn(i64) -> Datum<'static>,
        Datum::Timestamp,
        Datum::TimestampTz,
    ] {
        let dt = mk(0).data_type().unwrap();
        check_ordered_chain(
            dt,
            &[
                mk(i64::MIN),
                mk(i64::MIN + 1),
                mk(-1),
                mk(0),
                mk(1),
                mk(i64::MAX - 1),
                mk(i64::MAX),
                Datum::Null,
            ],
        );
    }
    check_ordered_chain(
        DataType::Uuid,
        &[
            Datum::Uuid([0; 16]),
            Datum::Uuid([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
            Datum::Uuid([
                0x7F, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
                0xFF, 0xFF,
            ]),
            Datum::Uuid([0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
            Datum::Uuid([0xFF; 16]),
            Datum::Null,
        ],
    );
}

fn check_variable_chains() {
    let long = "x".repeat(64);
    let (long_z, long_zz, long_a) = (
        format!("{long}\0"),
        format!("{long}\0\0"),
        format!("{long}a"),
    );
    let texts = [
        "",
        "\0",
        "\0\0",
        "\0\0\0",
        "\0a",
        "a",
        "a\0",
        "a\0\0",
        "a\0b",
        "a\x01",
        "aa",
        long.as_str(),
        long_z.as_str(),
        long_zz.as_str(),
        long_a.as_str(),
        "\u{7F}",
        "\u{80}",
        "\u{7FF}",
        "\u{800}",
        "\u{D7FF}",
        "\u{E000}",
        "\u{FFFF}",
        "\u{10000}",
        "\u{10FFFF}",
    ];
    let mut text_chain: Vec<Datum<'_>> = texts.into_iter().map(|s| Datum::Text(s.into())).collect();
    text_chain.push(Datum::Null);
    check_ordered_chain(DataType::Text, &text_chain);

    let bytea_slices: [&[u8]; 12] = [
        b"",
        b"\0",
        b"\0\0",
        b"\0\xFF",
        b"a",
        b"a\0",
        b"a\0\xFF",
        b"a\x01",
        b"\xFE",
        b"\xFF",
        b"\xFF\0",
        b"\xFF\xFF",
    ];
    let mut bytea_chain: Vec<Datum<'_>> = bytea_slices
        .into_iter()
        .map(|b| Datum::Bytea(b.into()))
        .collect();
    bytea_chain.push(Datum::Null);
    check_ordered_chain(DataType::Bytea, &bytea_chain);
}

#[test]
fn adversarial_order_and_prefix_freedom() {
    check_variable_chains();
    check_fixed_chains();

    // 1-column key is never a prefix of a 2-column key with a longer first column.
    for dir in [asc(DataType::Text), desc(DataType::Text)] {
        let one = enc(&[dir], &[Datum::Text("a".into())]);
        for longer in ["a\0", "a\0\0", "aa", "a\x01"] {
            let two = enc(
                &[dir, asc(DataType::Int4)],
                &[Datum::Text(longer.into()), Datum::Int4(0)],
            );
            assert!(!two.starts_with(&one), "{dir:?}: {longer:?}");
        }
    }

    // 3-column mixed-direction composite ordering and RowId suffix isolation.
    let cols = [
        desc(DataType::Date),
        asc(DataType::Text),
        desc(DataType::Float4),
    ];
    let tuples = [
        [Datum::Null, Datum::Text("".into()), Datum::Float4(f32::NAN)],
        [Datum::Date(i32::MAX), Datum::Text("".into()), Datum::Null],
        [
            Datum::Date(i32::MAX),
            Datum::Text("".into()),
            Datum::Float4(f32::NAN),
        ],
        [
            Datum::Date(i32::MAX),
            Datum::Text("".into()),
            Datum::Float4(0.0),
        ],
        [
            Datum::Date(i32::MAX),
            Datum::Text("\0".into()),
            Datum::Float4(-0.0),
        ],
        [Datum::Date(0), Datum::Text("a".into()), Datum::Float4(1.0)],
        [
            Datum::Date(0),
            Datum::Text("a\0".into()),
            Datum::Float4(1.0),
        ],
        [Datum::Date(0), Datum::Null, Datum::Float4(1.0)],
        [
            Datum::Date(i32::MIN),
            Datum::Text("z".into()),
            Datum::Float4(f32::NEG_INFINITY),
        ],
    ];
    for (i, a) in tuples.iter().enumerate() {
        for (j, b) in tuples.iter().enumerate() {
            let (mut ea, mut eb) = (enc(&cols, a), enc(&cols, b));
            assert_eq!(ea.cmp(&eb), compare(&cols, a, b), "{i} vs {j}");
            if i != j {
                assert!(!eb.starts_with(&ea));
                encode_row_id(RowId::MAX, &mut ea);
                encode_row_id(RowId::ZERO, &mut eb);
                assert_eq!(ea.cmp(&eb), compare(&cols, a, b), "{i} vs {j} with RowId");
            }
        }
    }
}

fn check_float4_bit_sweep() {
    let mut prev_asc: Option<(Datum<'static>, [u8; 5])> = None;
    let mut buf = Vec::with_capacity(5);
    for hi in 0..=u16::MAX {
        for lo in [0x0000_u16, 0x0001, 0x7FFF, 0xFFFF] {
            let encoded_bits = (u32::from(hi) << 16) | u32::from(lo);
            let mut candidate = [1u8, 0, 0, 0, 0];
            candidate[1..].copy_from_slice(&encoded_bits.to_be_bytes());
            let candidate_desc = candidate.map(|b| !b);
            let raw_bits = if encoded_bits >> 31 == 0 {
                !encoded_bits
            } else {
                encoded_bits ^ (1 << 31)
            };
            let f = f32::from_bits(raw_bits);
            let is_canonical = raw_bits != 0x8000_0000 && (!f.is_nan() || raw_bits == 0x7FC0_0000);

            match decode(&[asc(DataType::Float4)], &candidate) {
                Ok((vals, rest)) => {
                    assert!(
                        is_canonical,
                        "accepted non-canonical asc {encoded_bits:#010x}"
                    );
                    assert!(rest.is_empty());
                    buf.clear();
                    encode(&[asc(DataType::Float4)], &vals, &mut buf).unwrap();
                    assert_eq!(buf.as_slice(), &candidate[..]);
                    if let Some((ref pv, ref pb)) = prev_asc {
                        assert_eq!(pb.cmp(&candidate), pv.sql_cmp(&vals[0]).unwrap());
                    }
                    prev_asc = Some((vals[0].clone().into_owned(), candidate));
                }
                Err(e) => {
                    assert!(!is_canonical, "rejected canonical asc {encoded_bits:#010x}");
                    assert_eq!(e, KeyError::Corrupt { column: 0 });
                }
            }
            assert_eq!(
                decode(&[desc(DataType::Float4)], &candidate_desc).is_ok(),
                is_canonical,
                "desc {encoded_bits:#010x}"
            );
        }
    }
}

#[test]
fn adversarial_float_canonicality_and_bit_sweep() {
    // Pin explicit NaN and zero bit patterns against docs/format/key.md.
    for nan32 in [
        f32::NAN,
        -f32::NAN,
        f32::from_bits(0x7FC0_0000),
        f32::from_bits(0x7FC0_0001),
        f32::from_bits(0x7FFF_FFFF),
        f32::from_bits(0x7F80_0001),
        f32::from_bits(0xFF80_0001),
        f32::from_bits(0xFFFF_FFFF),
    ] {
        assert_eq!(
            enc(&[asc(DataType::Float4)], &[Datum::Float4(nan32)]),
            [1, 0xFF, 0xC0, 0, 0],
            "bits={:#010x}",
            nan32.to_bits()
        );
        assert_eq!(
            enc(&[desc(DataType::Float4)], &[Datum::Float4(nan32)]),
            [0xFE, 0x00, 0x3F, 0xFF, 0xFF],
            "desc bits={:#010x}",
            nan32.to_bits()
        );
    }
    for nan64 in [
        f64::NAN,
        -f64::NAN,
        f64::from_bits(0x7FF8_0000_0000_0000),
        f64::from_bits(0x7FF8_0000_0000_0001),
        f64::from_bits(0x7FFF_FFFF_FFFF_FFFF),
        f64::from_bits(0x7FF0_0000_0000_0001),
        f64::from_bits(0xFFF0_0000_0000_0001),
        f64::from_bits(0xFFFF_FFFF_FFFF_FFFF),
    ] {
        assert_eq!(
            enc(&[asc(DataType::Float8)], &[Datum::Float8(nan64)]),
            [1, 0xFF, 0xF8, 0, 0, 0, 0, 0, 0],
            "bits={:#018x}",
            nan64.to_bits()
        );
        assert_eq!(
            enc(&[desc(DataType::Float8)], &[Datum::Float8(nan64)]),
            [0xFE, 0x00, 0x07, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF],
            "desc bits={:#018x}",
            nan64.to_bits()
        );
    }
    assert_eq!(
        enc(&[asc(DataType::Float4)], &[Datum::Float4(-0.0)]),
        enc(&[asc(DataType::Float4)], &[Datum::Float4(0.0)])
    );
    assert_eq!(
        enc(&[desc(DataType::Float8)], &[Datum::Float8(-0.0)]),
        enc(&[desc(DataType::Float8)], &[Datum::Float8(0.0)])
    );

    // Every non-canonical Float8 pattern (in both ASC and DESC) must be refused.
    for bad_bits in [
        0x7FFF_FFFF_FFFF_FFFF_u64, // -0.0
        0xFFF8_0000_0000_0001,     // +qNaN with payload
        0xFFFF_FFFF_FFFF_FFFF,     // +qNaN max payload
        0xFFF0_0000_0000_0001,     // +sNaN min payload
        0xFFF7_FFFF_FFFF_FFFF,     // +sNaN max payload
        0x0000_0000_0000_0000,     // -qNaN max payload
        0x0007_FFFF_FFFF_FFFF,     // -qNaN zero payload
        0x0008_0000_0000_0000,     // -sNaN max payload
        0x000F_FFFF_FFFF_FFFE,     // -sNaN min payload
    ] {
        let mut asc_bytes = [1u8; 9];
        asc_bytes[1..].copy_from_slice(&bad_bits.to_be_bytes());
        assert_eq!(
            decode(&[asc(DataType::Float8)], &asc_bytes),
            Err(KeyError::Corrupt { column: 0 }),
            "asc Float8 {bad_bits:#018x}"
        );
        let desc_bytes = asc_bytes.map(|b| !b);
        assert_eq!(
            decode(&[desc(DataType::Float8)], &desc_bytes),
            Err(KeyError::Corrupt { column: 0 }),
            "desc Float8 {bad_bits:#018x}"
        );
    }
    check_float4_bit_sweep();
}

#[test]
fn exhaustive_short_descending_text_and_damaged_keys() {
    // Exhaustively decode every byte string of length 0..=6 over an 8-byte critical
    // alphabet covering markers, flipped/unflipped 0x00 & 0xFF, bad escapes, ASCII,
    // and 2-byte UTF-8 ("à" = C3 A0, flipped = 3C 5F), in both DESC and ASC.
    const ALPHABET: [u8; 8] = [0x00, 0x01, 0x3C, 0x5F, 0x9E, 0xFD, 0xFE, 0xFF];
    let mut buf = [0u8; 6];
    let mut reencoded = Vec::with_capacity(8);
    for len in 0..=6 {
        let total = 1usize << (3 * len);
        for mut code in 0..total {
            for slot in &mut buf[..len] {
                *slot = ALPHABET[code & 7];
                code >>= 3;
            }
            let input = &buf[..len];
            for col in [desc(DataType::Text), asc(DataType::Text)] {
                if let Ok((values, rest)) = decode(&[col], input) {
                    let consumed = &input[..input.len() - rest.len()];
                    reencoded.clear();
                    encode(&[col], &values, &mut reencoded).unwrap();
                    assert_eq!(reencoded.as_slice(), consumed, "{col:?} {input:?}");
                }
            }
        }
    }

    // Exhaustively decode all 65,536 two-byte payloads in a descending Text column.
    for b0 in 0..=u8::MAX {
        for b1 in 0..=u8::MAX {
            let input = [0xFE, b0, b1, 0xFF, 0xFF];
            if let Ok((values, rest)) = decode(&[desc(DataType::Text)], &input) {
                let consumed = &input[..input.len() - rest.len()];
                reencoded.clear();
                encode(&[desc(DataType::Text)], &values, &mut reencoded).unwrap();
                assert_eq!(reencoded.as_slice(), consumed);
            }
        }
    }

    // Specific Q3 & Q7 edge cases in DESC and multi-column error reporting.
    let (vals, rest) = decode(&[desc(DataType::Text)], &[0xFE, 0xFF, 0x00, 0xFF, 0xFF]).unwrap();
    assert_eq!(vals, [Datum::Text("\0".into())]);
    assert!(rest.is_empty());

    for (col, bad) in [
        (desc(DataType::Text), &[][..]),
        (desc(DataType::Text), &[0xFF]),
        (desc(DataType::Text), &[0xFC]),
        (desc(DataType::Text), &[0xFE]),
        (desc(DataType::Text), &[0xFE, 0xFF]), // flipped zero at very end
        (desc(DataType::Text), &[0xFE, 0x9E, 0xFF]), // payload + flipped zero at end
        (desc(DataType::Text), &[0xFE, 0xFF, 0x00]), // escaped zero, missing terminator
        (desc(DataType::Text), &[0xFE, 0xFF, 0x00, 0xFF]), // escaped zero + half terminator
        (desc(DataType::Text), &[0xFE, 0xFF, 0xFE, 0xFF, 0xFF]), // invalid escape byte
        (desc(DataType::Text), &[0xFE, !0xC3, 0xFF, 0xFF]), // invalid UTF-8
        (
            desc(DataType::Text),
            &[0xFE, !0xED, !0xA0, !0x80, 0xFF, 0xFF],
        ), // UTF-16 surrogate
        (desc(DataType::Bytea), &[0xFE, 0xFF]),
        (desc(DataType::Bool), &[0xFE]),
        (desc(DataType::Bool), &[0xFE, 0xFD]), // boolean byte 2 flipped
        (desc(DataType::Int2), &[0xFE, 0x00]),
        (desc(DataType::Int8), &[0xFE, 0, 0, 0, 0, 0, 0, 0]),
        (desc(DataType::Uuid), &[0xFE; 16]),
    ] {
        assert_eq!(
            decode(&[col], bad),
            Err(KeyError::Corrupt { column: 0 }),
            "{col:?} {bad:?}"
        );
        // Also in column 1 after a valid column 0.
        let mut two = vec![2u8]; // column 0 = asc Null
        two.extend_from_slice(bad);
        assert_eq!(
            decode(&[asc(DataType::Int4), col], &two),
            Err(KeyError::Corrupt { column: 1 })
        );
    }

    // decode_row_id accepts only exact 8-byte slices.
    assert_eq!(decode_row_id(&[]), None);
    assert_eq!(decode_row_id(&[0; 7]), None);
    assert_eq!(decode_row_id(&[0; 9]), None);

    // Large descending escaped-zero payload (16,384 zero bytes -> 32,771 encoded bytes)
    // decodes linearly and rejects truncation at the final byte.
    let zeros = vec![0u8; 16_384];
    let large = enc(
        &[desc(DataType::Bytea)],
        &[Datum::Bytea(zeros.as_slice().into())],
    );
    assert_eq!(large.len(), 1 + 16_384 * 2 + 2);
    let (decoded_large, rest) = decode(&[desc(DataType::Bytea)], &large).unwrap();
    assert!(rest.is_empty());
    assert_eq!(decoded_large, [Datum::Bytea(zeros.into())]);
    assert_eq!(
        decode(&[desc(DataType::Bytea)], &large[..large.len() - 1]),
        Err(KeyError::Corrupt { column: 0 })
    );
}

fn ref_encode_col(col: KeyColumn, val: &Datum<'_>) -> Vec<u8> {
    let mut b = Vec::new();
    match val {
        Datum::Null => b.push(0x02),
        Datum::Bool(v) => b.extend([0x01, u8::from(*v)]),
        Datum::Int2(v) => {
            b.push(0x01);
            b.extend(u16::try_from(i32::from(*v) + 0x8000).unwrap().to_be_bytes());
        }
        Datum::Int4(v) | Datum::Date(v) => {
            b.push(0x01);
            b.extend(
                u32::try_from(i64::from(*v) + 0x8000_0000)
                    .unwrap()
                    .to_be_bytes(),
            );
        }
        Datum::Int8(v) | Datum::Timestamp(v) | Datum::TimestampTz(v) => {
            b.push(0x01);
            b.extend(
                u64::try_from(i128::from(*v) + 0x8000_0000_0000_0000)
                    .unwrap()
                    .to_be_bytes(),
            );
        }
        Datum::Float4(v) => {
            b.push(0x01);
            let raw = if v.is_nan() {
                0x7FC0_0000_u32
            } else if *v == 0.0 {
                0
            } else {
                v.to_bits()
            };
            let ord = if raw & 0x8000_0000 != 0 {
                !raw
            } else {
                raw | 0x8000_0000
            };
            b.extend(ord.to_be_bytes());
        }
        Datum::Float8(v) => {
            b.push(0x01);
            let raw = if v.is_nan() {
                0x7FF8_0000_0000_0000_u64
            } else if *v == 0.0 {
                0
            } else {
                v.to_bits()
            };
            let ord = if raw & (1 << 63) != 0 {
                !raw
            } else {
                raw | (1 << 63)
            };
            b.extend(ord.to_be_bytes());
        }
        Datum::Text(s) => {
            b.push(0x01);
            for &ch in s.as_bytes() {
                if ch == 0 {
                    b.extend([0x00, 0xFF]);
                } else {
                    b.push(ch);
                }
            }
            b.extend([0x00, 0x00]);
        }
        Datum::Bytea(s) => {
            b.push(0x01);
            for &ch in s.iter() {
                if ch == 0 {
                    b.extend([0x00, 0xFF]);
                } else {
                    b.push(ch);
                }
            }
            b.extend([0x00, 0x00]);
        }
        Datum::Uuid(u) => {
            b.push(0x01);
            b.extend_from_slice(u);
        }
    }
    if col.descending {
        for byte in &mut b {
            *byte ^= 0xFF;
        }
    }
    b
}

fn next_rng(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

#[allow(clippy::cast_possible_truncation)]
fn draw_ref_datum(state: &mut u64, dt: DataType) -> Datum<'static> {
    let r = next_rng(state);
    if r.is_multiple_of(7) {
        return Datum::Null;
    }
    let idx = r as usize;
    match dt {
        DataType::Bool => Datum::Bool(r & 1 == 1),
        DataType::Int2 => Datum::Int2([i16::MIN, -1, 0, 1, i16::MAX][idx % 5]),
        DataType::Int4 => Datum::Int4([i32::MIN, -1, 0, 1, i32::MAX][idx % 5]),
        DataType::Date => Datum::Date([i32::MIN, -1, 0, 1, i32::MAX][idx % 5]),
        DataType::Int8 => Datum::Int8([i64::MIN, -1, 0, 1, i64::MAX][idx % 5]),
        DataType::Timestamp => Datum::Timestamp([i64::MIN, 0, i64::MAX][idx % 3]),
        DataType::TimestampTz => Datum::TimestampTz([i64::MIN, 0, i64::MAX][idx % 3]),
        DataType::Float4 => Datum::Float4(
            [
                f32::NEG_INFINITY,
                -1.0,
                -0.0,
                0.0,
                1.0,
                f32::INFINITY,
                f32::NAN,
                -f32::NAN,
                f32::from_bits(0x7F80_0001),
            ][idx % 9],
        ),
        DataType::Float8 => Datum::Float8(
            [
                f64::NEG_INFINITY,
                -1.0,
                -0.0,
                0.0,
                1.0,
                f64::INFINITY,
                f64::NAN,
                -f64::NAN,
                f64::from_bits(0xFFF0_0000_0000_0001),
            ][idx % 9],
        ),
        DataType::Text => Datum::Text(
            ["", "\0", "a", "a\0", "a\0b", "ab", "xxxxxxxxxxxxxxxxxxxx\0"][idx % 7].into(),
        ),
        DataType::Bytea => Datum::Bytea(
            [&b""[..], b"\0", b"\0\xFF", b"\xFF", b"abc\0def"][idx % 5]
                .to_vec()
                .into(),
        ),
        DataType::Uuid => Datum::Uuid(u128::from(r).to_be_bytes()),
    }
}

#[test]
fn independent_reference_model_differential() {
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    for _ in 0..1500 {
        let cols: Vec<KeyColumn> = (0..3)
            .map(|_| {
                #[allow(clippy::cast_possible_truncation)]
                let dt_idx = (next_rng(&mut state) as usize) % DataType::ALL.len();
                KeyColumn {
                    data_type: DataType::ALL[dt_idx],
                    descending: next_rng(&mut state) & 1 == 1,
                }
            })
            .collect();
        let a: Vec<Datum<'static>> = cols
            .iter()
            .map(|c| draw_ref_datum(&mut state, c.data_type))
            .collect();
        let mut b: Vec<Datum<'static>> = cols
            .iter()
            .map(|c| draw_ref_datum(&mut state, c.data_type))
            .collect();
        #[allow(clippy::cast_possible_truncation)]
        let shared = (next_rng(&mut state) as usize) % 3;
        b[..shared].clone_from_slice(&a[..shared]);

        let expected_a: Vec<u8> = cols
            .iter()
            .zip(&a)
            .flat_map(|(&c, v)| ref_encode_col(c, v))
            .collect();
        let expected_b: Vec<u8> = cols
            .iter()
            .zip(&b)
            .flat_map(|(&c, v)| ref_encode_col(c, v))
            .collect();
        let (actual_a, actual_b) = (enc(&cols, &a), enc(&cols, &b));
        assert_eq!(actual_a, expected_a);
        assert_eq!(actual_b, expected_b);
        assert_eq!(actual_a.cmp(&actual_b), compare(&cols, &a, &b));
        let (decoded, rest) = decode(&cols, &actual_a).unwrap();
        assert!(rest.is_empty());
        assert_eq!(compare(&cols, &a, &decoded), Ordering::Equal);
    }
}

fn check_ordered_domain(data_type: DataType, ordered: &[Datum<'static>]) {
    for column in [asc(data_type), desc(data_type)] {
        let cols = [column];
        let encoded: Vec<Vec<u8>> = ordered
            .iter()
            .map(|v| enc(&cols, std::slice::from_ref(v)))
            .collect();
        for (i, a) in ordered.iter().enumerate() {
            let (decoded, rest) = decode(&cols, &encoded[i]).unwrap();
            assert!(rest.is_empty());
            assert_eq!(
                compare(&cols, std::slice::from_ref(a), &decoded),
                Ordering::Equal
            );
            assert_eq!(enc(&cols, &decoded), encoded[i]);
            for (j, b) in ordered.iter().enumerate() {
                let expected = compare(&cols, std::slice::from_ref(a), std::slice::from_ref(b));
                assert_eq!(
                    encoded[i].cmp(&encoded[j]),
                    expected,
                    "{column:?}: {a:?} vs {b:?}"
                );
                assert!(
                    encoded[i] == encoded[j] || !encoded[j].starts_with(&encoded[i]),
                    "prefix collision for {column:?}: {a:?} vs {b:?}"
                );
            }
        }
    }
}

#[test]
fn adversarial_integer_and_date_infinities() {
    check_ordered_domain(
        DataType::Int2,
        &[
            Datum::Int2(i16::MIN),
            Datum::Int2(i16::MIN + 1),
            Datum::Int2(-1),
            Datum::Int2(0),
            Datum::Int2(1),
            Datum::Int2(i16::MAX - 1),
            Datum::Int2(i16::MAX),
            Datum::Null,
        ],
    );
    check_ordered_domain(
        DataType::Int4,
        &[
            Datum::Int4(i32::MIN),
            Datum::Int4(i32::MIN + 1),
            Datum::Int4(-1),
            Datum::Int4(0),
            Datum::Int4(1),
            Datum::Int4(i32::MAX - 1),
            Datum::Int4(i32::MAX),
            Datum::Null,
        ],
    );
    check_ordered_domain(
        DataType::Date,
        &[
            Datum::Date(i32::MIN),
            Datum::Date(i32::MIN + 1),
            Datum::Date(-1),
            Datum::Date(0),
            Datum::Date(1),
            Datum::Date(i32::MAX - 1),
            Datum::Date(i32::MAX),
            Datum::Null,
        ],
    );
    for (dt, wrap) in [
        (DataType::Int8, Datum::Int8 as fn(i64) -> Datum<'static>),
        (DataType::Timestamp, Datum::Timestamp),
        (DataType::TimestampTz, Datum::TimestampTz),
    ] {
        check_ordered_domain(
            dt,
            &[
                wrap(i64::MIN),
                wrap(i64::MIN + 1),
                wrap(-1),
                wrap(0),
                wrap(1),
                wrap(i64::MAX - 1),
                wrap(i64::MAX),
                Datum::Null,
            ],
        );
    }
}

#[test]
fn adversarial_float_nans_and_descending_noncanonical() {
    let f32_nans = [
        f32::NAN,
        -f32::NAN,
        f32::from_bits(0x7FC0_0000),
        f32::from_bits(0x7FC0_0001),
        f32::from_bits(0x7FFF_FFFF),
        f32::from_bits(0xFFC0_0001),
        f32::from_bits(0xFFFF_FFFF),
        f32::from_bits(0x7F80_0001),
        f32::from_bits(0xFF80_0001),
    ];
    for nan in f32_nans {
        assert_eq!(
            enc(&[asc(DataType::Float4)], &[Datum::Float4(nan)]),
            [1, 0xFF, 0xC0, 0, 0]
        );
        assert_eq!(
            enc(&[desc(DataType::Float4)], &[Datum::Float4(nan)]),
            [0xFE, 0x00, 0x3F, 0xFF, 0xFF]
        );
    }

    let f64_nans = [
        f64::NAN,
        -f64::NAN,
        f64::from_bits(0x7FF8_0000_0000_0000),
        f64::from_bits(0x7FF8_0000_0000_0001),
        f64::from_bits(0x7FFF_FFFF_FFFF_FFFF),
        f64::from_bits(0xFFF8_0000_0000_0001),
        f64::from_bits(0xFFFF_FFFF_FFFF_FFFF),
        f64::from_bits(0x7FF0_0000_0000_0001),
        f64::from_bits(0xFFF0_0000_0000_0001),
    ];
    for nan in f64_nans {
        assert_eq!(
            enc(&[asc(DataType::Float8)], &[Datum::Float8(nan)]),
            [1, 0xFF, 0xF8, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(
            enc(&[desc(DataType::Float8)], &[Datum::Float8(nan)]),
            [0xFE, 0x00, 0x07, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]
        );
    }

    // Non-canonical float bit patterns (ascending encodings) must be rejected
    // in both ascending and descending columns.
    let bad_f32: &[[u8; 5]] = &[
        [1, 0x7F, 0xFF, 0xFF, 0xFF], // -0.0
        [1, 0xFF, 0xC0, 0x00, 0x01], // +qNaN payload 1
        [1, 0xFF, 0xFF, 0xFF, 0xFF], // +qNaN max payload
        [1, 0xFF, 0x80, 0x00, 0x01], // +sNaN
        [1, 0x00, 0x3F, 0xFF, 0xFF], // -qNaN
        [1, 0x00, 0x00, 0x00, 0x00], // -qNaN max payload
        [1, 0x00, 0x7F, 0xFF, 0xFE], // -sNaN
    ];
    for asc_bytes in bad_f32 {
        assert_eq!(
            decode(&[asc(DataType::Float4)], asc_bytes),
            Err(KeyError::Corrupt { column: 0 })
        );
        let desc_bytes = asc_bytes.map(|b| !b);
        assert_eq!(
            decode(&[desc(DataType::Float4)], &desc_bytes),
            Err(KeyError::Corrupt { column: 0 })
        );
    }

    let bad_f64: &[[u8; 9]] = &[
        [1, 0x7F, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF], // -0.0
        [1, 0xFF, 0xF8, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01], // +qNaN payload 1
        [1, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF], // +qNaN max payload
        [1, 0xFF, 0xF0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01], // +sNaN
        [1, 0x00, 0x07, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF], // -qNaN
        [1, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // -qNaN max payload
        [1, 0x00, 0x0F, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFE], // -sNaN
    ];
    for asc_bytes in bad_f64 {
        assert_eq!(
            decode(&[asc(DataType::Float8)], asc_bytes),
            Err(KeyError::Corrupt { column: 0 })
        );
        let desc_bytes = asc_bytes.map(|b| !b);
        assert_eq!(
            decode(&[desc(DataType::Float8)], &desc_bytes),
            Err(KeyError::Corrupt { column: 0 })
        );
    }
}

#[test]
fn adversarial_descending_text_up_to_6_bytes() {
    let col = [desc(DataType::Text)];
    let verify = |bytes: &[u8], full_keys: &mut Vec<(Vec<u8>, Datum<'static>)>| {
        if let Ok((values, rest)) = decode(&col, bytes) {
            let consumed = &bytes[..bytes.len() - rest.len()];
            assert_eq!(
                enc(&col, &values),
                consumed,
                "non-canonical accepted: {bytes:?}"
            );
            if rest.is_empty() {
                full_keys.push((
                    consumed.to_vec(),
                    values.into_iter().next().unwrap().into_owned(),
                ));
            }
        }
    };

    let mut full_keys = Vec::new();
    // All byte strings of length 0..=2 over all 256 byte values.
    verify(&[], &mut full_keys);
    for b0 in 0..=u8::MAX {
        verify(&[b0], &mut full_keys);
        for b1 in 0..=u8::MAX {
            verify(&[b0, b1], &mut full_keys);
        }
    }

    // All byte strings of length 0..=6 over the critical boundary alphabet:
    // !0xFF (0x00), !0xC3 UTF-8 lead (0x3C), !0xA9 UTF-8 cont (0x56),
    // !b'a' (0x9E), !NULL (0xFD), !VALUE (0xFE), !0x00 (0xFF).
    let alpha = [0x00_u8, 0x3C, 0x56, 0x9E, 0xFD, 0xFE, 0xFF];
    let mut buf = [0_u8; 6];
    for len in 3..=6 {
        let total = alpha.len().pow(u32::try_from(len).unwrap());
        for mut n in 0..total {
            for slot in &mut buf[..len] {
                *slot = alpha[n % alpha.len()];
                n /= alpha.len();
            }
            verify(&buf[..len], &mut full_keys);
        }
    }

    full_keys.sort_by(|(a, _), (b, _)| a.cmp(b));
    full_keys.dedup_by(|(a, _), (b, _)| a == b);
    for pair in full_keys.windows(2) {
        let ((ka, va), (kb, vb)) = (&pair[0], &pair[1]);
        assert!(!kb.starts_with(ka), "prefix collision: {ka:?} vs {kb:?}");
        assert_eq!(va.sql_cmp(vb), Some(Ordering::Greater), "{va:?} vs {vb:?}");
    }
}

#[test]
fn adversarial_long_shared_prefixes_and_row_id_bounds() {
    let base = "é\0🦀a".repeat(200); // 1,600 UTF-8 bytes with zero bytes and multi-byte chars
    let variants: Vec<String> = vec![
        base.clone(),
        format!("{base}\0"),
        format!("{base}\0\0"),
        format!("{base}\u{0001}"),
        format!("{base}a"),
        format!("{base}é"),
        format!("{base}🦀"),
    ];
    let datums: Vec<Datum<'static>> = variants
        .iter()
        .map(|s| Datum::Text(Cow::Owned(s.clone())))
        .chain(std::iter::once(Datum::Null))
        .collect();
    check_ordered_domain(DataType::Text, &datums);

    let bytea_datums: Vec<Datum<'static>> = variants
        .iter()
        .map(|s| Datum::Bytea(Cow::Owned(s.as_bytes().to_vec())))
        .chain(std::iter::once(Datum::Bytea(Cow::Owned({
            let mut v = base.as_bytes().to_vec();
            v.push(0xFF);
            v
        }))))
        .chain(std::iter::once(Datum::Null))
        .collect();
    check_ordered_domain(DataType::Bytea, &bytea_datums);

    // 5-column key (> 3 columns) with mixed directions and shared long prefixes.
    let cols = [
        asc(DataType::Text),
        desc(DataType::Bytea),
        asc(DataType::Date),
        desc(DataType::Float4),
        asc(DataType::Uuid),
    ];
    let k1 = [
        Datum::Text(base.as_str().into()),
        Datum::Bytea(base.as_bytes().into()),
        Datum::Date(i32::MIN),
        Datum::Float4(-0.0),
        Datum::Uuid([0xAA; 16]),
    ];
    let k2 = [
        Datum::Text(base.as_str().into()),
        Datum::Bytea(base.as_bytes().into()),
        Datum::Date(i32::MAX),
        Datum::Float4(f32::from_bits(0x7FC0_0001)),
        Datum::Uuid([0xAA; 16]),
    ];
    let (e1, e2) = (enc(&cols, &k1), enc(&cols, &k2));
    assert_eq!(e1.cmp(&e2), compare(&cols, &k1, &k2));
    assert_eq!(decode(&cols, &e1).unwrap().0, k1);

    // Linear unescape on 32,768 escaped zero bytes (asc and desc) and missing terminator.
    let zeros = vec![0_u8; 32_768];
    for column in [asc(DataType::Bytea), desc(DataType::Bytea)] {
        let mut encoded = enc(&[column], &[Datum::Bytea(zeros.as_slice().into())]);
        let (decoded, rest) = decode(&[column], &encoded).unwrap();
        assert!(rest.is_empty());
        assert_eq!(decoded, [Datum::Bytea(zeros.as_slice().into())]);
        encoded.pop(); // drop final byte of terminator -> ends on single 0x00 / 0xFF
        assert_eq!(
            decode(&[column], &encoded),
            Err(KeyError::Corrupt { column: 0 })
        );
    }

    // Error atomicity on column 4 and `decode_row_id` exact-length check (both < 8 and > 8).
    let mut out = vec![0x42];
    let bad = [
        Datum::Null,
        Datum::Bytea(b"ok".as_slice().into()),
        Datum::Date(0),
        Datum::Float4(1.0),
        Datum::Int8(1),
    ];
    assert_eq!(
        encode(&cols, &bad, &mut out),
        Err(KeyError::Type {
            column: 4,
            expected: DataType::Uuid,
            found: DataType::Int8,
        })
    );
    assert_eq!(out, [0x42]);

    for len in 0..=16 {
        let slice = vec![0_u8; len];
        assert_eq!(decode_row_id(&slice).is_some(), len == 8, "len = {len}");
    }
}

#[test]
#[ignore = "exhaustive 2^32 f32 sweep; run with --profile sim -- --ignored"]
fn adversarial_exhaustive_f32_all_bits() {
    // Pass 1: every raw IEEE-754 f32 bit pattern encodes to canonical order_f32 bits.
    for raw in 0..=u32::MAX {
        let v = f32::from_bits(raw);
        let mapped = order_f32(v);
        if v.is_nan() {
            assert_eq!(mapped, 0xFFC0_0000, "raw NaN {raw:#010x}");
        } else if v == 0.0 {
            assert_eq!(mapped, 0x8000_0000, "raw zero {raw:#010x}");
        }
    }

    // Pass 2: sweep all 2^32 encoded 4-byte payloads in memcmp order (0..=u32::MAX),
    // checking both ascending and descending decode, canonical rejection, and neighbor order.
    let mut prev: Option<f32> = None;
    let mut accepted: u64 = 0;
    for encoded_u32 in 0..=u32::MAX {
        let be = encoded_u32.to_be_bytes();
        let asc_buf = [VALUE, be[0], be[1], be[2], be[3]];
        let desc_buf = asc_buf.map(|b| !b);

        let mut asc_reader = Reader {
            bytes: &asc_buf,
            flip: 0,
        };
        let mut desc_reader = Reader {
            bytes: &desc_buf,
            flip: 0xFF,
        };
        let asc_val = asc_reader.value(DataType::Float4);
        let desc_val = desc_reader.value(DataType::Float4);

        let is_canonical = encoded_u32 != 0x7FFF_FFFF
            && (0x007F_FFFF..=0xFF80_0000).contains(&encoded_u32)
            || encoded_u32 == 0xFFC0_0000;

        if is_canonical {
            accepted += 1;
            let Some(Datum::Float4(v_asc)) = asc_val else {
                panic!("canonical rejected (asc): {encoded_u32:#010x}");
            };
            let Some(Datum::Float4(v_desc)) = desc_val else {
                panic!("canonical rejected (desc): {encoded_u32:#010x}");
            };
            assert_eq!(v_asc.to_bits(), v_desc.to_bits());
            assert_eq!(order_f32(v_asc), encoded_u32);
            if let Some(p) = prev {
                assert_eq!(
                    Datum::Float4(p).sql_cmp(&Datum::Float4(v_asc)),
                    Some(Ordering::Less),
                    "order broken between {p:?} and {v_asc:?} at {encoded_u32:#010x}"
                );
            }
            prev = Some(v_asc);
        } else {
            assert!(
                asc_val.is_none(),
                "non-canonical accepted (asc): {encoded_u32:#010x}"
            );
            assert!(
                desc_val.is_none(),
                "non-canonical accepted (desc): {encoded_u32:#010x}"
            );
        }
    }
    // 2^32 total - 1 (-0.0) - (2^24 - 2 - 1 non-canonical NaNs) = 4,278,190,082.
    assert_eq!(accepted, 4_278_190_082);
}
