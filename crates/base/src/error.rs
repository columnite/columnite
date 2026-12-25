// SPDX-License-Identifier: AGPL-3.0-only

//! SQLSTATE codes and the error contract shared by every crate.
//!
//! Each crate defines its own error enum (rule C6) and implements [`SqlError`]
//! for it, so the protocol layer can turn any error into a PostgreSQL-style
//! error response. The SQLSTATE codes are the PostgreSQL ones wherever the
//! meaning overlaps; drivers base their retry logic on `40001` and `40P01`.

use core::fmt;

/// A five-character SQLSTATE code such as `40001`.
///
/// Stored inline as five ASCII bytes; comparisons and copies are free.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SqlState([u8; 5]);

impl SqlState {
    /// Builds a code at compile time.
    ///
    /// # Panics
    /// Panics (at compile time when used in a `const`) if a byte is not an
    /// ASCII digit or uppercase letter.
    pub const fn new(code: &[u8; 5]) -> Self {
        let mut i = 0;
        while i < 5 {
            assert!(is_code_byte(code[i]), "SQLSTATE bytes must be 0-9 or A-Z");
            i += 1;
        }
        Self(*code)
    }

    /// Parses a code from text.
    ///
    /// # Returns
    /// `None` unless `s` is exactly five ASCII digits or uppercase letters.
    ///
    /// # Complexity
    /// O(1).
    pub fn parse(s: &str) -> Option<Self> {
        let bytes: &[u8; 5] = s.as_bytes().try_into().ok()?;
        if bytes.iter().all(|&b| is_code_byte(b)) {
            Some(Self(*bytes))
        } else {
            None
        }
    }

    /// The code as a string slice.
    pub fn as_str(&self) -> &str {
        // Every constructor checks that all bytes are ASCII.
        core::str::from_utf8(&self.0).unwrap_or("XX000")
    }

    /// The two-character class, e.g. `"40"` for transaction rollback.
    pub fn class(&self) -> &str {
        &self.as_str()[..2]
    }

    /// `true` for errors a client may retry by rerunning the transaction:
    /// serialization failure (`40001`) and deadlock (`40P01`).
    pub const fn is_retryable(&self) -> bool {
        matches!(&self.0, b"40001" | b"40P01")
    }

    /// Successful completion.
    pub const SUCCESSFUL_COMPLETION: Self = Self::new(b"00000");
    /// Connection failure.
    pub const CONNECTION_FAILURE: Self = Self::new(b"08006");
    /// Protocol violation.
    pub const PROTOCOL_VIOLATION: Self = Self::new(b"08P01");
    /// Feature not supported by the Columnite dialect.
    pub const FEATURE_NOT_SUPPORTED: Self = Self::new(b"0A000");
    /// Numeric value out of range (overflow).
    pub const NUMERIC_VALUE_OUT_OF_RANGE: Self = Self::new(b"22003");
    /// Division by zero.
    pub const DIVISION_BY_ZERO: Self = Self::new(b"22012");
    /// Invalid parameter value.
    pub const INVALID_PARAMETER_VALUE: Self = Self::new(b"22023");
    /// Not-null constraint violation.
    pub const NOT_NULL_VIOLATION: Self = Self::new(b"23502");
    /// Unique constraint violation.
    pub const UNIQUE_VIOLATION: Self = Self::new(b"23505");
    /// The cursor cannot be read any more.
    pub const INVALID_CURSOR_STATE: Self = Self::new(b"24000");
    /// Invalid transaction state.
    pub const INVALID_TRANSACTION_STATE: Self = Self::new(b"25000");
    /// The transaction has failed: only a rollback is accepted.
    pub const IN_FAILED_SQL_TRANSACTION: Self = Self::new(b"25P02");
    /// There is no such savepoint.
    pub const INVALID_SAVEPOINT_SPECIFICATION: Self = Self::new(b"3B001");
    /// Serialization failure; retryable.
    pub const SERIALIZATION_FAILURE: Self = Self::new(b"40001");
    /// Deadlock detected; retryable.
    pub const DEADLOCK_DETECTED: Self = Self::new(b"40P01");
    /// Insufficient privilege.
    pub const INSUFFICIENT_PRIVILEGE: Self = Self::new(b"42501");
    /// Syntax error.
    pub const SYNTAX_ERROR: Self = Self::new(b"42601");
    /// Undefined column.
    pub const UNDEFINED_COLUMN: Self = Self::new(b"42703");
    /// Undefined table.
    pub const UNDEFINED_TABLE: Self = Self::new(b"42P01");
    /// Undefined object.
    pub const UNDEFINED_OBJECT: Self = Self::new(b"42704");
    /// Invalid name.
    pub const INVALID_NAME: Self = Self::new(b"42602");
    /// Duplicate column.
    pub const DUPLICATE_COLUMN: Self = Self::new(b"42701");
    /// Duplicate table.
    pub const DUPLICATE_TABLE: Self = Self::new(b"42P07");
    /// Wrong object type.
    pub const WRONG_OBJECT_TYPE: Self = Self::new(b"42809");
    /// Invalid table definition.
    pub const INVALID_TABLE_DEFINITION: Self = Self::new(b"42P16");
    /// Dependent objects still exist.
    pub const DEPENDENT_OBJECTS_STILL_EXIST: Self = Self::new(b"2BP01");
    /// Disk full.
    pub const DISK_FULL: Self = Self::new(b"53100");
    /// Out of memory (query exceeded its memory budget).
    pub const OUT_OF_MEMORY: Self = Self::new(b"53200");
    /// Program limit exceeded (an operation is too large).
    pub const PROGRAM_LIMIT_EXCEEDED: Self = Self::new(b"54000");
    /// Object not in prerequisite state (there is no database to open).
    pub const OBJECT_NOT_IN_PREREQUISITE_STATE: Self = Self::new(b"55000");
    /// Lock not available (lock timeout).
    pub const LOCK_NOT_AVAILABLE: Self = Self::new(b"55P03");
    /// Query canceled.
    pub const QUERY_CANCELED: Self = Self::new(b"57014");
    /// Server shutting down.
    pub const ADMIN_SHUTDOWN: Self = Self::new(b"57P01");
    /// I/O error.
    pub const IO_ERROR: Self = Self::new(b"58030");
    /// Snapshot too old.
    pub const SNAPSHOT_TOO_OLD: Self = Self::new(b"72000");
    /// Configuration file error.
    pub const CONFIG_FILE_ERROR: Self = Self::new(b"F0000");
    /// Internal error.
    pub const INTERNAL_ERROR: Self = Self::new(b"XX000");
    /// Data corrupted (checksum mismatch).
    pub const DATA_CORRUPTED: Self = Self::new(b"XX001");
}

