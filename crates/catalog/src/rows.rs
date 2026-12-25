// SPDX-License-Identifier: AGPL-3.0-only

//! The rows of the catalog's own tables (`docs/format/catalog.md`).

use columnite_base::id::{IndexId, TableId};
use columnite_storage::table::Row;
use columnite_types::key::{KeyColumn, encode_prefix};
use columnite_types::{DataType, Datum};

use crate::definition::{
    ColumnDef, IndexColumns, IndexDef, NewColumn, NewIndex, NewTable, SchemaId, TableDef,
};
use crate::error::CatalogError;

/// `sys.relations`: a row for each table and each index.
pub const RELATIONS: TableId = TableId::new(1);
/// `sys.columns`: a row for each column of a table.
pub const COLUMNS: TableId = TableId::new(2);
/// Of `sys.relations`: by schema and name.
pub const BY_NAME: IndexId = IndexId::new(1);
/// Of `sys.relations`: by table and index.
pub const BY_ID: IndexId = IndexId::new(2);
/// Of `sys.columns`: by table and column.
pub const BY_COLUMN: IndexId = IndexId::new(3);
/// How many indexes each of the tables has, in the order of their IDs.
pub const SYSTEM: [usize; 2] = [2, 1];
/// The place of `version` in a row of `sys.relations`.
pub const VERSION: usize = 5;

/// The definitions of the two tables, which have no rows about themselves.
pub fn system_tables() -> [TableDef; 2] {
    use DataType::{Bool, Bytea, Int4, Text};
    let column = |name: &str, data_type, nullable| NewColumn {
        name: name.into(),
        data_type,
        nullable,
        default: None,
    };
    let index = |name: &str, primary, columns: [&str; 2]| NewIndex {
        name: name.into(),
        unique: true,
        primary,
        columns: columns.map(|name| (name.to_owned(), false)).to_vec(),
    };
    let relations = NewTable {
        schema: SchemaId::PUBLIC,
        name: "relations".into(),
        columns: vec![
            column("table_id", Int4, false),
            column("id", Int4, false),
            column("storage", Int4, false),
            column("schema", Int4, false),
            column("name", Text, false),
            column("version", Int4, true),
            column("is_unique", Bool, true),
            column("is_primary", Bool, true),
            column("columns", Bytea, true),
        ],
        indexes: vec![
            index("relations_name", false, ["schema", "name"]),
            index("relations_pkey", true, ["table_id", "id"]),
        ],
    };
    let columns = NewTable {
        schema: SchemaId::PUBLIC,
        name: "columns".into(),
        columns: vec![
            column("table_id", Int4, false),
            column("id", Int4, false),
            column("name", Text, false),
            column("type", Int4, false),
            column("nullable", Bool, false),
            column("default", Text, true),
        ],
        indexes: vec![index("columns_pkey", true, ["table_id", "id"])],
    };
    let ids = [
        (RELATIONS, vec![BY_NAME, BY_ID]),
        (COLUMNS, vec![BY_COLUMN]),
    ];
    let mut new = [relations, columns].into_iter().zip(ids);
    std::array::from_fn(|_| {
        let made = new.next().and_then(|(new, (id, indexes))| {
            let checked = new.check().ok()?;
            Some(define(new, checked, id, &indexes))
        });
        let mut made = made.unwrap_or_else(|| unreachable!("the definitions are right"));
        // Only `check` refuses it.
        made.schema = SchemaId::SYS;
        made
    })
}

/// The definition of a new table.
///
/// # Arguments
/// * `checked` - from [`NewTable::check`].
/// * `storage`, `indexes` - the IDs that storage gave.
pub fn define(
    new: NewTable,
    (columns, of_indexes): (Vec<ColumnDef>, Vec<IndexColumns>),
    storage: TableId,
    indexes: &[IndexId],
) -> TableDef {
    let indexes = new.indexes.into_iter().zip(of_indexes).zip(indexes);
    let indexes = indexes.map(|((new, columns), &id)| define_index(new, columns, id));
    TableDef {
        // The first storage of a table gives it its ID for good.
        id: storage,
        storage,
        schema: new.schema,
        name: new.name,
        version: 1,
        columns,
        indexes: indexes.collect(),
    }
}

/// The definition of a new index, see [`define`].
pub fn define_index(new: NewIndex, columns: IndexColumns, storage: IndexId) -> IndexDef {
    IndexDef {
        id: storage,
        storage,
        name: new.name,
        unique: new.unique,
        primary: new.primary,
        columns,
    }
}

/// A row of `sys.relations`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Relation {
    pub table: TableId,
    pub schema: SchemaId,
    pub name: String,
    pub what: What,
}

/// What the row is about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum What {
    Table { storage: TableId, version: u32 },
    Index(IndexDef),
}

fn number(id: u32) -> Datum<'static> {
    // No ID has the highest bit: it would not fit to the owner of a page.
    Datum::Int4(i32::try_from(id).unwrap_or(i32::MAX))
}

/// `version` of a table.
pub fn version(version: u32) -> Datum<'static> {
    number(version)
}

