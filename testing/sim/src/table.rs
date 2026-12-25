// SPDX-License-Identifier: AGPL-3.0-only

//! A table with indexes: concurrent operations, checkpoints, crashes and
//! recovery (P1-D12, P1-A22).
//!
//! The seed chooses the columns and the indexes. Several tasks insert, update,
//! delete and read rows with few different values, so that they often want the
//! same unique key. The checker demands:
//!
//! 1. every answer agrees with a map of rows that is changed in the order of
//!    the log, and row IDs are never given out again;
//! 2. after an opening the table holds the map after some prefix of the
//!    operations, which includes every acknowledged one;
//! 3. every index leads to exactly the rows that there are, also with the
//!    entries that changes and rollbacks leave behind, and
//!    `columnite_storage::check` finds no fault. Without faults the indexes
//!    have no other entries in the end;
//! 4. on a full disk changes are refused, and rows can still be read.
//!
//! Some of the tasks run transactions of several statements (`table/clients.rs`).
//!
//! # Silent faults
//!
//! The scenario `storage` is the same one on a disk that also flips bits,
//! loses writes or puts them elsewhere. Then the database may be refused as
//! damaged, if [`expect`] says so; this ends the scenario. After bit rot in
//! the page file alone, the checker demands more: every answer is still
//! right, and the error names a slot where a bit was flipped.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::time::Duration;

use columnite_base::error::{SqlError, SqlState};
use columnite_base::id::{IndexId, Lsn, PageId, RowId, Slot, TableId};
use columnite_base::memory::{Limit, MemoryBudget};
use columnite_btree::check::Stopped;
use columnite_buffer::change::change_len;
use columnite_buffer::page::{FileHeader, PAGE_SIZE, PageCodec, PageHeader};
use columnite_hot::page::{self as hot, Column, numbered};
use columnite_storage::check::{Summary, check};
use columnite_storage::create::create;
use columnite_storage::database::{Database, MIN_LOG_BUFFER, MIN_VERSIONS};
use columnite_storage::manifest::Manifest;
use columnite_storage::manifests::{FILES, PAGE_FILE};
use columnite_storage::store::Config;
use columnite_storage::table::{
    FIRST_ROW, IndexSchema, MAX_PINS, Row, Schema, Table, TableError, Unconfirmed,
};
use columnite_storage::transaction::{Level, Statement, TransactionError};
use columnite_storage::verify::verify;
use columnite_sys::Env;
use columnite_sys::rng::Rng;
use columnite_sys::sim::{DiskFaults, FaultKind, InjectedFault, SECTOR, SimConfig, SimEnv};
use columnite_types::key::{KeyColumn, encode, encode_row_id};
use columnite_types::{DataType, Datum};
use columnite_wal::scan::LogScanner;
use columnite_wal::segment::{DIRECTORY, Geometry, LogId, file_name};
use columnite_wal::writer::Wal;

mod clients;
mod tables;

pub(crate) use clients::cut;

use crate::oracle::{FileClass, StateCheck, expect, file_class};
use crate::{Failure, chains};

type Rows = BTreeMap<RowId, Row>;

/// Scenario parameters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Params {
    /// Seed of the environment.
    pub seed: u64,
    /// Rounds before the last one, which has no faults.
    pub rounds: u32,
    /// Tasks at the same time.
    pub tasks: u64,
    /// Most operations of a task in a round.
    pub ops: u32,
    /// Whether the disk has silent faults.
    pub silent: bool,
}

impl Params {
    /// Default parameters for `seed`.
    pub const fn new(seed: u64) -> Self {
        Self {
            seed,
            rounds: 3,
            tasks: 5,
            ops: 40,
            silent: false,
        }
    }

    /// Those of the scenario `storage`.
    pub const fn silent(seed: u64) -> Self {
        let mut p = Self::new(seed);
        p.silent = true;
        p
    }

    const fn scenario(&self) -> &'static str {
        if self.silent { "storage" } else { "table" }
    }
}

/// Counts of what happened, to prove that the scenario reaches it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Coverage {
    /// Openings that succeeded.
    pub opened: u32,
    /// Changes acknowledged.
    pub acked: u32,
    /// Changes that an opening did not find.
    pub lost: u32,
    /// Unique keys refused.
    pub refused: u32,
    /// Rows that an update has moved.
    pub moved: u32,
    /// Updates in place that were too long beside an image of their page.
    pub long: u32,
    /// Checkpoints completed.
    pub checkpoints: u32,
    /// Checkpoints that the database took by itself, counted when it closed.
    pub automatic: u32,
    /// Pages of all databases at their openings.
    pub pages: u32,
    /// Openings that found dropped trees with pages.
    pub dead: u32,
    /// Those of them where some pages were free already.
    pub partly: u32,
    /// Closed databases with free pages.
    pub free: u32,
    /// Compensations in the log that were compared with their change.
    pub compared: u32,
    /// Databases whose files were checked after the last round.
    pub verified: u32,
    /// Operations refused because the disk was full.
    pub full: u32,
    /// Databases that were refused as damaged.
    pub corrupt: u32,
    /// Those of them where only bits in the page file had been flipped.
    pub rotten: u32,
    /// Databases given up because the end of the log was lost and a page
    /// holds a change from there (P2-A8).
    pub ahead: u32,
    /// Openings with the right rows although a fault had hit the page file.
    pub survived: u32,
    /// Transactions of several statements that were committed.
    pub committed: u32,
    /// Those that were rolled back.
    pub undone: u32,
    /// Those of them that had undone everything before, and gone on.
    pub restarted: u32,
    /// Calls that found their transaction rolled back for a full disk.
    pub evicted: u32,
    /// Rollbacks to a savepoint.
    pub back: u32,
    /// Savepoints released.
    pub released: u32,
    /// Indexes created on a table with more rows than are filled in at a time.
    pub portions: u32,
    /// Statements and commits that were dropped in the middle.
    pub cut: u32,
    /// Statements that were dropped during a change.
    pub half: u32,
    /// Older statements that went on after newer ones.
    pub older: u32,
    /// Rows that a statement met again after its transaction changed them.
    pub passed: u32,
    /// Rows that somebody else had changed, in READ COMMITTED.
    pub told: u32,
    /// The same in REPEATABLE READ.
    pub serialization: u32,
    /// Deadlocks.
    pub deadlocks: u32,
    /// Times that the indexes had exactly the entries of the rows.
    pub exact: u32,
    /// Changes that waited for memory for versions, and went on.
    pub waited: u32,
    /// Changes refused because open transactions needed all of it.
    pub crowded: u32,
    /// Calls that found their snapshot too old, or in the way of their own
    /// change.
    pub too_old: u32,
    /// Times that old snapshots have lost their protection.
    pub unprotected: u32,
    /// Tables that a transaction has created beside the main one.
    pub created: u32,
    /// Those that a transaction has dropped.
    pub dropped: u32,
    /// Calls that found their table dropped, or not there yet.
    pub no_table: u32,
    /// Changes in REPEATABLE READ of a table that somebody else had dropped.
    pub table_changed: u32,
    /// Indexes that a transaction has created on these tables.
    pub indexed: u32,
    /// Indexes that a transaction has dropped.
    pub index_dropped: u32,
    /// Reads by an index of these tables.
    pub by_index: u32,
    /// Indexes that a snapshot has, but a statement could not use.
    pub not_usable: u32,
    /// Drops that found that somebody else had dropped the index.
    pub no_index: u32,
}

/// One commit: rows of the main table that were written or removed, or what
/// was done to the other tables.
struct Change {
    end: Lsn,
    rows: Vec<(RowId, Option<Row>)>,
    tables: Vec<(TableId, tables::Step)>,
}

struct World {
    env: SimEnv,
    config: Config,
    schema: Schema,
    now: RefCell<Rows>,
    base: RefCell<Rows>,
    since: RefCell<Vec<Change>>,
    acked: Cell<Lsn>,
    /// How many faults had been injected at the last successful opening.
    opened: Cell<usize>,
    /// How many faults had been injected at the last crash.
    crashed: Cell<usize>,
    /// Highest ID of a row since the opening, also if it was deleted.
    highest: Cell<RowId>,
    /// Row IDs that were given out since the last opening.
    given: RefCell<BTreeSet<RowId>>,
    /// Where rows went that an update has moved, since the last opening, and
    /// the number of the commit.
    moved: RefCell<BTreeMap<RowId, (RowId, usize)>>,
    /// Highest ID of a row that the database has had for certain, also if
    /// the row was deleted: it is never given out again, also after a crash.
    kept: Cell<RowId>,
    silent: bool,
    /// The database is damaged, and rightly refused.
    corrupt: Cell<bool>,
    /// The log of the open database.
    log: RefCell<Option<Wal<SimEnv>>>,
    /// Whose log it is.
    id: RefCell<Option<LogId>>,
    /// The highest position that was durable in any log so far. No page may
    /// lie above it. The highest there is if an opening has failed, which
    /// does not tell how far it came.
    durable: Cell<Lsn>,
    /// A fault took the end of the log, and before an opening a page lay
    /// above what was left (P2-A8). It stays: the opening that finds the page
    /// may fail, and the log be longer than the page at the next one.
    ahead: Cell<bool>,
    /// There is little memory for versions.
    tight: bool,
    /// The database gives the pages of dropped trees back in this round.
    frees: Cell<bool>,
    /// How many I/Os had failed on purpose when the round began.
    io_errors: Cell<u64>,
    /// The other tables.
    side: tables::Side,
    coverage: Cell<Coverage>,
}

/// Why something ended.
enum Trouble {
    /// An I/O error.
    Fault,
    /// The disk is full. Nothing has happened.
    Full,
    /// The disk is full, and the transaction was rolled back for it.
    Evicted,
    /// A single operation gave way to a transaction. Nothing has happened.
    Deadlock,
    /// The versions that it needs are gone, or are in its own way.
    TooOld,
    /// Open transactions need all memory for versions.
    Crowded,
    /// The database is refused as damaged.
    Corrupt(String),
    /// A violation.
    Wrong(String),
}

impl From<TableError> for Trouble {
    fn from(e: TableError) -> Self {
        if e == TableError::Transaction(TransactionError::Evicted) {
            return Self::Evicted;
        }
        if matches!(
            e,
            TableError::Transaction(TransactionError::VersionMemory { .. })
        ) {
            return Self::Crowded;
        }
        match e.sqlstate() {
            SqlState::IO_ERROR => Self::Fault,
            SqlState::DISK_FULL => Self::Full,
            SqlState::DATA_CORRUPTED => Self::Corrupt(e.to_string()),
            SqlState::DEADLOCK_DETECTED => Self::Deadlock,
            SqlState::SNAPSHOT_TOO_OLD => Self::TooOld,
            _ => Self::Wrong(e.to_string()),
        }
    }
}

