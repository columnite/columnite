// SPDX-License-Identifier: AGPL-3.0-only

//! A page of hot rows (`docs/format/hot.md`).
//!
//! The page describes itself: redo, the freezer and tools need no schema.
//! [`HotPage`] checks what it reads, so a damaged page is noticed and never
//! causes a panic.

use std::borrow::Cow;

use columnite_base::id::RowId;
use columnite_buffer::access::{Page, PageMut};
use columnite_buffer::change::Change;
use columnite_buffer::page::{BODY, Owner, OwnerKind, PageType};
use columnite_types::{DataType, Datum};

/// The resource manager of the records of hot pages.
pub const RM_HOT: u8 = 3;
/// Record: the page becomes an empty one with this layout.
pub const INIT: u8 = 1;
/// Record: a row in the next slot.
pub const INSERT: u8 = 2;
/// Record: a row is deleted. Its values stay until [`COMPACT`].
pub const DELETE: u8 = 3;
/// Record: some columns of a row get new values.
pub const UPDATE: u8 = 4;
/// Record: only the variable values of live rows stay.
pub const COMPACT: u8 = 5;
/// Record: gives columns of a row their old values back, see
/// [`restore_body`].
pub const RESTORE: u8 = 6;
/// Record: makes a deleted row live again, see [`undelete_body`].
pub const UNDELETE: u8 = 7;
/// Record: takes an inserted row away, see [`remove_body`].
pub const REMOVE: u8 = 8;

/// The longest text or bytes value.
pub const MAX_VALUE: usize = 2048;
/// The most columns of a table.
pub const MAX_COLUMNS: usize = 256;

const BASE: usize = 32;
const SCHEMA: usize = 40;
const CAPACITY: usize = 44;
const COLUMNS: usize = 46;
const GARBAGE: usize = 48;
const DIRECTORY: usize = 64;
/// Bytes of a column in the directory.
const ENTRY: usize = 8;
const END: usize = BODY.end;
const LIVE: u8 = 1;
const DELETED: u8 = 2;
/// Instead of a length in an [`UPDATE`] record.
const NULL: usize = 0xFFFF;
/// Least variable bytes per row that a page is laid out for, if it has
/// columns of variable length. Otherwise a row without them could make a page
/// that has no room for the next one.
const MIN_VARIABLE: usize = 32;

/// A column, as far as a page knows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Column {
    /// Its type.
    pub data_type: DataType,
    /// Whether it may be null.
    pub nullable: bool,
}

/// What is in a slot that was used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// A row.
    Live,
    /// A row that was deleted.
    Deleted,
}

/// Types in the order of their codes, which start at 1.
const TYPES: [DataType; 12] = [
    DataType::Bool,
    DataType::Int2,
    DataType::Int4,
    DataType::Int8,
    DataType::Float4,
    DataType::Float8,
    DataType::Text,
    DataType::Bytea,
    DataType::Date,
    DataType::Timestamp,
    DataType::TimestampTz,
    DataType::Uuid,
];

fn code(data_type: DataType) -> u8 {
    let at = TYPES.iter().position(|&t| t == data_type).unwrap_or(0);
    u8::try_from(at + 1).unwrap_or(0)
}

fn from_code(code: u8) -> Option<DataType> {
    TYPES.get(usize::from(code).checked_sub(1)?).copied()
}

/// `true` if the values of a type have different lengths.
#[must_use]
pub const fn is_variable(data_type: DataType) -> bool {
    matches!(data_type, DataType::Text | DataType::Bytea)
}

/// Bytes per row in the array of a column; for a variable one those of the
/// reference.
const fn width(data_type: DataType) -> usize {
    match data_type {
        DataType::Bool => 1,
        DataType::Int2 => 2,
        DataType::Int4 | DataType::Float4 | DataType::Date | DataType::Text | DataType::Bytea => 4,
        DataType::Int8 | DataType::Float8 | DataType::Timestamp | DataType::TimestampTz => 8,
        DataType::Uuid => 16,
    }
}

const fn bitmap(capacity: usize) -> usize {
    capacity.div_ceil(8).next_multiple_of(8)
}

/// Where the arrays of a page are.
struct Layout {
    /// For each column the null bitmap, 0 if it has none, and the values.
    columns: Vec<(usize, usize)>,
    end: usize,
}

impl Layout {
    fn new(columns: &[Column], capacity: usize) -> Self {
        let mut at = DIRECTORY + ENTRY * columns.len() + capacity.next_multiple_of(8);
        let columns = columns.iter().map(|column| {
            let nulls = if column.nullable { at } else { 0 };
            if column.nullable {
                at += bitmap(capacity);
            }
            let values = at;
            at += (capacity * width(column.data_type)).next_multiple_of(8);
            (nulls, values)
        });
        let columns = columns.collect();
        Self { columns, end: at }
    }
}