const fn is_code_byte(b: u8) -> bool {
    b.is_ascii_digit() || b.is_ascii_uppercase()
}

impl fmt::Debug for SqlState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SqlState({})", self.as_str())
    }
}

impl fmt::Display for SqlState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Contract every crate error type fulfils.
///
/// The `Display` implementation says what happened; [`SqlError::hint`] says
/// what the user can do about it (rule C6).
pub trait SqlError: std::error::Error {
    /// The SQLSTATE code reported to clients.
    fn sqlstate(&self) -> SqlState;

    /// Optional advice for the user.
    fn hint(&self) -> Option<&str> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_format() {
        let s = SqlState::parse("40P01").unwrap();
        assert_eq!(s, SqlState::DEADLOCK_DETECTED);
        assert_eq!(s.as_str(), "40P01");
        assert_eq!(s.class(), "40");
        assert_eq!(s.to_string(), "40P01");
        assert_eq!(format!("{s:?}"), "SqlState(40P01)");
        assert!(s.is_retryable());
        assert!(SqlState::SERIALIZATION_FAILURE.is_retryable());
        assert!(!SqlState::OUT_OF_MEMORY.is_retryable());
    }

    #[test]
    fn parse_rejects_bad_input() {
        for bad in ["", "4000", "400001", "40p01", "40-01", "ÄÄÄ"] {
            assert_eq!(SqlState::parse(bad), None, "{bad}");
        }
    }

    #[test]
    #[should_panic(expected = "SQLSTATE bytes")]
    fn new_rejects_lowercase() {
        let _ = SqlState::new(b"abcde");
    }

    #[test]
    fn all_constants_are_distinct() {
        let all = [
            SqlState::SUCCESSFUL_COMPLETION,
            SqlState::CONNECTION_FAILURE,
            SqlState::PROTOCOL_VIOLATION,
            SqlState::FEATURE_NOT_SUPPORTED,
            SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
            SqlState::DIVISION_BY_ZERO,
            SqlState::INVALID_PARAMETER_VALUE,
            SqlState::NOT_NULL_VIOLATION,
            SqlState::UNIQUE_VIOLATION,
            SqlState::INVALID_CURSOR_STATE,
            SqlState::INVALID_TRANSACTION_STATE,
            SqlState::IN_FAILED_SQL_TRANSACTION,
            SqlState::INVALID_SAVEPOINT_SPECIFICATION,
            SqlState::SERIALIZATION_FAILURE,
            SqlState::DEADLOCK_DETECTED,
            SqlState::INSUFFICIENT_PRIVILEGE,
            SqlState::SYNTAX_ERROR,
            SqlState::UNDEFINED_COLUMN,
            SqlState::UNDEFINED_TABLE,
            SqlState::UNDEFINED_OBJECT,
            SqlState::INVALID_NAME,
            SqlState::DUPLICATE_COLUMN,
            SqlState::DUPLICATE_TABLE,
            SqlState::WRONG_OBJECT_TYPE,
            SqlState::INVALID_TABLE_DEFINITION,
            SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
            SqlState::DISK_FULL,
            SqlState::OUT_OF_MEMORY,
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            SqlState::LOCK_NOT_AVAILABLE,
            SqlState::QUERY_CANCELED,
            SqlState::ADMIN_SHUTDOWN,
            SqlState::IO_ERROR,
            SqlState::SNAPSHOT_TOO_OLD,
            SqlState::CONFIG_FILE_ERROR,
            SqlState::INTERNAL_ERROR,
            SqlState::DATA_CORRUPTED,
        ];
        let mut sorted = all.to_vec();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), all.len());
        for s in all {
            assert_eq!(SqlState::parse(s.as_str()), Some(s));
        }
    }

    #[test]
    fn default_hint_is_none() {
        #[derive(Debug)]
        struct E;
        impl fmt::Display for E {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("e")
            }
        }
        impl std::error::Error for E {}
        impl SqlError for E {
            fn sqlstate(&self) -> SqlState {
                SqlState::INTERNAL_ERROR
            }
        }
        assert_eq!(E.hint(), None);
        assert_eq!(E.sqlstate(), SqlState::INTERNAL_ERROR);
        assert_eq!(E.to_string(), "e");
    }
}
