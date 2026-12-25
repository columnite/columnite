// SPDX-License-Identifier: AGPL-3.0-only

//! A table: pages of rows, the row ID tree that finds them, and indexes
//! (P1-A22).
//!
//! What a transaction reads and changes is in [`within`]. The operations here
//! are each a transaction of its own. They are answered as [`Unconfirmed`],
//! because they may be lost until the log is durable up to there.
//!
//! Those who change a table take turns, from before they read anything until
//! their group is in the log. So nothing that such an operation has read
//! changes before it writes, except that others commit or are undone. Readers
//! need no turn, and nobody waits for a transaction while it is his turn.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fmt;
use std::rc::Rc;

use columnite_base::error::{SqlError, SqlState};
use columnite_base::id::{IndexId, Lsn, PageId, RowId, TableId, Ts};
use columnite_btree::node::{MAX_KEY, entry_space};
use columnite_btree::tree::{Batch, Refused, SPLIT_PINS, Tree, TreeError, write_log};
use columnite_buffer::change::{Change, change_len};
use columnite_buffer::page::Owner;
use columnite_buffer::pool::{Permit, Pin, Pool, PoolError};
use columnite_hot::page::{
    self as hot, Column, HotPage, INIT, INSERT, MAX_COLUMNS, MAX_VALUE, RM_HOT, State,
};
use columnite_sys::Env;
use columnite_txn::manager::TxnError;
use columnite_types::key::{KeyColumn, encode, encode_row_id};
use columnite_types::{DataType, Datum};
use columnite_wal::error::WalError;
use columnite_wal::writer::Wal;

use crate::store::StoreError;
use crate::system::{MAX_INDEXES, Roots};
use crate::transaction::{Level, Transaction, TransactionError, Transactions};
use crate::turn::Turns;
use crate::versions::{self, Index, Versions};

mod clean;
mod index;
mod whole;
pub mod within;

use within::Outcome;

/// The first row of a table.
pub const FIRST_ROW: RowId = RowId::new(1);
/// Pins that every operation finds enough: two pages of rows, two leaves for
/// each index, and a split of one of them. A change has used one leaf of each
/// index since it leaves the old entries.
pub const MAX_PINS: usize = pins(MAX_INDEXES);
// The hints of `TableError` name these numbers.
const _: () = assert!(
    MAX_PINS == 43
        && columnite_buffer::page::PAGE_SIZE == 16 * 1024
        && MAX_VALUE == 2048
        && MAX_KEY - 8 == 2032
);
/// Bytes of a value of the row ID tree.
const TARGET: usize = 16;
/// What a value of the row ID tree points to: a page of rows.
const HOT: u64 = 1;

const fn pins(indexes: usize) -> usize {
    2 + 2 * indexes + SPLIT_PINS
}

/// The columns and indexes of a table. Names are the catalog's business.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Schema {
    /// Goes into new pages.
    pub version: u32,
    /// 1 to 256 columns, whose IDs rise.
    pub columns: Vec<Column>,
    /// At most 16 indexes.
    pub indexes: Vec<IndexSchema>,
}

/// The columns of an index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexSchema {
    /// Number of the column, and whether it is `DESC`.
    pub columns: Vec<(usize, bool)>,
    /// Whether a key without nulls may be there only once.
    pub unique: bool,
}

impl Schema {
    pub(crate) fn check(&self) -> Result<(), TableError> {
        if self.indexes.len() > MAX_INDEXES {
            return Err(TableError::Schema);
        }
        self.check_all()
    }

    /// [`Schema::check`], but it may have more indexes than are there.
    pub(crate) fn check_all(&self) -> Result<(), TableError> {
        let columns = self.columns.len();
        let valid =
            (1..=MAX_COLUMNS).contains(&columns) && hot::capacity(&self.columns, 0, 0).is_some();
        // A page refuses other IDs only when its record is in the log.
        let valid = valid && hot::rising(&self.columns);
        if valid && self.indexes.iter().all(|index| self.allows(index)) {
            Ok(())
        } else {
            Err(TableError::Schema)
        }
    }

    /// Whether the table can have such an index: the columns are there, and
    /// even the shortest key fits into a tree (review 10B).
    pub(crate) fn allows(&self, index: &IndexSchema) -> bool {
        let there = |&(column, _): &(usize, bool)| column < self.columns.len();
        let shortest: Vec<_> = self.columns.iter().copied().map(shortest).collect();
        !index.columns.is_empty()
            && index.columns.iter().all(there)
            && self.index_key(index, &shortest).is_ok()
    }