/// How many rows a new page is laid out for.
///
/// # Arguments
/// * `average` - variable bytes of a row that are to be expected.
/// * `first` - variable bytes of the first row, for which there must be room.
///
/// # Returns
/// `None` if not even one row fits.
#[must_use]
pub fn capacity(columns: &[Column], average: usize, first: usize) -> Option<u16> {
    let variable = columns.iter().any(|c| is_variable(c.data_type));
    let average = if variable {
        average.max(MIN_VARIABLE)
    } else {
        0
    };
    // Saturating, so that any sizes give an answer instead of an overflow.
    let need =
        |rows: usize, variable: usize| Layout::new(columns, rows).end.saturating_add(variable);
    let fits = |rows: usize| need(rows, first.max(rows.saturating_mul(average))) <= END;
    let (mut low, mut high) = (0, END);
    while low < high {
        let middle = (low + high).div_ceil(2);
        if fits(middle) {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    // A row that is longer than the average has a page of its own.
    if low == 0 && need(1, first) <= END {
        low = 1;
    }
    u16::try_from(low).ok().filter(|&rows| rows > 0)
}

/// Where a variable value's reference is, the value's offset and length,
/// and whether its row is live.
type Reference = (usize, (usize, usize), bool);

/// A page that can be read. Its methods return `None` if it is damaged.
#[derive(Clone, Copy)]
pub struct HotPage<'a> {
    page: Page<'a>,
    count: usize,
    capacity: usize,
    columns: usize,
    heap: usize,
}

impl<'a> HotPage<'a> {
    /// Looks at the header of a page.
    ///
    /// # Returns
    /// `None` if it is no page of hot rows or its header is damaged.
    #[must_use]
    pub fn open(page: Page<'a>) -> Option<Self> {
        let this = Self {
            page,
            count: page.count().into(),
            capacity: page.u16_at(CAPACITY).into(),
            columns: page.u16_at(COLUMNS).into(),
            heap: page.free().into(),
        };
        let states = DIRECTORY + ENTRY * this.columns + this.capacity;
        // Row IDs begin at 1, and the last slot's has to exist.
        let base = page.u64_at(BASE);
        let ids = base >= 1 && base.checked_add(this.capacity as u64).is_some();
        (page.page_type() == Some(PageType::HotRow)
            && ids
            && (1..=MAX_COLUMNS).contains(&this.columns)
            && this.count <= this.capacity
            && states <= this.heap
            && this.heap <= END
            && this.garbage() <= END - this.heap)
            .then_some(this)
    }

    /// The row in slot 0; the others follow.
    #[must_use]
    pub const fn base(&self) -> RowId {
        RowId::new(self.page.u64_at(BASE))
    }

    /// Version of the table's schema with which it was made.
    #[must_use]
    pub const fn schema_version(&self) -> u32 {
        self.page.u32_at(SCHEMA)
    }

    /// Number of slots that were used. They are the first ones.
    #[must_use]
    pub const fn count(&self) -> usize {
        self.count
    }

    /// Number of slots.
    #[must_use]
    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    /// Number of columns.
    #[must_use]
    pub const fn columns(&self) -> usize {
        self.columns
    }

    fn garbage(&self) -> usize {
        self.page.u16_at(GARBAGE).into()
    }

    /// A column.
    #[must_use]
    pub fn column(&self, column: usize) -> Option<Column> {
        self.arrays(column).map(|(column, ..)| column)
    }

    /// The ID of a column in the catalog.
    ///
    /// # Returns
    /// `None` if there is no such column.
    #[must_use]
    pub fn column_id(&self, column: usize) -> Option<u16> {
        (column < self.columns).then(|| self.page.u16_at(DIRECTORY + ENTRY * column + 2))
    }

    /// A column with the offsets of its null bitmap and its values.
    fn arrays(&self, column: usize) -> Option<(Column, usize, usize)> {
        if column >= self.columns {
            return None;
        }
        let at = DIRECTORY + ENTRY * column;
        let data_type = from_code(self.page.u8_at(at))?;
        let nulls = usize::from(self.page.u16_at(at + 4));
        let values = usize::from(self.page.u16_at(at + 6));
        let states = DIRECTORY + ENTRY * self.columns + self.capacity;
        let inside = (nulls == 0 || nulls >= states && nulls + bitmap(self.capacity) <= self.heap)
            && values >= states
            && values + self.capacity * width(data_type) <= self.heap;
        let nullable = nulls != 0;
        inside.then_some((
            Column {
                data_type,
                nullable,
            },
            nulls,
            values,
        ))
    }

    const fn state_at(&self, slot: usize) -> usize {
        DIRECTORY + ENTRY * self.columns + slot
    }

    /// What is in a slot.
    ///
    /// # Returns
    /// `Some(None)` if the slot was never used or does not exist.
    #[must_use]
    pub fn state(&self, slot: usize) -> Option<Option<State>> {
        if slot >= self.count {
            return Some(None);
        }
        match self.page.u8_at(self.state_at(slot)) {
            LIVE => Some(Some(State::Live)),
            DELETED => Some(Some(State::Deleted)),
            _ => None,
        }
    }

    fn is_null(&self, nulls: usize, slot: usize) -> bool {
        nulls != 0 && self.page.u8_at(nulls + slot / 8) >> (slot % 8) & 1 == 1
    }

    /// Offset and length of a variable value.
    fn reference(&self, values: usize, slot: usize) -> Option<(usize, usize)> {
        let at = usize::from(self.page.u16_at(values + 4 * slot));
        let len = usize::from(self.page.u16_at(values + 4 * slot + 2));
        let inside = if len == 0 {
            at == 0
        } else {
            len <= MAX_VALUE && at >= self.heap && at + len <= END
        };
        inside.then_some((at, len))
    }

    /// Length of a variable value, 0 for others and null.
    fn variable_len(&self, slot: usize, column: usize) -> Option<usize> {
        let (column, _, values) = self.arrays(column)?;
        if is_variable(column.data_type) {
            self.reference(values, slot).map(|(_, len)| len)
        } else {
            Some(0)
        }
    }

    /// Bytes that the variable values of a row take.
    #[must_use]
    pub fn variable(&self, slot: usize) -> Option<usize> {
        let mut columns = 0..self.columns;
        columns.try_fold(0, |sum, column| {
            Some(sum + self.variable_len(slot, column)?)
        })
    }

    /// A value of a slot that was used, also of a deleted row until the page
    /// is compacted.
    #[must_use]
    pub fn value(&self, slot: usize, column: usize) -> Option<Datum<'static>> {
        if slot >= self.count {
            return None;
        }
        let (column, nulls, values) = self.arrays(column)?;
        if self.is_null(nulls, slot) {
            // A null refers to no bytes.
            let none =
                !is_variable(column.data_type) || self.reference(values, slot) == Some((0, 0));
            return none.then_some(Datum::Null);
        }
        let at = values + slot * width(column.data_type);
        let (low, high) = match width(column.data_type) {
            1 => (u64::from(self.page.u8_at(at)), 0),
            2 => (u64::from(self.page.u16_at(at)), 0),
            4 => (u64::from(self.page.u32_at(at)), 0),
            8 => (self.page.u64_at(at), 0),
            _ => (self.page.u64_at(at), self.page.u64_at(at + 8)),
        };
        let b = low.to_le_bytes();
        let (two, four) = ([b[0], b[1]], [b[0], b[1], b[2], b[3]]);
        Some(match column.data_type {
            DataType::Bool => match low {
                0 => Datum::Bool(false),
                1 => Datum::Bool(true),
                _ => return None,
            },
            DataType::Int2 => Datum::Int2(i16::from_le_bytes(two)),
            DataType::Int4 => Datum::Int4(i32::from_le_bytes(four)),
            DataType::Int8 => Datum::Int8(i64::from_le_bytes(b)),
            DataType::Float4 => Datum::Float4(f32::from_le_bytes(four)),
            DataType::Float8 => Datum::Float8(f64::from_le_bytes(b)),
            DataType::Date => Datum::Date(i32::from_le_bytes(four)),
            DataType::Timestamp => Datum::Timestamp(i64::from_le_bytes(b)),
            DataType::TimestampTz => Datum::TimestampTz(i64::from_le_bytes(b)),
            DataType::Uuid => {
                let mut uuid = [0; 16];
                uuid[..8].copy_from_slice(&b);
                uuid[8..].copy_from_slice(&high.to_le_bytes());
                Datum::Uuid(uuid)
            }
            DataType::Text | DataType::Bytea => {
                let (at, len) = self.reference(values, slot)?;
                let mut bytes = Vec::with_capacity(len);
                self.page.copy_to(at..at + len, &mut bytes);
                if column.data_type == DataType::Bytea {
                    Datum::Bytea(Cow::Owned(bytes))
                } else {
                    Datum::Text(Cow::Owned(String::from_utf8(bytes).ok()?))
                }
            }
        })
    }

    /// All values of a slot, see [`HotPage::value`].
    #[must_use]
    pub fn row(&self, slot: usize) -> Option<Vec<Datum<'static>>> {
        (0..self.columns).map(|c| self.value(slot, c)).collect()
    }

    /// End of the arrays, in front of the gap. `None` if a column is
    /// damaged.
    fn arrays_end(&self) -> Option<usize> {
        let states = self.state_at(self.capacity).next_multiple_of(8);
        (0..self.columns).try_fold(states, |end, column| {
            let (column, _, values) = self.arrays(column)?;
            let array = (values + self.capacity * width(column.data_type)).next_multiple_of(8);
            Some(end.max(array))
        })
    }

    /// Room for variable bytes right now; none if a column is damaged.
    #[must_use]
    pub fn gap(&self) -> usize {
        self.arrays_end()
            .map_or(0, |end| self.heap.saturating_sub(end))
    }

    /// Room for variable bytes after [`COMPACT`], as the header claims it;
    /// [`COMPACT`] refuses a page where that is not true.
    #[must_use]
    pub fn room(&self) -> usize {
        self.gap() + self.garbage()
    }

    /// The references that [`COMPACT`] keeps, and checks for that: each is
    /// valid and the sizes add up.
    fn live(&self) -> Option<Vec<Reference>> {
        let mut references = Vec::new();
        let mut live = 0;
        for column in 0..self.columns {
            let (Column { data_type, .. }, _, values) = self.arrays(column)?;
            if is_variable(data_type) {
                for slot in 0..self.count {
                    let alive = self.state(slot)? == Some(State::Live);
                    let (at, len) = self.reference(values, slot)?;
                    live += if alive { len } else { 0 };
                    references.push((values + 4 * slot, (at, len), alive));
                }
            }
        }
        let floor = self.arrays_end()?;
        let fits = live + self.garbage() == END - self.heap && floor + live <= END;
        fits.then_some(references)
    }

    /// Variable bytes of the live rows, and how many rows have ever been
    /// here, to guess what the next page needs.
    #[must_use]
    pub fn used(&self) -> (usize, usize) {
        (END - self.heap - self.garbage(), self.count)
    }

    /// By how much the variable bytes of a row grow in an update: the
    /// [room](HotPage::room) that it needs. What a row shrinks by is what
    /// undoing the update will need.
    ///
    /// # Arguments
    /// * `values` - the columns that change, each once, with their new values.
    ///
    /// # Returns
    /// `None` if the page is damaged or has no such column.
    #[must_use]
    pub fn update_space(&self, slot: usize, values: &[(usize, Datum<'_>)]) -> Option<usize> {
        let (mut old, mut new) = (0, 0);
        for (column, value) in values {
            old += self.variable_len(slot, *column)?;
            new += variable_bytes(value);
        }
        Some(new.saturating_sub(old))
    }

    /// Whether a value of a slot has exactly these bytes, `None` for null.
    fn has(&self, slot: usize, column: usize, bytes: Option<&[u8]>) -> Option<bool> {
        let (Column { data_type, .. }, nulls, values) = self.arrays(column)?;
        if self.is_null(nulls, slot) {
            return Some(bytes.is_none());
        }
        let Some(bytes) = bytes else {
            return Some(false);
        };
        let (at, len) = if is_variable(data_type) {
            self.reference(values, slot)?
        } else {
            (values + slot * width(data_type), width(data_type))
        };
        let mut found = Vec::with_capacity(len);
        self.page.copy_to(at..at + len, &mut found);
        Some(found == bytes)
    }

    /// Checks everything that concerns this page alone.
    ///
    /// # Returns
    /// What is wrong, if anything.
    #[must_use]
    pub fn problem(&self) -> Option<&'static str> {
        if self.capacity == 0 {
            return Some("it has no slots");
        }
        if self.page.flags() != 0 {
            return Some("the flags are not zero");
        }
        let columns: Option<Vec<Column>> = (0..self.columns).map(|c| self.column(c)).collect();
        let Some(columns) = columns else {
            return Some("a column lies outside of the page");
        };
        if !rising((0..self.columns).filter_map(|c| self.column_id(c))) {
            return Some("the column IDs do not rise");
        }
        let layout = Layout::new(&columns, self.capacity);
        let offsets = |(column, &(nulls, values)): (usize, &(usize, usize))| {
            self.arrays(column)
                .is_some_and(|(_, n, v)| (n, v) == (nulls, values))
        };
        if !layout.columns.iter().enumerate().all(offsets) {
            return Some("the columns are not in their places");
        }
        if layout.end > self.heap {
            return Some("the variable values begin inside of the columns");
        }
        if !Owner::from_raw(self.page.owner()).is_some_and(is_table) {
            return Some("it belongs to no table");
        }
        let mut live = 0;
        for slot in 0..self.count {
            let Some(Some(state)) = self.state(slot) else {
                return Some("a slot has an unknown state");
            };
            if self.row(slot).is_none() {
                return Some("a value is damaged");
            }
            let Some(bytes) = self.variable(slot) else {
                return Some("a value is damaged");
            };
            if state == State::Live {
                live += bytes;
            }
        }
        if live + self.garbage() != END - self.heap {
            return Some("the sizes do not add up");
        }
        // An update in place would change another value too.
        let Some(mut references) = self.live() else {
            return Some("the sizes do not add up");
        };
        references.retain(|&(_, (_, len), alive)| alive && len > 0);
        references.sort_unstable_by_key(|&(_, (at, _), _)| at);
        let overlap = references.windows(2).any(|pair| {
            let ((_, (at, len), _), (_, (next, _), _)) = (pair[0], pair[1]);
            at + len > next
        });
        if overlap {
            return Some("two values overlap");
        }
        let mut rest = Vec::new();
        self.page.copy_to(50..DIRECTORY, &mut rest);
        // States, values and null bits of slots not used yet, and padding
        // (review 11A).
        let states = self.state_at(self.capacity).next_multiple_of(8);
        self.page
            .copy_to(self.state_at(self.count)..states, &mut rest);
        for (column, &(nulls, values)) in columns.iter().zip(&layout.columns) {
            let width = width(column.data_type);
            let end = values + (self.capacity * width).next_multiple_of(8);
            self.page
                .copy_to(values + self.count * width..end, &mut rest);
            if nulls != 0 {
                let (byte, bit) = (self.count / 8, self.count % 8);
                if bit != 0 && self.page.u8_at(nulls + byte) >> bit != 0 {
                    return Some("unused bytes are not zero");
                }
                let end = nulls + bitmap(self.capacity);
                self.page
                    .copy_to(nulls + self.count.div_ceil(8)..end, &mut rest);
            }
        }
        self.page.copy_to(layout.end..self.heap, &mut rest);
        for column in 0..self.columns {
            let at = DIRECTORY + ENTRY * column;
            self.page.copy_to(at + 1..at + 2, &mut rest);
        }
        (rest.iter().any(|&b| b != 0)).then_some("unused bytes are not zero")
    }
}

