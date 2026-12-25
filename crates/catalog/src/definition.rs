// SPDX-License-Identifier: AGPL-3.0-only

//! What a table, a column and an index are, with their names.

use std::collections::BTreeSet;

use columnite_base::id::{IndexId, TableId};
use columnite_hot::page::{Column, MAX_COLUMNS, MAX_VALUE};
use columnite_storage::system::MAX_INDEXES;
use columnite_storage::table::{IndexSchema, Schema};
use columnite_types::DataType;

use crate::error::CatalogError;

/// The longest name, as in PostgreSQL.
pub const MAX_NAME: usize = 63;
/// The most columns of an index, as in PostgreSQL.
pub const MAX_INDEX_COLUMNS: usize = 32;
/// Goes into the pages of the tables of users, until ALTER TABLE exists.
const PAGE_VERSION: u32 = 1;
/// Goes into the pages of the catalog: the version of its format.
const FORMAT: u32 = 1;

/// A schema: where a name is looked up.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SchemaId(pub(crate) i32);

impl SchemaId {
    /// `sys`, the catalog itself. Its tables can only be read.
    pub const SYS: Self = Self(1);
    /// `public`, everything else.
    pub const PUBLIC: Self = Self(2);

    /// The schema with a name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "sys" => Some(Self::SYS),
            "public" => Some(Self::PUBLIC),
            _ => None,
        }
    }
}

/// A column.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnDef {
    /// Its number in the table, which no other column of it ever gets.
    pub id: u16,
    /// Its name.
    pub name: String,
    /// Its type.
    pub data_type: DataType,
    /// Whether it may be null.
    pub nullable: bool,
    /// The text of the expression for a value that is not given.
    pub default: Option<String>,
}

/// An index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexDef {
    /// What it is called by everything that is stored.
    pub id: IndexId,
    /// Its tree, for [`Table`](columnite_storage::table::Table).
    pub storage: IndexId,
    /// Its name.
    pub name: String,
    /// Whether a key without nulls may be there only once.
    pub unique: bool,
    /// Whether it is that of the primary key.
    pub primary: bool,
    /// The IDs of its columns, and whether each is `DESC`.
    pub columns: Vec<(u16, bool)>,
}

/// A table as a statement sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableDef {
    /// What it is called by everything that is stored. It never changes.
    pub id: TableId,
    /// Where its rows are now.
    pub storage: TableId,
    /// Where its name is looked up.
    pub schema: SchemaId,
    /// Its name.
    pub name: String,
    /// Another one after each change of the definition that was committed. A
    /// rollback can bring a number back, so it tells nothing of a definition
    /// that the own transaction has changed.
    pub version: u32,
    /// Its columns, by rising IDs, in the order of the values of a row.
    pub columns: Vec<ColumnDef>,
    /// Its indexes, by rising IDs. A statement may use those of them that
    /// [`Table::indexes`](columnite_storage::table::Table::indexes) has too.
    pub indexes: Vec<IndexDef>,
}

impl TableDef {
    /// What storage has to know of it, and the IDs of the indexes there.
    ///
    /// # Returns
    /// `None` if an index has a column that is not there.
    #[must_use]
    pub fn storage_schema(&self) -> Option<(Schema, Vec<IndexId>)> {
        let place = |id: u16| self.columns.iter().position(|column| column.id == id);
        let index = |index: &IndexDef| {
            let columns = index.columns.iter();
            let columns = columns.map(|&(id, descending)| Some((place(id)?, descending)));
            Some(IndexSchema {
                columns: columns.collect::<Option<_>>()?,
                unique: index.unique,
            })
        };
        let schema = Schema {
            version: if self.schema == SchemaId::SYS {
                FORMAT
            } else {
                PAGE_VERSION
            },
            columns: self.columns.iter().map(ColumnDef::storage).collect(),
            indexes: self.indexes.iter().map(index).collect::<Option<_>>()?,
        };
        let ids = self.indexes.iter().map(|index| index.storage).collect();
        Some((schema, ids))
    }
}

impl ColumnDef {
    const fn storage(&self) -> Column {
        Column {
            id: self.id,
            data_type: self.data_type,
            nullable: self.nullable,
        }
    }
}

