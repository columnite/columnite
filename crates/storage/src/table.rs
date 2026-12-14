// SPDX-License-Identifier: AGPL-3.0-only

//! A table: pages of rows, the row ID tree that finds them, and indexes
//! (P1-A22).
//!
//! There are no transactions yet. Every operation is one atomic group. It is
//! answered as [`Unconfirmed`], because it may be lost until the log is
//! durable up to there.
//!
//! Those who change a table take turns, from before they read anything until
//! their group is in the log, but not until it is durable. So nothing that
//! such an operation has read changes before it writes, and a commit still
//! serves many operations. Readers need no turn.

use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::Rc;

use columnite_base::error::{SqlError, SqlState};
use columnite_base::id::{Lsn, PageId, RowId, TableId};
use columnite_btree::node::{MAX_KEY, entry_space};
use columnite_btree::tree::{Batch, Refused, SPLIT_PINS, Tree, TreeError, write_log};
use columnite_buffer::change::{Change, change_len};
use columnite_buffer::page::Owner;
use columnite_buffer::pool::{Permit, Pin, Pool, PoolError};
use columnite_hot::page::{
    self as hot, COMPACT, Column, DELETE, HotPage, INIT, INSERT, MAX_COLUMNS, MAX_VALUE, RM_HOT,
    State, UPDATE,
};
use columnite_sys::Env;
use columnite_types::key::{KeyColumn, encode, encode_row_id};
use columnite_types::{DataType, Datum};
use columnite_wal::writer::Wal;

use crate::check::Bits;
use crate::store::StoreError;
use crate::system::{MAX_INDEXES, Roots};
use crate::turn::Turns;

/// The first row of a table.
pub const FIRST_ROW: RowId = RowId::new(1);
/// Pins of the largest operation: two pages of rows, two leaves for each
/// index, and a split of one of them.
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
    /// 1 to 256 columns.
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
        let columns = self.columns.len();
        let index = |index: &IndexSchema| {
            !index.columns.is_empty() && index.columns.iter().all(|&(column, _)| column < columns)
        };
        let valid = (1..=MAX_COLUMNS).contains(&columns)
            && self.indexes.len() <= MAX_INDEXES
            && self.indexes.iter().all(index)
            && hot::capacity(&self.columns, 0, 0).is_some();
        // Even the shortest key of each index fits into a tree (review 10B).
        let shortest: Vec<_> = self.columns.iter().copied().map(shortest).collect();
        let fit = |index| self.key(index, &shortest).is_ok();
        if valid && (0..self.indexes.len()).all(fit) {
            Ok(())
        } else {
            Err(TableError::Schema)
        }
    }

    /// The key of a row in an index, without the row ID.
    pub(crate) fn key(&self, index: usize, row: &[Datum<'_>]) -> Result<Vec<u8>, TableError> {
        let index = &self.indexes[index];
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
    /// The system root has no room for another table.
    TooManyTables,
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
        /// Number of the index.
        index: usize,
    },
    /// A page has changed although it was this operation's turn.
    Changed,
}

impl fmt::Display for TableError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(e) => e.fmt(f),
            Self::Damaged(id) => write!(f, "page {} is damaged", id.get()),
            Self::Limits => f.write_str("log_buffer or memory_limit is too small"),
            Self::Schema => f.write_str("the schema is not possible for this table"),
            Self::NoTable(id) => write!(f, "there is no table {}", id.get()),
            Self::TooManyTables => f.write_str("there is no room for another table"),
            Self::Columns => f.write_str("the values do not fit to the columns"),
            Self::Null { column } => write!(f, "column {column} must not be null"),
            Self::TooLong => f.write_str("a value, an index key or the row is too long"),
            Self::Unique { index } => write!(f, "index {index} has this key already"),
            Self::Changed => f.write_str("a page was changed out of turn"),
        }
    }
}