/// Whether column IDs are at least 1 and each is above the one before.
fn rising(ids: impl IntoIterator<Item = u16>) -> bool {
    let mut last = 0;
    ids.into_iter()
        .all(|id| id > std::mem::replace(&mut last, id))
}

/// The ID of a column until the catalog assigns them: its position + 1.
#[must_use]
pub fn default_id(column: usize) -> u16 {
    u16::try_from(column + 1).unwrap_or(u16::MAX)
}

/// Bytes of a value in the variable area.
#[must_use]
pub fn variable_bytes(value: &Datum<'_>) -> usize {
    match value {
        Datum::Text(text) => text.len(),
        Datum::Bytea(bytes) => bytes.len(),
        _ => 0,
    }
}

/// The bytes of a value that is not null, as they are in pages and records.
fn encode(value: &Datum<'_>, out: &mut Vec<u8>) {
    match value {
        Datum::Null => {}
        Datum::Bool(v) => out.push(u8::from(*v)),
        Datum::Int2(v) => out.extend(v.to_le_bytes()),
        Datum::Int4(v) | Datum::Date(v) => out.extend(v.to_le_bytes()),
        Datum::Int8(v) | Datum::Timestamp(v) | Datum::TimestampTz(v) => {
            out.extend(v.to_le_bytes());
        }
        Datum::Float4(v) => out.extend(v.to_le_bytes()),
        Datum::Float8(v) => out.extend(v.to_le_bytes()),
        Datum::Text(v) => out.extend(v.as_bytes()),
        Datum::Bytea(v) => out.extend(v.iter()),
        Datum::Uuid(v) => out.extend(v),
    }
}