fn wrong<T>(message: impl Into<String>) -> Result<T, Trouble> {
    Err(Trouble::Wrong(message.into()))
}

/// The ID of an index of the main table by its place in the schema.
fn id_of(table: &Table<SimEnv>, place: usize) -> IndexId {
    table.current_indexes()[place].0
}

/// The place of an index of the main table in the schema.
fn place_of(table: &Table<SimEnv>, id: IndexId) -> Result<usize, Trouble> {
    let indexes = table.current_indexes();
    let place = indexes.iter().position(|index| index.0 == id);
    place.map_or_else(|| wrong(format!("there is no index {}", id.get())), Ok)
}

fn change(rows: &mut Rows, change: &Change) {
    for (id, row) in &change.rows {
        match row {
            Some(row) => rows.insert(*id, row.clone()),
            None => rows.remove(id),
        };
    }
}

/// Whether an opening failed because of the manifest within what P1-D12
/// leaves out of scope: a copy lost or rotten while a crash tore the other.
/// Torn writes are no injected faults, so the other copy is looked at: it
/// must be unusable on the disk (review 11A). After a lost write the older
/// copy it hides may name a removed segment.
fn manifest(env: &SimEnv, faults: &[InjectedFault], error: &str) -> bool {
    let hit = |f: &InjectedFault| {
        file_class(f.path.as_deref()) == FileClass::Manifest
            && matches!(f.kind, FaultKind::LostWrite | FaultKind::BitRot)
    };
    let lost = |f: &InjectedFault| hit(f) && f.kind == FaultKind::LostWrite;
    let missing = error.starts_with("WAL segment") && error.contains("is missing");
    let copies: BTreeSet<_> = faults
        .iter()
        .filter(|f| hit(f))
        .map(|f| f.path.as_deref())
        .collect();
    let torn = match copies.into_iter().collect::<Vec<_>>()[..] {
        [Some(copy)] => FILES.iter().filter(|&&other| other != copy).all(|other| {
            let bytes = env.sim_disk().contents(other);
            bytes.is_none_or(|bytes| Manifest::decode(&bytes).is_err())
        }),
        _ => false,
    };
    (error.starts_with("no valid manifest") && torn) || (missing && faults.iter().any(lost))
}

/// Whether a refusal names the slot that a flipped bit hit: slot 0 is the
/// header of the page file, which is told without a page.
fn names_slot(error: &str, slot: u64) -> bool {
    mentions_slot(error, slot) && (slot == 0 || error.contains("checksum"))
}

/// Whether an error is about the slot `slot` of the page file, or about its
/// header for slot 0.
fn mentions_slot(error: &str, slot: u64) -> bool {
    if slot == 0 {
        let header = error
            .strip_prefix(PAGE_FILE)
            .and_then(|e| e.strip_prefix(": "));
        return header.is_some_and(|e| !e.starts_with("page ") && !e.starts_with("slot "));
    }
    let named = |e: &str| {
        e.contains(&format!("in slot {slot} of {PAGE_FILE}:"))
            || e.contains(&format!(": slot {slot}:"))
    };
    named(error)
}

/// Whether a stray copy in the page file hit the slot that an error names.
fn names_stray(error: &str, f: &InjectedFault) -> bool {
    let per_slot = (PAGE_SIZE / SECTOR) as u64;
    let (Some(at), Some(PAGE_FILE)) = (f.landed, f.landed_in.as_deref()) else {
        return false;
    };
    f.kind == FaultKind::StrayWrite
        && (at / per_slot..=(at + f.sectors - 1) / per_slot).any(|slot| mentions_slot(error, slot))
}

fn pick(env: &SimEnv, n: usize) -> usize {
    usize::try_from(env.below(n as u64)).unwrap_or(0)
}

/// Columns and indexes.
fn schema(env: &SimEnv) -> Schema {
    // Some with nothing but text, so that rows have long updates.
    let texts = env.below(4) == 0;
    let columns = if texts { 6 } else { 2 + pick(env, 5) };
    let columns = (0..columns).map(|_| Column {
        id: 1,
        // Half of them text, because only that makes pages full.
        data_type: match env.below(2) {
            _ if texts => DataType::Text,
            0 => DataType::Text,
            _ => DataType::ALL[pick(env, DataType::ALL.len())],
        },
        nullable: env.below(2) == 0,
    });
    let columns = numbered(columns);
    let indexes = (0..env.below(5)).map(|_| IndexSchema {
        columns: (0..=env.below(2))
            .map(|_| (pick(env, columns.len()), env.below(2) == 0))
            .collect(),
        unique: env.below(3) != 0,
    });
    Schema {
        version: 1,
        indexes: indexes.collect(),
        columns,
    }
}

impl World {
    /// Counts what a database did by itself before it is closed.
    fn closing(&self, db: &Database<SimEnv>) {
        let automatic = db.store().automatic_checkpoints();
        let small = |n: u64| u32::try_from(n).unwrap_or(u32::MAX);
        let versions = db.version_counts();
        self.count(|c| {
            c.automatic += small(automatic);
            c.waited += small(versions.waited);
            c.unprotected += small(versions.unprotected);
        });
    }

    fn count(&self, f: impl FnOnce(&mut Coverage)) {
        let mut c = self.coverage.get();
        f(&mut c);
        self.coverage.set(c);
    }

