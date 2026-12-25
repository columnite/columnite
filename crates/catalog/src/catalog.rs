// SPDX-License-Identifier: AGPL-3.0-only

//! The open catalog: which table has a name, and creating and dropping them.
//!
//! The row of a table in `sys.relations` is the head of its definition.
//! Whoever changes anything of an existing table locks it first and raises
//! its version last. So nobody can change a definition that he does not see
//! as it is now, whatever his snapshot shows.

use std::collections::BTreeMap;

use columnite_base::id::{IndexId, RowId, TableId};
use columnite_storage::database::Database;
use columnite_storage::store::Config;
use columnite_storage::table::within::Outcome;
use columnite_storage::table::{FIRST_ROW, Row, Table, TableError};
use columnite_storage::transaction::{Level, Statement, Transaction};
use columnite_sys::Env;
use columnite_types::Datum;

use crate::definition::{ColumnDef, IndexDef, NewIndex, NewTable, SchemaId, TableDef, writable};
use crate::error::CatalogError;
use crate::rows::{self, BY_COLUMN, BY_ID, BY_NAME, Relation, SYSTEM, VERSION, What};

/// An open database whose tables have names.
///
/// It must be closed with [`Catalog::close`], like a [`Database`].
pub struct Catalog<E: Env> {
    database: Database<E>,
    relations: Table<E>,
    columns: Table<E>,
    system: [TableDef; 2],
}

/// A definition with the places of its rows.
struct Found {
    table: TableDef,
    head: RowId,
    /// In the order of the definition.
    indexes: Vec<RowId>,
    columns: Vec<RowId>,
}

/// What a name is wanted for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Table,
    Index,
}

impl Kind {
    fn missing(self, name: &str) -> CatalogError {
        match self {
            Self::Table => CatalogError::NoTable(name.to_owned()),
            Self::Index => CatalogError::NoIndex(name.to_owned()),
        }
    }
}

/// A definition that nobody else can change until the transaction ends.
struct Locked<E: Env + Clone + 'static> {
    /// Sees it as it is.
    statement: Statement<E>,
    found: Found,
}

