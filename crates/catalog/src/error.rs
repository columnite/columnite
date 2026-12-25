// SPDX-License-Identifier: AGPL-3.0-only

//! Why the catalog refuses something.

use std::fmt;

use columnite_base::error::{SqlError, SqlState};
use columnite_storage::table::TableError;
use columnite_storage::transaction::TransactionError;

/// Why something with a name was not done.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CatalogError {
    /// Something below the catalog.
    Storage(TableError),
    /// There is no table with this name. Nothing has happened.
    NoTable(String),
    /// There is no index with this name. Nothing has happened.
    NoIndex(String),
    /// A table or an index has this name already. If that was known only when
    /// the name was written, the transaction has failed.
    Duplicate(String),
    /// The name is of an index where that of a table is wanted, or the
    /// reverse.
    WrongKind(String),
    /// This is no name: it is empty, too long, or has a zero byte.
    Name(String),
    /// Two columns of a table have this name.
    DuplicateColumn(String),
    /// The table has no such column.
    NoColumn(String),
    /// The primary index is not possible as it is defined.
    Primary(&'static str),
    /// This index is the primary one, which goes only with its table.
    IsPrimary(String),
    /// Nobody can create or drop something in the schema `sys`.
    System,
    /// There is too much of something.
    Limit(&'static str),
    /// A row of the catalog is not what it should be, or is missing.
    Damaged(String),
}

impl CatalogError {
    /// Whether the call has found out, before it has changed anything, that
    /// there is nothing to do: the transaction has not failed by that.
    pub(crate) const fn is_nothing_to_do(&self) -> bool {
        matches!(
            self,
            Self::NoTable(_) | Self::NoIndex(_) | Self::Duplicate(_)
        )
    }

    pub(crate) fn damaged<T>(what: impl Into<String>) -> Result<T, Self> {
        Err(Self::Damaged(what.into()))
    }
}

impl fmt::Display for CatalogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Storage(e) => e.fmt(f),
            Self::NoTable(name) => write!(f, "relation \"{name}\" does not exist"),
            Self::NoIndex(name) => write!(f, "index \"{name}\" does not exist"),
            Self::Duplicate(name) => write!(f, "relation \"{name}\" already exists"),
            Self::WrongKind(name) => write!(f, "\"{name}\" is of the wrong kind"),
            Self::Name(name) => write!(f, "\"{}\" is not a valid name", name.escape_default()),
            Self::DuplicateColumn(name) => {
                write!(f, "column \"{name}\" is specified more than once")
            }
            Self::NoColumn(name) => write!(f, "column \"{name}\" does not exist"),
            Self::Primary(why) | Self::Limit(why) => f.write_str(why),
            Self::IsPrimary(name) => write!(
                f,
                "cannot drop index \"{name}\" because it is the primary key of its table"
            ),
            Self::System => f.write_str("the schema sys cannot be changed"),
            Self::Damaged(what) => write!(f, "the catalog is damaged: {what}"),
        }
    }
}

impl std::error::Error for CatalogError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Storage(e) => Some(e),
            _ => None,
        }
    }
}

impl SqlError for CatalogError {
    fn sqlstate(&self) -> SqlState {
        match self {
            Self::Storage(e) => e.sqlstate(),
            Self::NoTable(_) => SqlState::UNDEFINED_TABLE,
            Self::NoIndex(_) => SqlState::UNDEFINED_OBJECT,
            Self::Duplicate(_) => SqlState::DUPLICATE_TABLE,
            Self::WrongKind(_) => SqlState::WRONG_OBJECT_TYPE,
            Self::Name(_) => SqlState::INVALID_NAME,
            Self::DuplicateColumn(_) => SqlState::DUPLICATE_COLUMN,
            Self::NoColumn(_) => SqlState::UNDEFINED_COLUMN,
            Self::Primary(_) => SqlState::INVALID_TABLE_DEFINITION,
            Self::IsPrimary(_) => SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
            Self::System => SqlState::INSUFFICIENT_PRIVILEGE,
            Self::Limit(_) => SqlState::PROGRAM_LIMIT_EXCEEDED,
            Self::Damaged(_) => SqlState::DATA_CORRUPTED,
        }
    }

    fn hint(&self) -> Option<&str> {
        match self {
            Self::Storage(e) => e.hint(),
            Self::Name(_) => Some("a name has 1 to 63 bytes"),
            Self::IsPrimary(_) => Some("drop the table"),
            Self::Damaged(_) => Some(
                "run columnitectl check on the stopped database; restore from a backup if it finds damage",
            ),
            _ => None,
        }
    }
}

impl From<TableError> for CatalogError {
    fn from(e: TableError) -> Self {
        Self::Storage(e)
    }
}

impl From<TransactionError> for CatalogError {
    fn from(e: TransactionError) -> Self {
        Self::Storage(e.into())
    }
}