    /// One of a few values for a column.
    fn value(&self, column: usize) -> Datum<'static> {
        let env = &self.env;
        let column = self.schema.columns[column];
        if column.nullable && env.below(6) == 0 {
            return Datum::Null;
        }
        let n = env.below(150);
        let small = u8::try_from(n).unwrap_or(0);
        let text = || {
            // A key may have two of them.
            let len = match n % 10 {
                0..=2 => 900,
                3 => 150,
                _ => 0,
            };
            format!("{n}{}", "x".repeat(len))
        };
        match column.data_type {
            DataType::Bool => Datum::Bool(n > 75),
            DataType::Int2 => Datum::Int2(i16::from(small) - 75),
            DataType::Int4 => Datum::Int4(i32::from(small) - 75),
            DataType::Int8 => Datum::Int8(i64::from(small) - 75),
            DataType::Float4 => Datum::Float4((f32::from(small) - 75.0) / 4.0),
            // Both zeros.
            DataType::Float8 if n == 0 => Datum::Float8(-0.0),
            DataType::Float8 => Datum::Float8((f64::from(small) - 75.0) / 4.0),
            DataType::Text => Datum::Text(Cow::Owned(text())),
            DataType::Bytea => Datum::Bytea(Cow::Owned(text().into_bytes())),
            DataType::Date => Datum::Date(small.into()),
            DataType::Timestamp => Datum::Timestamp(small.into()),
            DataType::TimestampTz => Datum::TimestampTz(small.into()),
            DataType::Uuid => Datum::Uuid([small; 16]),
        }
    }

    /// Values for some columns of a row.
    ///
    /// # Arguments
    /// * `wide` - every text that no index has is as long as it can be. Twice
    ///   for a row, and its update is too long beside an image (P2-A2).
    fn values(
        &self,
        columns: impl Iterator<Item = usize>,
        wide: bool,
    ) -> Vec<(usize, Datum<'static>)> {
        columns
            .map(|c| {
                let indexes = &self.schema.indexes;
                let keyed = indexes
                    .iter()
                    .any(|i| i.columns.iter().any(|&(at, _)| at == c));
                let long = || "w".repeat(hot::MAX_VALUE);
                let value = match self.schema.columns[c].data_type {
                    DataType::Text if wide && !keyed => Datum::Text(Cow::Owned(long())),
                    DataType::Bytea if wide && !keyed => {
                        Datum::Bytea(Cow::Owned(long().into_bytes()))
                    }
                    _ => self.value(c),
                };
                (c, value)
            })
            .collect()
    }

    /// The key of a row in an index, and whether it may be there only once.
    fn key(&self, index: usize, row: &Row) -> (Vec<u8>, bool) {
        let index = &self.schema.indexes[index];
        let columns = index.columns.iter().map(|&(c, descending)| KeyColumn {
            data_type: self.schema.columns[c].data_type,
            descending,
        });
        let columns: Vec<_> = columns.collect();
        let values: Vec<_> = index.columns.iter().map(|&(c, _)| row[c].clone()).collect();
        let mut key = Vec::new();
        if encode(&columns, &values, &mut key).is_err() {
            unreachable!("the values have the types of the columns");
        }
        (key, index.unique && !values.iter().any(Datum::is_null))
    }

    /// Whether a row of `rows` other than `id` has the same unique key.
    fn conflicts<'a>(
        &self,
        index: usize,
        id: Option<RowId>,
        row: &Row,
        mut rows: impl Iterator<Item = (&'a RowId, &'a Row)>,
    ) -> bool {
        let (key, unique) = self.key(index, row);
        unique && rows.any(|(other, r)| Some(*other) != id && self.key(index, r).0 == key)
    }

    /// The faults injected so far, and how many of them came before the last
    /// successful opening. A lost write counts only from the crash that
    /// loses it: until then it reads back.
    fn injected(&self) -> (Vec<InjectedFault>, usize) {
        let (all, crashed) = (self.env.sim_disk().injected(), self.crashed.get());
        let counts =
            |(i, f): &(usize, &InjectedFault)| f.kind != FaultKind::LostWrite || *i < crashed;
        let opened = all
            .iter()
            .enumerate()
            .take(self.opened.get())
            .filter(counts)
            .count();
        let faults = all
            .iter()
            .enumerate()
            .filter(counts)
            .map(|(_, f)| f.clone())
            .collect();
        (faults, opened)
    }

    /// Ends the scenario for a page that is ahead of the log.
    fn give_up(&self) {
        self.count(|c| c.ahead += 1);
        self.corrupt.set(true);
    }

    /// Notes how far the log came that was open, and which one is now.
    fn follow(&self, log: Option<Wal<SimEnv>>) {
        if let Some(before) = self.log.replace(log) {
            self.durable.set(self.durable.get().max(before.durable()));
        }
    }

    /// Compares the compensations in the log on the disk with their changes.
    ///
    /// # Errors
    /// One that reverses another change.
    fn chains(&self) -> Result<(), String> {
        if let Some(log) = &*self.id.borrow() {
            let compared = chains::check(&self.env, log)?;
            self.count(|c| c.compared += compared);
        }
        Ok(())
    }

    /// Looks at the files before an opening changes them: is a page ahead of
    /// the log (P2-A8)?
    ///
    /// # Errors
    /// A page was written before its log was durable. No fault explains that.
    fn look(&self) -> Result<(), String> {
        self.chains()?;
        let disk = self.env.sim_disk();
        let file = disk.contents(PAGE_FILE).unwrap_or_default();
        let mut slots = file.as_chunks::<PAGE_SIZE>().0.iter().zip(0..);
        let Some(Ok(header)) = slots.next().map(|(slot, _)| FileHeader::decode(slot)) else {
            return Ok(()); // the opening will refuse it
        };
        let codec = PageCodec::new(header.cluster_id);
        let lsns = slots.filter_map(|(page, n)| {
            codec.verify_checksum(Slot::new(n)?, page).ok()?;
            Some(PageHeader::read_from(page).ok()?.page_lsn)
        });
        let highest = lsns.max().unwrap_or(Lsn::ZERO);
        let durable = self.durable.get();
        if highest > durable {
            return Err(format!(
                "a page has the LSN {highest}, but the log was durable up to {durable}"
            ));
        }
        let (faults, opened) = self.injected();
        if expect(&faults, opened).state == StateCheck::AnyPrefix
            && self.log_end().is_some_and(|end| highest > end)
        {
            self.ahead.set(true);
        }
        Ok(())
    }

    /// Where an opening will find the end of the log. `None` if it will
    /// refuse the log or the manifest.
    fn log_end(&self) -> Option<Lsn> {
        let disk = self.env.sim_disk();
        let copies = FILES.iter().filter_map(|copy| disk.contents(copy));
        let copies = copies.filter_map(|bytes| Manifest::decode(&bytes).ok());
        let newest = copies.max_by_key(|copy| copy.sequence)?;
        let mut scanner = LogScanner::new(newest.log, newest.anchor).ok()?;
        loop {
            let number = scanner.next_segment();
            let path = format!("{DIRECTORY}/{}", file_name(number));
            let Some(segment) = disk.contents(&path) else {
                break;
            };
            scanner.segment(number, &segment, &mut |_| {}).ok()?;
        }
        Some(scanner.finish().ok()?.end)
    }

    /// Decides whether the faults explain why something ended.
    ///
    /// # Errors
    /// The violation.
    fn explain(&self, trouble: Trouble, may_fail: bool) -> Result<(), String> {
        let (faults, opened) = self.injected();
        let expected = expect(&faults, opened);
        match trouble {
            Trouble::Fault | Trouble::Full | Trouble::Evicted if may_fail => Ok(()),
            Trouble::Fault => Err("an I/O error without faults".into()),
            Trouble::Full | Trouble::Evicted => Err("a full disk without faults".into()),
            Trouble::Deadlock => Err("a deadlock of nobody".into()),
            Trouble::TooOld => Err("a snapshot is too old without need".into()),
            Trouble::Crowded => Err("there is no memory for versions".into()),
            Trouble::Wrong(_) if self.ahead.get() => {
                self.give_up();
                Ok(())
            }
            Trouble::Wrong(_) if expected.state == StateCheck::Skip => {
                self.corrupt.set(true);
                Ok(())
            }
            Trouble::Wrong(e) => Err(e),
            Trouble::Corrupt(e)
                if !expected.may_refuse
                    && !manifest(&self.env, faults.get(opened..).unwrap_or_default(), &e) =>
            {
                Err(format!("refused without a reason: {e}"))
            }
            Trouble::Corrupt(e) => {
                // Both copies of the manifest, or the log. A copy hit before
                // the last opening was repaired by it.
                let recent = faults.get(opened..).unwrap_or_default();
                let others = faults.iter().enumerate().any(|(i, f)| {
                    let class = file_class(f.path.as_deref());
                    f.kind != FaultKind::DiskFull
                        && (f.kind, class) != (FaultKind::BitRot, FileClass::Pages)
                        && !(f.kind == FaultKind::StrayWrite
                            && f.landed_in.as_deref() == Some(PAGE_FILE))
                        && (class != FileClass::Manifest || i >= opened)
                });
                // A flipped bit in one copy, and a crash while the other was
                // written: the scenario `manifest` knows when this is right.
                let others = others || manifest(&self.env, recent, &e);
                let per_slot = (PAGE_SIZE / SECTOR) as u64;
                let named = faults.iter().any(|f| {
                    (f.kind == FaultKind::BitRot && names_slot(&e, f.sector / per_slot))
                        || names_stray(&e, f)
                });
                if !others && !named {
                    return Err(format!("no flipped bit or stray write explains this: {e}"));
                }
                self.count(|c| {
                    c.corrupt += 1;
                    c.rotten += u32::from(!others);
                });
                self.corrupt.set(true);
                Ok(())
            }
        }
    }

    /// Checks that a full disk does not keep anybody from reading.
    async fn read_when_full(&self, table: &Table<SimEnv>) -> Result<(), Trouble> {
        self.count(|c| c.full += 1);
        let some = self.now.borrow().keys().next().copied();
        let answer = table.get(some.unwrap_or(FIRST_ROW)).await;
        match answer.map_err(Trouble::from) {
            Err(Trouble::Full) => wrong("a row cannot be read on a full disk"),
            Err(e) => Err(e),
            Ok(_) => Ok(()),
        }
    }

    /// Checks an insert or an update that was refused or not.
    fn check_unique(
        &self,
        id: Option<RowId>,
        row: &Row,
        refused: Option<usize>,
        before: usize,
        conflicted: &[bool],
    ) -> Result<(), Trouble> {
        let now = self.now.borrow();
        if let Some(index) = refused {
            let since = self.since.borrow();
            let written = since[before..].iter().flat_map(|c| &c.rows);
            let written = written.filter_map(|(id, row)| Some((id, row.as_ref()?)));
            if !conflicted[index]
                && !self.conflicts(index, id, row, now.iter())
                && !self.conflicts(index, id, row, written)
            {
                return wrong(format!("a key of index {index} was refused"));
            }
            self.count(|c| c.refused += 1);
            return Ok(());
        }
        let twice = (0..self.schema.indexes.len())
            .find(|&index| self.conflicts(index, id, row, now.iter()));
        match twice {
            Some(index) => wrong(format!("index {index} has a key twice")),
            None => Ok(()),
        }
    }

    /// Checks that a refusal rests on a state that was durable when it was
    /// made.
    ///
    /// The refusal saw a row with the key, written by some change `i` and
    /// still there when the operation began, after change `before`; and it
    /// waited until change `i` was durable. An update also waited for the
    /// last change `t` of the row it read (broad review A1). So if `durable`
    /// covers the first `d` changes, then `i, t <= d`, and in the state
    /// after `j` changes, for some `j` between `before.min(d)` and `d`, the
    /// row that was refused conflicts.
    ///
    /// # Arguments
    /// * `id` - the row that was updated, if it was an update.
    /// * `candidate` - the row that was refused, in a state; `None` if it
    ///   could not have been refused there.
    /// * `durable` - the durable end of the log after the refusal.
    fn check_durable_refusal(
        &self,
        index: usize,
        id: Option<RowId>,
        candidate: impl Fn(&Rows) -> Option<Row>,
        before: usize,
        durable: Lsn,
    ) -> Result<(), Trouble> {
        let since = self.since.borrow();
        let d = since.iter().take_while(|c| c.end <= durable).count();
        let mut rows = self.base.borrow().clone();
        let conflicts = |rows: &Rows| {
            candidate(rows).is_some_and(|row| self.conflicts(index, id, &row, rows.iter()))
        };
        for (j, done) in since[..d].iter().enumerate() {
            if j >= before.min(d) && conflicts(&rows) {
                return Ok(());
            }
            change(&mut rows, done);
        }
        if conflicts(&rows) {
            return Ok(());
        }
        wrong(format!(
            "a key of index {index} was refused before it was durable"
        ))
    }

    /// Checks that an error waits for what it has seen: the client is told
    /// when the log is durable up to `depends`. In the step of the error.
    fn rests_on_commits(&self, depends: Lsn) -> Result<(), Trouble> {
        if self.since.borrow().last().is_some_and(|c| c.end > depends) {
            return wrong("a refusal does not wait for what it has seen");
        }
        Ok(())
    }

    /// One operation: most change the table.
    async fn operate(&self, db: &Database<SimEnv>, table: &Table<SimEnv>) -> Result<(), Trouble> {
        let (env, wal) = (&self.env, db.store().wal());
        let columns = self.schema.columns.len();
        // Mostly a row that is there.
        let id = {
            let now = self.now.borrow();
            let nth = now.keys().nth(pick(env, now.len().max(1))).copied();
            let any = RowId::new(env.below(self.highest.get().get() + 3));
            nth.filter(|_| env.below(8) != 0).unwrap_or(any)
        };
        let before = self.since.borrow().len();
        let old = self.now.borrow().get(&id).cloned();
        match env.below(12) {
            0..=4 => {
                let row = self.values(0..columns, env.below(5) == 0).into_iter();
                let row: Row = row.map(|(_, value)| value).collect();
                let conflicted = self.conflicted(None, &row);
                match table.insert(&row).await {
                    Ok(answer) => {
                        let id = *answer.peek();
                        self.check_unique(None, &row, None, before, &conflicted)?;
                        self.new_id(id)?;
                        self.changed(table, &answer, vec![(id, Some(row))]).await
                    }
                    Err(TableError::Unique { index }) => {
                        let index = place_of(table, index)?;
                        let same = |_: &Rows| Some(row.clone());
                        self.check_durable_refusal(index, None, same, before, wal.durable())?;
                        self.check_unique(None, &row, Some(index), before, &conflicted)
                    }
                    Err(e) => Err(e.into()),
                }
            }
            5..=7 => self.update(table, wal, id, old, before).await,
            8 => {
                let answer = table.delete(id).await?;
                let id = self.trail(id, before).pop().unwrap_or(id);
                let found = self.now.borrow().contains_key(&id);
                if *answer.peek() != found {
                    return wrong(format!("delete of {id}: {}", answer.peek()));
                }
                if found {
                    return self.changed(table, &answer, vec![(id, None)]).await;
                }
                self.check_lsn(id, answer.lsn(), self.since.borrow().len())?;
                Ok(table.confirm(answer).await.map(|_| ())?)
            }
            9 => {
                let answer = table.get(id).await?;
                let found = answer.peek();
                if found.as_ref() != self.now.borrow().get(&id) && *found != old {
                    return wrong(format!("get of {id}: {found:?}"));
                }
                // Also "none" waits for the change that deleted the row.
                self.check_lsn(id, answer.lsn(), before)?;
                Ok(table.confirm(answer).await.map(|_| ())?)
            }
            10 => self.scan(table, id).await,
            _ if self.schema.indexes.is_empty() => Ok(()),
            _ => {
                let index = pick(env, self.schema.indexes.len());
                self.scan_index(db, table, index).await
            }
        }
    }

    /// Checks that the indexes have the entries of the rows, and no others.
    ///
    /// # Arguments
    /// * `reads` - what a crash has left is there still, so all indexes are
    ///   read first, which has to be enough to find it.
    async fn exact(
        &self,
        db: &Database<SimEnv>,
        table: &Table<SimEnv>,
        reads: bool,
    ) -> Result<(), Trouble> {
        db.quiet().await;
        if db.version_counts().used > 0 {
            return wrong("versions are left that nobody needs");
        }
        if let Some(difference) = db.check_owners().await? {
            return wrong(difference);
        }
        let indexes = 0..self.schema.indexes.len();
        if reads {
            for index in indexes.clone() {
                self.scan_index(db, table, index).await?;
            }
            db.quiet().await;
        }
        for index in indexes {
            let entry = |(id, row): (&RowId, &Row)| {
                let (mut key, _) = self.key(index, row);
                encode_row_id(*id, &mut key);
                key
            };
            let needed: BTreeSet<_> = self.now.borrow().iter().map(entry).collect();
            let (mut found, mut from) = (BTreeSet::new(), Some(Vec::new()));
            while let Some(first) = from.take() {
                let answer = table.index_entries(id_of(table, index), &first).await?;
                found.extend(answer.peek().entries.iter().map(|(key, _)| key.clone()));
                from.clone_from(&answer.peek().next);
            }
            if found != needed {
                let more = found.difference(&needed).count();
                let less = needed.difference(&found).count();
                return wrong(format!(
                    "index {index} has {more} old entries and lacks {less}, after a reading: \
                     {reads}"
                ));
            }
        }
        if self.frees.get() {
            // All that was dropped or undone since the opening has gone, and
            // every page is used or free.
            let (summary, pages) = Self::check_pages(db).await?;
            let space = db.space().await?;
            if (summary.dropped, summary.dropped_indexes) != (0, 0) {
                return wrong(format!("dropped trees are left: {summary:?}"));
            }
            if pages.len() as u64 + space.free != space.pages {
                let used = pages.len();
                return wrong(format!("{used} pages are in use, and {space:?}"));
            }
        }
        if table.missed_entries() > 0 {
            return wrong("index entries were not looked at");
        }
        self.count(|c| c.exact += 1);
        Ok(())
    }

    /// For each index whether a row now has the unique key of this one.
    fn conflicted(&self, id: Option<RowId>, row: &Row) -> Vec<bool> {
        let now = self.now.borrow();
        (0..self.schema.indexes.len())
            .map(|index| self.conflicts(index, id, row, now.iter()))
            .collect()
    }

    /// Updates a row.
    ///
    /// # Arguments
    /// * `old` - its values now.
    /// * `before` - number of changes before this one began.
    async fn update(
        &self,
        table: &Table<SimEnv>,
        wal: &Wal<SimEnv>,
        id: RowId,
        old: Option<Row>,
        before: usize,
    ) -> Result<(), Trouble> {
        // Mostly half of them; often all of a row that has long texts.
        let long = |value: &Datum<'_>| hot::variable_bytes(value) == hot::MAX_VALUE;
        let long = old.as_ref().is_some_and(|old| old.iter().any(long));
        let all = self.env.below(if long { 2 } else { 6 }) == 0;
        let columns = (0..self.schema.columns.len()).filter(|_| all || self.env.below(2) == 0);
        let values = self.values(columns.collect::<Vec<_>>().into_iter(), all);
        let updated = |old: &Row| {
            let mut new = old.clone();
            for (column, value) in &values {
                new[*column] = value.clone();
            }
            new
        };
        let was = old
            .as_ref()
            .map(|old| self.conflicted(Some(id), &updated(old)));
        let answer = table.update(id, &values).await;
        // Others may have changed it while this one waited, or moved it.
        let trail = self.trail(id, before);
        let id = *trail.last().unwrap_or(&id);
        let found = self.now.borrow().get(&id).cloned();
        match answer {
            Ok(answer) => match (*answer.peek(), found) {
                (None, None) => {
                    self.check_lsn(id, answer.lsn(), self.since.borrow().len())?;
                    Ok(table.confirm(answer).await.map(|_| ())?)
                }
                (Some(new_id), Some(found)) => {
                    let new = updated(&found);
                    self.check_unique(Some(id), &new, None, before, &[])?;
                    let mut rows = vec![(new_id, Some(new))];
                    if new_id != id {
                        self.new_id(new_id)?;
                        let at = self.since.borrow().len();
                        self.moved.borrow_mut().insert(id, (new_id, at));
                        self.count(|c| c.moved += 1);
                        rows.insert(0, (id, None));
                    } else if change_len(hot::update_body(0, &values, &found).len()).is_none() {
                        self.count(|c| c.long += 1);
                    }
                    self.changed(table, &answer, rows).await
                }
                (answer, _) => wrong(format!("update of {id}: {answer:?}")),
            },
            Err(TableError::Unique { index }) => {
                let index = place_of(table, index)?;
                // The row as it was read, if that changes the key.
                let candidate = |rows: &Rows| {
                    let old = trail.iter().find_map(|id| rows.get(id))?;
                    let new = updated(old);
                    (self.key(index, old).0 != self.key(index, &new).0).then_some(new)
                };
                self.check_durable_refusal(index, Some(id), candidate, before, wal.durable())?;
                // If the row was changed as well, nobody knows any more
                // what it was compared with now.
                match (was, found == old, found) {
                    (Some(was), true, Some(found)) => {
                        let new = updated(&found);
                        self.check_unique(Some(id), &new, Some(index), before, &was)
                    }
                    _ => Ok(()),
                }
            }
            Err(e) => Err(e.into()),
        }
    }

    /// The IDs that a row has had since a snapshot, the last one now. A
    /// change that has to wait for the one that moves the row follows it.
    ///
    /// # Arguments
    /// * `before` - the number of commits in the snapshot.
    fn trail(&self, id: RowId, before: usize) -> Vec<RowId> {
        let moved = self.moved.borrow();
        let mut trail = vec![id];
        let mut now = id;
        while let Some(&(to, _)) = moved.get(&now).filter(|(_, at)| *at >= before) {
            trail.push(to);
            now = to;
        }
        trail
    }

    /// A row got a new ID.
    ///
    /// Transactions that insert at the same time need not commit in the order
    /// of their row IDs.
    fn new_id(&self, id: RowId) -> Result<(), Trouble> {
        self.highest.set(self.highest.get().max(id));
        if id <= self.kept.get() || !self.given.borrow_mut().insert(id) {
            return wrong(format!("row ID {id} was given out twice"));
        }
        Ok(())
    }

    /// Checks that an answer about a row waits for the last change of the row
    /// that it has seen.
    ///
    /// The log becomes durable group by group, so any position inside a group
    /// stands for all of it.
    ///
    /// # Arguments
    /// * `commits` - the number of commits that it has seen. The values do not
    ///   tell: a later commit may have written the same ones again.
    fn check_lsn(&self, id: RowId, lsn: Lsn, commits: usize) -> Result<(), Trouble> {
        let since = self.since.borrow();
        let touches = |c: &Change| c.rows.iter().any(|(other, _)| *other == id);
        let Some(last) = since[..commits].iter().rposition(touches) else {
            return Ok(());
        };
        let start = last.checked_sub(1).map_or(Lsn::ZERO, |n| since[n].end);
        if lsn <= start {
            return wrong(format!("an answer about row {id} may be lost"));
        }
        Ok(())
    }

    /// Notes a change, right after it was made, and waits until it is
    /// durable.
    async fn changed<T: Clone>(
        &self,
        table: &Table<SimEnv>,
        answer: &Unconfirmed<T>,
        rows: Vec<(RowId, Option<Row>)>,
    ) -> Result<(), Trouble> {
        let end = answer.lsn();
        let done = Change {
            end,
            rows,
            tables: Vec::new(),
        };
        change(&mut self.now.borrow_mut(), &done);
        self.since.borrow_mut().push(done);
        table.confirm(answer.clone()).await?;
        self.acked.set(self.acked.get().max(end));
        self.count(|c| c.acked += 1);
        Ok(())
    }

    async fn scan(&self, table: &Table<SimEnv>, from: RowId) -> Result<(), Trouble> {
        let mut from = Some(from);
        while let Some(first) = from {
            // The snapshot is taken in this step.
            let before = self.now.borrow().clone();
            let commits = self.since.borrow().len();
            let answer = table.scan(first).await?;
            let found = answer.peek();
            let expected = before.range(first..);
            let expected = expected.take_while(|(id, _)| found.next.is_none_or(|n| **id < n));
            if !expected.eq(found.rows.iter().map(|(id, row)| (id, row))) {
                return wrong(format!("a scan from {first} differs"));
            }
            for (id, _) in &found.rows {
                self.check_lsn(*id, answer.lsn(), commits)?;
            }
            from = found.next;
        }
        Ok(())
    }

    /// Reads all rows by an index, in one statement.
    ///
    /// # Returns
    /// The rows and their entries.
    async fn by_index(
        &self,
        table: &Table<SimEnv>,
        statement: &Statement<SimEnv>,
        index: usize,
    ) -> Result<(Rows, Vec<Vec<u8>>), Trouble> {
        let (mut keys, mut rows) = (Vec::new(), Rows::new());
        let mut from = Some(Vec::new());
        while let Some(first) = from.take() {
            let found = table
                .scan_index_in(statement, id_of(table, index), &first, None)
                .await?;
            for (id, row) in found.rows {
                let (mut key, _) = self.key(index, &row);
                encode_row_id(id, &mut key);
                keys.push(key);
                if rows.insert(id, row).is_some() {
                    return wrong(format!("index {index} leads to row {id} twice"));
                }
            }
            from = found.next;
        }
        if !keys.is_sorted() {
            return wrong(format!("the rows of index {index} are not in order"));
        }
        Ok((rows, keys))
    }

    /// Reads all rows by an index, in one statement, and the entries as they
    /// are.
    async fn scan_index(
        &self,
        db: &Database<SimEnv>,
        table: &Table<SimEnv>,
        index: usize,
    ) -> Result<(), Trouble> {
        let mut transaction = db.begin(Level::ReadCommitted);
        let statement = transaction.statement().map_err(TableError::from)?;
        let before = self.now.borrow().clone();
        let (rows, keys) = self.by_index(table, &statement, index).await?;
        if rows != before {
            return wrong(format!("the rows of index {index} differ"));
        }
        let (mut entries, mut from) = (BTreeSet::new(), Some(Vec::new()));
        while let Some(first) = from.take() {
            let answer = table.index_entries(id_of(table, index), &first).await?;
            for (entry, value) in &answer.peek().entries {
                if !value.is_empty() || !entries.insert(entry.clone()) {
                    return wrong(format!("an entry of index {index} is wrong"));
                }
            }
            from.clone_from(&answer.peek().next);
        }
        // Those of others may have come since. None of these can go as long as
        // the statement is there and protected.
        table.get_in(&statement, FIRST_ROW).await?;
        if keys.iter().any(|key| !entries.contains(key)) {
            return wrong(format!("index {index} lacks an entry"));
        }
        Ok(())
    }

    /// Checks all pages.
    ///
    /// # Returns
    /// What was found, and the pages in use.
    async fn check_pages(db: &Database<SimEnv>) -> Result<(Summary, BTreeSet<PageId>), Trouble> {
        let permit = db.store().pool().permit(1).await;
        let permit = permit.map_err(TableError::from)?;
        let read = async |id| {
            permit.page(id).await?.read(|page| {
                let mut bytes = Vec::with_capacity(PAGE_SIZE);
                page.copy_to(0..PAGE_SIZE, &mut bytes);
                bytes
            })
        };
        let mut pages = BTreeSet::new();
        let mut twice = None;
        let checked = check(read, |id| {
            if !pages.insert(id) {
                twice = Some(id);
            }
        });
        let summary = match checked.await {
            Ok(summary) => summary,
            Err(Stopped::Fault(fault)) => return wrong(fault.to_string()),
            Err(Stopped::Read(e)) => return Err(TableError::from(e).into()),
        };
        drop(permit);
        if let Some(id) = twice {
            return wrong(format!("page {id} is used twice"));
        }
        Ok((summary, pages))
    }

    /// Checks the whole database and compares it.
    async fn compare(&self, db: &Database<SimEnv>) -> Result<Table<SimEnv>, Trouble> {
        let there = db.tables().await?;
        // The main one was created before all others.
        let table = match there.first() {
            Some(roots) => {
                db.table(roots.table, &self.schema, &roots.index_ids())
                    .await?
            }
            None => db.create_table(self.schema.clone()).await?,
        };
        let space = db.space().await?;
        // One that cannot be read stays until the next opening.
        let is_read = self.env.sim_disk().io_errors() == self.io_errors.get();
        if space.damaged_trees > 0 && is_read && !self.silent && !self.corrupt.get() {
            return wrong("a dropped tree is damaged");
        }
        self.count(|c| {
            c.dead += u32::from(space.dead_trees > 0);
            c.partly += u32::from(space.dead_trees > 0 && space.free > 0);
        });
        // The pages of dead trees must not go while they are looked at. Half
        // of a tree can be there in the rounds that leave them alone.
        let checked = if self.frees.get() && space.dead_trees > 0 {
            None
        } else {
            Some(Self::check_pages(db).await?)
        };
        let (mut found, mut from) = (Rows::new(), Some(FIRST_ROW));
        while let Some(id) = from {
            let part = table.scan(id).await?;
            let part = table.confirm(part).await?;
            found.extend(part.rows);
            from = part.next;
        }
        let others = tables::read_all(self, db, &there[there.len().min(1)..]).await?;
        if let Some((summary, _)) = &checked {
            if summary.rows != found.len() as u64 + tables::count_rows(&others) {
                return wrong("a scan misses rows");
            }
            if summary.tables != 1 + others.len() as u64 {
                return wrong(format!("{} tables, not {summary:?}", 1 + others.len()));
            }
        }
        // The state after each prefix that has all that was acknowledged.
        let mut state = self.base.borrow().clone();
        let mut side = self.side.base.borrow().clone();
        let since = std::mem::take(&mut *self.since.borrow_mut());
        let (faults, opened) = self.injected();
        if expect(&faults, opened).state != StateCheck::Exact {
            // The end of the log can be gone.
            self.acked.set(Lsn::ZERO);
        }
        self.opened.set(self.env.sim_disk().injected().len());
        let acked = since.iter().take_while(|c| c.end <= self.acked.get());
        let acked = acked.count();
        for done in &since[..acked] {
            change(&mut state, done);
            tables::apply(&mut side, &done.tables);
        }
        let mut lost = since.len() - acked;
        for done in &since[acked..] {
            if state == found && side == others {
                break;
            }
            change(&mut state, done);
            tables::apply(&mut side, &done.tables);
            lost -= 1;
        }
        // The shortest prefix that matches: of the others nobody can tell.
        let kept = since[..since.len() - lost].iter().flat_map(|c| &c.rows);
        let kept = kept.map(|(id, _)| *id).chain(found.keys().copied());
        self.kept.set(kept.fold(self.kept.get(), RowId::max));
        if state != found {
            return wrong(format!(
                "{} rows are as after no prefix with the {acked} acknowledged changes",
                found.len()
            ));
        }
        if side != others {
            return wrong(format!(
                "the other tables are {others:?} and not {side:?}, as after the same commit"
            ));
        }
        self.count(|c| {
            c.opened += 1;
            c.survived += u32::from(faults.iter().any(|f| {
                f.kind != FaultKind::DiskFull && file_class(f.path.as_deref()) == FileClass::Pages
            }));
            c.lost += u32::try_from(lost).unwrap_or(0);
            let pages = checked.map_or(0, |(_, pages)| pages.len());
            c.pages += u32::try_from(pages).unwrap_or(0);
        });
        self.highest.set(self.kept.get());
        self.given.borrow_mut().clear();
        self.moved.borrow_mut().clear();
        self.base.borrow_mut().clone_from(&found);
        *self.now.borrow_mut() = found;
        self.side.base.borrow_mut().clone_from(&others);
        *self.side.now.borrow_mut() = others;
        self.acked.set(Lsn::ZERO);
        for index in 0..self.schema.indexes.len() {
            self.scan_index(db, &table, index).await?;
        }
        Ok(table)
    }

    /// The faults of one round.
    fn faults(&self) -> DiskFaults {
        let env = &self.env;
        let chance = |ppm| if env.below(6) == 0 { ppm } else { 0 };
        let crash = (env.below(4) != 0).then(|| env.sim_disk().io_count() + 1 + env.below(500));
        let mut faults = DiskFaults {
            crash_after_io: crash,
            torn_ppm: 600_000,
            io_error_ppm: chance(3_000),
            fsync_error_ppm: chance(20_000),
            short_io_ppm: chance(100_000),
            slow_io_ppm: chance(20_000),
            capacity: (env.below(4) == 0).then(|| {
                // Often enough for a few segments of the log.
                let more = if env.below(2) == 0 { 40 } else { 240 };
                env.sim_disk().used() + (env.below(more) << 14)
            }),
            strict_dir_sync: env.below(2) == 0,
            ..DiskFaults::default()
        };
        if self.silent {
            match env.below(9) {
                0..=2 => {
                    faults.bit_rot_ppm = 500_000;
                    faults.bit_rot_in = PAGE_FILE;
                }
                3 => faults.bit_rot_ppm = 100_000,
                4 => faults.lost_write_ppm = 10_000,
                5 => faults.dropped_write_ppm = 10_000,
                6 => faults.misdirected_write_ppm = 10_000,
                // The target half of a misdirected write, from any file,
                // without the lost source: judged exactly (broad review A2).
                7 => {
                    faults.stray_write_ppm = 10_000;
                    faults.stray_into = PAGE_FILE;
                }
                _ => {}
            }
        }
        faults
    }
}