impl<E: Env + Clone + 'static> Catalog<E> {
    /// Opens a database, see [`Database::open_with`]. A new one gets an empty
    /// catalog.
    ///
    /// # Errors
    /// Those of [`Database::open_with`]: also if the database was made without a
    /// catalog. Everything is closed then.
    pub async fn open(env: E, config: Config) -> Result<Self, CatalogError> {
        let database = Database::open_with(env, config, &SYSTEM).await?;
        let system = rows::system_tables();
        match Self::open_system(&database, &system).await {
            Ok((relations, columns)) => Ok(Self {
                database,
                relations,
                columns,
                system,
            }),
            Err(e) => {
                // The first error counts.
                let _ = database.close().await;
                Err(e)
            }
        }
    }

    async fn open_system(
        database: &Database<E>,
        [relations, columns]: &[TableDef; 2],
    ) -> Result<(Table<E>, Table<E>), CatalogError> {
        let open = async |table: &TableDef| {
            let (schema, ids) = storage_schema(table)?;
            let opened = database.table(table.storage, &schema, &ids).await;
            opened.map_err(|e| not_its_schema(e, table))
        };
        Ok((open(relations).await?, open(columns).await?))
    }

    /// The database below, for transactions and their changes of rows. Its
    /// tables and indexes must be created and dropped only by the catalog.
    pub const fn database(&self) -> &Database<E> {
        &self.database
    }

    /// Closes the database, see [`Database::close`].
    ///
    /// # Errors
    /// [`CatalogError::Storage`]. Everything is closed in any case.
    pub async fn close(self) -> Result<(), CatalogError> {
        drop((self.relations, self.columns));
        Ok(self.database.close().await?)
    }

    /// Finds a table by its name, as a statement sees it.
    ///
    /// # Returns
    /// `None` if there is none with this name.
    ///
    /// # Errors
    /// [`CatalogError::WrongKind`] if it is the name of an index;
    /// [`CatalogError::Storage`]; [`CatalogError::Damaged`]. The transaction
    /// has not failed by it, except for `72000`.
    ///
    /// # Complexity
    /// O(columns and indexes of the table), and three searches.
    pub async fn table(
        &self,
        statement: &Statement<E>,
        schema: SchemaId,
        name: &str,
    ) -> Result<Option<TableDef>, CatalogError> {
        if schema == SchemaId::SYS {
            let mut tables = self.system.iter();
            return Ok(tables.find(|table| table.name == name).cloned());
        }
        let Some(relation) = self.by_name(statement, schema, name).await? else {
            return Ok(None);
        };
        if let What::Index(_) = relation.what {
            return Err(CatalogError::WrongKind(name.to_owned()));
        }
        let found = self.definition(statement, relation.table).await?;
        Ok(Some(found.table))
    }

    /// All tables of a schema that a statement sees, by rising IDs.
    ///
    /// # Errors
    /// Those of [`Catalog::table`].
    pub async fn tables(
        &self,
        statement: &Statement<E>,
        schema: SchemaId,
    ) -> Result<Vec<TableDef>, CatalogError> {
        if schema == SchemaId::SYS {
            return Ok(self.system.to_vec());
        }
        let (mut relations, mut columns) = (BTreeMap::new(), BTreeMap::new());
        for (id, row) in all(&self.relations, statement).await? {
            let relation = rows::relation(&row)?;
            let of_table: &mut Vec<_> = relations.entry(relation.table).or_default();
            of_table.push((id, relation));
        }
        for (id, row) in all(&self.columns, statement).await? {
            let (table, column) = rows::column(&row)?;
            let of_table: &mut Vec<_> = columns.entry(table).or_default();
            of_table.push((id, column));
        }
        let mut tables = Vec::new();
        for (id, relations) in relations {
            let columns = columns.remove(&id).unwrap_or_default();
            let table = assemble(id, relations, columns)?.table;
            if table.schema == schema {
                tables.push(table);
            }
        }
        if let Some((id, _)) = columns.first_key_value() {
            return CatalogError::damaged(format!("columns of table {id}, which is not there"));
        }
        Ok(tables)
    }

    /// Opens a table that a statement has found, to read or change its rows.
    ///
    /// # Errors
    /// [`CatalogError::Storage`]: why the transaction has failed meanwhile, or
    /// `72000`; [`CatalogError::Damaged`]. A damaged row that names the storage
    /// of another table with the same columns is found only by
    /// [`Catalog::check`].
    pub async fn open_table(
        &self,
        statement: &Statement<E>,
        table: &TableDef,
    ) -> Result<Table<E>, CatalogError> {
        if table.schema == SchemaId::SYS {
            let is_first = table.id == rows::RELATIONS;
            let own = if is_first {
                &self.relations
            } else {
                &self.columns
            };
            return Ok(own.clone());
        }
        let (schema, ids) = storage_schema(table)?;
        let opened = self.database.table(table.storage, &schema, &ids).await;
        opened.map_err(|e| match e {
            // It was there, or its row would not have been seen.
            TableError::NoTable(_) => statement.gone().into(),
            e => not_its_schema(e, table),
        })
    }

    /// Creates a table. Others see it when the transaction has committed.
    ///
    /// # Returns
    /// Its definition.
    ///
    /// # Errors
    /// [`CatalogError::Duplicate`]; what [`CatalogError`] says of names,
    /// columns and limits; [`CatalogError::Storage`]. The transaction has
    /// failed if anything was changed.
    pub async fn create_table(
        &self,
        transaction: &mut Transaction<E>,
        new: NewTable,
    ) -> Result<TableDef, CatalogError> {
        let checked = new.check()?;
        let mut t = transaction.several();
        let done = self.try_create_table(&mut t, new, checked).await;
        if ends(&done) {
            t.done();
        }
        done
    }

    async fn try_create_table(
        &self,
        t: &mut Transaction<E>,
        new: NewTable,
        checked: (Vec<ColumnDef>, Vec<Vec<(u16, bool)>>),
    ) -> Result<TableDef, CatalogError> {
        // Storage that is not used takes a place until it is given back.
        let statement = t.statement()?;
        let names = new.indexes.iter().map(|index| &index.name);
        for name in std::iter::once(&new.name).chain(names) {
            if self.by_name(&statement, new.schema, name).await?.is_some() {
                return Err(CatalogError::Duplicate(name.clone()));
            }
        }
        drop(statement);
        // With places instead of IDs, since storage gives those.
        let places = (1..=new.indexes.len()).filter_map(|id| u32::try_from(id).ok());
        let places: Vec<_> = places.map(IndexId::new).collect();
        let draft = rows::define(new.clone(), checked.clone(), TableId::new(1), &places);
        let (schema, _) = storage_schema(&draft)?;
        let storage = self.database.create_table_in(t, schema).await?;
        let ids: Vec<_> = storage.current_indexes().iter().map(|i| i.0).collect();
        let table = rows::define(new, checked, storage.id(), &ids);
        self.insert(t, &table.name, &rows::table_row(&table))
            .await?;
        for index in &table.indexes {
            let row = rows::index_row(&table, index);
            self.insert(t, &index.name, &row).await?;
        }
        for column in &table.columns {
            let row = rows::column_row(table.id, column);
            let inserted = self.columns.insert_in(t, &row).await;
            inserted.map_err(not_unique)?;
        }
        Ok(table)
    }

    /// Drops a table with its indexes. Waits until no other transaction that
    /// has changed something in it, or its definition, is active.
    ///
    /// # Returns
    /// Its definition before.
    ///
    /// # Errors
    /// [`CatalogError::NoTable`], which does not fail the transaction;
    /// [`CatalogError::WrongKind`]; [`CatalogError::System`];
    /// [`CatalogError::Storage`]: also `40001` in REPEATABLE READ if somebody
    /// else has changed the definition since the snapshot;
    /// [`CatalogError::Damaged`].
    pub async fn drop_table(
        &self,
        transaction: &mut Transaction<E>,
        schema: SchemaId,
        name: &str,
    ) -> Result<TableDef, CatalogError> {
        writable(schema)?;
        let mut t = transaction.several();
        let done = self.try_drop_table(&mut t, schema, name).await;
        if ends(&done) {
            t.done();
        }
        done
    }

    async fn try_drop_table(
        &self,
        t: &mut Transaction<E>,
        schema: SchemaId,
        name: &str,
    ) -> Result<TableDef, CatalogError> {
        let Locked { statement, found } = self.lock(t, schema, name, Kind::Table).await?;
        let table = self.open_table(&statement, &found.table).await?;
        // The wait can be long, and the snapshot would be in the way of
        // others, or get too old. Nobody else can change the rows.
        drop(statement);
        let dropped = self.database.drop_table_in(t, &table).await;
        dropped.map_err(|e| gone(t, e))?;
        let statement = t.statement()?;
        for &id in std::iter::once(&found.head).chain(&found.indexes) {
            done(self.relations.delete_in(t, &statement, id).await?)?;
        }
        for &id in &found.columns {
            done(self.columns.delete_in(t, &statement, id).await?)?;
        }
        Ok(found.table)
    }

    /// Creates an index on a table, see [`Database::create_index_in`]. Waits as
    /// [`Catalog::drop_table`].
    ///
    /// # Returns
    /// The definition of the table with the index, the last one of them.
    ///
    /// # Errors
    /// [`CatalogError::NoTable`] and [`CatalogError::Duplicate`], which do not
    /// fail the transaction if they are found before the filling; those of
    /// [`Catalog::drop_table`] and of [`Database::create_index_in`]; what
    /// [`CatalogError`] says of names, columns and limits. Whatever is refused
    /// once the table is locked fails the transaction, except for a duplicate.
    pub async fn create_index(
        &self,
        transaction: &mut Transaction<E>,
        schema: SchemaId,
        table: &str,
        new: NewIndex,
    ) -> Result<TableDef, CatalogError> {
        writable(schema)?;
        if new.primary {
            return Err(CatalogError::Primary(
                "a primary key can only be created with its table",
            ));
        }
        let mut t = transaction.several();
        let done = self.try_create_index(&mut t, schema, table, new).await;
        if ends(&done) {
            t.done();
        }
        done
    }

    async fn try_create_index(
        &self,
        t: &mut Transaction<E>,
        schema: SchemaId,
        name: &str,
        new: NewIndex,
    ) -> Result<TableDef, CatalogError> {
        let locked = self.lock(t, schema, name, Kind::Table).await?;
        let Locked { statement, found } = locked;
        let mut table = found.table;
        let columns = new.check(&table.columns)?;
        // Before the filling, which can last.
        let other = self.by_name(&statement, schema, &new.name).await?;
        if other.is_some() {
            return Err(CatalogError::Duplicate(new.name));
        }
        let storage = self.open_table(&statement, &table).await?;
        let index = rows::define_index(new, columns, IndexId::new(1));
        let mut index_schema = TableDef {
            indexes: vec![index.clone()],
            ..table.clone()
        };
        let (mut definition, _) = storage_schema(&index_schema)?;
        index_schema.indexes.clear();
        let Some(definition) = definition.indexes.pop() else {
            return CatalogError::damaged("an index without a definition");
        };
        // As for DROP TABLE.
        drop(statement);
        let made = self.database.create_index_in(t, &storage, definition);
        let id = made.await.map_err(|e| gone(t, e))?;
        let index = IndexDef {
            id,
            storage: id,
            ..index
        };
        let row = rows::index_row(&table, &index);
        self.insert(t, &index.name, &row).await?;
        let statement = t.statement()?;
        table.indexes.push(index);
        self.raise(t, &statement, found.head, &mut table).await?;
        Ok(table)
    }

    /// Drops an index. Waits as [`Catalog::drop_table`].
    ///
    /// # Returns
    /// The definition of its table without it.
    ///
    /// # Errors
    /// [`CatalogError::NoIndex`], which does not fail the transaction;
    /// [`CatalogError::IsPrimary`]; those of [`Catalog::drop_table`].
    pub async fn drop_index(
        &self,
        transaction: &mut Transaction<E>,
        schema: SchemaId,
        name: &str,
    ) -> Result<TableDef, CatalogError> {
        writable(schema)?;
        let mut t = transaction.several();
        let done = self.try_drop_index(&mut t, schema, name).await;
        if ends(&done) {
            t.done();
        }
        done
    }

    async fn try_drop_index(
        &self,
        t: &mut Transaction<E>,
        schema: SchemaId,
        name: &str,
    ) -> Result<TableDef, CatalogError> {
        let Locked { statement, found } = self.lock(t, schema, name, Kind::Index).await?;
        let mut table = found.table;
        let place = table.indexes.iter().position(|index| index.name == name);
        let Some(place) = place else {
            return CatalogError::damaged(format!("index {name} is of another table"));
        };
        if table.indexes[place].primary {
            return Err(CatalogError::IsPrimary(name.to_owned()));
        }
        let storage = self.open_table(&statement, &table).await?;
        let index = table.indexes.remove(place);
        // As for DROP TABLE.
        drop(statement);
        let dropped = self.database.drop_index_in(t, &storage, index.storage);
        dropped.await.map_err(|e| gone(t, e))?;
        let statement = t.statement()?;
        let row = found.indexes[place];
        done(self.relations.delete_in(t, &statement, row).await?)?;
        self.raise(t, &statement, found.head, &mut table).await?;
        Ok(table)
    }

    /// Finds what has a name and locks the definition of its table, as it is
    /// now.
    async fn lock(
        &self,
        t: &mut Transaction<E>,
        schema: SchemaId,
        name: &str,
        kind: Kind,
    ) -> Result<Locked<E>, CatalogError> {
        loop {
            let statement = t.statement()?;
            let relation = self.by_name(&statement, schema, name).await?;
            let relation = relation.ok_or_else(|| kind.missing(name))?;
            let is_table = matches!(relation.what, What::Table { .. });
            if is_table != (kind == Kind::Table) {
                return Err(CatalogError::WrongKind(name.to_owned()));
            }
            let head = self.head(&statement, relation.table).await?;
            match self.relations.lock_in(t, &statement, head).await? {
                Outcome::Done(_) => {}
                // Somebody else has changed the definition: the name may be of
                // something else now.
                Outcome::Changed { .. } | Outcome::Gone => continue,
                Outcome::Passed => return CatalogError::damaged("a lock has met itself"),
            }
            // The definition is as the first statement saw it, or the lock
            // would have told. But the wait may have been long, and other
            // names can have come since: this one has to see them.
            let statement = t.statement()?;
            let found = self.definition(&statement, relation.table).await?;
            return Ok(Locked { statement, found });
        }
    }

    /// Raises the version of a locked definition.
    async fn raise(
        &self,
        t: &mut Transaction<E>,
        statement: &Statement<E>,
        head: RowId,
        table: &mut TableDef,
    ) -> Result<(), CatalogError> {
        table.version = table.version.saturating_add(1);
        let values = [(VERSION, rows::version(table.version))];
        done(
            self.relations
                .update_in(t, statement, head, &values)
                .await?,
        )
    }

    /// Inserts a row of `sys.relations`.
    async fn insert(
        &self,
        t: &mut Transaction<E>,
        name: &str,
        row: &[Datum<'_>],
    ) -> Result<(), CatalogError> {
        match self.relations.insert_in(t, row).await {
            Ok(_) => Ok(()),
            // Somebody else has created it since the name was looked up.
            Err(TableError::Unique { index: BY_NAME }) => {
                Err(CatalogError::Duplicate(name.to_owned()))
            }
            Err(e) => Err(not_unique(e)),
        }
    }

    async fn by_name(
        &self,
        statement: &Statement<E>,
        schema: SchemaId,
        name: &str,
    ) -> Result<Option<Relation>, CatalogError> {
        let key = [Datum::Int4(schema.0), Datum::Text(name.into())];
        let mut found = search(&self.relations, statement, BY_NAME, &key).await?;
        let row = found.pop();
        if !found.is_empty() {
            return CatalogError::damaged(format!("two relations have the name {name}"));
        }
        row.map(|(_, row)| rows::relation(&row)).transpose()
    }

    /// The row of a table.
    async fn head(&self, statement: &Statement<E>, table: TableId) -> Result<RowId, CatalogError> {
        let [id] = rows::of_table(table);
        let found = search(&self.relations, statement, BY_ID, &[id, Datum::Int4(0)]).await?;
        match found[..] {
            [(id, _)] => Ok(id),
            _ => CatalogError::damaged(format!("table {table} has not one row")),
        }
    }

    /// The whole definition of a table that is there.
    async fn definition(
        &self,
        statement: &Statement<E>,
        table: TableId,
    ) -> Result<Found, CatalogError> {
        let key = rows::of_table(table);
        let mut relations = Vec::new();
        for (id, row) in search(&self.relations, statement, BY_ID, &key).await? {
            relations.push((id, rows::relation(&row)?));
        }
        let mut columns = Vec::new();
        for (id, row) in search(&self.columns, statement, BY_COLUMN, &key).await? {
            columns.push((id, rows::column(&row)?.1));
        }
        assemble(table, relations, columns)
    }

    /// Compares the catalog with what storage has, for checks. Nobody may
    /// create or drop anything meanwhile.
    ///
    /// # Errors
    /// [`CatalogError::Damaged`] with the first difference;
    /// [`CatalogError::Storage`].
    pub async fn check(&self) -> Result<(), CatalogError> {
        let mut t = self.database.begin(Level::ReadCommitted);
        let statement = t.statement()?;
        let named = self.tables(&statement, SchemaId::PUBLIC).await?;
        for table in &named {
            // Compares the columns on its pages.
            self.open_table(&statement, table).await?;
        }
        let named = named.iter().chain(&self.system).map(|table| {
            // Not a set: two names must not lead to one index.
            let indexes = table.indexes.iter().map(|index| index.storage);
            let mut indexes: Vec<_> = indexes.collect();
            indexes.sort_unstable();
            (table.storage, indexes)
        });
        let named: Vec<_> = named.collect();
        let count = named.len();
        let named: BTreeMap<_, _> = named.into_iter().collect();
        let there = self.database.tables().await?;
        let there = there.iter().map(|roots| {
            let mut indexes = roots.index_ids();
            indexes.sort_unstable();
            (roots.table, indexes)
        });
        let there: BTreeMap<_, _> = there.collect();
        if named != there || named.len() != count {
            return CatalogError::damaged(format!("{named:?} have names, {there:?} are there"));
        }
        Ok(())
    }
}