    /// The key of a row in an index of the schema, by its place.
    #[cfg(test)]
    pub(crate) fn key(&self, index: usize, row: &[Datum<'_>]) -> Result<Vec<u8>, TableError> {
        self.index_key(&self.indexes[index], row)
    }

    /// The key of a row in an index, without the row ID.
    pub(crate) fn index_key(
        &self,
        index: &IndexSchema,
        row: &[Datum<'_>],
    ) -> Result<Vec<u8>, TableError> {
        let column = |&(column, descending): &(usize, bool)| KeyColumn {
            data_type: self.columns[column].data_type,
            descending,
        };
        let columns: Vec<_> = index.columns.iter().map(column).collect();
        let values = index.columns.iter().map(|&(column, _)| row[column].clone());
        let values: Vec<_> = values.collect();
        let mut key = Vec::new();
        // The types were checked.
        encode(&columns, &values, &mut key).map_err(|_| TableError::Schema)?;
        if key.len() + 8 > MAX_KEY {
            return Err(TableError::TooLong);
        }
        Ok(key)
    }

    /// Checks a value.
    fn value(&self, column: usize, value: &Datum<'_>) -> Result<(), TableError> {
        let Some(c) = self.columns.get(column) else {
            return Err(TableError::Columns);
        };
        match value.data_type() {
            None if c.nullable => Ok(()),
            None => Err(TableError::Null { column }),
            Some(found) if found != c.data_type => Err(TableError::Columns),
            Some(_) if hot::variable_bytes(value) > MAX_VALUE => Err(TableError::TooLong),
            Some(_) => Ok(()),
        }
    }

    /// Checks whether a row fits into a page of its own.
    fn fits(&self, variable: usize) -> Result<(), TableError> {
        let capacity = hot::capacity(&self.columns, variable, variable);
        capacity.map(|_| ()).ok_or(TableError::TooLong)
    }
}

/// The value of a column with the shortest key.
fn shortest(column: Column) -> Datum<'static> {
    if column.nullable {
        return Datum::Null;
    }
    match column.data_type {
        DataType::Bool => Datum::Bool(false),
        DataType::Int2 => Datum::Int2(0),
        DataType::Int4 => Datum::Int4(0),
        DataType::Int8 => Datum::Int8(0),
        DataType::Float4 => Datum::Float4(0.0),
        DataType::Float8 => Datum::Float8(0.0),
        DataType::Text => Datum::Text("".into()),
        DataType::Bytea => Datum::Bytea(Vec::new().into()),
        DataType::Date => Datum::Date(0),
        DataType::Timestamp => Datum::Timestamp(0),
        DataType::TimestampTz => Datum::TimestampTz(0),
        DataType::Uuid => Datum::Uuid([0; 16]),
    }
}

/// Why an operation on a table or a database failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TableError {
    /// Something below the tables.
    Store(StoreError),
    /// This page is not what it should be.
    Damaged(PageId),
    /// The log buffer or the pool is too small for the largest operation.
    Limits,
    /// The schema is not possible, or not that of the table.
    Schema,
    /// There is no such table.
    NoTable(TableId),
    /// There is no such index for this statement or transaction.
    NoIndex(IndexId),
    /// The system root has no room for another table or index.
    TooManyTables,
    /// The table has as many indexes as it can have.
    TooManyIndexes,
    /// The number or a type of the values is wrong.
    Columns,
    /// A null where none may be.
    Null {
        /// The column.
        column: usize,
    },
    /// A value, a key or the row is too long.
    TooLong,
    /// There is a row with this key.
    Unique {
        /// The index.
        index: IndexId,
    },
    /// A page has changed although it was this operation's turn.
    Changed,
    /// The transaction.
    Transaction(TransactionError),
    /// Somebody else has changed the row since the transaction's snapshot.
    Serialization,
}

impl TableError {
    /// Whether the log had no space for a request.
    pub(crate) const fn is_disk_full(&self) -> bool {
        matches!(
            self,
            Self::Store(
                StoreError::Log(WalError::DiskFull)
                    | StoreError::Pages(PoolError::Log(WalError::DiskFull))
            )
        )
    }
}