fn push(out: &mut Vec<u8>, n: usize) {
    out.extend(u16::try_from(n).unwrap_or(u16::MAX).to_le_bytes());
}

/// The body of an [`INIT`] record. The columns get their [`default_id`]s.
#[must_use]
pub fn init_body(
    owner: Owner,
    schema_version: u32,
    base: RowId,
    capacity: u16,
    columns: &[Column],
) -> Vec<u8> {
    let mut out = owner.raw().to_le_bytes().to_vec();
    out.extend(schema_version.to_le_bytes());
    out.extend(base.get().to_le_bytes());
    out.extend(capacity.to_le_bytes());
    push(&mut out, columns.len());
    for (at, column) in columns.iter().enumerate() {
        out.extend([code(column.data_type), u8::from(column.nullable)]);
        out.extend(default_id(at).to_le_bytes());
    }
    out
}

/// The body of an [`INSERT`] record. The values must be of the page's types.
#[must_use]
pub fn insert_body(slot: usize, row: &[Datum<'_>]) -> Vec<u8> {
    let mut out = Vec::new();
    push(&mut out, slot);
    let nulls = out.len();
    out.resize(nulls + row.len().div_ceil(8), 0);
    for (column, value) in row.iter().enumerate() {
        if value.is_null() {
            out[nulls + column / 8] |= 1 << (column % 8);
        } else if let Datum::Text(_) | Datum::Bytea(_) = value {
            push(&mut out, variable_bytes(value));
        }
        encode(value, &mut out);
    }
    out
}

/// The body of a [`DELETE`] record.
///
/// # Arguments
/// * `row` - its values, which the page is checked for and undo takes back.
#[must_use]
pub fn delete_body(slot: usize, row: &[Datum<'_>]) -> Vec<u8> {
    insert_body(slot, row)
}

/// The body of an [`UPDATE`] record.
///
/// # Arguments
/// * `values` - the new values, each column at most once.
/// * `row` - all values of the row before.
///
/// # Panics
/// If `row` has no value for one of the columns.
#[must_use]
pub fn update_body(slot: usize, values: &[(usize, Datum<'_>)], row: &[Datum<'_>]) -> Vec<u8> {
    let mut out = Vec::new();
    push(&mut out, slot);
    push(&mut out, values.len());
    for (column, value) in values {
        push(&mut out, *column);
        push_value(&mut out, value);
        push_value(&mut out, &row[*column]);
    }
    out
}

/// The body of a [`RESTORE`] record.
///
/// # Arguments
/// * `values` - the values from before the update that is undone.
#[must_use]
pub fn restore_body(slot: usize, values: &[(usize, Datum<'_>)]) -> Vec<u8> {
    let mut out = Vec::new();
    push(&mut out, slot);
    push(&mut out, values.len());
    for (column, value) in values {
        push(&mut out, *column);
        push_value(&mut out, value);
    }
    out
}

/// The body of an [`UNDELETE`] record: the row as it was deleted.
#[must_use]
pub fn undelete_body(slot: usize, row: &[Datum<'_>]) -> Vec<u8> {
    insert_body(slot, row)
}

/// The body of a [`REMOVE`] record.
#[must_use]
pub fn remove_body(slot: usize) -> Vec<u8> {
    let mut out = Vec::new();
    push(&mut out, slot);
    out
}

/// What reverses a change, from its record alone
/// (`columnite_buffer::change::Undo`).
///
/// # Returns
/// The kind and the body of the reversing record, which is not longer.
/// `None` if this is no [`INSERT`], [`DELETE`] or [`UPDATE`], or a damaged
/// one. Whether it fits to the page is seen when it is applied.
#[must_use]
pub fn compensation(change: Change<'_>) -> Option<(u8, Vec<u8>)> {
    let mut body = Body(change.body);
    match (change.rm, change.kind) {
        (RM_HOT, INSERT) => Some((REMOVE, remove_body(body.u16()?))),
        // Both have the whole row.
        (RM_HOT, DELETE) => Some((UNDELETE, change.body.to_vec())),
        (RM_HOT, UPDATE) => {
            let (slot, changed) = (body.take(2)?, body.take(2)?);
            let count = usize::from(u16::from_le_bytes([changed[0], changed[1]]));
            let mut out = [slot, changed].concat();
            for _ in 0..count {
                out.extend(body.take(2)?);
                body.value()?;
                let old = body.0;
                body.value()?;
                out.extend(&old[..old.len() - body.0.len()]);
            }
            body.end()?;
            Some((RESTORE, out))
        }
        _ => None,
    }
}

/// A value with its length, or [`NULL`].
fn push_value(out: &mut Vec<u8>, value: &Datum<'_>) {
    let at = out.len();
    push(out, NULL);
    encode(value, out);
    if !value.is_null() {
        let len = u16::try_from(out.len() - at - 2).unwrap_or(u16::MAX);
        out[at..at + 2].copy_from_slice(&len.to_le_bytes());
    }
}

const fn is_table(owner: Owner) -> bool {
    matches!(owner.kind(), OwnerKind::Table(_))
}

/// Takes the body of a record apart.
struct Body<'a>(&'a [u8]);

impl<'a> Body<'a> {
    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        let (taken, rest) = self.0.split_at_checked(len)?;
        self.0 = rest;
        Some(taken)
    }

    fn number(&mut self, len: usize) -> Option<u64> {
        let bytes = self.take(len)?;
        Some(bytes.iter().rev().fold(0, |n, &b| n << 8 | u64::from(b)))
    }

    fn u16(&mut self) -> Option<usize> {
        Some(usize::try_from(self.number(2)?).unwrap_or(0))
    }

    /// What `push_value` wrote: `None` in it is null.
    #[expect(clippy::option_option, reason = "a null is not a body that ends")]
    fn value(&mut self) -> Option<Option<&'a [u8]>> {
        match self.u16()? {
            NULL => Some(None),
            len => self.take(len).map(Some),
        }
    }

    /// Only the padding of a record may be left.
    fn end(&self) -> Option<()> {
        (self.0.len() < 8 && self.0.iter().all(|&b| b == 0)).then_some(())
    }
}

/// Applies a record of this resource manager (`columnite_buffer::change::Apply`).
///
/// A record is checked whole before the page is changed: if it is refused,
/// the page is as it was.
///
/// # Returns
/// `false` if it does not fit to the page.
///
/// # Panics
/// In debug builds, if a record that was accepted leaves a page that was
/// whole (see [`HotPage::problem`]) damaged: a check is missing then.
#[must_use]
pub fn apply(change: Change<'_>, page: &mut PageMut<'_>) -> bool {
    #[cfg(debug_assertions)]
    let whole = is_whole(page.as_page());
    let done = plan(change, page.as_page()).and_then(|plan| plan.execute(page));
    #[cfg(debug_assertions)]
    assert!(
        done.is_none() || !whole || is_whole(page.as_page()),
        "record {} broke a whole page",
        change.kind
    );
    done.is_some()
}

/// Whether [`apply`] would accept a record, without changing the page. The
/// table asks this inside its write group, before anything is logged.
///
/// # Complexity
/// That of the record's checks; no copy of the page.
#[must_use]
pub fn accepts(change: Change<'_>, page: Page<'_>) -> bool {
    plan(change, page).is_some()
}

/// Whether [`apply`] would accept these records, one after the other. A
/// single one is checked in place; several are tried on a copy of the page,
/// since each one changes what the next one finds.
///
/// # Arguments
/// * `records` - kinds and bodies of records of [`RM_HOT`].
///
/// # Complexity
/// That of [`accepts`] for one record; a copy of the page for more.
#[must_use]
pub fn accepts_all(records: &[(u8, Vec<u8>)], page: Page<'_>) -> bool {
    fn change((kind, body): &(u8, Vec<u8>)) -> Change<'_> {
        Change {
            rm: RM_HOT,
            kind: *kind,
            body,
        }
    }
    if let [record] = records {
        return accepts(change(record), page);
    }
    let mut bytes = vec![0; columnite_buffer::page::PAGE_SIZE];
    let Some(mut copy) = PageMut::copy(page, &mut bytes) else {
        return false;
    };
    records
        .iter()
        .all(|record| apply(change(record), &mut copy))
}

#[cfg(debug_assertions)]
fn is_whole(page: Page<'_>) -> bool {
    HotPage::open(page).is_some_and(|hot| hot.problem().is_none())
}

/// What a record does, when it was found to fit.
enum Plan<'b> {
    Init {
        owner: Owner,
        schema: u32,
        base: u64,
        capacity: usize,
        columns: Vec<Column>,
        ids: Vec<u16>,
        layout: Layout,
    },
    Write {
        slot: usize,
        /// Where the state is, if the row becomes live.
        state: Option<usize>,
        /// The number of used slots, if it changes.
        count: Option<usize>,
        /// Done first, if the values do not fit into the gap.
        compaction: Option<Compaction>,
        floor: usize,
        values: Vec<Value<'b>>,
    },
    Delete {
        state: usize,
        bytes: usize,
    },
    Compact(Compaction),
}

struct Compaction {
    heap: usize,
    floor: usize,
    /// All variable values, and which of them stay.
    references: Vec<Reference>,
}

/// A column that a record writes.
struct Value<'b> {
    /// Its null bitmap, 0 if it has none.
    nulls: usize,
    /// Its place in the array of values.
    at: usize,
    /// `None` for null.
    bytes: Option<&'b [u8]>,
    kind: Kind,
}