/// Whether a call has come to an end that does not fail the transaction.
const fn ends<T>(done: &Result<T, CatalogError>) -> bool {
    match done {
        Ok(_) => true,
        Err(e) => e.is_nothing_to_do(),
    }
}

/// What a change of a row of a locked definition has led to.
fn done(outcome: Outcome) -> Result<(), CatalogError> {
    match outcome {
        Outcome::Done(_) => Ok(()),
        other => CatalogError::damaged(format!("a locked row: {other:?}")),
    }
}

/// The error of a call that has not found a table or an index that is locked.
fn gone<E: Env + Clone + 'static>(t: &mut Transaction<E>, e: TableError) -> CatalogError {
    match e {
        TableError::NoTable(_) | TableError::NoIndex(_) => match t.statement() {
            Ok(statement) => statement.gone().into(),
            Err(e) => e.into(),
        },
        e => e.into(),
    }
}

/// Only names can be there twice.
fn not_unique(e: TableError) -> CatalogError {
    match e {
        TableError::Unique { index } => {
            CatalogError::Damaged(format!("index {index} has an ID already"))
        }
        e => e.into(),
    }
}

fn not_its_schema(e: TableError, table: &TableDef) -> CatalogError {
    match e {
        TableError::Schema => CatalogError::Damaged(format!(
            "table {} has other columns or indexes than its definition",
            table.id
        )),
        e => e.into(),
    }
}