/// Closes a database that no task uses any more.
async fn close(db: Rc<Database<SimEnv>>) -> Result<(), TableError> {
    match Rc::into_inner(db) {
        Some(db) => db.close().await,
        None => unreachable!("a task still uses the database"),
    }
}

/// Opens the database, works with it and closes it.
#[expect(clippy::too_many_lines, reason = "one round, step by step")]
async fn round(world: Rc<World>, p: Params, faults: Option<DiskFaults>) -> Result<(), String> {
    let env = world.env.clone();
    let may_fail = faults.is_some();
    env.sim_disk().set_faults(faults.unwrap_or_default());
    let explain = |e: Trouble| world.explain(e, may_fail);
    world.io_errors.set(env.sim_disk().io_errors());
    world.look()?;
    world.frees.set(env.below(4) > 0);
    let config = Config {
        free_trees: world.frees.get(),
        ..world.config.clone()
    };
    let db = match Database::open(env.clone(), config).await {
        Ok(db) => Rc::new(db),
        Err(e) => {
            world.durable.set(Lsn::new(u64::MAX));
            return explain(e.into()).map_err(|e| format!("opening: {e}"));
        }
    };
    world.id.replace(Some(db.store().log()));
    world.follow(Some(db.store().wal().clone()));
    let table = match world.compare(&db).await {
        Ok(table) => table,
        Err(e) => {
            world.closing(&db);
            let _ = close(db).await;
            return explain(e);
        }
    };
    if world.ahead.get() {
        // The rows are right, but the log will not have an image of that page
        // before its next change, and older faults no longer count.
        world.give_up();
        drop(table);
        let _ = close(db).await;
        return Ok(());
    }
    let is_sound = || !may_fail && !world.corrupt.get();
    if is_sound() {
        let done = world.exact(&db, &table, true).await;
        done.or_else(|e| explain(e).map_err(|e| format!("before the work: {e}")))?;
    }
    let mut tasks = Vec::new();
    for _ in 0..p.tasks {
        let (world, db, table) = (Rc::clone(&world), Rc::clone(&db), table.clone());
        let ops = world.env.below(u64::from(p.ops) + 1);
        tasks.push(env.spawn(async move {
            for _ in 0..ops {
                let done = if world.env.below(6) == 0 {
                    clients::transaction(&world, &db, &table).await
                } else if world.env.below(12) == 0 {
                    tables::transaction(&world, &db).await
                } else {
                    world.operate(&db, &table).await
                };
                let done = match done {
                    Err(Trouble::Deadlock) => {
                        world.count(|c| c.deadlocks += 1);
                        Ok(())
                    }
                    Err(e @ (Trouble::TooOld | Trouble::Crowded)) if world.tight => {
                        world.count(|c| match e {
                            Trouble::TooOld => c.too_old += 1,
                            _ => c.crowded += 1,
                        });
                        Ok(())
                    }
                    Err(Trouble::Full | Trouble::Evicted) if may_fail => {
                        world.read_when_full(&table).await
                    }
                    done => done,
                };
                // Others have transactions open.
                db.check_versions()?;
                // A page that an I/O error or a crash hides is left alone.
                let disk = world.env.sim_disk();
                let is_read = !disk.has_crashed() && disk.io_errors() == world.io_errors.get();
                if is_read && db.store().pool().distrusted() > 0 {
                    let e = "a free page seems to be in use".to_owned();
                    return world.explain(Trouble::Wrong(e), may_fail);
                }
                if let Err(e) = done {
                    return world.explain(e, may_fail);
                }
            }
            Ok(())
        }));
    }
    for _ in 0..env.below(3) {
        env.sleep(Duration::from_micros(env.below(9000))).await;
        match db.checkpoint().await {
            Ok(()) => world.count(|c| c.checkpoints += 1),
            Err(e) => {
                explain(e.into()).map_err(|e| format!("checkpoint: {e}"))?;
                break;
            }
        }
    }
    for task in tasks {
        task.await?;
    }
    if is_sound() {
        let done = world.exact(&db, &table, false).await;
        done.or_else(|e| explain(e).map_err(|e| format!("after the work: {e}")))?;
    }
    drop(table);
    world.closing(&db);
    if may_fail || world.corrupt.get() {
        return match close(db).await {
            Err(e) => explain(e.into()).map_err(|e| format!("close: {e}")),
            Ok(()) => Ok(()),
        };
    }
    verified(&world, db).await
}