impl fmt::Display for TableError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(e) => e.fmt(f),
            Self::Damaged(id) => write!(f, "page {} is damaged", id.get()),
            Self::Limits => f.write_str(
                "the log buffer, the memory for old versions or memory.limit is too small",
            ),
            Self::Schema => f.write_str("the schema is not possible for this table"),
            Self::NoTable(id) => write!(f, "there is no table {}", id.get()),
            Self::TooManyTables => f.write_str("there is no room for another table or index"),
            Self::NoIndex(id) => write!(f, "there is no index {}", id.get()),
            Self::TooManyIndexes => {
                write!(f, "a table has at most {MAX_INDEXES} indexes")
            }
            Self::Columns => f.write_str("the values do not fit to the columns"),
            Self::Null { column } => write!(f, "column {column} must not be null"),
            Self::TooLong => f.write_str("a value, an index key or the row is too long"),
            Self::Unique { index } => write!(f, "index {} has this key already", index.get()),
            Self::Changed => f.write_str("a page was changed out of turn"),
            Self::Transaction(e) => e.fmt(f),
            Self::Serialization => f.write_str(
                "the row or its table was changed by another transaction in the meantime",
            ),
        }
    }
}

impl std::error::Error for TableError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(e) => Some(e),
            Self::Transaction(e) => Some(e),
            _ => None,
        }
    }
}

impl SqlError for TableError {
    fn sqlstate(&self) -> SqlState {
        match self {
            Self::Store(e) => e.sqlstate(),
            Self::Damaged(_) => SqlState::DATA_CORRUPTED,
            Self::Limits => SqlState::CONFIG_FILE_ERROR,
            Self::NoTable(_) => SqlState::UNDEFINED_TABLE,
            Self::NoIndex(_) => SqlState::UNDEFINED_OBJECT,
            Self::TooManyTables | Self::TooManyIndexes | Self::TooLong => {
                SqlState::PROGRAM_LIMIT_EXCEEDED
            }
            Self::Null { .. } => SqlState::NOT_NULL_VIOLATION,
            Self::Unique { .. } => SqlState::UNIQUE_VIOLATION,
            Self::Transaction(e) => e.sqlstate(),
            Self::Serialization => SqlState::SERIALIZATION_FAILURE,
            Self::Schema | Self::Columns | Self::Changed => SqlState::INTERNAL_ERROR,
        }
    }

    fn hint(&self) -> Option<&str> {
        match self {
            Self::Store(e) => e.hint(),
            Self::Transaction(e) => e.hint(),
            Self::Serialization => Some("run the transaction again"),
            Self::Damaged(_) => Some(
                "run columnitectl check on the stopped database; restore from a backup if it finds damage",
            ),
            Self::TooLong => Some(
                "a value has at most 2048 bytes, an index key at most 2032, and a row fits into a page of 16 KiB",
            ),
            Self::Limits => Some(
                "the log buffer needs 1 MiB at least, old versions 128 KiB, and memory.limit room for the 43 pages of 16 KiB that a change may pin",
            ),
            _ => None,
        }
    }
}

impl From<StoreError> for TableError {
    fn from(e: StoreError) -> Self {
        Self::Store(e)
    }
}

impl From<TransactionError> for TableError {
    fn from(e: TransactionError) -> Self {
        match e {
            TransactionError::Store(e) => Self::Store(e),
            TransactionError::Txn(TxnError::Log(e)) => Self::Store(StoreError::Log(e)),
            e => Self::Transaction(e),
        }
    }
}

impl From<TxnError> for TableError {
    fn from(e: TxnError) -> Self {
        TransactionError::Txn(e).into()
    }
}

impl From<PoolError> for TableError {
    fn from(e: PoolError) -> Self {
        Self::Store(StoreError::Pages(e))
    }
}

impl From<TreeError> for TableError {
    fn from(e: TreeError) -> Self {
        match e {
            TreeError::Pool(e) => e.into(),
            TreeError::Damaged(id) => Self::Damaged(id),
            TreeError::TooLong => Self::TooLong,
        }
    }
}

impl From<Refused> for TableError {
    fn from(e: Refused) -> Self {
        match e {
            Refused::Restart => Self::Changed,
            Refused::Damaged(id) => Self::Damaged(id),
        }
    }
}

/// An answer that a crash may still make wrong. [`Table::confirm`] waits
/// until it cannot.
#[must_use = "nobody may be told before it is confirmed"]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unconfirmed<T> {
    value: T,
    lsn: Lsn,
}

impl<T> Unconfirmed<T> {
    /// The answer, for the next operation of the same client.
    pub const fn peek(&self) -> &T {
        &self.value
    }

    /// It is right once the log is durable up to here.
    pub const fn lsn(&self) -> Lsn {
        self.lsn
    }
}

/// A row.
pub type Row = Vec<Datum<'static>>;

/// Rows of one page.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Rows {
    /// The rows with their IDs.
    pub rows: Vec<(RowId, Row)>,
    /// Where to continue; `None` after the last page.
    pub next: Option<RowId>,
}

/// The page that gets new rows.
#[derive(Clone, Copy)]
struct Last {
    page: PageId,
    base: u64,
    count: usize,
}

