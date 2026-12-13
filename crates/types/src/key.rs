// SPDX-License-Identifier: AGPL-3.0-only

//! Order-preserving encoding of index keys (P1-D9, `docs/format/key.md`).
//!
//! The encodings of two keys with the same columns compare with `memcmp`
//! as the keys do in SQL. No encoding of a column is a prefix of another, so
//! columns are simply put one after the other, and the encoding of the first
//! columns is a prefix of the whole key's.
//!
//! Every value has exactly one encoding, and the decoder refuses anything
//! else: equal keys are equal bytes.

use std::borrow::Cow;
use std::fmt;

use columnite_base::id::RowId;

use crate::datum::{DataType, Datum};

/// First byte of a value that is not null.
const VALUE: u8 = 1;
/// First and only byte of a null. Above [`VALUE`]: nulls sort last.
const NULL: u8 = 2;
/// Follows a zero byte that is part of a text or of bytes. The end is two
/// zero bytes.
const ESCAPED: u8 = 0xFF;

/// A column of a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyColumn {
    /// Its type.
    pub data_type: DataType,
    /// `DESC`. Nulls then come first, which is Postgres' default.
    pub descending: bool,
}

/// Why a key cannot be encoded or decoded.
///
/// It has no SQLSTATE of its own: the index and page of a damaged key are
/// known only to the caller, which reports the error with them (P1-D1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyError {
    /// [`encode`] was not given one value for each column, or
    /// [`encode_prefix`] was given more values than columns.
    Columns {
        /// Number of columns.
        expected: usize,
        /// Number of values.
        found: usize,
    },
    /// A value of another type than its column.
    Type {
        /// Index of the column.
        column: usize,
        /// The column's type.
        expected: DataType,
        /// The value's type.
        found: DataType,
    },
    /// These bytes are not the encoding of a value for this column.
    Corrupt {
        /// Index of the column.
        column: usize,
    },
}

impl fmt::Display for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Columns { expected, found } => {
                write!(f, "a key with {found} values for {expected} columns")
            }
            Self::Type {
                column,
                expected,
                found,
            } => write!(f, "key column {column} is {expected}, the value is {found}"),
            Self::Corrupt { column } => write!(f, "key column {column} is damaged"),
        }
    }
}

impl std::error::Error for KeyError {}