/// Closes the database when nothing has failed, and checks its files.
async fn verified(world: &World, db: Rc<Database<SimEnv>>) -> Result<(), String> {
    let env = &world.env;
    let explain = |e: Trouble| world.explain(e, false);
    // The rollback of a transaction that was dropped may still go on. What it
    // logs during a checkpoint need not be in the page file afterwards, so
    // the one before the check is taken when nobody else does anything.
    if let Err(e) = close(db).await {
        return explain(e.into()).map_err(|e| format!("close: {e}"));
    }
    // The log of the last round too.
    world.chains()?;
    let db = match Database::open(env.clone(), world.config.clone()).await {
        Ok(db) => Rc::new(db),
        Err(e) => return explain(e.into()).map_err(|e| format!("opening again: {e}")),
    };
    world.follow(Some(db.store().wal().clone()));
    // The opening gives back what a crash or the closing has left.
    db.quiet().await;
    match db.check_owners().await {
        Ok(None) => {}
        Ok(Some(difference)) => return explain(Trouble::Wrong(difference)),
        Err(e) => return explain(e.into()).map_err(|e| format!("the owners: {e}")),
    }
    let done = db.checkpoint().await;
    let id = db.store().log().cluster_id;
    let end = db.store().wal().insert_position();
    if let Err(e) = done.and(close(db).await) {
        return explain(e.into()).map_err(|e| format!("last checkpoint: {e}"));
    }
    let report = match verify(env, id, end).await {
        Ok(report) => report,
        Err(e) => {
            return explain(Trouble::Corrupt(e.to_string()))
                .map_err(|e| format!("the closed database: {e}"));
        }
    };
    let others = tables::count_rows(&world.side.now.borrow());
    if report.tables.rows != world.now.borrow().len() as u64 + others {
        return Err("the closed database has other rows".into());
    }
    if (report.tables.dropped, report.tables.dropped_indexes) != (0, 0) {
        return Err("dropped trees are left in the closed database".into());
    }
    world.count(|c| {
        c.verified += 1;
        c.free += u32::from(report.free > 0);
    });
    Ok(())
}

