// SPDX-License-Identifier: AGPL-3.0-only

//! Errors returned by system interfaces.

use std::fmt;

use columnite_base::error::{SqlError, SqlState};

/// Error from a [`crate::Disk`], [`crate::Net`] or runtime operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SysError {
    /// The path or handle does not exist.
    NotFound,
    /// The path already exists.
    AlreadyExists,
    /// Misaligned buffer, offset or length for direct I/O, or another bad
    /// argument (`EINVAL`).
    InvalidInput(&'static str),
    /// The handle was closed or belongs to a previous incarnation of the
    /// process (after a simulated crash).
    BadHandle,
    /// The device reported an I/O error (`EIO`); after a failed `fsync` the
    /// state of unsynced data is unknown.
    Io,
    /// No space left on the device.
    NoSpace,
    /// The file would grow beyond the largest size that the file system or
    /// the process allows (`EFBIG`; review 7B).
    TooLarge,
    /// The peer closed or reset the connection.
    ConnectionReset,
    /// Nothing listens at the address.
    ConnectionRefused,
    /// Another socket already listens at the address.
    AddressInUse,
    /// A write on this stream was dropped before it completed, so an unknown
    /// prefix of its bytes may have been sent; later writes would corrupt
    /// the byte stream, so the stream refuses them.
    Poisoned,
    /// The simulated process crashed at this I/O; every later operation fails
    /// until the simulator restarts it.
    Crashed,
    /// An operating system error code not covered above.
    Os(i32),
    /// The runtime has nothing to run and nothing in flight, so the awaited
    /// future can never complete.
    Deadlock,
    /// The kernel does not provide a required facility (for example `io_uring`
    /// is disabled by sysctl or blocked by seccomp).
    Unsupported(&'static str),
    /// A path below the data directory leads through a symbolic link or into
    /// another mount (P1-A24).
    Foreign,
}

impl fmt::Display for SysError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => f.write_str("no such file or directory"),
            Self::AlreadyExists => f.write_str("file already exists"),
            Self::InvalidInput(why) => write!(f, "invalid argument: {why}"),
            Self::BadHandle => f.write_str("bad file or socket handle"),
            Self::Io => f.write_str("input/output error"),
            Self::NoSpace => f.write_str("no space left on device"),
            Self::TooLarge => f.write_str("file too large"),
            Self::ConnectionReset => f.write_str("connection reset by peer"),
            Self::ConnectionRefused => f.write_str("connection refused"),
            Self::AddressInUse => f.write_str("address already in use"),
            Self::Poisoned => f.write_str("stream is out of sync after a dropped write"),
            Self::Crashed => f.write_str("simulated crash"),
            Self::Os(code) => write!(f, "operating system error {code}"),
            Self::Deadlock => f.write_str("deadlock: no runnable task and nothing in flight"),
            Self::Unsupported(what) => write!(f, "unsupported: {what}"),
            Self::Foreign => {
                f.write_str("a symbolic link or another mount below the data directory")
            }
        }
    }
}

impl std::error::Error for SysError {}

impl SqlError for SysError {
    fn sqlstate(&self) -> SqlState {
        match self {
            Self::NoSpace | Self::TooLarge => SqlState::DISK_FULL,
            Self::ConnectionReset | Self::ConnectionRefused | Self::Poisoned => {
                SqlState::CONNECTION_FAILURE
            }
            _ => SqlState::IO_ERROR,
        }
    }

    fn hint(&self) -> Option<&str> {
        match self {
            Self::NoSpace => Some("free disk space or move the data directory"),
            Self::TooLarge => Some(
                "move tables to another database, or the data directory to a file system with larger files",
            ),
            Self::Unsupported(_) => Some(
                "Columnite needs io_uring: check the kernel.io_uring_disabled sysctl and the container seccomp profile",
            ),
            Self::Foreign => Some(
                "make wal/ and pages/ real directories on the mount of the data directory; to use another device, put the whole data directory on it",
            ),
            _ => None,
        }
    }
}

/// Result alias for this crate.
pub type Result<T, E = SysError> = std::result::Result<T, E>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_and_sqlstate() {
        let all = [
            SysError::NotFound,
            SysError::AlreadyExists,
            SysError::InvalidInput("x"),
            SysError::BadHandle,
            SysError::Io,
            SysError::NoSpace,
            SysError::TooLarge,
            SysError::ConnectionReset,
            SysError::ConnectionRefused,
            SysError::AddressInUse,
            SysError::Poisoned,
            SysError::Crashed,
            SysError::Os(5),
            SysError::Deadlock,
            SysError::Unsupported("io_uring"),
            SysError::Foreign,
        ];
        for e in &all {
            assert!(!e.to_string().is_empty());
        }
        assert_eq!(SysError::NoSpace.sqlstate(), SqlState::DISK_FULL);
        assert_eq!(SysError::TooLarge.sqlstate(), SqlState::DISK_FULL);
        assert!(SysError::TooLarge.hint().is_some());
        assert_eq!(
            SysError::ConnectionReset.sqlstate(),
            SqlState::CONNECTION_FAILURE
        );
        assert_eq!(SysError::Io.sqlstate(), SqlState::IO_ERROR);
        assert!(SysError::NoSpace.hint().is_some());
        assert!(SysError::Unsupported("x").hint().is_some());
        assert!(
            SysError::Foreign
                .hint()
                .unwrap()
                .contains("real directories")
        );
        assert!(SysError::Io.hint().is_none());
        assert_eq!(SysError::Os(5).to_string(), "operating system error 5");
    }
}