impl std::error::Error for TableError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(e) => Some(e),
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
            Self::TooManyTables | Self::TooLong => SqlState::PROGRAM_LIMIT_EXCEEDED,
            Self::Null { .. } => SqlState::NOT_NULL_VIOLATION,
            Self::Unique { .. } => SqlState::UNIQUE_VIOLATION,
            Self::Schema | Self::Columns | Self::Changed => SqlState::INTERNAL_ERROR,
        }
    }

    fn hint(&self) -> Option<&str> {
        match self {
            Self::Store(e) => e.hint(),
            Self::Damaged(_) => Some(
                "run columnitectl check on the stopped database; restore from a backup if it finds damage",
            ),
            Self::TooLong => Some(
                "a value has at most 2048 bytes, an index key at most 2032, and a row fits into a page of 16 KiB",
            ),
            Self::Limits => Some(
                "log_buffer needs 1 MiB at least, and memory_limit room for the 43 pages of 16 KiB that a change may pin",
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

/// A page of rows and what is to happen to it.
struct HotChange<E: Env> {
    pin: Pin<E>,
    records: Vec<(u8, Vec<u8>)>,
}

/// What is to happen to an index.
struct Edit {
    index: usize,
    old: Option<Vec<u8>>,
    new: Option<Vec<u8>>,
}

struct Inner<E: Env> {
    pool: Pool<E>,
    wal: Wal<E>,
    owner: Owner,
    schema: Schema,
    rows: Tree<E>,
    indexes: Vec<Tree<E>>,
    turns: Turns,
    last: Cell<Option<Last>>,
    /// Pages of rows whose whole format was checked since the table was
    /// opened (review 10B).
    checked: RefCell<Bits>,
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
    pub(crate) fn new(pool: &Pool<E>, wal: Wal<E>, roots: &Roots, schema: Schema) -> Self {
        let tree = |root, owner: Option<Owner>| {
            // The IDs were checked when the system root was read.
            Tree::new(pool.clone(), root, owner.unwrap_or(Owner::SYSTEM))
        };
        let owner = Owner::table(roots.table);
        let indexes = roots.indexes.iter();
        Self(Rc::new(Inner {
            rows: tree(roots.rows, owner),
            indexes: indexes
                .map(|&(id, root)| tree(root, Owner::index(id)))
                .collect(),
            owner: owner.unwrap_or(Owner::SYSTEM),
            pool: pool.clone(),
            wal,
            schema,
            turns: Turns::default(),
            last: Cell::new(None),
            checked: RefCell::default(),
        }))
    }

    /// Finds the last page, when the table is opened.
    pub(crate) async fn find_end(&self) -> Result<(), TableError> {
        let t = &*self.0;
        let permit = t.pool.permit(1).await?;
        let (found, _) = self.page_of(&permit, RowId::MAX).await?;
        let Some((base, pin)) = found else {
            return Ok(());
        };
        let (page, schema, count) = self.read_any(&pin, |hot, page| {
            Some((page, self.has_schema(&hot), hot.count()))
        })?;
        if !schema {
            return Err(TableError::Schema);
        }
        let base = base.get();
        t.last.set(Some(Last { page, base, count }));
        Ok(())
    }

    /// Its schema.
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

    /// Checks the whole format of a page before its first update in this
    /// process (review 10B).
    ///
    /// An update writes a value that is not longer than the old one in its
    /// place. On a damaged page whose values share bytes that would change
    /// another row, which nothing could find after the next compaction. A
    /// page that passed stays whole: what this process writes keeps it so,
    /// and what it reads back from disk is what it wrote.
    ///
    /// # Returns
    /// `None` if the page is damaged.
    ///
    /// # Complexity
    /// O(n log n) for n values, once per page; O(1) after that.
    fn whole(&self, hot: &HotPage<'_>, page: PageId) -> Option<()> {
        if !self.0.checked.borrow().contains(page.get()) {
            hot.problem().is_none().then_some(())?;
            self.0.checked.borrow_mut().insert(page.get());
        }
        Some(())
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
    ) -> Result<(Option<(RowId, Pin<E>)>, Lsn), TableError> {
        let key = id.get().to_be_bytes();
        let (found, lsn) = self.0.rows.floor(permit, &key).await?;
        let Some((key, value)) = found else {
            return Ok((None, lsn));
        };
        let Some((base, page)) = decode_target(&key, &value) else {
            return Err(TableError::Damaged(self.0.rows.root()));
        };
        let pin = permit.page(page).await?;
        if self.read_any(&pin, |hot, _| Some(hot.base()))? != base {
            return Err(TableError::Damaged(page));
        }
        let lsn = lsn.max(pin.read(|page| page.page_lsn())?);
        Ok((Some((base, pin)), lsn))
    }

    /// Finds a row that is not deleted: its page, its slot and its values.
    async fn find(
        &self,
        permit: &Permit<E>,
        id: RowId,
    ) -> Result<(Option<(Pin<E>, usize, Row)>, Lsn), TableError> {
        let (found, lsn) = self.page_of(permit, id).await?;
        let Some((base, pin)) = found else {
            return Ok((None, lsn));
        };
        let slot = usize::try_from(id.get() - base.get()).unwrap_or(usize::MAX);
        let row = self.read(&pin, |hot, _| match hot.state(slot)? {
            Some(State::Live) => Some(Some(hot.row(slot)?)),
            _ => Some(None),
        })?;
        Ok((row.map(|row| (pin, slot, row)), lsn))
    }

    /// Reads a row.
    ///
    /// # Returns
    /// `None` if there is none with this ID. An update may have given it
    /// another one.
    ///
    /// # Errors
    /// [`TableError::Store`], [`TableError::Damaged`].
    pub async fn get(&self, id: RowId) -> Result<Unconfirmed<Option<Row>>, TableError> {
        let permit = self.0.pool.permit(1).await?;
        let (found, lsn) = self.find(&permit, id).await?;
        let value = found.map(|(.., row)| row);
        Ok(Unconfirmed { value, lsn })
    }

    /// Reads rows in the order of their IDs: those of one page, in one step.
    ///
    /// Between two calls rows change. One that an update moves to the end may
    /// so be seen twice, with both IDs.
    ///
    /// # Arguments
    /// * `from` - [`FIRST_ROW`], or [`Rows::next`] of the last call.
    ///
    /// # Errors
    /// [`TableError::Store`], [`TableError::Damaged`].
    pub async fn scan(&self, from: RowId) -> Result<Unconfirmed<Rows>, TableError> {
        let permit = self.0.pool.permit(1).await?;
        let from = from.max(FIRST_ROW);
        let mut before = None;
        loop {
            let (found, lsn) = self.page_of(&permit, from).await?;
            let Some((base, pin)) = found else {
                let value = Rows::default();
                return Ok(Unconfirmed { value, lsn });
            };
            let (value, page) = self.rows_from(&pin, base, from)?;
            if value.next != Some(from) {
                return Ok(Unconfirmed { value, lsn });
            }
            // The next page was added after the search, so now it is found.
            if before.replace(page) == Some(page) {
                return Err(TableError::Damaged(page));
            }
        }
    }

    /// Reads the rows of a page, as [`Table::scan`] returns them.
    fn rows_from(
        &self,
        pin: &Pin<E>,
        base: RowId,
        from: RowId,
    ) -> Result<(Rows, PageId), TableError> {
        let last = self.0.last.get().map(|last| last.page);
        self.read(pin, |hot, page| {
            let first = usize::try_from(from.get() - base.get()).ok()?;
            let id = |slot: usize| RowId::new(base.get() + slot as u64);
            let mut rows = Vec::new();
            for slot in first..hot.count() {
                if hot.state(slot)? == Some(State::Live) {
                    rows.push((id(slot), hot.row(slot)?));
                }
            }
            let next = (last != Some(page)).then(|| id(hot.count()).max(from));
            Some((Rows { rows, next }, page))
        })
    }

    /// Reads entries of an index: the keys of `docs/format/key.md` with the
    /// row IDs, those of one leaf, in one step.
    ///
    /// # Arguments
    /// * `index` - its number in the schema.
    /// * `from` - the first key, or [`Batch::next`] of the last call.
    ///
    /// # Returns
    /// The entries. There can be none although there is more to come: only
    /// [`Batch::next`] tells the end.
    ///
    /// # Errors
    /// [`TableError::Store`], [`TableError::Damaged`].
    ///
    /// # Panics
    /// If there is no such index.
    pub async fn scan_index(
        &self,
        index: usize,
        from: &[u8],
    ) -> Result<Unconfirmed<Batch>, TableError> {
        let permit = self.0.pool.permit(1).await?;
        let value = self.0.indexes[index].scan(&permit, from).await?;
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
    /// [`TableError::Unique`], which is certain; [`TableError::Store`],
    /// [`TableError::Damaged`]. The row is not there then.
    pub async fn insert(&self, row: &[Datum<'_>]) -> Result<Unconfirmed<RowId>, TableError> {
        let t = &*self.0;
        if row.len() != t.schema.columns.len() {
            return Err(TableError::Columns);
        }
        for (column, value) in row.iter().enumerate() {
            t.schema.value(column, value)?;
        }
        t.schema.fits(variable(row))?;
        let indexes = 0..t.indexes.len();
        let keys = indexes.map(|index| t.schema.key(index, row));
        let keys = keys.collect::<Result<Vec<_>, _>>()?;

        let turn = t.turns.take().await;
        let permit = t.pool.permit(pins(t.indexes.len())).await?;
        for (index, key) in keys.iter().enumerate() {
            if let Some(lsn) = self.conflict(&permit, index, row, key).await? {
                drop((permit, turn));
                return self.refuse(index, lsn).await;
            }
        }
        let (id, change) = self.place(&permit, row).await?;
        let edits = keys.into_iter().enumerate().map(|(index, key)| Edit {
            index,
            old: None,
            new: Some(with_row_id(key, id)),
        });
        let lsn = self.commit(&permit, vec![change], edits.collect()).await?;
        self.used_slot();
        Ok(Unconfirmed { value: id, lsn })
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
        let t = &*self.0;
        for (at, (column, value)) in values.iter().enumerate() {
            t.schema.value(*column, value)?;
            let twice = values[..at].iter().any(|(other, _)| other == column);
            assert!(!twice, "column {column} is updated twice");
        }
        let turn = t.turns.take().await;
        let permit = t.pool.permit(pins(t.indexes.len())).await?;
        let (found, lsn) = self.find(&permit, id).await?;
        let Some((pin, slot, old)) = found else {
            return Ok(Unconfirmed { value: None, lsn });
        };
        let mut new: Vec<Datum<'_>> = old.clone();
        for (column, value) in values {
            new[*column] = value.clone();
        }
        t.schema.fits(variable(&new))?;
        let mut keys = Vec::new();
        for index in 0..t.indexes.len() {
            let before = t.schema.key(index, &old)?;
            let after = t.schema.key(index, &new)?;
            // The keys count, not the values: 0.0 and -0.0 have the same.
            // The refusal rests on the row as it was read too, which may come
            // from a group that is not durable yet (broad review A1).
            if before != after
                && let Some(conflict) = self.conflict(&permit, index, &new, &after).await?
            {
                drop((pin, permit, turn));
                return self.refuse(index, lsn.max(conflict)).await;
            }
            keys.push((before, after));
        }
        let (need, gap, room) = self.read(&pin, |hot, page| {
            self.whole(&hot, page)?;
            Some((hot.update_space(slot, values)?, hot.gap(), hot.room()))
        })?;
        let mut records = Vec::new();
        let (new_id, hot) = if need <= room {
            if need > gap {
                records.push((COMPACT, Vec::new()));
            }
            records.push((UPDATE, hot::update_body(slot, values)));
            (id, vec![HotChange { pin, records }])
        } else {
            // It needs more in a page where it is not yet, so it cannot get
            // into the same one again.
            let (new_id, change) = self.place(&permit, &new).await?;
            records.push((DELETE, hot::delete_body(slot).to_vec()));
            (new_id, vec![HotChange { pin, records }, change])
        };
        let edits = keys.into_iter().enumerate();
        let edits = edits.filter(|(_, (before, after))| new_id != id || before != after);
        let edits = edits.map(|(index, (before, after))| Edit {
            index,
            old: Some(with_row_id(before, id)),
            new: Some(with_row_id(after, new_id)),
        });
        let lsn = self.commit(&permit, hot, edits.collect()).await?;
        if new_id != id {
            self.used_slot();
        }
        let value = Some(new_id);
        Ok(Unconfirmed { value, lsn })
    }

    /// Deletes a row.
    ///
    /// # Returns
    /// Whether there was one with this ID.
    ///
    /// # Errors
    /// [`TableError::Store`], [`TableError::Damaged`]. The row is still there
    /// then.
    pub async fn delete(&self, id: RowId) -> Result<Unconfirmed<bool>, TableError> {
        let t = &*self.0;
        let _turn = t.turns.take().await;
        let permit = t.pool.permit(pins(t.indexes.len())).await?;
        let (found, lsn) = self.find(&permit, id).await?;
        let Some((pin, slot, row)) = found else {
            return Ok(Unconfirmed { value: false, lsn });
        };
        let mut edits = Vec::new();
        for index in 0..t.indexes.len() {
            edits.push(Edit {
                index,
                old: Some(with_row_id(t.schema.key(index, &row)?, id)),
                new: None,
            });
        }
        let records = vec![(DELETE, hot::delete_body(slot).to_vec())];
        let hot = vec![HotChange { pin, records }];
        let lsn = self.commit(&permit, hot, edits).await?;
        Ok(Unconfirmed { value: true, lsn })
    }

    /// Looks whether a unique index has a key already.
    ///
    /// # Returns
    /// Where the log has to be durable before that is certain.
    async fn conflict(
        &self,
        permit: &Permit<E>,
        index: usize,
        row: &[Datum<'_>],
        key: &[u8],
    ) -> Result<Option<Lsn>, TableError> {
        let schema = &self.0.schema.indexes[index];
        if !schema.unique || schema.columns.iter().any(|&(c, _)| row[c].is_null()) {
            return Ok(None);
        }
        // No key is the beginning of another one.
        let (found, lsn) = self.0.indexes[index].ceiling(permit, key).await?;
        Ok(found
            .is_some_and(|(found, _)| found.starts_with(key))
            .then_some(lsn))
    }

    /// Reports a key that is there already, when that is certain.
    async fn refuse<T>(&self, index: usize, lsn: Lsn) -> Result<T, TableError> {
        self.confirm(Unconfirmed { value: (), lsn }).await?;
        Err(TableError::Unique { index })
    }

    /// Finds the slot for a new row, in a new page if necessary.
    async fn place(
        &self,
        permit: &Permit<E>,
        row: &[Datum<'_>],
    ) -> Result<(RowId, HotChange<E>), TableError> {
        let need = variable(row);
        let mut used = (0, 0);
        if let Some(last) = self.0.last.get() {
            let pin = permit.page(last.page).await?;
            let (free, gap, room);
            (free, gap, room, used) = self.read(&pin, |hot, _| {
                // The page that the table knows as its last one.
                let known = (hot.base().get(), hot.count()) == (last.base, last.count);
                let free = hot.count() < hot.capacity();
                known.then(|| (free, hot.gap(), hot.room(), hot.used()))
            })?;
            if free && need <= room {
                return Ok(Self::insertion(last, pin, row, need > gap));
            }
        }
        // As many bytes per row as there were in the last page.
        let average = (used.0 + need).div_ceil(used.1 + 1);
        let pin = self.add_page(permit, average, need).await?;
        let last = self.0.last.get().ok_or(TableError::Changed)?;
        Ok(Self::insertion(last, pin, row, false))
    }

    fn insertion(
        last: Last,
        pin: Pin<E>,
        row: &[Datum<'_>],
        compact: bool,
    ) -> (RowId, HotChange<E>) {
        let mut records = Vec::new();
        if compact {
            records.push((COMPACT, Vec::new()));
        }
        records.push((INSERT, hot::insert_body(last.count, row)));
        let id = RowId::new(last.base + last.count as u64);
        (id, HotChange { pin, records })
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
        let leaf = t.rows.leaf_with_room(permit, &key, TARGET).await?;
        let new = permit.allocate(1).await?;
        let page = new.first();
        let target = [HOT.to_le_bytes(), page.get().to_le_bytes()].concat();
        let bytes = bytes + write_log(key.len(), TARGET);
        let credit = t.pool.credit_new(bytes, 1, &new).await?;
        let done = t.pool.with_new(&[&leaf], new, credit, |w| {
            let space = entry_space(key.len(), TARGET);
            let place = t.rows.place(w.page(0), &key, space)?;
            w.init(1, RM_HOT, INIT, &body);
            t.rows.write(w, 0, place, &key, &target);
            Ok::<_, TableError>(())
        })?;
        done?;
        let count = 0;
        t.last.set(Some(Last { page, base, count }));
        drop(leaf);
        Ok(permit.page(page).await?)
    }

    /// Makes all changes of an operation in one group.
    ///
    /// It is this one's turn, so the pages are as they were read. That is
    /// checked again before the first change, for the indexes at least.
    ///
    /// # Returns
    /// The end of its records.
    async fn commit(
        &self,
        permit: &Permit<E>,
        hot: Vec<HotChange<E>>,
        edits: Vec<Edit>,
    ) -> Result<Lsn, TableError> {
        let t = &*self.0;
        let mut bytes = 0;
        let mut pins = Vec::new();
        let mut records = Vec::new();
        for change in hot {
            for (_, body) in &change.records {
                bytes += change_len(body.len()).ok_or(TableError::TooLong)?;
            }
            records.push(change.records);
            pins.push(change.pin);
        }
        // For each edit the numbers of its leaves.
        let mut leaves = Vec::new();
        for edit in &edits {
            let tree = &t.indexes[edit.index];
            let (mut new, mut old) = (None, None);
            // First the one that may split the other.
            if let Some(key) = &edit.new {
                let pin = tree.leaf_with_room(permit, key, 0).await?;
                new = Some(add(&mut pins, pin)?);
                bytes += write_log(key.len(), 0);
            }
            if let Some(key) = &edit.old {
                old = Some(add(&mut pins, tree.leaf(permit, key).await?)?);
                bytes += write_log(0, 0);
            }
            leaves.push((new, old));
        }
        let credit = t.pool.credit(bytes, pins.len()).await?;
        let pins: Vec<_> = pins.iter().collect();
        let done = t.pool.with_write(&pins, credit, |w| {
            // A record that the page refuses would stop the server after the
            // others were logged: the page is damaged, and nothing is logged.
            for (at, records) in records.iter().enumerate() {
                if !hot::accepts_all(records, w.page(at)) {
                    return Err(TableError::Damaged(w.page(at).page_id()));
                }
            }
            let mut places = Vec::new();
            for (edit, (new, old)) in edits.iter().zip(&leaves) {
                let tree = &t.indexes[edit.index];
                if let (Some(key), Some(at)) = (&edit.old, *old)
                    && !tree.place(w.page(at), key, 0)?.found()
                {
                    // The index does not agree with the row.
                    return Err(TableError::Damaged(w.page(at).page_id()));
                }
                places.push(match (&edit.new, *new) {
                    (Some(key), Some(at)) => {
                        let place = tree.place(w.page(at), key, entry_space(key.len(), 0))?;
                        // Keys hold the row ID, and a new one differs from the
                        // old: an entry that is there already is damage.
                        if place.found() {
                            return Err(TableError::Damaged(w.page(at).page_id()));
                        }
                        Some((at, place))
                    }
                    _ => None,
                });
            }
            for (at, records) in records.iter().enumerate() {
                for (kind, body) in records {
                    w.change(at, RM_HOT, *kind, body);
                }
            }
            for ((edit, (_, old)), place) in edits.iter().zip(&leaves).zip(places) {
                let tree = &t.indexes[edit.index];
                if let (Some(key), Some((at, place))) = (&edit.new, place) {
                    tree.write(w, at, place, key, &[]);
                }
                if let (Some(key), Some(at)) = (&edit.old, *old) {
                    tree.erase_key(w, at, key);
                }
            }
            Ok(())
        })?;
        let ((), end) = done?;
        Ok(end.unwrap_or_default())
    }
}

/// Adds a pin, unless its page is there already.
///
/// # Returns
/// The number of the page.
fn add<E: Env>(pins: &mut Vec<Pin<E>>, pin: Pin<E>) -> Result<usize, TableError> {
    let id = pin.read(|page| page.page_id())?;
    for (at, other) in pins.iter().enumerate() {
        if other.read(|page| page.page_id())? == id {
            return Ok(at);
        }
    }
    pins.push(pin);
    Ok(pins.len() - 1)
}