/// Runs the scenario for one seed.
///
/// # Errors
/// The violation found.
pub fn run(p: &Params) -> Result<(), Failure> {
    run_counted(p).map(|_| ())
}

/// Like [`run`], and tells what happened.
///
/// # Errors
/// The violation found.
pub fn run_counted(p: &Params) -> Result<Coverage, Failure> {
    let env = SimEnv::new(p.seed, SimConfig::default());
    let fail = |message: String| Failure {
        scenario: p.scenario(),
        seed: p.seed,
        rounds: 0,
        message,
    };
    let stuck = |e| fail(format!("the simulator stopped: {e:?}"));
    let geometry = Geometry::new(1 << 20).ok_or_else(|| fail("bad segment size".into()))?;
    let tight = !p.silent && env.below(3) == 0;
    let world = Rc::new(World {
        env: env.clone(),
        config: Config {
            geometry,
            log_buffer: MIN_LOG_BUFFER,
            versions: if tight { MIN_VERSIONS } else { 16 << 20 },
            budget: MemoryBudget::root("table", Limit::Unlimited),
            max_frames: MAX_PINS + pick(&env, 40),
            grow_by: 16 * PAGE_SIZE as u64,
            apply: |_, _| false,
            check: |_| None,
            undo: |_| None,
            checkpoints: crate::checkpoints(&env),
            free_trees: true,
        },
        schema: schema(&env),
        now: RefCell::default(),
        base: RefCell::default(),
        since: RefCell::default(),
        acked: Cell::new(Lsn::ZERO),
        opened: Cell::new(0),
        crashed: Cell::new(0),
        highest: Cell::new(RowId::ZERO),
        given: RefCell::default(),
        moved: RefCell::default(),
        kept: Cell::new(RowId::ZERO),
        silent: p.silent,
        corrupt: Cell::new(false),
        log: RefCell::default(),
        id: RefCell::default(),
        durable: Cell::new(geometry.segment_start(1).unwrap_or(Lsn::ZERO)),
        ahead: Cell::new(false),
        tight,
        frees: Cell::new(true),
        io_errors: Cell::new(0),
        side: tables::Side::default(),
        coverage: Cell::default(),
    });
    let (e, budget) = (env.clone(), world.config.budget.clone());
    let created = env.block_on(async move { create(e, geometry, &budget).await });
    created.map_err(stuck)?.map_err(|e| fail(e.to_string()))?;
    for n in 0..=p.rounds {
        let faults = (n < p.rounds).then(|| world.faults());
        let ended = env.block_on(round(Rc::clone(&world), p.clone(), faults));
        ended
            .map_err(stuck)?
            .map_err(|e| fail(format!("round {n}: {e}")))?;
        world.follow(None);
        if world.corrupt.get() {
            break;
        }
        if env.below(3) == 0 {
            env.kill();
        } else {
            env.crash();
            world.crashed.set(env.sim_disk().injected().len());
        }
        env.sim_disk().set_faults(DiskFaults::default());
    }
    if world.corrupt.get() {
        return Ok(world.coverage.get());
    }
    // What the last crash left must hold all that was acknowledged.
    let check = Params {
        tasks: 0,
        ..p.clone()
    };
    let ended = env.block_on(round(Rc::clone(&world), check, None));
    ended
        .map_err(stuck)?
        .map_err(|e| fail(format!("after the last round: {e}")))?;
    Ok(world.coverage.get())
}

#[cfg(test)]
mod tests {
    use columnite_sys::Disk;
    use columnite_sys::buf::AlignedBuf;

    use super::*;

    fn sum(params: impl Fn(u64) -> Params) -> Coverage {
        let mut sum = Coverage::default();
        for seed in 0..150 {
            let c = run_counted(&params(seed)).unwrap_or_else(|f| panic!("{f}"));
            sum.opened += c.opened;
            sum.acked += c.acked;
            sum.lost += c.lost;
            sum.refused += c.refused;
            sum.moved += c.moved;
            sum.long += c.long;
            sum.checkpoints += c.checkpoints;
            sum.automatic += c.automatic;
            sum.pages += c.pages;
            sum.verified += c.verified;
            sum.full += c.full;
            sum.corrupt += c.corrupt;
            sum.rotten += c.rotten;
            sum.ahead += c.ahead;
            sum.survived += c.survived;
            sum.committed += c.committed;
            sum.undone += c.undone;
            sum.back += c.back;
            sum.released += c.released;
            sum.portions += c.portions;
            sum.restarted += c.restarted;
            sum.evicted += c.evicted;
            sum.cut += c.cut;
            sum.half += c.half;
            sum.older += c.older;
            sum.passed += c.passed;
            sum.told += c.told;
            sum.serialization += c.serialization;
            sum.deadlocks += c.deadlocks;
            sum.exact += c.exact;
            sum.waited += c.waited;
            sum.crowded += c.crowded;
            sum.too_old += c.too_old;
            sum.unprotected += c.unprotected;
            sum.dead += c.dead;
            sum.partly += c.partly;
            sum.free += c.free;
            sum.compared += c.compared;
            sum.created += c.created;
            sum.dropped += c.dropped;
            sum.no_table += c.no_table;
            sum.table_changed += c.table_changed;
            sum.indexed += c.indexed;
            sum.index_dropped += c.index_dropped;
            sum.by_index += c.by_index;
            sum.not_usable += c.not_usable;
            sum.no_index += c.no_index;
        }
        println!("{sum:?}");
        sum
    }

    #[test]
    fn damage_is_noticed() {
        let sum = sum(Params::silent);
        assert!(sum.corrupt > 20 && sum.rotten > 10, "{sum:?}");
        assert!(sum.survived > 20 && sum.verified > 40, "{sum:?}");
    }

    #[test]
    fn tables_survive_and_every_case_is_reached() {
        let sum = sum(Params::new);
        assert!(sum.full > 20 && sum.corrupt == 0, "{sum:?}");
        assert!(sum.opened > 400 && sum.acked > 10_000, "{sum:?}");
        assert!(sum.lost > 30 && sum.checkpoints > 100, "{sum:?}");
        assert!(sum.automatic > 300, "{sum:?}");
        assert!(sum.refused > 1000 && sum.moved > 150, "{sum:?}");
        assert!(sum.long > 20, "{sum:?}");
        // Transactions, and what they meet.
        assert!(sum.committed > 2000 && sum.undone > 1000, "{sum:?}");
        assert!(sum.back > 1000 && sum.restarted > 50, "{sum:?}");
        assert!(sum.released > 1000 && sum.portions > 90, "{sum:?}");
        assert!(sum.older > 1000 && sum.passed > 1000, "{sum:?}");
        assert!(sum.told > 80 && sum.serialization > 200, "{sum:?}");
        assert!(
            sum.exact == 2 * sum.verified && sum.cut > 20 && sum.half > 20 && sum.deadlocks > 20,
            "{sum:?}"
        );
        // A third of the seeds have little memory for versions.
        assert!(sum.waited > 50 && sum.crowded > 25, "{sum:?}");
        assert!(sum.created > 500 && sum.dropped > 200, "{sum:?}");
        // `partly` was 28 here. It depends on where the crashes fall.
        assert!(
            sum.dead > 50 && sum.partly > 15 && sum.free > 100 && sum.compared > 1000,
            "{sum:?}"
        );
        assert!(sum.no_table > 100 && sum.table_changed > 5, "{sum:?}");
        assert!(sum.indexed > 200 && sum.index_dropped > 100, "{sum:?}");
        assert!(sum.by_index > 500 && sum.no_index > 10, "{sum:?}");
        assert!(sum.not_usable > 5, "{sum:?}");
        assert!(sum.too_old > 40 && sum.unprotected > 40, "{sum:?}");
        // Two rounds of each seed have no faults: the last and the check after it.
        assert!(sum.pages > 3000 && sum.verified == 300, "{sum:?}");
    }

