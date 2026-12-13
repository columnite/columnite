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
    let fits = |rows: usize| Layout::new(columns, rows).end + first.max(rows * average) <= END;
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
    if low == 0 && Layout::new(columns, 1).end + first <= END {
        low = 1;
    }
    u16::try_from(low).ok().filter(|&rows| rows > 0)
}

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
        (page.page_type() == Some(PageType::HotRow)
            && this.columns <= MAX_COLUMNS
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
            return Some(Datum::Null);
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

    /// End of the arrays, in front of the gap.
    fn arrays_end(&self) -> usize {
        let arrays = (0..self.columns).filter_map(|column| {
            let (column, _, values) = self.arrays(column)?;
            Some((values + self.capacity * width(column.data_type)).next_multiple_of(8))
        });
        let states = self.state_at(self.capacity).next_multiple_of(8);
        arrays.fold(states, usize::max)
    }

    /// Room for variable bytes right now.
    #[must_use]
    pub fn gap(&self) -> usize {
        self.heap.saturating_sub(self.arrays_end())
    }

    /// Room for variable bytes after [`COMPACT`].
    #[must_use]
    pub fn room(&self) -> usize {
        self.gap() + self.garbage()
    }

    /// Variable bytes of the live rows, and how many rows have ever been
    /// here, to guess what the next page needs.
    #[must_use]
    pub fn used(&self) -> (usize, usize) {
        (END - self.heap - self.garbage(), self.count)
    }

    /// Room for variable bytes that an update needs.
    #[must_use]
    pub fn update_space(&self, slot: usize, values: &[(usize, Datum<'_>)]) -> Option<usize> {
        values.iter().try_fold(0, |sum, (column, value)| {
            let new = variable_bytes(value);
            let grows = new > self.variable_len(slot, *column)?;
            Some(sum + if grows { new } else { 0 })
        })
    }

    /// Checks everything that concerns this page alone.
    ///
    /// # Returns
    /// What is wrong, if anything.
    #[must_use]
    pub fn problem(&self) -> Option<&'static str> {
        let columns: Option<Vec<Column>> = (0..self.columns).map(|c| self.column(c)).collect();
        let Some(columns) = columns else {
            return Some("a column lies outside of the page");
        };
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
            if state == State::Live {
                live += self.variable(slot).unwrap_or(0);
            }
        }
        if live + self.garbage() != END - self.heap {
            return Some("the sizes do not add up");
        }
        let mut rest = Vec::new();
        self.page.copy_to(50..DIRECTORY, &mut rest);
        self.page.copy_to(
            self.state_at(self.count)..self.state_at(self.capacity),
            &mut rest,
        );
        self.page.copy_to(layout.end..self.heap, &mut rest);
        for column in 0..self.columns {
            let at = DIRECTORY + ENTRY * column;
            self.page.copy_to(at + 1..at + 4, &mut rest);
        }
        (rest.iter().any(|&b| b != 0)).then_some("unused bytes are not zero")
    }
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

/// The body of an [`INIT`] record.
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
    for column in columns {
        out.extend([code(column.data_type), u8::from(column.nullable)]);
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
#[must_use]
pub fn delete_body(slot: usize) -> [u8; 8] {
    (slot as u64).to_le_bytes()
}

/// The body of an [`UPDATE`] record: each column at most once.
#[must_use]
pub fn update_body(slot: usize, values: &[(usize, Datum<'_>)]) -> Vec<u8> {
    let mut out = Vec::new();
    push(&mut out, slot);
    push(&mut out, values.len());
    for (column, value) in values {
        push(&mut out, *column);
        let at = out.len();
        push(&mut out, NULL);
        encode(value, &mut out);
        if !value.is_null() {
            let len = u16::try_from(out.len() - at - 2).unwrap_or(u16::MAX);
            out[at..at + 2].copy_from_slice(&len.to_le_bytes());
        }
    }
    out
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

    /// Only the padding of a record may be left.
    fn end(&self) -> Option<()> {
        (self.0.len() < 8 && self.0.iter().all(|&b| b == 0)).then_some(())
    }
}

/// Applies a record of this resource manager (`columnite_buffer::change::Apply`).
///
/// # Returns
/// `false` if it does not fit to the page.
#[must_use]
pub fn apply(change: Change<'_>, page: &mut PageMut<'_>) -> bool {
    if change.rm != RM_HOT {
        return false;
    }
    let body = Body(change.body);
    let done = match change.kind {
        INIT => init(body, page),
        INSERT => insert(body, page),
        DELETE => delete(body, page),
        UPDATE => update(body, page),
        COMPACT => compact(&body, page),
        _ => None,
    };
    done.is_some()
}

fn init(mut body: Body<'_>, page: &mut PageMut<'_>) -> Option<()> {
    // A new page, or one without rows (hot.md).
    if page.as_page().count() != 0 {
        return None;
    }
    let owner = Owner::from_raw(u32::try_from(body.number(4)?).ok()?);
    let owner = owner.filter(|&owner| is_table(owner))?;
    let schema = u32::try_from(body.number(4)?).ok()?;
    let base = body.number(8)?;
    let (capacity, count) = (body.u16()?, body.u16()?);
    if capacity == 0 || count > MAX_COLUMNS {
        return None;
    }
    let mut columns = Vec::with_capacity(count);
    for _ in 0..count {
        let [data_type, nullable @ (0 | 1)] = *body.take(2)? else {
            return None;
        };
        columns.push(Column {
            data_type: from_code(data_type)?,
            nullable: nullable == 1,
        });
    }
    body.end()?;
    let layout = Layout::new(&columns, capacity);
    if layout.end > END {
        return None;
    }
    page.set_kind(PageType::HotRow, owner);
    page.fill(BODY, 0);
    page.set_flags(0);
    page.set_count(0);
    page.set_free(u16::try_from(END).ok()?);
    page.put_u64(BASE, base);
    page.put_u32(SCHEMA, schema);
    page.put_u16(CAPACITY, u16::try_from(capacity).ok()?);
    page.put_u16(COLUMNS, u16::try_from(count).ok()?);
    for (at, (column, (nulls, values))) in columns.iter().zip(&layout.columns).enumerate() {
        let at = DIRECTORY + ENTRY * at;
        page.put(at, &[code(column.data_type)]);
        page.put_u16(at + 4, u16::try_from(*nulls).ok()?);
        page.put_u16(at + 6, u16::try_from(*values).ok()?);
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
        DataType::Text => std::str::from_utf8(bytes).is_ok(),
        DataType::Bytea => true,
        _ => bytes.len() == width(data_type),
    }
}

fn insert(mut body: Body<'_>, page: &mut PageMut<'_>) -> Option<()> {
    let slot = body.u16()?;
    let hot = HotPage::open(page.as_page())?;
    if slot != hot.count || slot >= hot.capacity {
        return None;
    }
    let (columns, state, floor) = (hot.columns, hot.state_at(slot), hot.arrays_end());
    let null_bits = body.take(columns.div_ceil(8))?;
    page.put(state, &[LIVE]);
    page.set_count(u16::try_from(slot + 1).ok()?);
    for column in 0..columns {
        let (Column { data_type, .. }, nulls, values) =
            HotPage::open(page.as_page())?.arrays(column)?;
        let null = null_bits[column / 8] >> (column % 8) & 1 == 1;
        set_null(page, nulls, slot, null)?;
        if null {
            continue;
        }
        let at = values + slot * width(data_type);
        let len = if is_variable(data_type) {
            body.u16()?
        } else {
            width(data_type)
        };
        let bytes = body.take(len)?;
        if !valid(data_type, bytes) {
            return None;
        }
        if is_variable(data_type) {
            store(page, floor, at, bytes)?;
        } else {
            page.put(at, bytes);
        }
    }
    body.end()
}

fn delete(mut body: Body<'_>, page: &mut PageMut<'_>) -> Option<()> {
    let slot = usize::try_from(body.number(8)?).ok()?;
    body.end()?;
    let hot = HotPage::open(page.as_page())?;
    if hot.state(slot)? != Some(State::Live) {
        return None;
    }
    let (state, bytes) = (hot.state_at(slot), hot.variable(slot)?);
    page.put(state, &[DELETED]);
    waste(page, bytes)
}

fn update(mut body: Body<'_>, page: &mut PageMut<'_>) -> Option<()> {
    let (slot, changed) = (body.u16()?, body.u16()?);
    let hot = HotPage::open(page.as_page())?;
    if hot.state(slot)? != Some(State::Live) {
        return None;
    }
    let floor = hot.arrays_end();
    for _ in 0..changed {
        let (column, len) = (body.u16()?, body.u16()?);
        let hot = HotPage::open(page.as_page())?;
        let (Column { data_type, .. }, nulls, values) = hot.arrays(column)?;
        let at = values + slot * width(data_type);
        let null = len == NULL;
        let bytes = body.take(if null { 0 } else { len })?;
        if !null && !valid(data_type, bytes) {
            return None;
        }
        set_null(page, nulls, slot, null)?;
        if !is_variable(data_type) {
            if null {
                page.fill(at..at + width(data_type), 0);
            } else {
                page.put(at, bytes);
            }
            continue;
        }
        let (old, old_len) = HotPage::open(page.as_page())?.reference(values, slot)?;
        if !bytes.is_empty() && bytes.len() <= old_len {
            // It takes the old one's place.
            page.put(old, bytes);
            page.fill(old + bytes.len()..old + old_len, 0);
            page.put_u16(at + 2, u16::try_from(bytes.len()).ok()?);
            waste(page, old_len - bytes.len())?;
        } else {
            store(page, floor, at, bytes)?;
            waste(page, old_len)?;
        }
    }
    body.end()
}

fn compact(body: &Body<'_>, page: &mut PageMut<'_>) -> Option<()> {
    body.end()?;
    let hot = HotPage::open(page.as_page())?;
    let (count, columns, heap) = (hot.count, hot.columns, hot.heap);
    let floor = hot.arrays_end();
    let mut old = Vec::with_capacity(END - heap);
    page.as_page().copy_to(heap..END, &mut old);
    let mut references = Vec::new();
    for column in 0..columns {
        let (Column { data_type, .. }, _, values) = hot.arrays(column)?;
        if is_variable(data_type) {
            for slot in 0..count {
                let live = hot.state(slot)? == Some(State::Live);
                references.push((values + 4 * slot, hot.reference(values, slot)?, live));
            }
        }
    }
    page.fill(heap..END, 0);
    page.set_free(u16::try_from(END).ok()?);
    page.put_u16(GARBAGE, 0);
    for (reference, (at, len), live) in references {
        let bytes = if live && len > 0 {
            &old[at - heap..at - heap + len]
        } else {
            &[]
        };
        store(page, floor, reference, bytes)?;
    }
    Some(())
}

#[cfg(test)]
mod tests;