/// Appends the encoding of a key: what an index entry starts with.
///
/// # Arguments
/// * `columns` - the columns, in the order in which they count.
/// * `values` - one value for each.
/// * `out` - unchanged if there is an error.
///
/// # Errors
/// [`KeyError::Columns`] unless there are as many values as columns,
/// [`KeyError::Type`].
///
/// # Complexity
/// O(bytes of the values).
///
/// # Examples
/// ```
/// use columnite_types::key::{KeyColumn, encode};
/// use columnite_types::{DataType, Datum};
///
/// let columns = [KeyColumn { data_type: DataType::Int4, descending: false }];
/// let (mut a, mut b) = (Vec::new(), Vec::new());
/// encode(&columns, &[Datum::Int4(-5)], &mut a)?;
/// encode(&columns, &[Datum::Int4(3)], &mut b)?;
/// assert!(a < b);
/// # Ok::<(), columnite_types::key::KeyError>(())
/// ```
pub fn encode(
    columns: &[KeyColumn],
    values: &[Datum<'_>],
    out: &mut Vec<u8>,
) -> Result<(), KeyError> {
    if values.len() != columns.len() {
        return Err(KeyError::Columns {
            expected: columns.len(),
            found: values.len(),
        });
    }
    encode_prefix(columns, values, out)
}

/// Appends the encoding of the first columns of a key: what the entries
/// with these values start with, to search for. It is not a key to store.
///
/// # Arguments
/// * `columns` - the columns, in the order in which they count.
/// * `values` - a value for each of the first columns, maybe none.
/// * `out` - unchanged if there is an error.
///
/// # Errors
/// [`KeyError::Columns`] if there are more values than columns,
/// [`KeyError::Type`].
///
/// # Complexity
/// O(bytes of the values).
///
/// # Examples
/// ```
/// use columnite_types::key::{KeyColumn, encode, encode_prefix};
/// use columnite_types::{DataType, Datum};
///
/// let columns = [
///     KeyColumn { data_type: DataType::Text, descending: false },
///     KeyColumn { data_type: DataType::Int4, descending: true },
/// ];
/// let (mut prefix, mut key) = (Vec::new(), Vec::new());
/// encode_prefix(&columns, &[Datum::Text("a".into())], &mut prefix)?;
/// encode(&columns, &[Datum::Text("a".into()), Datum::Int4(1)], &mut key)?;
/// assert!(key.starts_with(&prefix));
/// # Ok::<(), columnite_types::key::KeyError>(())
/// ```
pub fn encode_prefix(
    columns: &[KeyColumn],
    values: &[Datum<'_>],
    out: &mut Vec<u8>,
) -> Result<(), KeyError> {
    if values.len() > columns.len() {
        return Err(KeyError::Columns {
            expected: columns.len(),
            found: values.len(),
        });
    }
    for (column, (c, value)) in columns.iter().zip(values).enumerate() {
        if let Some(found) = value.data_type()
            && found != c.data_type
        {
            return Err(KeyError::Type {
                column,
                expected: c.data_type,
                found,
            });
        }
    }
    for (c, value) in columns.iter().zip(values) {
        let start = out.len();
        encode_value(value, out);
        if c.descending {
            out[start..].iter_mut().for_each(|b| *b = !*b);
        }
    }
    Ok(())
}

fn encode_value(value: &Datum<'_>, out: &mut Vec<u8>) {
    if value.is_null() {
        out.push(NULL);
        return;
    }
    out.push(VALUE);
    match value {
        Datum::Null => {}
        Datum::Bool(v) => out.push(u8::from(*v)),
        // Flipping the sign bit puts negative numbers first.
        Datum::Int2(v) => out.extend((v ^ i16::MIN).to_be_bytes()),
        Datum::Int4(v) | Datum::Date(v) => out.extend((v ^ i32::MIN).to_be_bytes()),
        Datum::Int8(v) | Datum::Timestamp(v) | Datum::TimestampTz(v) => {
            out.extend((v ^ i64::MIN).to_be_bytes());
        }
        Datum::Float4(v) => out.extend(order_f32(*v).to_be_bytes()),
        Datum::Float8(v) => out.extend(order_f64(*v).to_be_bytes()),
        Datum::Text(v) => escape(v.as_bytes(), out),
        Datum::Bytea(v) => escape(v, out),
        Datum::Uuid(v) => out.extend(v),
    }
}

/// Bits that compare like the number: for a negative one all bits flipped,
/// otherwise the sign bit. One zero and one NaN.
fn order_f64(v: f64) -> u64 {
    let v = if v.is_nan() {
        f64::from_bits(0x7FF8_0000_0000_0000)
    } else if v == 0.0 {
        0.0
    } else {
        v
    };
    let bits = v.to_bits();
    if v.is_sign_negative() {
        !bits
    } else {
        bits ^ (1 << 63)
    }
}

/// [`order_f64`] for `real`.
fn order_f32(v: f32) -> u32 {
    let v = if v.is_nan() {
        f32::from_bits(0x7FC0_0000)
    } else if v == 0.0 {
        0.0
    } else {
        v
    };
    let bits = v.to_bits();
    if v.is_sign_negative() {
        !bits
    } else {
        bits ^ (1 << 31)
    }
}

fn escape(bytes: &[u8], out: &mut Vec<u8>) {
    out.reserve(bytes.len() + 2);
    for (i, part) in bytes.split(|&b| b == 0).enumerate() {
        if i > 0 {
            out.extend([0, ESCAPED]);
        }
        out.extend(part);
    }
    out.extend([0, 0]);
}

/// Decodes a key.
///
/// # Arguments
/// * `bytes` - the key, and whatever follows it.
///
/// # Returns
/// The values, and the bytes after the key. A NaN is the positive quiet one
/// and a zero is positive, whatever was encoded.
///
/// # Errors
/// [`KeyError::Corrupt`] for anything that [`encode`] does not produce.
///
/// # Complexity
/// O(bytes of the key).
pub fn decode<'a>(
    columns: &[KeyColumn],
    bytes: &'a [u8],
) -> Result<(Vec<Datum<'a>>, &'a [u8]), KeyError> {
    let mut values = Vec::with_capacity(columns.len());
    let mut rest = bytes;
    for (column, c) in columns.iter().enumerate() {
        let mut reader = Reader {
            bytes: rest,
            flip: if c.descending { 0xFF } else { 0 },
        };
        let value = reader.value(c.data_type);
        values.push(value.ok_or(KeyError::Corrupt { column })?);
        rest = reader.bytes;
    }
    Ok((values, rest))
}

struct Reader<'a> {
    bytes: &'a [u8],
    /// 0xFF in a descending column.
    flip: u8,
}