enum Kind {
    /// Of this width.
    Fixed(usize),
    /// A variable value at the end of the heap.
    Heap { old_len: usize },
    /// A variable value in the place of the old one, which is not shorter.
    InPlace { old: usize, old_len: usize },
}

fn plan<'b>(change: Change<'b>, page: Page<'_>) -> Option<Plan<'b>> {
    if change.rm != RM_HOT {
        return None;
    }
    let body = Body(change.body);
    match change.kind {
        INIT => plan_init(body, page),
        INSERT => plan_insert(body, page),
        DELETE => plan_delete(body, page),
        UPDATE => plan_update(body, page, true),
        COMPACT => plan_compact(&body, page),
        RESTORE => plan_update(body, page, false),
        UNDELETE => plan_undelete(body, page),
        REMOVE => plan_remove(body, page),
        _ => None,
    }
}

fn plan_init<'b>(mut body: Body<'b>, page: Page<'_>) -> Option<Plan<'b>> {
    let owner = Owner::from_raw(u32::try_from(body.number(4)?).ok()?);
    let owner = owner.filter(|&owner| is_table(owner))?;
    // A new page, or an empty one of the same table (hot.md).
    let empty = page.count() == 0
        && match page.page_type() {
            None => true,
            Some(PageType::HotRow) => page.owner() == owner.raw(),
            Some(_) => false,
        };
    if !empty {
        return None;
    }
    let schema = u32::try_from(body.number(4)?).ok()?;
    let base = body.number(8)?;
    let (capacity, count) = (body.u16()?, body.u16()?);
    let rows = base >= 1 && base.checked_add(capacity as u64).is_some();
    if capacity == 0 || !(1..=MAX_COLUMNS).contains(&count) || !rows {
        return None;
    }
    let mut columns = Vec::with_capacity(count);
    let mut ids = Vec::with_capacity(count);
    for _ in 0..count {
        let [data_type, nullable @ (0 | 1)] = *body.take(2)? else {
            return None;
        };
        columns.push(Column {
            data_type: from_code(data_type)?,
            nullable: nullable == 1,
        });
        ids.push(u16::try_from(body.u16()?).ok()?);
    }
    body.end()?;
    if !rising(ids.iter().copied()) {
        return None;
    }
    let layout = Layout::new(&columns, capacity);
    (layout.end <= END).then_some(Plan::Init {
        owner,
        schema,
        base,
        capacity,
        columns,
        ids,
        layout,
    })
}

