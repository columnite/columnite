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