/// A page of rows and what is to happen to one of them.
struct HotChange<E: Env> {
    pin: Pin<E>,
    row: RowId,
    slot: usize,
    /// The page is compacted first, in the same group.
    compact: bool,
    kind: u8,
    body: Vec<u8>,
    /// What was there before.
    change: versions::Change,
    /// Bytes on the page that undo needs (P2-A2).
    hold: usize,
}

impl<E: Env> HotChange<E> {
    /// Kinds and bodies of its records.
    fn records(&self) -> Vec<(u8, Vec<u8>)> {
        let compact = self.compact.then(|| (hot::COMPACT, Vec::new()));
        let record = (self.kind, self.body.clone());
        compact.into_iter().chain([record]).collect()
    }
}

struct Inner<E: Env> {
    pool: Pool<E>,
    wal: Wal<E>,
    transactions: Transactions<E>,
    versions: Rc<RefCell<Versions>>,
    id: TableId,
    owner: Owner,
    schema: Rc<Schema>,
    /// `None` when the table was handed over (P2-A10).
    rows: RefCell<Option<Tree<E>>>,
    /// Of its indexes, also of those that are dropped, until they are handed
    /// over. Those that are there are in the list of the versions.
    trees: RefCell<BTreeMap<IndexId, Tree<E>>>,
    turns: Turns,
    last: Cell<Option<Last>>,
    /// The task that removes index entries runs.
    cleaning: Cell<bool>,
}

/// An open table. Clones are the same table.
pub struct Table<E: Env>(Rc<Inner<E>>);

impl<E: Env> Clone for Table<E> {
    fn clone(&self) -> Self {
        Self(Rc::clone(&self.0))
    }
}

/// The page of rows that an entry of the row ID tree points to, after the ID
/// of its first row.
pub(crate) fn decode_target(key: &[u8], value: &[u8]) -> Option<(RowId, PageId)> {
    let base = u64::from_be_bytes(key.try_into().ok()?);
    let (tag, page) = value.split_first_chunk::<8>()?;
    let page = u64::from_le_bytes(page.try_into().ok()?);
    (u64::from_le_bytes(*tag) == HOT).then(|| (RowId::new(base), PageId::new(page)))
}

fn with_row_id(mut key: Vec<u8>, id: RowId) -> Vec<u8> {
    encode_row_id(id, &mut key);
    key
}