/// Takes the values of a whole row from a body to its end.
///
/// # Returns
/// The values, `None` for null, each of its column's type.
fn row_values<'b>(body: &mut Body<'b>, hot: &HotPage<'_>) -> Option<Vec<Option<&'b [u8]>>> {
    let columns = hot.columns;
    let null_bits = body.take(columns.div_ceil(8))?;
    // Bits after the last column are zero.
    let unused = columns % 8;
    if unused != 0 && null_bits.last().is_some_and(|&bits| bits >> unused != 0) {
        return None;
    }
    let mut values = Vec::with_capacity(columns);
    for column in 0..columns {
        let (Column { data_type, .. }, nulls, _) = hot.arrays(column)?;
        if null_bits[column / 8] >> (column % 8) & 1 == 1 {
            if nulls == 0 {
                return None;
            }
            values.push(None);
            continue;
        }
        let len = if is_variable(data_type) {
            body.u16()?
        } else {
            width(data_type)
        };
        let bytes = body.take(len)?;
        if !valid(data_type, bytes) {
            return None;
        }
        values.push(Some(bytes));
    }
    body.end()?;
    Some(values)
}

/// The plan for a whole row in a slot without a live one.
fn plan_row<'b>(
    hot: &HotPage<'_>,
    slot: usize,
    count: Option<usize>,
    row: Vec<Option<&'b [u8]>>,
) -> Option<Plan<'b>> {
    let mut values = Vec::with_capacity(row.len());
    let mut heap = 0;
    for (column, bytes) in row.into_iter().enumerate() {
        let (Column { data_type, .. }, nulls, array) = hot.arrays(column)?;
        let kind = if is_variable(data_type) {
            heap += bytes.map_or(0, <[u8]>::len);
            // What a deleted row refers to is garbage already.
            Kind::Heap { old_len: 0 }
        } else {
            Kind::Fixed(width(data_type))
        };
        values.push(Value {
            nulls,
            at: array + slot * width(data_type),
            bytes,
            kind,
        });
    }
    let floor = hot.arrays_end()?;
    let compaction = if floor + heap <= hot.heap {
        None
    } else {
        Some(plan_room(hot, heap, |_| false)?)
    };
    Some(Plan::Write {
        slot,
        state: Some(hot.state_at(slot)),
        count,
        compaction,
        floor,
        values,
    })
}

