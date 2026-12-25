// SPDX-License-Identifier: AGPL-3.0-only

//! Errors of the pool.

use std::fmt;

use columnite_base::error::{SqlError, SqlState};
use columnite_base::id::{Lsn, PageId, Slot};
use columnite_base::memory::OutOfBudget;
use columnite_sys::SysError;
use columnite_wal::error::WalError;

use crate::page::PageError;

/// Why the pool cannot do something.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PoolError {
    /// A page in the file is damaged or of a newer format.
    Page {
        /// The page asked for.
        id: PageId,
        /// Where it should be.
        slot: Slot,
        /// What is wrong.
        error: PageError,
    },
    /// A page in the file has changes that are not in the log.
    AheadOfLog {
        /// The page.
        id: PageId,
        /// Where it is.
        slot: Slot,
        /// Its last change.
        lsn: Lsn,
    },
    /// An I/O error of the page file. After a write or an fsync the pool has
    /// stopped.
    Io {
        /// What failed.
        operation: &'static str,
        /// The error.
        cause: SysError,
    },
    /// The memory budget has no room for another page.
    OutOfMemory(OutOfBudget),
    /// An operation needs this many pages at once, more than the pool may
    /// hold.
    TooManyPins(usize),
    /// There is no page with this ID: what points to it is wrong.
    Unmapped(PageId),
    /// This page of the mapping or of the list of free pages contradicts
    /// itself or others, or is on that list by mistake.
    Mapping(PageId),
    /// The disk is full.
    Full,
    /// The file has the most pages or slots that the format allows, or the
    /// file system refuses a longer file (review 7B).
    NoMorePages,
    /// Somebody else is creating this page: start the operation again.
    InUse(PageId),
    /// The record at this position cannot be applied, to this page if the
    /// record names one.
    Redo(Lsn, Option<PageId>),
    /// The log failed.
    Log(WalError),
    /// The pool is closed or closing.
    Closed,
}

impl fmt::Display for PoolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Page { id, slot, error } => write!(
                f,
                "page {} in slot {} of pages/main.db: {error}",
                id.get(),
                slot.get()
            ),
            Self::AheadOfLog { id, slot, lsn } => write!(
                f,
                "page {} in slot {} of pages/main.db was changed at {}, after the end of the WAL",
                id.get(),
                slot.get(),
                lsn.get()
            ),
            Self::Io { operation, cause } => write!(f, "{operation} of pages/main.db: {cause}"),
            Self::OutOfMemory(e) => e.fmt(f),
            Self::TooManyPins(n) => {
                write!(f, "an operation needs {n} pages at once, more than fit")
            }
            Self::Unmapped(id) => write!(f, "page {} does not exist", id.get()),
            Self::Mapping(id) => write!(
                f,
                "the page mapping or the list of free pages is damaged at page {:#x}",
                id.get()
            ),
            Self::Full => f.write_str("no space for new pages in pages/main.db"),
            Self::NoMorePages => f.write_str("pages/main.db has the most pages that it can have"),
            Self::InUse(id) => write!(f, "page {} is being created", id.get()),
            Self::Redo(lsn, None) => write!(f, "the WAL record at {} cannot be applied", lsn.get()),
            Self::Redo(lsn, Some(id)) => write!(
                f,
                "the WAL record at {} cannot be applied to page {}",
                lsn.get(),
                id.get()
            ),
            Self::Log(e) => e.fmt(f),
            Self::Closed => f.write_str("the page pool is closed"),
        }
    }
}

impl std::error::Error for PoolError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Page { error, .. } => Some(error),
            Self::Io { cause, .. } => Some(cause),
            Self::OutOfMemory(e) => Some(e),
            Self::Log(e) => Some(e),
            _ => None,
        }
    }
}

impl SqlError for PoolError {
    fn sqlstate(&self) -> SqlState {
        match self {
            Self::Page { error, .. } => error.sqlstate(),
            Self::AheadOfLog { .. } | Self::Redo(..) | Self::Unmapped(_) | Self::Mapping(_) => {
                SqlState::DATA_CORRUPTED
            }
            // P1-D3: a file with the most pages is full too (review 7A). A
            // copy-on-write file system may refuse to overwrite a block when
            // it is full (broad review B1).
            Self::Full
            | Self::NoMorePages
            | Self::Io {
                cause: SysError::NoSpace,
                ..
            } => SqlState::DISK_FULL,
            Self::Io { .. } => SqlState::IO_ERROR,
            Self::OutOfMemory(_) | Self::TooManyPins(_) => SqlState::OUT_OF_MEMORY,
            Self::InUse(_) => SqlState::INTERNAL_ERROR,
            Self::Log(e) => e.sqlstate(),
            Self::Closed => SqlState::ADMIN_SHUTDOWN,
        }
    }

    fn hint(&self) -> Option<&str> {
        match self {
            Self::Page { error, .. } => Some(error.hint()),
            Self::AheadOfLog { .. } | Self::Redo(..) | Self::Unmapped(_) | Self::Mapping(_) => {
                Some("restore from a backup; do not delete WAL or manifest files")
            }
            // A link or mount says what to do itself (P1-A24, review 6B).
            Self::Io { cause, .. } => cause.hint().or(Some(
                "check the device and the system log, then restart the database",
            )),
            Self::Full => Some("free space on the device"),
            Self::NoMorePages => Some("move tables to another database"),
            Self::OutOfMemory(_) | Self::TooManyPins(_) => Some("raise memory.limit"),
            Self::Log(e) => e.hint(),
            Self::InUse(_) | Self::Closed => None,
        }
    }
}