/// A column of a table that is to be created.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewColumn {
    /// Its name.
    pub name: String,
    /// Its type.
    pub data_type: DataType,
    /// Whether it may be null.
    pub nullable: bool,
    /// See [`ColumnDef::default`].
    pub default: Option<String>,
}

/// An index that is to be created.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewIndex {
    /// Its name.
    pub name: String,
    /// Whether a key without nulls may be there only once.
    pub unique: bool,
    /// Whether it is that of the primary key: only together with its table.
    pub primary: bool,
    /// The names of its columns, and whether each is `DESC`.
    pub columns: Vec<(String, bool)>,
}

/// A table that is to be created.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewTable {
    /// Where its name is looked up.
    pub schema: SchemaId,
    /// Its name.
    pub name: String,
    /// Its columns.
    pub columns: Vec<NewColumn>,
    /// The indexes that it has from the beginning.
    pub indexes: Vec<NewIndex>,
}

impl NewTable {
    /// Checks everything that needs no look at the catalog.
    ///
    /// # Returns
    /// The columns, and for each index its columns.
    pub(crate) fn check(&self) -> Result<(Vec<ColumnDef>, Vec<IndexColumns>), CatalogError> {
        writable(self.schema)?;
        check_name(&self.name)?;
        if !(1..=MAX_COLUMNS).contains(&self.columns.len()) {
            return Err(CatalogError::Limit("a table has 1 to 256 columns"));
        }
        if self.indexes.len() > MAX_INDEXES {
            return Err(CatalogError::Limit("a table has at most 16 indexes"));
        }
        let mut names = BTreeSet::new();
        let mut columns = Vec::new();
        for (id, column) in (1..).zip(&self.columns) {
            check_name(&column.name)?;
            if !names.insert(&column.name) {
                return Err(CatalogError::DuplicateColumn(column.name.clone()));
            }
            let default = column.default.clone();
            if default.as_ref().is_some_and(|text| text.len() > MAX_VALUE) {
                return Err(CatalogError::Limit("a default has at most 2048 bytes"));
            }
            columns.push(ColumnDef {
                id,
                name: column.name.clone(),
                data_type: column.data_type,
                nullable: column.nullable,
                default,
            });
        }
        let mut relations = BTreeSet::from([&self.name]);
        let mut indexes = Vec::new();
        for index in &self.indexes {
            indexes.push(index.check(&columns)?);
            if !relations.insert(&index.name) {
                return Err(CatalogError::Duplicate(index.name.clone()));
            }
        }
        if self.indexes.iter().filter(|index| index.primary).count() > 1 {
            return Err(CatalogError::Primary("a table has at most one primary key"));
        }
        Ok((columns, indexes))
    }
}

/// The columns of an index: IDs, and whether each is `DESC`.
pub(crate) type IndexColumns = Vec<(u16, bool)>;

impl NewIndex {
    /// Checks it against the columns of its table.
    pub(crate) fn check(&self, columns: &[ColumnDef]) -> Result<IndexColumns, CatalogError> {
        check_name(&self.name)?;
        if !(1..=MAX_INDEX_COLUMNS).contains(&self.columns.len()) {
            return Err(CatalogError::Limit("an index has 1 to 32 columns"));
        }
        let mut found = Vec::new();
        for (name, descending) in &self.columns {
            let column = columns.iter().find(|column| column.name == *name);
            let column = column.ok_or_else(|| CatalogError::NoColumn(name.clone()))?;
            if self.primary && column.nullable {
                return Err(CatalogError::Primary(
                    "a column of the primary key cannot be null",
                ));
            }
            found.push((column.id, *descending));
        }
        if self.primary && !self.unique {
            return Err(CatalogError::Primary("a primary key is unique"));
        }
        Ok(found)
    }
}

/// Refuses the schema of the catalog.
pub(crate) fn writable(schema: SchemaId) -> Result<(), CatalogError> {
    if schema == SchemaId::SYS {
        return Err(CatalogError::System);
    }
    Ok(())
}

fn check_name(name: &str) -> Result<(), CatalogError> {
    if name.is_empty() || name.len() > MAX_NAME || name.contains('\0') {
        return Err(CatalogError::Name(name.to_owned()));
    }
    Ok(())
}
