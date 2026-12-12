// SPDX-License-Identifier: AGPL-3.0-only

//! SQL types and values.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::fmt;

/// A SQL type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DataType {
    /// `boolean`
    Bool,
    /// `smallint`
    Int2,
    /// `integer`
    Int4,
    /// `bigint`
    Int8,
    /// `real`
    Float4,
    /// `double precision`
    Float8,
    /// `text`
    Text,
    /// `bytea`
    Bytea,
    /// `date`
    Date,
    /// `timestamp without time zone`
    Timestamp,
    /// `timestamp with time zone`
    TimestampTz,
    /// `uuid`
    Uuid,
}

impl DataType {
    /// All types.
    pub const ALL: [Self; 12] = [
        Self::Bool,
        Self::Int2,
        Self::Int4,
        Self::Int8,
        Self::Float4,
        Self::Float8,
        Self::Text,
        Self::Bytea,
        Self::Date,
        Self::Timestamp,
        Self::TimestampTz,
        Self::Uuid,
    ];

    /// The type's OID in Postgres, which drivers know.
    #[must_use]
    pub const fn oid(self) -> u32 {
        match self {
            Self::Bool => 16,
            Self::Bytea => 17,
            Self::Int8 => 20,
            Self::Int2 => 21,
            Self::Int4 => 23,
            Self::Text => 25,
            Self::Float4 => 700,
            Self::Float8 => 701,
            Self::Date => 1082,
            Self::Timestamp => 1114,
            Self::TimestampTz => 1184,
            Self::Uuid => 2950,
        }
    }

    /// The type with this OID.
    #[must_use]
    pub fn from_oid(oid: u32) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.oid() == oid)
    }

    /// The name that Postgres shows.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Bool => "boolean",
            Self::Int2 => "smallint",
            Self::Int4 => "integer",
            Self::Int8 => "bigint",
            Self::Float4 => "real",
            Self::Float8 => "double precision",
            Self::Text => "text",
            Self::Bytea => "bytea",
            Self::Date => "date",
            Self::Timestamp => "timestamp without time zone",
            Self::TimestampTz => "timestamp with time zone",
            Self::Uuid => "uuid",
        }
    }
}