impl<'a> Reader<'a> {
    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (head, rest) = self.bytes.split_first_chunk::<N>()?;
        self.bytes = rest;
        Some(head.map(|b| b ^ self.flip))
    }

    fn value(&mut self, data_type: DataType) -> Option<Datum<'a>> {
        match self.take::<1>()? {
            [NULL] => return Some(Datum::Null),
            [VALUE] => {}
            _ => return None,
        }
        Some(match data_type {
            DataType::Bool => match self.take::<1>()? {
                [0] => Datum::Bool(false),
                [1] => Datum::Bool(true),
                _ => return None,
            },
            DataType::Int2 => Datum::Int2(i16::from_be_bytes(self.take()?) ^ i16::MIN),
            DataType::Int4 => Datum::Int4(self.i32()?),
            DataType::Date => Datum::Date(self.i32()?),
            DataType::Int8 => Datum::Int8(self.i64()?),
            DataType::Timestamp => Datum::Timestamp(self.i64()?),
            DataType::TimestampTz => Datum::TimestampTz(self.i64()?),
            DataType::Float4 => {
                let bits = u32::from_be_bytes(self.take()?);
                let negative = bits >> 31 == 0;
                let v = f32::from_bits(if negative { !bits } else { bits ^ (1 << 31) });
                // Only the one NaN and the one zero.
                (order_f32(v) == bits).then_some(Datum::Float4(v))?
            }
            DataType::Float8 => {
                let bits = u64::from_be_bytes(self.take()?);
                let negative = bits >> 63 == 0;
                let v = f64::from_bits(if negative { !bits } else { bits ^ (1 << 63) });
                (order_f64(v) == bits).then_some(Datum::Float8(v))?
            }
            DataType::Text => Datum::Text(match self.unescape()? {
                Cow::Borrowed(b) => Cow::Borrowed(std::str::from_utf8(b).ok()?),
                Cow::Owned(b) => Cow::Owned(String::from_utf8(b).ok()?),
            }),
            DataType::Bytea => Datum::Bytea(self.unescape()?),
            DataType::Uuid => Datum::Uuid(self.take()?),
        })
    }

    fn i32(&mut self) -> Option<i32> {
        Some(i32::from_be_bytes(self.take()?) ^ i32::MIN)
    }

    fn i64(&mut self) -> Option<i64> {
        Some(i64::from_be_bytes(self.take()?) ^ i64::MIN)
    }

    /// Borrows if the bytes are in the key as they are.
    fn unescape(&mut self) -> Option<Cow<'a, [u8]>> {
        let flip = self.flip;
        let mut out = Vec::new();
        loop {
            let zero = self.bytes.iter().position(|&b| b == flip)?;
            let (part, rest) = self.bytes.split_at(zero);
            let next = *rest.get(1)? ^ flip;
            self.bytes = &rest[2..];
            if next == 0 && flip == 0 && out.is_empty() {
                return Some(Cow::Borrowed(part));
            }
            out.extend(part.iter().map(|b| b ^ flip));
            match next {
                0 => return Some(Cow::Owned(out)),
                ESCAPED => out.push(0),
                _ => return None,
            }
        }
    }
}

/// Appends the row ID that makes an index key unique (P1-D11).
pub fn encode_row_id(id: RowId, out: &mut Vec<u8>) {
    out.extend(id.get().to_be_bytes());
}

/// Reads what [`encode_row_id`] wrote; `None` unless `bytes` is exactly that.
#[must_use]
pub fn decode_row_id(bytes: &[u8]) -> Option<RowId> {
    Some(RowId::new(u64::from_be_bytes(bytes.try_into().ok()?)))
}

#[cfg(test)]
mod tests;