fn storage_schema(
    table: &TableDef,
) -> Result<(columnite_storage::table::Schema, Vec<IndexId>), CatalogError> {
    let schema = table.storage_schema();
    schema.map_or_else(
        || CatalogError::damaged(format!("an index of table {} has no such column", table.id)),
        Ok,
    )
}

/// Makes a definition from its rows.
fn assemble(
    id: TableId,
    relations: Vec<(RowId, Relation)>,
    mut columns: Vec<(RowId, ColumnDef)>,
) -> Result<Found, CatalogError> {
    let (mut head, mut indexes) = (None, Vec::new());
    let mut schemas = relations.iter().map(|(_, relation)| relation.schema);
    let first = schemas.next();
    if schemas.any(|schema| Some(schema) != first) {
        return CatalogError::damaged(format!("table {id} is in two schemas"));
    }
    for (row, relation) in relations {
        match relation.what {
            What::Table { storage, version } if head.is_none() => {
                head = Some((row, relation.schema, relation.name, storage, version));
            }
            What::Table { .. } => {
                return CatalogError::damaged(format!("table {id} has two rows"));
            }
            What::Index(index) => indexes.push((row, index)),
        }
    }
    let Some((head, schema, name, storage, version)) = head else {
        return CatalogError::damaged(format!("table {id} has no row"));
    };
    if columns.is_empty() {
        return CatalogError::damaged(format!("table {id} has no columns"));
    }
    indexes.sort_by_key(|(_, index)| index.id);
    columns.sort_by_key(|(_, column)| column.id);
    let (index_rows, indexes) = indexes.into_iter().unzip();
    let (column_rows, columns) = columns.into_iter().unzip();
    Ok(Found {
        table: TableDef {
            id,
            storage,
            schema,
            name,
            version,
            columns,
            indexes,
        },
        head,
        indexes: index_rows,
        columns: column_rows,
    })
}

/// The rows whose keys begin with some values.
async fn search<E: Env + Clone + 'static>(
    table: &Table<E>,
    statement: &Statement<E>,
    index: IndexId,
    values: &[Datum<'_>],
) -> Result<Vec<(RowId, Row)>, CatalogError> {
    let (from, to) = rows::range(values)?;
    let (mut found, mut next) = (Vec::new(), Some(from));
    while let Some(from) = next {
        let part = table.scan_index_in(statement, index, &from, Some(&to));
        let part = part.await?;
        found.extend(part.rows);
        next = part.next;
    }
    Ok(found)
}

async fn all<E: Env + Clone + 'static>(
    table: &Table<E>,
    statement: &Statement<E>,
) -> Result<Vec<(RowId, Row)>, CatalogError> {
    let (mut found, mut next) = (Vec::new(), Some(FIRST_ROW));
    while let Some(from) = next {
        let part = table.scan_in(statement, from).await?;
        found.extend(part.rows);
        next = part.next;
    }
    Ok(found)
}

#[cfg(test)]
mod tests;