    /// A world for tests that say themselves what happens.
    fn quiet_world(env: &SimEnv, geometry: Geometry, schema: Schema) -> Rc<World> {
        Rc::new(World {
            env: env.clone(),
            config: Config {
                geometry,
                log_buffer: MIN_LOG_BUFFER,
                versions: 16 << 20,
                budget: MemoryBudget::root("table-test", Limit::Unlimited),
                max_frames: MAX_PINS + 8,
                grow_by: 16 * PAGE_SIZE as u64,
                apply: |_, _| false,
                check: |_| None,
                undo: |_| None,
                checkpoints: crate::checkpoints(env),
                free_trees: true,
            },
            schema,
            now: RefCell::default(),
            base: RefCell::default(),
            since: RefCell::default(),
            acked: Cell::new(Lsn::ZERO),
            opened: Cell::new(0),
            crashed: Cell::new(0),
            highest: Cell::new(RowId::ZERO),
            given: RefCell::default(),
            moved: RefCell::default(),
            kept: Cell::new(RowId::ZERO),
            silent: false,
            corrupt: Cell::new(false),
            log: RefCell::default(),
            id: RefCell::default(),
            durable: Cell::new(Lsn::new(u64::MAX)),
            ahead: Cell::new(false),
            tight: false,
            frees: Cell::new(true),
            io_errors: Cell::new(0),
            side: tables::Side::default(),
            coverage: Cell::default(),
        })
    }

    #[test]
    fn deleted_row_id_reused_after_crash_is_rejected() {
        let env = SimEnv::new(7, SimConfig::default());
        let geometry = Geometry::new(1 << 20).unwrap();
        let world = quiet_world(&env, geometry, schema(&env));
        let (e, budget) = (env.clone(), world.config.budget.clone());
        env.block_on(async move { create(e, geometry, &budget).await.unwrap() })
            .unwrap();
        let id2 = {
            let (e, w) = (env.clone(), Rc::clone(&world));
            env.block_on(async move {
                let db = Database::open(e, w.config.clone()).await.unwrap();
                let table = w.compare(&db).await.ok().unwrap();
                let cols = w.schema.columns.len();
                let r1: Row = (0..cols).map(|c| w.value(c)).collect();
                let u1 = table.insert(&r1).await.unwrap();
                let id1 = *u1.peek();
                w.new_id(id1).ok().unwrap();
                w.changed(&table, &u1, vec![(id1, Some(r1))])
                    .await
                    .ok()
                    .unwrap();

                // Second row with distinct values if needed; keep trying until
                // unique indexes accept it.
                let (u2, r2) = loop {
                    let candidate: Row = (0..cols).map(|c| w.value(c)).collect();
                    if let Ok(u2) = table.insert(&candidate).await {
                        break (u2, candidate);
                    }
                };
                let id2 = *u2.peek();
                w.new_id(id2).ok().unwrap();
                w.changed(&table, &u2, vec![(id2, Some(r2))])
                    .await
                    .ok()
                    .unwrap();

                // Delete `id2` and confirm durability before the crash.
                let del = table.delete(id2).await.unwrap();
                assert!(*del.peek());
                w.changed(&table, &del, vec![(id2, None)])
                    .await
                    .ok()
                    .unwrap();
                db.close().await.unwrap();
                id2
            })
            .unwrap()
        };
        env.crash();
        let (e, w) = (env.clone(), Rc::clone(&world));
        let reused = env
            .block_on(async move {
                let db = Database::open(e, w.config.clone()).await.unwrap();
                let _table = w.compare(&db).await.ok().unwrap();
                // Simulate a buggy engine giving out `id2` again after recovery.
                let res = w.new_id(id2).is_err();
                db.close().await.unwrap();
                res
            })
            .unwrap();
        assert!(
            reused,
            "checker failed to reject acknowledged RowId({id2}) re-issued after crash"
        );
    }

    #[test]
    fn a_flipped_bit_explains_only_its_own_slot() {
        let pool = "page 3 in slot 1 of pages/main.db: checksum mismatch: stored 0x1, computed 0x2";
        let verify = "pages/main.db: page 3: slot 12: checksum mismatch: stored 0x1, computed 0x2";
        assert!(names_slot(pool, 1) && !names_slot(pool, 10) && !names_slot(pool, 0));
        assert!(names_slot(verify, 12) && !names_slot(verify, 1) && !names_slot(verify, 0));
        assert!(!names_slot(
            "pages/main.db: page 3: slot 12: it is newer than the log",
            12
        ));
        assert!(names_slot("pages/main.db: checksum mismatch", 0));
        assert!(!names_slot("pages/main.db: slot 5 belongs to no page", 0));
        assert!(!names_slot("MANIFEST.a: checksum mismatch", 0));
    }

    fn test_world(seed: u64) -> World {
        let env = SimEnv::new(seed, SimConfig::default());
        let geometry = Geometry::new(1 << 20).unwrap();
        let budget = MemoryBudget::root("test", Limit::Unlimited);
        let e = env.clone();
        let b = budget.clone();
        env.block_on(async move { create(e, geometry, &b).await.unwrap() })
            .unwrap();
        World {
            env: env.clone(),
            config: Config {
                geometry,
                log_buffer: MIN_LOG_BUFFER,
                versions: 16 << 20,
                budget,
                max_frames: MAX_PINS + 8,
                grow_by: 16 * PAGE_SIZE as u64,
                apply: |_, _| false,
                check: |_| None,
                undo: |_| None,
                checkpoints: crate::checkpoints(&env),
                free_trees: true,
            },
            schema: schema(&env),
            now: RefCell::default(),
            base: RefCell::default(),
            since: RefCell::default(),
            acked: Cell::new(Lsn::ZERO),
            opened: Cell::new(0),
            crashed: Cell::new(0),
            highest: Cell::new(RowId::ZERO),
            given: RefCell::default(),
            moved: RefCell::default(),
            kept: Cell::new(RowId::ZERO),
            silent: true,
            corrupt: Cell::new(false),
            log: RefCell::default(),
            id: RefCell::default(),
            durable: Cell::new(Lsn::new(u64::MAX)),
            ahead: Cell::new(false),
            tight: false,
            frees: Cell::new(true),
            io_errors: Cell::new(0),
            side: tables::Side::default(),
            coverage: Cell::default(),
        }
    }

    #[test]
    fn explain_rejects_wrong_slot_substring_on_bit_rot() {
        // Seed until `BitRot` hits slot 1 or slot 2 of `pages/main.db`.
        for seed in 0..50 {
            let world = test_world(seed);
            world.env.sim_disk().set_faults(DiskFaults {
                bit_rot_ppm: 1_000_000,
                bit_rot_in: PAGE_FILE,
                ..DiskFaults::default()
            });
            world.env.crash();
            let faults = world.env.sim_disk().injected();
            let per_slot = (PAGE_SIZE / SECTOR) as u64;
            if let Some(f) = faults.first()
                && f.sector / per_slot >= 1
            {
                let flipped_slot = f.sector / per_slot;
                let untouched_slot = flipped_slot * 10;
                let unrelated = format!(
                    "page 99 in slot {untouched_slot} of pages/main.db: \
                     checksum mismatch: stored 0x1, computed 0x2"
                );
                let res = world.explain(Trouble::Corrupt(unrelated), true);
                assert!(
                    res.is_err(),
                    "bit rot in slot {flipped_slot} falsely excused checksum failure in untouched slot {untouched_slot}"
                );
                return;
            }
        }
        panic!("expected a seed hitting slot >= 1");
    }

    /// P2-A8: wrong rows are excused only by a page above the end of a log
    /// that a fault has hit, and never by one that was written too early.
    #[test]
    fn a_page_ahead_of_the_log_needs_a_lost_end() {
        let world = test_world(1);
        let disk = world.env.sim_disk();
        world.look().unwrap();
        let end = world.log_end().unwrap();
        // The first page as if a record behind the end had changed it.
        let ahead = Lsn::new(end.get() + 64);
        let mut file = disk.contents(PAGE_FILE).unwrap();
        let codec = PageCodec::new(FileHeader::decode(&file[..PAGE_SIZE]).unwrap().cluster_id);
        let page = &mut file[PAGE_SIZE..2 * PAGE_SIZE];
        let mut header = PageHeader::read_from(page).unwrap();
        header.page_lsn = ahead;
        header.write_to(page);
        codec.seal(Slot::new(1).unwrap(), page);
        let page = AlignedBuf::from_slice(page);
        let env = world.env.clone();
        world
            .env
            .block_on(async move {
                let disk = env.disk();
                let file = disk.open(PAGE_FILE).await.unwrap();
                let written = disk.write_at(file, PAGE_SIZE as u64, page).await.0;
                assert_eq!(written, Ok(PAGE_SIZE));
                disk.fsync(file).await.unwrap();
                disk.close(file).await.unwrap();
            })
            .unwrap();
        let wrong = || world.explain(Trouble::Wrong("a row changed".into()), false);

        world.look().unwrap();
        assert!(
            !world.ahead.get() && wrong().is_err(),
            "no fault hit the log"
        );

        disk.set_faults(DiskFaults {
            bit_rot_ppm: 1_000_000,
            bit_rot_in: DIRECTORY,
            ..DiskFaults::default()
        });
        world.env.crash();
        disk.set_faults(DiskFaults::default());
        world.crashed.set(disk.injected().len());
        assert!(wrong().is_err(), "nobody has looked for a page");
        world.durable.set(end);
        assert!(world.look().is_err(), "it was written before its log");
        world.durable.set(ahead);
        world.look().unwrap();
        assert!(world.ahead.get() && wrong().is_ok());
        assert_eq!(world.coverage.get().ahead, 1);
    }

    #[test]
    fn explain_rejects_single_manifest_bit_rot_refusal() {
        let world = test_world(1);
        // Both `MANIFEST.a` and `MANIFEST.b` are durable and untouched; inject bit rot in `.a` only.
        world.env.sim_disk().set_faults(DiskFaults {
            bit_rot_ppm: 1_000_000,
            bit_rot_in: "MANIFEST.a",
            ..DiskFaults::default()
        });
        world.env.crash();
        let faults = world.env.sim_disk().injected();
        assert_eq!(faults.len(), 1);
        assert!(
            !expect(&faults, 0).may_refuse,
            "P1-D12 requires tolerating one damaged manifest copy"
        );

        let res = world.explain(
            Trouble::Corrupt("no valid manifest: MANIFEST.a: bad; MANIFEST.b: bad".into()),
            true,
        );
        assert!(
            res.is_err(),
            "explain accepted refusal of the database when only one manifest copy had bit rot"
        );
    }