fn text(text: &str) -> Datum<'static> {
    Datum::Text(text.to_owned().into())
}

/// The row of a table.
pub fn table_row(table: &TableDef) -> Row {
    vec![
        number(table.id.get()),
        Datum::Int4(0),
        number(table.storage.get()),
        Datum::Int4(table.schema.0),
        text(&table.name),
        version(table.version),
        Datum::Null,
        Datum::Null,
        Datum::Null,
    ]
}

/// The row of an index.
pub fn index_row(table: &TableDef, index: &IndexDef) -> Row {
    let mut columns = Vec::new();
    for (id, descending) in &index.columns {
        columns.extend(id.to_le_bytes());
        columns.push(u8::from(*descending));
    }
    vec![
        number(table.id.get()),
        number(index.id.get()),
        number(index.storage.get()),
        Datum::Int4(table.schema.0),
        text(&index.name),
        Datum::Null,
        Datum::Bool(index.unique),
        Datum::Bool(index.primary),
        Datum::Bytea(columns.into()),
    ]
}

/// The row of a column.
pub fn column_row(table: TableId, column: &ColumnDef) -> Row {
    vec![
        number(table.get()),
        Datum::Int4(column.id.into()),
        text(&column.name),
        number(column.data_type.oid()),
        Datum::Bool(column.nullable),
        column.default.as_deref().map_or(Datum::Null, text),
    ]
}

fn id(number: i32) -> Option<u32> {
    u32::try_from(number).ok().filter(|&id| id > 0)
}

/// Reads a row of `sys.relations`.
pub fn relation(row: &Row) -> Result<Relation, CatalogError> {
    let read = || {
        let [
            Datum::Int4(table),
            Datum::Int4(index),
            Datum::Int4(storage),
            Datum::Int4(schema),
            Datum::Text(name),
            rest @ ..,
        ] = &row[..]
        else {
            return None;
        };
        let storage = id(*storage)?;
        let what = match (index, rest) {
            (0, [Datum::Int4(version), Datum::Null, Datum::Null, Datum::Null]) => What::Table {
                storage: TableId::new(storage),
                version: id(*version)?,
            },
            (
                index,
                [
                    Datum::Null,
                    Datum::Bool(unique),
                    Datum::Bool(primary),
                    Datum::Bytea(columns),
                ],
            ) => What::Index(IndexDef {
                id: IndexId::new(id(*index)?),
                storage: IndexId::new(storage),
                name: name.to_string(),
                unique: *unique,
                primary: *primary,
                columns: index_columns(columns)?,
            }),
            _ => return None,
        };
        Some(Relation {
            table: TableId::new(id(*table)?),
            schema: SchemaId(*schema),
            name: name.to_string(),
            what,
        })
    };
    read().map_or_else(|| CatalogError::damaged("a row of sys.relations"), Ok)
}

fn index_columns(bytes: &[u8]) -> Option<IndexColumns> {
    let columns = bytes.chunks(3).map(|column| match *column {
        [low, high, descending @ (0 | 1)] => {
            Some((u16::from_le_bytes([low, high]), descending == 1))
        }
        _ => None,
    });
    columns
        .collect::<Option<Vec<_>>>()
        .filter(|c| !c.is_empty())
}

/// Reads a row of `sys.columns`.
pub fn column(row: &Row) -> Result<(TableId, ColumnDef), CatalogError> {
    let read = || {
        let [
            Datum::Int4(table),
            Datum::Int4(number),
            Datum::Text(name),
            Datum::Int4(oid),
            Datum::Bool(nullable),
            default,
        ] = &row[..]
        else {
            return None;
        };
        let column = ColumnDef {
            id: u16::try_from(id(*number)?).ok()?,
            name: name.to_string(),
            data_type: DataType::from_oid(id(*oid)?)?,
            nullable: *nullable,
            default: match default {
                Datum::Null => None,
                Datum::Text(text) => Some(text.to_string()),
                _ => return None,
            },
        };
        Some((TableId::new(id(*table)?), column))
    };
    read().map_or_else(|| CatalogError::damaged("a row of sys.columns"), Ok)
}

/// The keys of an index that begin with some values: the first one, and the
/// first one after them.
pub fn range(values: &[Datum<'_>]) -> Result<(Vec<u8>, Vec<u8>), CatalogError> {
    let columns = values.iter().map(|value| KeyColumn {
        data_type: value.data_type().unwrap_or(DataType::Int4),
        descending: false,
    });
    let columns: Vec<_> = columns.collect();
    let mut from = Vec::new();
    let encoded = encode_prefix(&columns, values, &mut from);
    encoded.or_else(|e| CatalogError::damaged(format!("a key: {e:?}")))?;
    let mut to = from.clone();
    while to.pop_if(|byte| *byte == u8::MAX).is_some() {}
    // No key has nothing but such bytes: each begins with a mark for null.
    if let Some(last) = to.last_mut() {
        *last += 1;
    }
    Ok((from, to))
}

/// The values that name everything of a table.
pub fn of_table(table: TableId) -> [Datum<'static>; 1] {
    [number(table.get())]
}