/// A compaction that makes room for `heap` bytes.
///
/// # Arguments
/// * `replaced` - whether the reference at an offset gets another value, so
///   that the one it has goes.
///
/// # Returns
/// `None` if there is not enough room, or the page is damaged.
fn plan_room(
    hot: &HotPage<'_>,
    heap: usize,
    replaced: impl Fn(usize) -> bool,
) -> Option<Compaction> {
    let floor = hot.arrays_end()?;
    let mut references = hot.live()?;
    let mut stay = 0;
    for (at, (_, len), alive) in &mut references {
        *alive &= !replaced(*at);
        stay += if *alive { *len } else { 0 };
    }
    (floor + stay + heap <= END).then_some(Compaction {
        heap: hot.heap,
        floor,
        references,
    })
}

fn plan_insert<'b>(mut body: Body<'b>, page: Page<'_>) -> Option<Plan<'b>> {
    let slot = body.u16()?;
    let hot = HotPage::open(page)?;
    if slot != hot.count || slot >= hot.capacity {
        return None;
    }
    let row = row_values(&mut body, &hot)?;
    plan_row(&hot, slot, Some(slot + 1), row)
}

fn plan_undelete<'b>(mut body: Body<'b>, page: Page<'_>) -> Option<Plan<'b>> {
    let slot = body.u16()?;
    let hot = HotPage::open(page)?;
    if hot.state(slot)? != Some(State::Deleted) {
        return None;
    }
    let row = row_values(&mut body, &hot)?;
    plan_row(&hot, slot, None, row)
}

fn plan_delete<'b>(mut body: Body<'b>, page: Page<'_>) -> Option<Plan<'b>> {
    let slot = body.u16()?;
    let hot = HotPage::open(page)?;
    if hot.state(slot)? != Some(State::Live) {
        return None;
    }
    for (column, bytes) in row_values(&mut body, &hot)?.into_iter().enumerate() {
        if !hot.has(slot, column, bytes)? {
            return None;
        }
    }
    plan_dead(&hot, slot)
}

fn plan_remove<'b>(mut body: Body<'b>, page: Page<'_>) -> Option<Plan<'b>> {
    let slot = body.u16()?;
    body.end()?;
    let hot = HotPage::open(page)?;
    if hot.state(slot)? != Some(State::Live) {
        return None;
    }
    plan_dead(&hot, slot)
}

fn plan_dead<'b>(hot: &HotPage<'_>, slot: usize) -> Option<Plan<'b>> {
    let bytes = hot.variable(slot)?;
    // More garbage than heap: values overlap.
    (hot.garbage() + bytes <= END - hot.heap).then_some(Plan::Delete {
        state: hot.state_at(slot),
        bytes,
    })
}

/// An [`UPDATE`], or a [`RESTORE`], which has no `old` values.
fn plan_update<'b>(mut body: Body<'b>, page: Page<'_>, old: bool) -> Option<Plan<'b>> {
    let (slot, changed) = (body.u16()?, body.u16()?);
    let hot = HotPage::open(page)?;
    if hot.state(slot)? != Some(State::Live) || changed > hot.columns {
        return None;
    }
    let mut seen = [false; MAX_COLUMNS];
    let mut values = Vec::with_capacity(changed);
    // Bytes for the heap, if short values stay in place and if none does.
    let (mut heap, mut all, mut wasted) = (0, 0, 0);
    for _ in 0..changed {
        let column = body.u16()?;
        let (Column { data_type, .. }, nulls, array) = hot.arrays(column)?;
        // Each column at most once.
        if std::mem::replace(&mut seen[column], true) {
            return None;
        }
        let bytes = body.value()?;
        if bytes.map_or(nulls == 0, |bytes| !valid(data_type, bytes)) {
            return None;
        }
        if old && !hot.has(slot, column, body.value()?)? {
            return None;
        }
        let kind = if is_variable(data_type) {
            let (old, old_len) = hot.reference(array, slot)?;
            let len = bytes.map_or(0, <[u8]>::len);
            all += len;
            if len > 0 && len <= old_len {
                wasted += old_len - len;
                Kind::InPlace { old, old_len }
            } else {
                (heap, wasted) = (heap + len, wasted + old_len);
                Kind::Heap { old_len }
            }
        } else {
            Kind::Fixed(width(data_type))
        };
        values.push(Value {
            nulls,
            at: array + slot * width(data_type),
            bytes,
            kind,
        });
    }
    body.end()?;
    let floor = hot.arrays_end()?;
    let compaction = if floor + heap <= hot.heap {
        if hot.garbage() + wasted > END - hot.heap + heap {
            return None;
        }
        None
    } else {
        let places: Vec<usize> = values
            .iter()
            .filter(|value| !matches!(value.kind, Kind::Fixed(_)))
            .map(|value| value.at)
            .collect();
        for value in &mut values {
            if !matches!(value.kind, Kind::Fixed(_)) {
                value.kind = Kind::Heap { old_len: 0 };
            }
        }
        Some(plan_room(&hot, all, |at| places.contains(&at))?)
    };
    Some(Plan::Write {
        slot,
        state: None,
        count: None,
        compaction,
        floor,
        values,
    })
}