impl fmt::Display for DataType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// A value of a [`DataType`], or null.
///
/// Text and bytes are borrowed where possible. `PartialEq` is that of Rust:
/// two NaN differ and `-0.0 == 0.0`. SQL's order is [`Datum::sql_cmp`].
#[derive(Clone, Debug, PartialEq)]
pub enum Datum<'a> {
    /// No value, of any type.
    Null,
    /// `boolean`
    Bool(bool),
    /// `smallint`
    Int2(i16),
    /// `integer`
    Int4(i32),
    /// `bigint`
    Int8(i64),
    /// `real`
    Float4(f32),
    /// `double precision`
    Float8(f64),
    /// `text`
    Text(Cow<'a, str>),
    /// `bytea`
    Bytea(Cow<'a, [u8]>),
    /// Days since 2000-01-01. The smallest and largest value are minus and
    /// plus infinity, as in Postgres.
    Date(i32),
    /// Microseconds since 2000-01-01 00:00, infinities as for `Date`.
    Timestamp(i64),
    /// Microseconds since 2000-01-01 00:00 UTC, infinities as for `Date`.
    TimestampTz(i64),
    /// `uuid`
    Uuid([u8; 16]),
}

impl Datum<'_> {
    /// The value's type; `None` for null.
    #[must_use]
    pub const fn data_type(&self) -> Option<DataType> {
        Some(match self {
            Self::Null => return None,
            Self::Bool(_) => DataType::Bool,
            Self::Int2(_) => DataType::Int2,
            Self::Int4(_) => DataType::Int4,
            Self::Int8(_) => DataType::Int8,
            Self::Float4(_) => DataType::Float4,
            Self::Float8(_) => DataType::Float8,
            Self::Text(_) => DataType::Text,
            Self::Bytea(_) => DataType::Bytea,
            Self::Date(_) => DataType::Date,
            Self::Timestamp(_) => DataType::Timestamp,
            Self::TimestampTz(_) => DataType::TimestampTz,
            Self::Uuid(_) => DataType::Uuid,
        })
    }

    /// `true` for null.
    #[must_use]
    pub const fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    /// The value without borrowed parts.
    #[must_use]
    pub fn into_owned(self) -> Datum<'static> {
        match self {
            Self::Null => Datum::Null,
            Self::Bool(v) => Datum::Bool(v),
            Self::Int2(v) => Datum::Int2(v),
            Self::Int4(v) => Datum::Int4(v),
            Self::Int8(v) => Datum::Int8(v),
            Self::Float4(v) => Datum::Float4(v),
            Self::Float8(v) => Datum::Float8(v),
            Self::Text(v) => Datum::Text(Cow::Owned(v.into_owned())),
            Self::Bytea(v) => Datum::Bytea(Cow::Owned(v.into_owned())),
            Self::Date(v) => Datum::Date(v),
            Self::Timestamp(v) => Datum::Timestamp(v),
            Self::TimestampTz(v) => Datum::TimestampTz(v),
            Self::Uuid(v) => Datum::Uuid(v),
        }
    }

    /// The order of `ORDER BY`: nulls last, every NaN equal and above all
    /// other numbers, `-0.0` equal to `0.0`, text by its bytes (collation
    /// `C`).
    ///
    /// # Returns
    /// `None` if the values are of different types.
    #[must_use]
    pub fn sql_cmp(&self, other: &Datum<'_>) -> Option<Ordering> {
        Some(match (self, other) {
            (Self::Null, Datum::Null) => Ordering::Equal,
            (Self::Null, _) => Ordering::Greater,
            (_, Datum::Null) => Ordering::Less,
            (Self::Bool(a), Datum::Bool(b)) => a.cmp(b),
            (Self::Int2(a), Datum::Int2(b)) => a.cmp(b),
            (Self::Int4(a), Datum::Int4(b)) | (Self::Date(a), Datum::Date(b)) => a.cmp(b),
            (Self::Int8(a), Datum::Int8(b))
            | (Self::Timestamp(a), Datum::Timestamp(b))
            | (Self::TimestampTz(a), Datum::TimestampTz(b)) => a.cmp(b),
            (Self::Float4(a), Datum::Float4(b)) => float_cmp(f64::from(*a), f64::from(*b)),
            (Self::Float8(a), Datum::Float8(b)) => float_cmp(*a, *b),
            (Self::Text(a), Datum::Text(b)) => a.as_bytes().cmp(b.as_bytes()),
            (Self::Bytea(a), Datum::Bytea(b)) => a.cmp(b),
            (Self::Uuid(a), Datum::Uuid(b)) => a.cmp(b),
            _ => return None,
        })
    }
}

fn float_cmp(a: f64, b: f64) -> Ordering {
    // Only a NaN has no order.
    a.partial_cmp(&b)
        .unwrap_or_else(|| a.is_nan().cmp(&b.is_nan()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types_have_distinct_oids_and_names() {
        for (i, t) in DataType::ALL.into_iter().enumerate() {
            assert_eq!(DataType::from_oid(t.oid()), Some(t));
            assert_eq!(t.to_string(), t.name());
            for u in &DataType::ALL[i + 1..] {
                assert!(t.oid() != u.oid() && t.name() != u.name());
            }
        }
        assert_eq!(DataType::from_oid(1), None);
    }

    #[test]
    fn order_of_special_values() {
        use Ordering::{Equal, Greater, Less};
        let cmp = |a: Datum<'_>, b: Datum<'_>| a.sql_cmp(&b);
        let f = Datum::Float8;
        assert_eq!(cmp(f(f64::NAN), f(f64::INFINITY)), Some(Greater));
        assert_eq!(cmp(f(1.0), f(f64::NAN)), Some(Less));
        assert_eq!(cmp(f(f64::NAN), f(-f64::NAN)), Some(Equal));
        assert_eq!(cmp(f(-0.0), f(0.0)), Some(Equal));
        assert_eq!(cmp(Datum::Null, Datum::Null), Some(Equal));
        assert_eq!(cmp(Datum::Null, Datum::Int4(i32::MAX)), Some(Greater));
        assert_eq!(cmp(Datum::Int4(1), Datum::Null), Some(Less));
        assert_eq!(cmp(Datum::Int4(1), Datum::Date(1)), None);
        assert_eq!(cmp(Datum::Timestamp(1), Datum::TimestampTz(1)), None);
        assert!(Datum::Null.is_null() && !Datum::Bool(false).is_null());
    }
}
