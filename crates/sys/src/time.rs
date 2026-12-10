// SPDX-License-Identifier: AGPL-3.0-only

//! Engine time.
//!
//! [`Instant`] counts nanoseconds since the environment started. It never
//! comes from `std::time` outside this crate (rule M2), so the simulator can
//! control it completely.

use std::fmt;
use std::ops::{Add, Sub};
use std::time::Duration;

/// A point in engine time: nanoseconds since the environment started.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Instant(u64);

impl Instant {
    /// The environment's start.
    pub const ZERO: Self = Self(0);

    /// Creates an instant `nanos` after the start.
    pub const fn from_nanos(nanos: u64) -> Self {
        Self(nanos)
    }

    /// Nanoseconds since the start.
    pub const fn as_nanos(self) -> u64 {
        self.0
    }

    /// Time elapsed from `earlier` to `self`, or zero if `earlier` is later.
    pub fn saturating_since(self, earlier: Self) -> Duration {
        Duration::from_nanos(self.0.saturating_sub(earlier.0))
    }
}

/// Converts a duration to whole nanoseconds, saturating at `u64::MAX`.
pub fn duration_nanos(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

impl Add<Duration> for Instant {
    type Output = Self;

    fn add(self, d: Duration) -> Self {
        Self(self.0.saturating_add(duration_nanos(d)))
    }
}

impl Sub for Instant {
    type Output = Duration;

    fn sub(self, other: Self) -> Duration {
        self.saturating_since(other)
    }
}

impl fmt::Debug for Instant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Instant({:?})", Duration::from_nanos(self.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arithmetic() {
        let a = Instant::from_nanos(1_000);
        let b = a + Duration::from_micros(2);
        assert_eq!(b.as_nanos(), 3_000);
        assert_eq!(b - a, Duration::from_nanos(2_000));
        assert_eq!(a - b, Duration::ZERO);
        assert_eq!(Instant::ZERO, Instant::default());
        assert_eq!(
            Instant::from_nanos(u64::MAX - 1) + Duration::MAX,
            Instant::from_nanos(u64::MAX)
        );
        assert_eq!(format!("{a:?}"), "Instant(1µs)");
        assert_eq!(duration_nanos(Duration::MAX), u64::MAX);
    }
}
