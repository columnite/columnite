// SPDX-License-Identifier: AGPL-3.0-only

//! Why the log refuses an operation.

use std::fmt;

use columnite_base::error::{SqlError, SqlState};
use columnite_base::memory::OutOfBudget;
use columnite_sys::SysError;

use crate::record::{MAX_RECORD, RuleError};
use crate::scan::LogError;

/// Error of the write-ahead log. Cloneable, because one failure can reach
/// many waiting operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WalError {
    /// An I/O error stopped the log. Nothing is written or acknowledged any
    /// more; the database must be opened again.
    Stopped {
        /// What failed.
        operation: &'static str,
        /// The file it failed on.
        file: String,
        /// The error.
        cause: SysError,
    },
    /// The log is closed or closing.
    Closed,
    /// The disk has no room for another segment. Nothing was changed, and
    /// the operation can be tried again.
    DiskFull,
    /// The memory budget has no room for the operation's records.
    OutOfMemory(OutOfBudget),
    /// The operation asks for more log than one operation may write.
    TooLarge {
        /// Bytes of records asked for.
        bytes: usize,
        /// The most that is possible.
        limit: usize,
    },
    /// A record with a body of this many bytes is longer than
    /// [`MAX_RECORD`].
    RecordTooLong(usize),
    /// A record that the log's reader would refuse.
    InvalidRecord(RuleError),
    /// A record of resource manager 0, which is the log itself.
    ReservedManager,
    /// The log is corrupt, or of a newer format.
    Corrupt(LogError),
}

impl fmt::Display for WalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stopped {
                operation,
                file,
                cause,
            } => write!(f, "the WAL has stopped: {operation} of {file}: {cause}"),
            Self::Closed => f.write_str("the WAL is closed"),
            Self::DiskFull => f.write_str("no space left on the device for another WAL segment"),
            Self::OutOfMemory(e) => e.fmt(f),
            Self::TooLarge { bytes, limit } => write!(
                f,
                "the operation needs {bytes} bytes of WAL records, the limit is {limit}"
            ),
            Self::RecordTooLong(body) => write!(
                f,
                "a WAL record with {body} bytes of contents exceeds the limit of {MAX_RECORD}"
            ),
            Self::InvalidRecord(rule) => write!(f, "invalid WAL record: {rule}"),
            Self::ReservedManager => {
                f.write_str("resource manager 0 is reserved for the WAL itself")
            }
            Self::Corrupt(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for WalError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Stopped { cause, .. } => Some(cause),
            Self::InvalidRecord(rule) => Some(rule),
            _ => None,
        }
    }
}

impl SqlError for WalError {
    fn sqlstate(&self) -> SqlState {
        match self {
            // Also for a cause that is retryable elsewhere: this log is not.
            Self::Stopped { .. } => SqlState::IO_ERROR,
            Self::Closed => SqlState::ADMIN_SHUTDOWN,
            Self::DiskFull => SqlState::DISK_FULL,
            Self::OutOfMemory(e) => e.sqlstate(),
            Self::TooLarge { .. } => SqlState::PROGRAM_LIMIT_EXCEEDED,
            Self::RecordTooLong(_) | Self::InvalidRecord(_) | Self::ReservedManager => {
                SqlState::INTERNAL_ERROR
            }
            Self::Corrupt(e) => e.sqlstate(),
        }
    }

    fn hint(&self) -> Option<&str> {
        match self {
            Self::Stopped {
                cause: cause @ SysError::Foreign,
                ..
            } => cause.hint(),
            Self::Stopped { .. } => {
                Some("check the device and the system log, then restart the database")
            }
            Self::DiskFull => Some("free space on the device that holds wal/, then try again"),
            Self::OutOfMemory(e) => e.hint(),
            Self::Corrupt(e) => e.hint(),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::segment::SegmentError;

    #[test]
    fn codes_and_texts() {
        let budget = OutOfBudget {
            budget: "wal",
            requested: 5,
            limit: 4,
            used: 3,
        };
        let newer = LogError::Segment {
            number: 1,
            error: SegmentError::UnknownFormat(2),
        };
        let stopped = WalError::Stopped {
            operation: "fsync",
            file: "wal/1.wal".into(),
            cause: SysError::NoSpace,
        };
        for (e, code, text, hint) in [
            (stopped, "58030", "fsync of wal/1.wal", true),
            (WalError::Closed, "57P01", "closed", false),
            (WalError::DiskFull, "53100", "no space", true),
            (WalError::OutOfMemory(budget), "53200", "`wal`", true),
            (
                WalError::TooLarge { bytes: 9, limit: 8 },
                "54000",
                "9 bytes",
                false,
            ),
            (WalError::RecordTooLong(70_000), "XX000", "70000", false),
            (
                WalError::InvalidRecord(RuleError::ReservedTxn),
                "XX000",
                "transaction",
                false,
            ),
            (WalError::ReservedManager, "XX000", "manager 0", false),
            (WalError::Corrupt(newer), "0A000", "format 2", true),
        ] {
            assert_eq!(e.sqlstate().as_str(), code, "{e}");
            assert!(e.to_string().contains(text), "{e}");
            assert_eq!(e.hint().is_some(), hint, "{e}");
            let has_source = matches!(e, WalError::Stopped { .. } | WalError::InvalidRecord(_));
            assert_eq!(std::error::Error::source(&e).is_some(), has_source);
        }
        let foreign = WalError::Stopped {
            operation: "open",
            file: "wal/1.wal".into(),
            cause: SysError::Foreign,
        };
        assert_eq!(foreign.hint(), SysError::Foreign.hint());
    }
}
