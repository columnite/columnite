// SPDX-License-Identifier: AGPL-3.0-only

//! Strongly typed identifiers.
//!
//! Every identifier is a `#[repr(transparent)]` newtype over an unsigned
//! integer, so it costs nothing at runtime while preventing a `RowId` from
//! being passed where an `Lsn` is expected.
//!
//! Version stamps follow the transaction design in
//! `docs/design/02-architecture-and-rules.md`: a single 64-bit counter issues
//! both start and commit timestamps, and an uncommitted version is marked with
//! the transaction id whose top bit is set. Checking "is this version
//! committed?" is therefore one comparison ([`Stamp::is_committed`]).

use core::fmt;
use core::num::NonZeroU32;

macro_rules! define_id {
    ($(#[$meta:meta])* $name:ident($inner:ty)) => {
        $(#[$meta])*
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
        #[repr(transparent)]
        pub struct $name($inner);

        impl $name {
            /// The zero value.
            pub const ZERO: Self = Self(0);
            /// The largest representable value.
            pub const MAX: Self = Self(<$inner>::MAX);

            /// Wraps a raw value.
            #[inline]
            pub const fn new(raw: $inner) -> Self {
                Self(raw)
            }

            /// Returns the raw value.
            #[inline]
            pub const fn get(self) -> $inner {
                self.0
            }

            /// Adds `n`, returning `None` on overflow.
            ///
            /// # Complexity
            /// O(1).
            #[inline]
            pub const fn checked_add(self, n: $inner) -> Option<Self> {
                match self.0.checked_add(n) {
                    Some(v) => Some(Self(v)),
                    None => None,
                }
            }

            /// Returns the next value, or `None` if `self` is [`Self::MAX`].
            #[inline]
            pub const fn next(self) -> Option<Self> {
                self.checked_add(1)
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, concat!(stringify!($name), "({})"), self.0)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(&self.0, f)
            }
        }

        impl From<$inner> for $name {
            #[inline]
            fn from(raw: $inner) -> Self {
                Self(raw)
            }
        }

        impl From<$name> for $inner {
            #[inline]
            fn from(id: $name) -> Self {
                id.0
            }
        }
    };
}

define_id! {
    /// Identifier of a table.
    TableId(u32)
}
define_id! {
    /// Identifier of an index.
    IndexId(u32)
}
define_id! {
    /// Identifier of a row within a table. Monotonically increasing, never
    /// reused and independent of the row's physical location.
    RowId(u64)
}
define_id! {
    /// Logical page identifier. Translated to a file offset by the page map.
    PageId(u64)
}
define_id! {
    /// Log sequence number: the byte offset of a record in the WAL.
    Lsn(u64)
}
define_id! {
    /// Timestamp issued by the transaction timestamp counter. Always below
    /// [`Stamp::UNCOMMITTED_BIT`].
    Ts(u64)
}

/// Number of a page slot in the page file (`docs/format/page.md`).
///
/// Valid slots are `1..=2^32 - 1`. Slot 0 holds the file header, and the
/// upper bound makes the wrong-slot guarantee of the page checksum hold: two
/// slots below 2^32 always give a page different checksums, while `s` and
/// `s ^ 0x1_05EC_76F1` never do. An exclusive end such as the file's
/// high-water mark can reach 2^32 and is therefore not a `Slot`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct Slot(NonZeroU32);

impl Slot {
    /// The first page slot.
    pub const MIN: Self = Self(NonZeroU32::MIN);
    /// The last page slot (2^32 - 1).
    pub const MAX: Self = Self(NonZeroU32::MAX);

    /// Creates a slot number.
    ///
    /// # Arguments
    /// * `raw` - a value in `1..=2^32 - 1`.
    ///
    /// # Returns
    /// `None` if `raw` is 0 or at least 2^32.
    #[inline]
    pub const fn new(raw: u64) -> Option<Self> {
        if raw > u32::MAX as u64 {
            return None;
        }
        #[allow(clippy::cast_possible_truncation)] // checked above
        match NonZeroU32::new(raw as u32) {
            Some(n) => Some(Self(n)),
            None => None,
        }
    }

    /// Returns the raw value.
    #[inline]
    pub const fn get(self) -> u64 {
        self.0.get() as u64
    }
}

impl fmt::Debug for Slot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Slot({})", self.0)
    }
}

impl fmt::Display for Slot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

/// Identifier of a running transaction.
///
/// Transaction ids are drawn from the same counter as timestamps but are only
/// 63 bits wide, so that [`Stamp`] can tag them with the top bit.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[repr(transparent)]
pub struct TxnId(u64);

impl TxnId {
    /// The largest valid transaction id (2^63 - 1).
    pub const MAX: Self = Self(Stamp::UNCOMMITTED_BIT - 1);
    /// Reserved id used by system records (for example in the WAL).
    pub const SYSTEM: Self = Self(0);

    /// Creates a transaction id.
    ///
    /// # Arguments
    /// * `raw` - a value below 2^63.
    ///
    /// # Returns
    /// `None` if `raw` has the top bit set.
    #[inline]
    pub const fn new(raw: u64) -> Option<Self> {
        if raw & Stamp::UNCOMMITTED_BIT == 0 {
            Some(Self(raw))
        } else {
            None
        }
    }

    /// Returns the raw value.
    #[inline]
    pub const fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Debug for TxnId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TxnId({})", self.0)
    }
}