    #[test]
    fn checker_rejects_reused_deleted_row_id_after_crash() {
        let env = SimEnv::new(7, SimConfig::default());
        let geometry = Geometry::new(1 << 20).unwrap();
        let world = quiet_world(&env, geometry, schema(&env));
        env.block_on({
            let (env, world) = (env.clone(), Rc::clone(&world));
            async move {
                create(env.clone(), geometry, &world.config.budget)
                    .await
                    .unwrap();
                let db = Database::open(env.clone(), world.config.clone())
                    .await
                    .unwrap();
                let table = world.compare(&db).await.ok().unwrap();
                let r1: Row = (0..world.schema.columns.len())
                    .map(|c| world.value(c))
                    .collect();
                let a1 = table.insert(&r1).await.unwrap();
                let id1 = *a1.peek();
                world.new_id(id1).ok().unwrap();
                world
                    .changed(&table, &a1, vec![(id1, Some(r1))])
                    .await
                    .ok()
                    .unwrap();

                let r2: Row = (0..world.schema.columns.len())
                    .map(|c| world.value(c))
                    .collect();
                // Clear unique conflicts by deleting only after inserting if needed, or retry until distinct.
                let mut r2 = r2;
                let a2 = loop {
                    match table.insert(&r2).await {
                        Ok(a) => break a,
                        Err(TableError::Unique { .. }) => {
                            r2 = (0..world.schema.columns.len())
                                .map(|c| world.value(c))
                                .collect();
                        }
                        Err(e) => panic!("{e}"),
                    }
                };
                let id2 = *a2.peek();
                assert_eq!(id2, RowId::new(2));
                world.new_id(id2).ok().unwrap();
                world
                    .changed(&table, &a2, vec![(id2, Some(r2))])
                    .await
                    .ok()
                    .unwrap();

                // Durably delete RowId(2), then crash and reopen.
                let del = table.delete(id2).await.unwrap();
                assert!(*del.peek());
                world
                    .changed(&table, &del, vec![(id2, None)])
                    .await
                    .ok()
                    .unwrap();
            }
        })
        .unwrap();

        env.crash();

        env.block_on({
            let (env, world) = (env.clone(), Rc::clone(&world));
            async move {
                let db = Database::open(env.clone(), world.config.clone())
                    .await
                    .unwrap();
                let _table = world.compare(&db).await.ok().unwrap();
                // RowId(2) was durably acknowledged to a client before the crash;
                // handing it out again after recovery must be rejected by new_id!
                assert!(
                    world.new_id(RowId::new(2)).is_err(),
                    "checker accepted RowId(2) being handed out twice across a crash"
                );
                db.close().await.unwrap();
            }
        })
        .unwrap();
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn checker_rejects_undurable_update_unique_refusal() {
        use columnite_hot::page::{Column, numbered};

        let env = SimEnv::new(29, SimConfig::default());
        let geometry = Geometry::new(1 << 20).unwrap();
        let composite_schema = Schema {
            version: 1,
            columns: numbered([
                Column {
                    id: 1,
                    data_type: DataType::Text,
                    nullable: false,
                },
                Column {
                    id: 1,
                    data_type: DataType::Int4,
                    nullable: false,
                },
            ]),
            indexes: vec![IndexSchema {
                columns: vec![(0, false), (1, false)],
                unique: true,
            }],
        };
        let world = quiet_world(&env, geometry, composite_schema);

        let key_of = |i: usize| format!("k{i:02}-{}", "x".repeat(1600));
        let checker_verdict = env
            .block_on({
                let (env, world) = (env.clone(), Rc::clone(&world));
                async move {
                    create(env.clone(), geometry, &world.config.budget)
                        .await
                        .unwrap();
                    let db = Database::open(env.clone(), world.config.clone())
                        .await
                        .unwrap();
                    let wal = db.store().wal().clone();
                    let table = world.compare(&db).await.ok().unwrap();
                    let mut r_low = FIRST_ROW;
                    for i in 0..12 {
                        let col1 = if i == 11 { 2 } else { 1 };
                        let r = vec![Datum::Text(key_of(i).into()), Datum::Int4(col1)];
                        let ans = table.insert(&r).await.unwrap();
                        let id = *ans.peek();
                        if i == 0 {
                            r_low = id;
                        }
                        world.new_id(id).ok().unwrap();
                        world
                            .changed(&table, &ans, vec![(id, Some(r))])
                            .await
                            .ok()
                            .unwrap();
                    }

                    // Task A updates r_low's col1 to 2 and places it in World (before confirm finishes).
                    let u1 = table.update(r_low, &[(1, Datum::Int4(2))]).await.unwrap();
                    assert!(wal.durable() < u1.lsn());
                    let undurable_row = vec![Datum::Text(key_of(0).into()), Datum::Int4(2)];
                    let done = Change {
                        end: u1.lsn(),
                        rows: vec![(r_low, Some(undurable_row.clone()))],
                        tables: Vec::new(),
                    };
                    change(&mut world.now.borrow_mut(), &done);
                    world.since.borrow_mut().push(done);

                    // Task B begins while u1 is still undurable, updates r_low's col0 to key_of(11),
                    // and gets an immediate Err(TableError::Unique { index: 0 }) while wal.durable() < u1.lsn().
                    let before = world.since.borrow().len();
                    let undurable = wal.durable();
                    let res = table
                        .update(r_low, &[(0, Datum::Text(key_of(11).into()))])
                        .await;
                    assert_eq!(res, Err(TableError::Unique { index: 1.into() }));
                    // Since the review the refusal waits for u1.
                    let durable = wal.durable();
                    assert!(durable >= u1.lsn());

                    // The check that `World::update` makes since the review: it
                    // accepts the refusal now, and would refuse it at the
                    // durable end from before the wait.
                    let updated = |rows: &Rows| {
                        let mut new = rows.get(&r_low)?.clone();
                        new[0] = Datum::Text(key_of(11).into());
                        Some(new)
                    };
                    let now = world.check_durable_refusal(0, Some(r_low), updated, before, durable);
                    assert!(now.is_ok());
                    world.check_durable_refusal(0, Some(r_low), updated, before, undurable)
                }
            })
            .unwrap();

        assert!(
            checker_verdict.is_err(),
            "World::check_unique / durably_conflicts accepted a Unique refusal on Table::update \
             whose target row change was still undurable"
        );
    }

    #[test]
    fn explain_rejects_invariant_violations_after_misdirected_page_write() {
        let world = test_world(11);
        // Inject one misdirected write on `pages/main.db` in an earlier round, followed
        // by a crash and a successful opening (`opened = 1`).
        // Adapted: a stray write, the target half of a misdirected write; its
        // source half is a lost write, out of scope (P1-A7), and excused.
        world.env.sim_disk().set_faults(DiskFaults {
            stray_write_ppm: 1_000_000,
            stray_into: PAGE_FILE,
            ..DiskFaults::default()
        });
        let e = world.env.clone();
        world
            .env
            .block_on(async move {
                use columnite_sys::Disk;
                use columnite_sys::buf::AlignedBuf;
                let f = e.disk().open(PAGE_FILE).await.unwrap();
                while e.sim_disk().injected().is_empty() {
                    let (res, _) = e
                        .disk()
                        .write_at(f, (2 * PAGE_SIZE) as u64, AlignedBuf::zeroed(SECTOR))
                        .await;
                    res.unwrap();
                }
                e.disk().close(f).await.unwrap();
            })
            .unwrap();
        world.env.crash();
        world.env.sim_disk().set_faults(DiskFaults::default());
        let faults_len = world.env.sim_disk().injected().len();
        assert_eq!(faults_len, 1);
        world.crashed.set(faults_len);
        world.opened.set(faults_len);

        // Even in a subsequent fault-free round (`may_fail = false`), `StateCheck::Skip`
        // persists across `opened` and excuses non-corruption violations (`Trouble::Wrong`),
        // including duplicate unique keys, reused RowIds, and fabricated data returned as `Ok`
        // (contrary to P1-D12: misdirected writes are "detected (XX001) or repaired by redo;
        // never returned as data").
        let res = world.explain(Trouble::Wrong("index 0 has a key twice".into()), false);
        assert!(
            res.is_err(),
            "World::explain excused duplicate unique key / corrupted data returned as Ok in a fault-free round: {res:?}"
        );
    }

    /// A stray write in the page file excuses a refusal only if it names a
    /// slot that the copy hit, and no wrong answer (broad review A2).
    #[test]
    fn a_stray_write_excuses_only_its_own_slots() {
        let world = test_world(12);
        world.env.sim_disk().set_faults(DiskFaults {
            stray_write_ppm: 1_000_000,
            stray_into: PAGE_FILE,
            ..DiskFaults::default()
        });
        let e = world.env.clone();
        world
            .env
            .block_on(async move {
                use columnite_sys::Disk;
                use columnite_sys::buf::AlignedBuf;
                let f = e.disk().open(PAGE_FILE).await.unwrap();
                while e.sim_disk().injected().is_empty() {
                    let (res, _) = e
                        .disk()
                        .write_at(f, (2 * PAGE_SIZE) as u64, AlignedBuf::zeroed(SECTOR))
                        .await;
                    res.unwrap();
                }
                e.disk().close(f).await.unwrap();
            })
            .unwrap();
        world.env.sim_disk().set_faults(DiskFaults::default());
        let faults = world.env.sim_disk().injected();
        let stray = &faults[0];
        assert_eq!(stray.kind, FaultKind::StrayWrite);
        let per_slot = (PAGE_SIZE / SECTOR) as u64;
        let hit = stray.landed.unwrap() / per_slot;
        let error = |slot: u64| match slot {
            0 => format!("{PAGE_FILE}: the file header is damaged"),
            _ => format!("page 9 in slot {slot} of {PAGE_FILE}: checksum mismatch"),
        };
        // Not hit: no excuse; slot 1000 is far beyond the test file.
        let refused = world.explain(Trouble::Corrupt(error(1000)), false);
        assert!(refused.is_err(), "{refused:?}");
        assert!(!world.corrupt.get());
        let wrong = world.explain(Trouble::Wrong("a row changed".into()), false);
        assert!(wrong.is_err(), "{wrong:?}");
        let excused = world.explain(Trouble::Corrupt(error(hit)), false);
        assert_eq!(excused, Ok(()));
        assert!(world.corrupt.get());
    }
}