fn plan_compact<'b>(body: &Body<'b>, page: Page<'_>) -> Option<Plan<'b>> {
    body.end()?;
    let hot = HotPage::open(page)?;
    plan_room(&hot, 0, |_| false).map(Plan::Compact)
}

impl Plan<'_> {
    /// Changes the page. The checks were made: nothing here fails on the page
    /// that was planned for.
    fn execute(self, page: &mut PageMut<'_>) -> Option<()> {
        match self {
            Self::Init {
                owner,
                schema,
                base,
                capacity,
                columns,
                ids,
                layout,
            } => {
                page.set_kind(PageType::HotRow, owner);
                page.fill(BODY, 0);
                page.set_flags(0);
                page.set_count(0);
                page.set_free(u16::try_from(END).ok()?);
                page.put_u64(BASE, base);
                page.put_u32(SCHEMA, schema);
                page.put_u16(CAPACITY, u16::try_from(capacity).ok()?);
                page.put_u16(COLUMNS, u16::try_from(columns.len()).ok()?);
                let arrays = columns.iter().zip(&ids).zip(&layout.columns).enumerate();
                for (at, ((column, id), (nulls, values))) in arrays {
                    let at = DIRECTORY + ENTRY * at;
                    page.put(at, &[code(column.data_type)]);
                    page.put_u16(at + 2, *id);
                    page.put_u16(at + 4, u16::try_from(*nulls).ok()?);
                    page.put_u16(at + 6, u16::try_from(*values).ok()?);
                }
            }
            Self::Write {
                slot,
                state,
                count,
                compaction,
                floor,
                values,
            } => {
                if let Some(compaction) = compaction {
                    compaction.execute(page)?;
                }
                if let Some(state) = state {
                    page.put(state, &[LIVE]);
                }
                if let Some(count) = count {
                    page.set_count(u16::try_from(count).ok()?);
                }
                write(page, slot, floor, values)?;
            }
            Self::Delete { state, bytes } => {
                page.put(state, &[DELETED]);
                waste(page, bytes)?;
            }
            Self::Compact(compaction) => compaction.execute(page)?,
        }
        Some(())
    }
}

impl Compaction {
    fn execute(self, page: &mut PageMut<'_>) -> Option<()> {
        let heap = self.heap;
        let mut old = Vec::with_capacity(END - heap);
        page.as_page().copy_to(heap..END, &mut old);
        page.fill(heap..END, 0);
        page.set_free(u16::try_from(END).ok()?);
        page.put_u16(GARBAGE, 0);
        for (reference, (at, len), stays) in self.references {
            let bytes = if stays && len > 0 {
                &old[at - heap..at - heap + len]
            } else {
                &[]
            };
            store(page, self.floor, reference, bytes)?;
        }
        Some(())
    }
}

/// Writes the values of a row or some of them.
fn write(page: &mut PageMut<'_>, slot: usize, floor: usize, values: Vec<Value<'_>>) -> Option<()> {
    for value in values {
        set_null(page, value.nulls, slot, value.bytes.is_none())?;
        let bytes = value.bytes.unwrap_or_default();
        match value.kind {
            Kind::Fixed(width) if value.bytes.is_none() => {
                page.fill(value.at..value.at + width, 0);
            }
            Kind::Fixed(_) => page.put(value.at, bytes),
            Kind::Heap { old_len } => {
                store(page, floor, value.at, bytes)?;
                waste(page, old_len)?;
            }
            Kind::InPlace { old, old_len } => {
                page.put(old, bytes);
                page.fill(old + bytes.len()..old + old_len, 0);
                page.put_u16(value.at + 2, u16::try_from(bytes.len()).ok()?);
                waste(page, old_len - bytes.len())?;
            }
        }
    }
    Some(())
}

/// Puts a variable value into the heap and its reference into the array.
///
/// # Arguments
/// * `floor` - the heap may not grow below it.
fn store(page: &mut PageMut<'_>, floor: usize, reference: usize, bytes: &[u8]) -> Option<()> {
    if bytes.is_empty() {
        page.put_u32(reference, 0);
        return Some(());
    }
    let at = usize::from(page.as_page().free()).checked_sub(bytes.len())?;
    if bytes.len() > MAX_VALUE || at < floor {
        return None;
    }
    page.put(at, bytes);
    page.set_free(u16::try_from(at).ok()?);
    page.put_u16(reference, u16::try_from(at).ok()?);
    page.put_u16(reference + 2, u16::try_from(bytes.len()).ok()?);
    Some(())
}

fn waste(page: &mut PageMut<'_>, bytes: usize) -> Option<()> {
    let garbage = usize::from(page.as_page().u16_at(GARBAGE)) + bytes;
    page.put_u16(GARBAGE, u16::try_from(garbage).ok()?);
    Some(())
}

fn set_null(page: &mut PageMut<'_>, nulls: usize, slot: usize, null: bool) -> Option<()> {
    if nulls == 0 {
        return (!null).then_some(());
    }
    let at = nulls + slot / 8;
    let others = page.as_page().u8_at(at) & !(1 << (slot % 8));
    page.put(at, &[others | u8::from(null) << (slot % 8)]);
    Some(())
}

fn valid(data_type: DataType, bytes: &[u8]) -> bool {
    match data_type {
        DataType::Bool => matches!(bytes, [0 | 1]),
        DataType::Text => bytes.len() <= MAX_VALUE && std::str::from_utf8(bytes).is_ok(),
        DataType::Bytea => bytes.len() <= MAX_VALUE,
        _ => bytes.len() == width(data_type),
    }
}

#[cfg(test)]
mod tests;