impl fmt::Display for TxnId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

/// Version stamp stored on a row version: either a commit timestamp or the id
/// of the transaction that wrote it and has not committed yet.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct Stamp(u64);

impl Stamp {
    /// Top bit; set for uncommitted versions.
    pub const UNCOMMITTED_BIT: u64 = 1 << 63;

    /// Stamp of a committed version.
    ///
    /// # Panics
    /// Panics if `ts` has the top bit set; the timestamp counter never issues
    /// such values, so this is an invariant violation (rule C4).
    #[inline]
    pub const fn committed(ts: Ts) -> Self {
        assert!(
            ts.0 & Self::UNCOMMITTED_BIT == 0,
            "timestamp overflowed into the uncommitted bit"
        );
        Self(ts.0)
    }

    /// Stamp of a version written by a transaction that has not committed.
    #[inline]
    pub const fn uncommitted(txn: TxnId) -> Self {
        Self(txn.0 | Self::UNCOMMITTED_BIT)
    }

    /// Returns `true` if the version is committed. A single comparison.
    #[inline]
    pub const fn is_committed(self) -> bool {
        self.0 < Self::UNCOMMITTED_BIT
    }

    /// The commit timestamp, if committed.
    #[inline]
    pub const fn commit_ts(self) -> Option<Ts> {
        if self.is_committed() {
            Some(Ts(self.0))
        } else {
            None
        }
    }

    /// The writing transaction, if uncommitted.
    #[inline]
    pub const fn writer(self) -> Option<TxnId> {
        if self.is_committed() {
            None
        } else {
            Some(TxnId(self.0 & !Self::UNCOMMITTED_BIT))
        }
    }

    /// Raw encoding, for persistence.
    #[inline]
    pub const fn to_raw(self) -> u64 {
        self.0
    }

    /// Decodes a raw encoding produced by [`Stamp::to_raw`].
    #[inline]
    pub const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }
}

impl fmt::Debug for Stamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.commit_ts(), self.writer()) {
            (Some(ts), _) => write!(f, "Stamp::Committed({})", ts.0),
            (None, Some(txn)) => write!(f, "Stamp::Uncommitted({})", txn.0),
            (None, None) => unreachable!("a stamp is either committed or uncommitted"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newtype_roundtrip_and_ordering() {
        let a = RowId::new(5);
        assert_eq!(a.get(), 5);
        assert_eq!(u64::from(a), 5);
        assert_eq!(RowId::from(5u64), a);
        assert!(RowId::ZERO < a && a < RowId::MAX);
        assert_eq!(a.next(), Some(RowId::new(6)));
        assert_eq!(RowId::MAX.next(), None);
        assert_eq!(TableId::new(7).checked_add(3), Some(TableId::new(10)));
        assert_eq!(format!("{a:?} {a}"), "RowId(5) 5");
        assert_eq!(Lsn::default(), Lsn::ZERO);
        assert_eq!(format!("{:?}", PageId::new(1)), "PageId(1)");
        assert_eq!(format!("{:?}", IndexId::new(2)), "IndexId(2)");
    }

    #[test]
    fn slot_bounds() {
        assert_eq!(Slot::new(0), None);
        assert_eq!(Slot::new(1), Some(Slot::MIN));
        assert_eq!(Slot::new(u64::from(u32::MAX)), Some(Slot::MAX));
        // Not truncated to 32 bits: 2^32 + 1 is not slot 1.
        for raw in [1 << 32, (1 << 32) + 1, u64::MAX] {
            assert_eq!(Slot::new(raw), None);
        }
        let s = Slot::new(9).unwrap();
        assert_eq!(s.get(), 9);
        assert_eq!(format!("{s} {s:?}"), "9 Slot(9)");
        assert!(Slot::MIN < s && s < Slot::MAX);
    }

    #[test]
    fn txn_id_rejects_top_bit() {
        assert!(TxnId::new(Stamp::UNCOMMITTED_BIT).is_none());
        let t = TxnId::new(42).unwrap();
        assert_eq!(t.get(), 42);
        assert_eq!(format!("{t:?} {t}"), "TxnId(42) 42");
        assert_eq!(TxnId::MAX.get(), u64::MAX >> 1);
        assert_eq!(TxnId::SYSTEM.get(), 0);
    }

    #[test]
    fn stamps() {
        let c = Stamp::committed(Ts::new(10));
        assert!(c.is_committed());
        assert_eq!(c.commit_ts(), Some(Ts::new(10)));
        assert_eq!(c.writer(), None);
        let u = Stamp::uncommitted(TxnId::new(3).unwrap());
        assert!(!u.is_committed());
        assert_eq!(u.commit_ts(), None);
        assert_eq!(u.writer(), TxnId::new(3));
        assert_eq!(Stamp::from_raw(u.to_raw()), u);
        assert_eq!(
            format!("{c:?} {u:?}"),
            "Stamp::Committed(10) Stamp::Uncommitted(3)"
        );
        // The largest committed timestamp still compares below every uncommitted stamp.
        let max_ts = Stamp::committed(Ts::new(Stamp::UNCOMMITTED_BIT - 1));
        assert!(max_ts.is_committed());
    }

    #[test]
    #[should_panic(expected = "uncommitted bit")]
    fn committed_stamp_rejects_top_bit() {
        let _ = Stamp::committed(Ts::new(Stamp::UNCOMMITTED_BIT));
    }
}