fn variable(row: &[Datum<'_>]) -> usize {
    row.iter().map(hot::variable_bytes).sum()
}

impl<E: Env + Clone + 'static> Table<E> {
    /// A table without rows, or before [`Table::find_end`].
    pub(crate) fn new(
        pool: &Pool<E>,
        wal: Wal<E>,
        transactions: &Transactions<E>,
        roots: &Roots,
        schema: Schema,
        ids: &[IndexId],
    ) -> Self {
        let owner = Owner::table(roots.table);
        let mut versions = Versions::new(transactions.queues());
        for index in roots.indexes.iter().filter(|index| !index.dropped) {
            // The caller has checked that each is there.
            let mut given = ids.iter().zip(&schema.indexes);
            if let Some((_, schema)) = given.find(|(id, _)| **id == index.id) {
                versions.add_index(Index {
                    id: index.id,
                    schema: Rc::new(schema.clone()),
                    dropped: false,
                    since: Ts::ZERO,
                });
            }
        }
        let table = Self(Rc::new(Inner {
            // The IDs were checked when the system root was read.
            rows: RefCell::new(Some(Tree::new(
                pool.clone(),
                roots.rows,
                owner.unwrap_or(Owner::SYSTEM),
            ))),
            trees: RefCell::default(),
            id: roots.table,
            owner: owner.unwrap_or(Owner::SYSTEM),
            pool: pool.clone(),
            wal,
            transactions: transactions.clone(),
            versions: Rc::new(RefCell::new(versions)),
            schema: Rc::new(schema),
            turns: Turns::default(),
            last: Cell::new(None),
            cleaning: Cell::new(false),
        }));
        // One that is dropped is handed over already.
        for index in roots.indexes.iter().filter(|index| !index.dropped) {
            table.add_tree(index.id, index.root);
        }
        table.watch();
        table
    }

    /// Notes where an index is. Its ID was checked.
    pub(crate) fn add_tree(&self, id: IndexId, root: PageId) {
        let owner = Owner::index(id).unwrap_or(Owner::SYSTEM);
        let tree = Tree::new(self.0.pool.clone(), root, owner);
        self.0.trees.borrow_mut().insert(id, tree);
    }

    /// The owners of the pages of its indexes, also of those that are dropped
    /// or being filled, until they are handed over.
    pub(crate) fn index_owners(&self) -> Vec<Owner> {
        let trees = self.0.trees.borrow();
        trees.keys().filter_map(|&id| Owner::index(id)).collect()
    }

    /// Forgets a tree that nobody can see any more, or all of them. Whoever
    /// got a permit before may still use it.
    ///
    /// # Arguments
    /// * `index` - `None` for the whole table.
    pub(crate) fn give_up(&self, index: Option<IndexId>) {
        if let Some(index) = index {
            self.0.trees.borrow_mut().remove(&index);
            return;
        }
        self.0.rows.take();
        self.0.trees.take();
        self.0.last.set(None);
        self.0.versions.borrow_mut().stale().close();
    }

    /// The tree of the row IDs.
    ///
    /// # Arguments
    /// * `_permit` - with which it is used. The pages of a tree stay until
    ///   the permits are gone with which it was found, so every permit needs
    ///   a look of its own.
    ///
    /// # Errors
    /// [`TableError::NoTable`] if it was handed over. The caller knows better
    /// what that means.
    fn rows(&self, _permit: &Permit<E>) -> Result<Tree<E>, TableError> {
        let rows = self.0.rows.borrow().clone();
        rows.ok_or(TableError::NoTable(self.0.id))
    }

    /// The tree of an index, like [`Table::rows`].
    ///
    /// # Errors
    /// [`TableError::NoIndex`] if it was handed over.
    pub(crate) fn tree(&self, _permit: &Permit<E>, id: IndexId) -> Result<Tree<E>, TableError> {
        let tree = self.0.trees.borrow().get(&id).cloned();
        tree.ok_or(TableError::NoIndex(id))
    }

    /// The ID of an index by its place, for tests.
    #[cfg(test)]
    pub(crate) fn nth(&self, place: usize) -> IndexId {
        self.0.versions.borrow().indexes()[place].id
    }

    /// Whether it has these columns, and each index that is in the list and
    /// is given has the given definition.
    pub(crate) fn has(&self, schema: &Schema, ids: &[IndexId]) -> bool {
        let own = &self.0.schema;
        let versions = self.0.versions.borrow();
        let mut given = ids.iter().zip(&schema.indexes);
        own.version == schema.version
            && own.columns == schema.columns
            && given.all(|(&id, schema)| versions.index(id).is_none_or(|i| *i.schema == *schema))
    }

    /// The indexes that are not dropped now, whoever can see them, in the
    /// order in which they were created. Changes maintain them.
    #[must_use]
    pub fn current_indexes(&self) -> Vec<(IndexId, IndexSchema)> {
        let indexes = self.0.versions.borrow().current_indexes();
        let index = |index: Index| (index.id, (*index.schema).clone());
        indexes.into_iter().map(index).collect()
    }

    /// Whether the queue of old index entries is closed.
    #[cfg(test)]
    pub(crate) fn takes_no_entries(&self) -> bool {
        let mut versions = self.0.versions.borrow_mut();
        versions
            .stale()
            .add(FIRST_ROW, vec![(IndexId::new(1), vec![1])]);
        versions.stale().is_empty()
    }

    /// See [`Versions::charges`].
    pub(crate) fn charges(&self) -> (usize, usize) {
        self.0.versions.borrow().charges()
    }

    /// Finds the last page, when the table is opened.
    pub(crate) async fn find_end(&self) -> Result<(), TableError> {
        let t = &*self.0;
        let permit = t.pool.permit(1).await?;
        let found = self.page_of(&permit, RowId::MAX).await?;
        let Some((base, pin)) = found else {
            return Ok(());
        };
        let (page, schema, count) = self.read_any(&pin, |hot, page| {
            Some((page, self.has_schema(&hot), hot.count()))
        })?;
        if !schema {
            // Pages of one table disagree: the last one is damaged, unless
            // the first one disagrees too (broad review B1).
            drop(pin);
            let first = self.page_of(&permit, FIRST_ROW).await?;
            let first = match first {
                Some((_, pin)) => self.read_any(&pin, |hot, _| Some(self.has_schema(&hot)))?,
                None => false,
            };
            return Err(if first {
                TableError::Damaged(page)
            } else {
                TableError::Schema
            });
        }
        let base = base.get();
        t.last.set(Some(Last { page, base, count }));
        Ok(())
    }

    /// Its ID, which no other table ever gets.
    #[must_use]
    pub fn id(&self) -> TableId {
        self.0.id
    }

    /// The schema that it was created or opened with. It may have other
    /// indexes since: see [`Table::indexes`].
    #[must_use]
    pub fn schema(&self) -> &Schema {
        &self.0.schema
    }

    /// Waits until an answer cannot become wrong by a crash any more.
    ///
    /// # Errors
    /// [`TableError::Store`] if the log has stopped. Nobody knows then whether
    /// a change will be there after the next opening.
    pub async fn confirm<T>(&self, answer: Unconfirmed<T>) -> Result<T, TableError> {
        let durable = self.0.wal.wait_durable(answer.lsn).await;
        durable.map_err(PoolError::Log)?;
        Ok(answer.value)
    }

    /// Reads a page of rows; `f` gets its ID too, and returns `None` if it
    /// is damaged. A page that was made for another schema is damaged too:
    /// in Phase 1 a table's schema does not change.
    fn read<T>(
        &self,
        pin: &Pin<E>,
        f: impl FnOnce(HotPage<'_>, PageId) -> Option<T>,
    ) -> Result<T, TableError> {
        self.read_any(pin, |hot, page| {
            self.has_schema(&hot).then(|| f(hot, page)).flatten()
        })
    }

    /// Whether a page has the columns of the table's schema, and its version.
    ///
    /// # Complexity
    /// O(columns).
    fn has_schema(&self, hot: &HotPage<'_>) -> bool {
        let schema = &self.0.schema;
        let columns = schema.columns.iter().enumerate();
        hot.schema_version() == schema.version
            && hot.columns() == schema.columns.len()
            && columns
                .into_iter()
                .all(|(at, &column)| hot.column(at) == Some(column))
    }

    /// [`Table::read`] without the schema.
    fn read_any<T>(
        &self,
        pin: &Pin<E>,
        f: impl FnOnce(HotPage<'_>, PageId) -> Option<T>,
    ) -> Result<T, TableError> {
        let owner = self.0.owner.raw();
        pin.read(|page| {
            let hot = HotPage::open(page).filter(|_| page.owner() == owner);
            let found = hot.and_then(|hot| f(hot, page.page_id()));
            found.ok_or(TableError::Damaged(page.page_id()))
        })?
    }

    /// Finds the page that has the slot of a row, with the ID of its first
    /// one. It may not have been used yet.
    async fn page_of(
        &self,
        permit: &Permit<E>,
        id: RowId,
    ) -> Result<Option<(RowId, Pin<E>)>, TableError> {
        let key = id.get().to_be_bytes();
        let rows = self.rows(permit)?;
        let (found, _) = rows.floor(permit, &key).await?;
        let Some((key, value)) = found else {
            return Ok(None);
        };
        let Some((base, page)) = decode_target(&key, &value) else {
            return Err(TableError::Damaged(rows.root()));
        };
        let pin = permit.page(page).await?;
        if self.read_any(&pin, |hot, _| Some(hot.base()))? != base {
            return Err(TableError::Damaged(page));
        }
        Ok(Some((base, pin)))
    }

    /// What is on the page now of a row: its slot, and its values if it is not
    /// deleted.
    fn newest(
        &self,
        pin: &Pin<E>,
        base: RowId,
        id: RowId,
    ) -> Result<(usize, Option<Row>), TableError> {
        let slot = usize::try_from(id.get() - base.get()).unwrap_or(usize::MAX);
        let row = self.read(pin, |hot, _| match hot.state(slot)? {
            Some(State::Live) => Some(Some(hot.row(slot)?)),
            _ => Some(None),
        })?;
        Ok((slot, row))
    }

    /// Does something in a transaction of its own.
    pub(crate) async fn alone<T>(
        &self,
        f: impl AsyncFnOnce(&mut Transaction<E>) -> Result<T, TableError>,
    ) -> Result<Unconfirmed<T>, TableError> {
        let mut transaction = self.0.transactions.begin(Level::ReadCommitted);
        match f(&mut transaction).await {
            Ok(value) => {
                let lsn = transaction.commit().await?.end;
                Ok(Unconfirmed { value, lsn })
            }
            Err(e) => {
                // The first error counts. This one would come again.
                let seen = transaction.rollback().await;
                let tells = matches!(
                    e,
                    TableError::Unique { .. }
                        | TableError::TooLong
                        | TableError::NoTable(_)
                        | TableError::NoIndex(_)
                        | TableError::TooManyIndexes
                        | TableError::Transaction(TransactionError::TooOld)
                );
                if let (Ok(lsn), true) = (seen, tells) {
                    self.confirm(Unconfirmed { value: (), lsn }).await?;
                }
                Err(e)
            }
        }
    }

    /// Reads a row.
    ///
    /// # Returns
    /// `None` if there is none with this ID. An update may have given it
    /// another one.
    ///
    /// # Errors
    /// [`TableError::Store`], [`TableError::Damaged`];
    /// [`TransactionError::TooOld`] if others needed the memory meanwhile.
    pub async fn get(&self, id: RowId) -> Result<Unconfirmed<Option<Row>>, TableError> {
        let read = async |t: &mut Transaction<E>| self.get_in(&t.statement()?, id).await;
        self.alone(read).await
    }

    /// Reads rows in the order of their IDs: those of one page.
    ///
    /// Each call has a snapshot of its own. A row that an update moves to the
    /// end between two calls may so be seen twice, with both IDs.
    ///
    /// # Arguments
    /// * `from` - [`FIRST_ROW`], or [`Rows::next`] of the last call.
    ///
    /// # Errors
    /// [`TableError::Store`], [`TableError::Damaged`].
    pub async fn scan(&self, from: RowId) -> Result<Unconfirmed<Rows>, TableError> {
        let read = async |t: &mut Transaction<E>| self.scan_in(&t.statement()?, from).await;
        self.alone(read).await
    }

    /// Reads entries of an index as they are: the keys of
    /// `docs/format/key.md` with the row IDs, those of one leaf, in one step.
    /// An entry tells only that a row had this key once, or that somebody is
    /// about to give it one: [`Table::scan_index_in`] finds rows.
    ///
    /// # Arguments
    /// * `index` - one that is there now, or was dropped and somebody can
    ///   still see it.
    /// * `from` - the first key, or [`Batch::next`] of the last call.
    ///
    /// # Returns
    /// The entries. There can be none although there is more to come: only
    /// [`Batch::next`] tells the end.
    ///
    /// # Errors
    /// [`TableError::NoIndex`], [`TableError::Store`],
    /// [`TableError::Damaged`].
    pub async fn index_entries(
        &self,
        index: IndexId,
        from: &[u8],
    ) -> Result<Unconfirmed<Batch>, TableError> {
        let permit = self.0.pool.permit(1).await?;
        let value = self.tree(&permit, index)?.scan(&permit, from).await?;
        let lsn = value.lsn;
        Ok(Unconfirmed { value, lsn })
    }

    /// Adds a row.
    ///
    /// # Returns
    /// Its ID.
    ///
    /// # Errors
    /// [`TableError::Columns`], [`TableError::Null`], [`TableError::TooLong`];
    /// [`TableError::Unique`], which is certain; [`TableError::Transaction`],
    /// for example after a deadlock; [`TableError::Store`],
    /// [`TableError::Damaged`]. The row is not there then.
    pub async fn insert(&self, row: &[Datum<'_>]) -> Result<Unconfirmed<RowId>, TableError> {
        let insert = async |t: &mut Transaction<E>| self.insert_in(t, row).await;
        self.alone(insert).await
    }

    /// Changes some columns of a row.
    ///
    /// # Arguments
    /// * `values` - the columns, each at most once, with their new values.
    ///
    /// # Returns
    /// The row's ID from now on: another one if the row had to move, because
    /// its page is full. `None` if there is no such row.
    ///
    /// # Errors
    /// Those of [`Table::insert`]. The row is unchanged then.
    ///
    /// # Panics
    /// If a column is there twice.
    pub async fn update(
        &self,
        id: RowId,
        values: &[(usize, Datum<'_>)],
    ) -> Result<Unconfirmed<Option<RowId>>, TableError> {
        let update = async |t: &mut Transaction<E>| {
            let statement = t.statement()?;
            let mut id = id;
            loop {
                match self.update_in(t, &statement, id, values).await? {
                    Outcome::Done(id) => return Ok(Some(id)),
                    // There is no condition that could be wrong now.
                    Outcome::Changed { id: now, .. } => id = now,
                    Outcome::Gone | Outcome::Passed => return Ok(None),
                }
            }
        };
        self.alone(update).await
    }

    /// Deletes a row.
    ///
    /// # Returns
    /// Whether there was one with this ID.
    ///
    /// # Errors
    /// [`TableError::Transaction`], [`TableError::Store`],
    /// [`TableError::Damaged`]. The row is still there then.
    pub async fn delete(&self, id: RowId) -> Result<Unconfirmed<bool>, TableError> {
        let delete = async |t: &mut Transaction<E>| {
            let statement = t.statement()?;
            let mut id = id;
            loop {
                match self.delete_in(t, &statement, id).await? {
                    Outcome::Done(_) => return Ok(true),
                    Outcome::Changed { id: now, .. } => id = now,
                    Outcome::Gone | Outcome::Passed => return Ok(false),
                }
            }
        };
        self.alone(delete).await
    }

    /// Room on a page that nobody's undo needs (P2-A2). Others may make it
    /// larger without a turn, but not smaller.
    fn available(&self, hot: &HotPage<'_>, page: PageId) -> usize {
        let held = self.0.versions.borrow().held(page);
        hot.room().saturating_sub(held)
    }

    /// Finds the slot for a new row, in a new page if necessary.
    ///
    /// # Arguments
    /// * `from` - the page that the row moves away from, which is not taken.
    async fn place(
        &self,
        permit: &Permit<E>,
        row: &[Datum<'_>],
        from: Option<PageId>,
    ) -> Result<(RowId, HotChange<E>), TableError> {
        // The last page is one of a tree too.
        self.rows(permit)?;
        let need = variable(row);
        let mut used = (0, 0);
        if let Some(last) = self.0.last.get() {
            let pin = permit.page(last.page).await?;
            let (free, room);
            (free, room, used) = self.read(&pin, |hot, page| {
                // The page that the table knows as its last one.
                let known = (hot.base().get(), hot.count()) == (last.base, last.count);
                let free = hot.count() < hot.capacity();
                known.then(|| (free, self.available(&hot, page), hot.used()))
            })?;
            if free && need <= room && from != Some(last.page) {
                return Ok(Self::insertion(last, pin, row));
            }
        }
        // As many bytes per row as there were in the last page.
        let average = (used.0 + need).div_ceil(used.1 + 1);
        let pin = self.add_page(permit, average, need).await?;
        let last = self.0.last.get().ok_or(TableError::Changed)?;
        Ok(Self::insertion(last, pin, row))
    }

    fn insertion(last: Last, pin: Pin<E>, row: &[Datum<'_>]) -> (RowId, HotChange<E>) {
        let id = RowId::new(last.base + last.count as u64);
        let change = HotChange {
            pin,
            row: id,
            slot: last.count,
            compact: false,
            kind: INSERT,
            body: hot::insert_body(last.count, row),
            change: versions::Change::Inserted,
            hold: 0,
        };
        (id, change)
    }

    /// The row of [`Table::place`] is there.
    fn used_slot(&self) {
        let last = self.0.last.get().map(|last| Last {
            count: last.count + 1,
            ..last
        });
        self.0.last.set(last);
    }

    /// Adds an empty page for the next rows, in a group of its own. If the
    /// last one is empty, it gets a new layout instead.
    ///
    /// # Arguments
    /// * `average`, `first` - see [`hot::capacity`].
    pub(crate) async fn add_page(
        &self,
        permit: &Permit<E>,
        average: usize,
        first: usize,
    ) -> Result<Pin<E>, TableError> {
        let t = &*self.0;
        let rows = self.rows(permit)?;
        let columns = &t.schema.columns;
        let capacity = hot::capacity(columns, average, first).ok_or(TableError::TooLong)?;
        let base = t.last.get().map_or(FIRST_ROW.get(), |last| {
            last.base + last.count as u64 // the IDs have no gaps
        });
        let id = RowId::new(base);
        let body = hot::init_body(t.owner, t.schema.version, id, capacity, columns);
        let bytes = change_len(body.len()).unwrap_or(0);
        if let Some(last) = t.last.get()
            && last.count == 0
        {
            let pin = permit.page(last.page).await?;
            let credit = t.pool.credit(bytes, 1).await?;
            let done = t.pool.with_write(&[&pin], credit, |w| {
                let change = Change {
                    rm: RM_HOT,
                    kind: INIT,
                    body: &body,
                };
                if !hot::accepts(change, w.page(0)) {
                    return Err(TableError::Damaged(w.page(0).page_id()));
                }
                w.change(0, RM_HOT, INIT, &body);
                Ok(())
            })?;
            done?;
            return Ok(pin);
        }
        let key = base.to_be_bytes();
        let leaf = rows.leaf_with_room(permit, &key, TARGET).await?;
        let new = permit.allocate(1).await?;
        let page = new.id(0);
        let target = [HOT.to_le_bytes(), page.get().to_le_bytes()].concat();
        let bytes = bytes + write_log(key.len(), TARGET);
        let credit = t.pool.credit_new(bytes, 1, &new).await?;
        let done = t.pool.with_new(&[&leaf], new, credit, |w| {
            let space = entry_space(key.len(), TARGET);
            let place = rows.place(w.page(0), &key, space)?;
            w.init(1, RM_HOT, INIT, &body);
            rows.write(w, 0, place, &key, &target);
            Ok::<_, TableError>(())
        })?;
        done?;
        let count = 0;
        t.last.set(Some(Last { page, base, count }));
        drop(leaf);
        Ok(permit.page(page).await?)
    }
}
