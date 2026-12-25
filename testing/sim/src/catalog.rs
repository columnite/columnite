// SPDX-License-Identifier: AGPL-3.0-only

//! The catalog under crashes and a full disk (P2-A9, "Done when").
//!
//! Clients create, drop and look up tables and indexes by a few names, which
//! both kinds share, in transactions of several statements with savepoints at
//! both levels. Some calls are dropped in the middle. The model has the
//! definitions by their names after each commit. So everything that a call
//! says is compared with what it can have seen: a lookup with its snapshot, a
//! change with the last commit, a refusal with any state since it began.
//!
//! Each table has one row with a number that no other table has. It shows that
//! a name leads to the right storage. What rows and indexes do otherwise is
//! the business of the scenario `table`.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::Duration;

use columnite_base::error::{SqlError, SqlState};
use columnite_base::id::Lsn;
use columnite_base::memory::{Limit, MemoryBudget};
use columnite_buffer::page::PAGE_SIZE;
use columnite_catalog::{
    Catalog, CatalogError, IndexDef, NewColumn, NewIndex, NewTable, SchemaId, TableDef,
};
use columnite_storage::create::create;
use columnite_storage::database::{MIN_LOG_BUFFER, MIN_VERSIONS};
use columnite_storage::store::Config;
use columnite_storage::table::{FIRST_ROW, MAX_PINS, TableError};
use columnite_storage::transaction::{Level, Savepoint, Statement, Transaction, TransactionError};
use columnite_storage::verify::verify;
use columnite_sys::Env;
use columnite_sys::rng::Rng;
use columnite_sys::sim::{DiskFaults, SimConfig, SimEnv};
use columnite_types::{DataType, Datum};
use columnite_wal::segment::Geometry;

use crate::Failure;
use crate::table::cut;

/// Scenario parameters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Params {
    /// Seed of the environment.
    pub seed: u64,
    /// Openings with faults. One without follows.
    pub rounds: u32,
    /// Clients at the same time.
    pub clients: u32,
    /// Transactions of a client in a round.
    pub transactions: u32,
}

impl Params {
    /// Default parameters for `seed`.
    #[must_use]
    pub const fn new(seed: u64) -> Self {
        Self {
            seed,
            rounds: 3,
            clients: 4,
            transactions: 8,
        }
    }
}

/// Counts of what happened, to prove that the scenario reaches it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Coverage {
    /// Openings that succeeded.
    pub opened: u32,
    /// Commits that an opening did not find.
    pub lost: u32,
    /// Transactions with DDL that were committed.
    pub committed: u32,
    /// Tables created.
    pub created: u32,
    /// Tables dropped.
    pub dropped: u32,
    /// Indexes created on a table that was there.
    pub indexed: u32,
    /// Indexes dropped.
    pub index_dropped: u32,
    /// Names that were there already.
    pub duplicate: u32,
    /// Those of them that were not, when the call began.
    pub raced: u32,
    /// Names that were not there.
    pub missing: u32,
    /// Those of them that were, when the call began.
    pub vanished: u32,
    /// Names of the wrong kind.
    pub wrong_kind: u32,
    /// Definitions that somebody else had changed since the snapshot.
    pub serialization: u32,
    /// Lookups that found a table.
    pub found: u32,
    /// Those of them that others had dropped or changed.
    pub old: u32,
    /// Calls that were dropped in the middle.
    pub cut: u32,
    /// Those of them that had changed something.
    pub half: u32,
    /// Rollbacks to a savepoint.
    pub back: u32,
    /// Calls refused because the disk was full.
    pub full: u32,
    /// Calls refused because the memory for versions was needed.
    pub memory: u32,
    /// Deadlocks.
    pub deadlocks: u32,
    /// Closed databases whose files were checked, with free pages.
    pub verified: u32,
}

/// A table with its number.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    table: TableDef,
    number: i32,
}

/// The tables by their names.
type Model = BTreeMap<String, Entry>;

/// What a transaction did.
#[derive(Clone, Debug)]
enum Step {
    /// A definition is new, or another one.
    Set(Entry),
    Dropped(String),
}

fn apply(model: &mut Model, steps: &[Step]) {
    for step in steps {
        match step {
            Step::Set(entry) => model.insert(entry.table.name.clone(), entry.clone()),
            Step::Dropped(name) => model.remove(name),
        };
    }
}

/// What a name is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Table,
    Index,
}

fn kind(model: &Model, name: &str) -> Option<Kind> {
    if model.contains_key(name) {
        return Some(Kind::Table);
    }
    owner(model, name).map(|_| Kind::Index)
}

/// The table of an index.
fn owner<'a>(model: &'a Model, index: &str) -> Option<&'a Entry> {
    let mut tables = model.values();
    tables.find(|entry| entry.table.indexes.iter().any(|i| i.name == index))
}

/// With so few names clients meet, and indexes meet tables.
const NAMES: [&str; 6] = ["a", "b", "c", "d", "e", "f"];
/// The most tables that one seed creates.
const MOST: u32 = 200;
/// The same for later indexes.
const MOST_INDEXES: u32 = 200;

struct World {
    env: SimEnv,
    config: Config,
    /// There is little memory for versions.
    tight: bool,
    /// The states since the last opening, and where their commits end.
    states: RefCell<Vec<(Lsn, Model)>>,
    acked: Cell<Lsn>,
    /// The last number that was given to a table.
    number: Cell<i32>,
    created: Cell<u32>,
    indexed: Cell<u32>,
    coverage: Cell<Coverage>,
}

/// Why something ended.
enum Trouble {
    /// The disk has stopped.
    Fault,
    /// The disk is full.
    Full,
    /// The memory for versions was needed.
    Memory,
    Deadlock,
    /// A violation.
    Wrong(String),
}

impl From<CatalogError> for Trouble {
    fn from(e: CatalogError) -> Self {
        let memory = TableError::Transaction(TransactionError::TooOld).sqlstate();
        if let CatalogError::Storage(TableError::Transaction(TransactionError::VersionMemory {
            ..
        })) = e
        {
            return Self::Memory;
        }
        match e.sqlstate() {
            SqlState::IO_ERROR => Self::Fault,
            SqlState::DISK_FULL => Self::Full,
            SqlState::DEADLOCK_DETECTED => Self::Deadlock,
            state if state == memory => Self::Memory,
            _ => Self::Wrong(format!("{e:?}")),
        }
    }
}

impl From<TableError> for Trouble {
    fn from(e: TableError) -> Self {
        CatalogError::from(e).into()
    }
}

impl From<TransactionError> for Trouble {
    fn from(e: TransactionError) -> Self {
        CatalogError::from(e).into()
    }
}

fn wrong<T>(message: impl Into<String>) -> Result<T, Trouble> {
    Err(Trouble::Wrong(message.into()))
}

impl World {
    fn count(&self, f: impl FnOnce(&mut Coverage)) {
        let mut c = self.coverage.get();
        f(&mut c);
        self.coverage.set(c);
    }

    fn pick(&self, n: usize) -> usize {
        usize::try_from(self.env.below(n as u64)).unwrap_or(0)
    }

    fn name(&self) -> String {
        NAMES[self.pick(NAMES.len())].to_owned()
    }

    /// What is committed.
    fn now(&self) -> Model {
        let states = self.states.borrow();
        states
            .last()
            .map(|state| state.1.clone())
            .unwrap_or_default()
    }

    /// Whether what a client has met is no violation.
    fn explain(&self, trouble: Trouble, may_fail: bool) -> Result<(), String> {
        match trouble {
            Trouble::Fault | Trouble::Full if may_fail => Ok(()),
            Trouble::Fault => Err("an I/O error without faults".into()),
            Trouble::Full => Err("a full disk without faults".into()),
            Trouble::Memory if self.tight => Ok(()),
            Trouble::Memory => Err("the memory for versions was needed".into()),
            Trouble::Deadlock => Err("a deadlock of nobody".into()),
            Trouble::Wrong(e) => Err(e),
        }
    }

    fn index(&self, name: String) -> NewIndex {
        NewIndex {
            name,
            unique: self.env.below(2) == 0,
            primary: false,
            columns: match self.env.below(3) {
                0 => vec![("number".into(), true)],
                1 => vec![("text".into(), false)],
                _ => vec![("text".into(), false), ("number".into(), false)],
            },
        }
    }

    /// A table with some of the names.
    fn table(&self, name: String) -> NewTable {
        let env = &self.env;
        let column = |name: &str, data_type, nullable| NewColumn {
            name: name.into(),
            data_type,
            nullable,
            default: (env.below(3) == 0).then(|| "x".repeat(self.pick(1000))),
        };
        let mut columns = vec![
            column("number", DataType::Int4, false),
            column("text", DataType::Text, true),
        ];
        // Each column is a row of the catalog, so many of them fill a small
        // memory for versions.
        let wide = self.tight && env.below(3) == 0;
        for n in 0..self.pick(if wide { 250 } else { 4 }) {
            columns.push(column(&format!("more{n}"), DataType::Int8, true));
        }
        let mut names: Vec<_> = NAMES.iter().filter(|&&other| *other != name).collect();
        let mut indexes = Vec::new();
        for n in 0..self.pick(3) {
            let name = names.swap_remove(self.pick(names.len()));
            let mut index = self.index((*name).to_owned());
            if n == 0 && env.below(2) == 0 {
                index.columns = vec![("number".into(), false)];
                (index.unique, index.primary) = (true, true);
            }
            indexes.push(index);
        }
        NewTable {
            schema: SchemaId::PUBLIC,
            name,
            columns,
            indexes,
        }
    }

    /// Reads the catalog and all numbers when nobody else does anything.
    async fn read_all(&self, catalog: &Catalog<SimEnv>) -> Result<Model, Trouble> {
        catalog.check().await?;
        let mut t = catalog.database().begin(Level::ReadCommitted);
        let statement = t.statement()?;
        let mut model = Model::new();
        for table in catalog.tables(&statement, SchemaId::PUBLIC).await? {
            let number = number(catalog, &statement, &table).await?;
            let name = table.name.clone();
            if model.insert(name, Entry { table, number }).is_some() {
                return wrong("two tables have one name");
            }
        }
        Ok(model)
    }

    /// Compares what an opening has found with the states before.
    async fn recovered(&self, catalog: &Catalog<SimEnv>) -> Result<(), Trouble> {
        let found = self.read_all(catalog).await?;
        let mut states = self.states.borrow_mut();
        let acked = |state: &&(Lsn, Model)| state.0 <= self.acked.get();
        let first = states.iter().take_while(acked).count().saturating_sub(1);
        let at = states[first..].iter().rposition(|state| state.1 == found);
        let Some(at) = at else {
            return wrong(format!(
                "after an opening there is {found:?}, but {:?} was acknowledged",
                states[first].1
            ));
        };
        let lost = states.len() - 1 - first - at;
        self.count(|c| {
            c.opened += 1;
            c.lost += u32::try_from(lost).unwrap_or(0);
        });
        *states = vec![(Lsn::ZERO, found)];
        self.acked.set(Lsn::ZERO);
        Ok(())
    }

    fn faults(&self) -> DiskFaults {
        let env = &self.env;
        let disk = env.sim_disk();
        DiskFaults {
            crash_after_io: (env.below(4) != 0).then(|| disk.io_count() + 1 + env.below(300)),
            torn_ppm: 600_000,
            capacity: (env.below(3) == 0).then(|| disk.used() + (env.below(100) << 14)),
            ..DiskFaults::default()
        }
    }
}

/// The number of a table, which has only one row.
async fn number(
    catalog: &Catalog<SimEnv>,
    statement: &Statement<SimEnv>,
    table: &TableDef,
) -> Result<i32, Trouble> {
    let storage = catalog.open_table(statement, table).await?;
    let rows = storage.scan_in(statement, FIRST_ROW).await?.rows;
    match &rows[..] {
        [(_, row)] => match row[0] {
            Datum::Int4(number) => Ok(number),
            _ => wrong(format!("table {} has the row {row:?}", table.name)),
        },
        _ => wrong(format!("table {} has {} rows", table.name, rows.len())),
    }
}

/// A DDL that is under way.
struct Ddl<'a> {
    /// What it changes, if that has to be there.
    target: Option<(Kind, &'a str)>,
    /// The names that it wants to give.
    new: Vec<&'a str>,
    /// The number of states when it began.
    from: usize,
    /// What a statement saw then.
    before: Model,
}

impl Ddl<'_> {
    /// The table that it changes, in what its first statement saw.
    fn table(&self) -> Option<&Entry> {
        match self.target? {
            (Kind::Table, name) => self.before.get(name),
            (Kind::Index, name) => owner(&self.before, name),
        }
    }
}

/// Whether an index is as it was wanted, and new.
fn is_index(index: &IndexDef, new: &NewIndex, table: &TableDef) -> bool {
    let id = |name: &String| {
        let mut columns = table.columns.iter();
        columns.find(|column| column.name == *name).map(|c| c.id)
    };
    let wanted = new.columns.iter().map(|(name, desc)| (id(name), *desc));
    let columns = index.columns.iter().map(|&(id, desc)| (Some(id), desc));
    (&index.name, index.unique, index.primary) == (&new.name, new.unique, new.primary)
        && index.id == index.storage
        && wanted.eq(columns)
}

struct Client<'a> {
    world: &'a World,
    catalog: &'a Catalog<SimEnv>,
    t: Transaction<SimEnv>,
    level: Level,
    /// That of the first statement, in REPEATABLE READ, and where its commit
    /// ends.
    snapshot: Option<(Lsn, Model)>,
    steps: Vec<Step>,
}

/// Runs one transaction.
async fn transaction(world: &World, catalog: &Catalog<SimEnv>) -> Result<(), Trouble> {
    let env = &world.env;
    let level = if env.below(2) == 0 {
        Level::ReadCommitted
    } else {
        Level::RepeatableRead
    };
    let mut client = Client {
        world,
        catalog,
        t: catalog.database().begin(level),
        level,
        snapshot: None,
        steps: Vec::new(),
    };
    let mut point: Option<(Savepoint, usize)> = None;
    for _ in 0..=env.below(5) {
        if env.below(3) == 0 {
            point = Some((client.t.savepoint()?, client.steps.len()));
        }
        if env.below(4) == 0 {
            // The client goes away in the middle.
            if let Some(done) = cut(1 + env.below(12), client.step()).await {
                done?;
            } else {
                let failed = client.t.has_failed();
                world.count(|c| {
                    c.cut += 1;
                    c.half += u32::from(failed);
                });
            }
        } else {
            client.step().await?;
        }
        if env.below(3) == 0 {
            env.sleep(Duration::from_micros(env.below(3000))).await;
        }
        if client.t.has_failed() || env.below(8) == 0 {
            let Some((savepoint, steps)) = point else {
                break;
            };
            client.t.rollback_to(savepoint).await?;
            client.steps.truncate(steps);
            world.count(|c| c.back += 1);
        }
    }
    if client.t.has_failed() || env.below(6) == 0 {
        if env.below(2) == 0 {
            client.t.rollback().await?;
        }
        return Ok(());
    }
    client.commit().await
}

impl Client<'_> {
    /// A state with the own changes.
    fn with_own(&self, mut model: Model) -> Model {
        apply(&mut model, &self.steps);
        model
    }

    /// What a change finds: the last commit and the own changes.
    fn newest(&self) -> Model {
        self.with_own(self.world.now())
    }

    /// What a statement that begins now sees.
    fn seen(&mut self) -> Model {
        let last = self.world.states.borrow().last().cloned();
        let now = last.unwrap_or_default();
        let model = match self.level {
            Level::ReadCommitted => now.1,
            Level::RepeatableRead => self.snapshot.get_or_insert(now).1.clone(),
        };
        self.with_own(model)
    }

    /// The states since there were `from`, each with the end of its commit.
    fn states_since(&self, from: usize) -> Vec<(Lsn, Model)> {
        let states = self.world.states.borrow();
        let since = states[from - 1..].iter();
        since
            .map(|(end, model)| (*end, self.with_own(model.clone())))
            .collect()
    }

    /// Notes that a DDL begins, which takes a snapshot in this step.
    fn begin<'n>(&mut self, target: Option<(Kind, &'n str)>, new: Vec<&'n str>) -> Ddl<'n> {
        Ddl {
            target,
            new,
            from: self.world.states.borrow().len(),
            before: self.seen(),
        }
    }

    /// Checks that a DDL could succeed.
    fn succeeded(&self, ddl: &Ddl<'_>, newest: &Model) -> Result<(), Trouble> {
        if self.t.has_failed() {
            return wrong("a DDL has succeeded and failed its transaction");
        }
        // CREATE TABLE has only one statement that looks names up. The others
        // may have begun again.
        let keeps = self.level == Level::RepeatableRead;
        for name in &ddl.new {
            let seen = (keeps || ddl.target.is_none()) && kind(&ddl.before, name).is_some();
            if seen || kind(newest, name).is_some() {
                return wrong(format!("{name} was created twice"));
            }
        }
        if ddl.target.is_some() && keeps {
            let old = ddl.table();
            if old.is_none() || old != old.and_then(|old| newest.get(&old.table.name)) {
                return wrong(format!("{old:?} was changed, but is not so any more"));
            }
        }
        Ok(())
    }

    async fn step(&mut self) -> Result<(), Trouble> {
        let name = self.world.name();
        match self.world.env.below(10) {
            0..=2 => self.create_table(name).await,
            3 => self.drop_table(&name).await,
            4..=5 => self.create_index(&name).await,
            6 => self.drop_index(&name).await,
            _ => self.look_up(&name).await,
        }
    }

    /// Looks a name up, and reads the table that it leads to, while others go
    /// on.
    async fn look_up(&mut self, name: &str) -> Result<(), Trouble> {
        let (world, catalog) = (self.world, self.catalog);
        let expected = self.seen();
        let statement = self.t.statement()?;
        let wait = async || {
            if world.env.below(3) == 0 {
                let time = Duration::from_micros(world.env.below(3000));
                world.env.sleep(time).await;
            }
        };
        wait().await;
        if world.env.below(6) == 0 {
            let mut all: Vec<_> = expected.values().map(|entry| &entry.table).collect();
            all.sort_by_key(|table| table.id);
            let found = catalog.tables(&statement, SchemaId::PUBLIC).await?;
            if !found.iter().eq(all.iter().copied()) {
                return wrong(format!("there are the tables {found:?}, not {all:?}"));
            }
            wait().await;
        }
        let found = catalog.table(&statement, SchemaId::PUBLIC, name).await;
        let found = match found {
            Err(CatalogError::WrongKind(_)) if kind(&expected, name) == Some(Kind::Index) => {
                world.count(|c| c.wrong_kind += 1);
                return Ok(());
            }
            found => found?,
        };
        let entry = expected.get(name);
        if found.as_ref() != entry.map(|entry| &entry.table) || owner(&expected, name).is_some() {
            return wrong(format!("{name} is {found:?}, not {entry:?}"));
        }
        let (Some(found), Some(entry)) = (found, entry) else {
            return Ok(());
        };
        wait().await;
        let number = number(catalog, &statement, &found).await?;
        if number != entry.number {
            return wrong(format!("table {name} has the row {number}, not {entry:?}"));
        }
        let is_old = self.newest().get(name) != Some(entry);
        world.count(|c| {
            c.found += 1;
            c.old += u32::from(is_old);
        });
        Ok(())
    }

    async fn create_table(&mut self, name: String) -> Result<(), Trouble> {
        let world = self.world;
        if world.created.get() == MOST {
            return Ok(());
        }
        let new = world.table(name.clone());
        let names = std::iter::once(&new.name).chain(new.indexes.iter().map(|i| &i.name));
        let ddl = self.begin(None, names.map(String::as_str).collect());
        // The number comes with the table, or neither does.
        let mut t = self.t.several();
        let done = self.catalog.create_table(&mut t, new.clone()).await;
        let table = match done {
            Ok(table) => table,
            Err(e) => {
                if matches!(e, CatalogError::Duplicate(_)) {
                    t.done();
                } else {
                    drop(t);
                }
                return self.refused(e, &ddl);
            }
        };
        world.created.set(world.created.get() + 1);
        let number = world.number.get() + 1;
        world.number.set(number);
        if world.env.below(4) == 0 {
            // It may be dropped between two calls.
            let time = Duration::from_micros(world.env.below(500));
            world.env.sleep(time).await;
        }
        let statement = t.statement()?;
        let storage = self.catalog.open_table(&statement, &table).await?;
        let mut row = vec![Datum::Null; table.columns.len()];
        row[0] = Datum::Int4(number);
        storage.insert_in(&mut t, &row).await?;
        t.done();

        let newest = self.newest();
        self.succeeded(&ddl, &newest)?;
        let columns = table.columns.iter().zip(1..).zip(&new.columns);
        let mut columns = columns.map(|((column, id), new)| {
            column.id == id
                && column.name == new.name
                && column.data_type == new.data_type
                && column.nullable == new.nullable
                && column.default == new.default
        });
        let mut indexes = table.indexes.iter().zip(&new.indexes);
        let is_right = table.name == name
            && table.version == 1
            && table.id == table.storage
            && table.columns.len() == new.columns.len()
            && columns.all(|right| right)
            && table.indexes.len() == new.indexes.len()
            && indexes.all(|(index, new)| is_index(index, new, &table));
        if !is_right {
            return wrong(format!("{new:?} was created as {table:?}"));
        }
        self.steps.push(Step::Set(Entry { table, number }));
        world.count(|c| c.created += 1);
        Ok(())
    }

    async fn drop_table(&mut self, name: &str) -> Result<(), Trouble> {
        let ddl = self.begin(Some((Kind::Table, name)), Vec::new());
        let done = self.catalog.drop_table(&mut self.t, SchemaId::PUBLIC, name);
        let dropped = match done.await {
            Ok(dropped) => dropped,
            Err(e) => return self.refused(e, &ddl),
        };
        let newest = self.newest();
        self.succeeded(&ddl, &newest)?;
        if newest.get(name).map(|entry| &entry.table) != Some(&dropped) {
            return wrong(format!(
                "{dropped:?} was dropped, not {:?}",
                newest.get(name)
            ));
        }
        self.steps.push(Step::Dropped(name.to_owned()));
        self.world.count(|c| c.dropped += 1);
        Ok(())
    }

    async fn create_index(&mut self, name: &str) -> Result<(), Trouble> {
        let world = self.world;
        if world.indexed.get() == MOST_INDEXES {
            return Ok(());
        }
        world.indexed.set(world.indexed.get() + 1);
        let new = world.index(world.name());
        let ddl = self.begin(Some((Kind::Table, name)), vec![&new.name]);
        let done = self
            .catalog
            .create_index(&mut self.t, SchemaId::PUBLIC, name, new.clone());
        let table = match done.await {
            Ok(table) => table,
            Err(e) => return self.refused(e, &ddl),
        };
        let newest = self.newest();
        let Some(old) = newest.get(name) else {
            return wrong(format!("{table:?} got an index, but is not there"));
        };
        self.succeeded(&ddl, &newest)?;
        let mut expected = old.table.clone();
        expected.version += 1;
        let index = table.indexes.last().cloned();
        let is_right = index.as_ref();
        let is_right = is_right.is_some_and(|index| is_index(index, &new, &table));
        expected.indexes.extend(index);
        self.changed(is_right, table, &expected, old.number)?;
        world.count(|c| c.indexed += 1);
        Ok(())
    }

    async fn drop_index(&mut self, name: &str) -> Result<(), Trouble> {
        let ddl = self.begin(Some((Kind::Index, name)), Vec::new());
        let done = self.catalog.drop_index(&mut self.t, SchemaId::PUBLIC, name);
        let table = match done.await {
            Ok(table) => table,
            Err(e) => return self.refused(e, &ddl),
        };
        let newest = self.newest();
        let Some(old) = owner(&newest, name) else {
            return wrong(format!("the index {name} was dropped, but is not there"));
        };
        self.succeeded(&ddl, &newest)?;
        let mut indexes = old.table.indexes.iter();
        if indexes.any(|index| index.name == name && index.primary) {
            return wrong(format!("the primary index {name} was dropped"));
        }
        let mut expected = old.table.clone();
        expected.version += 1;
        expected.indexes.retain(|index| index.name != name);
        self.changed(true, table, &expected, old.number)?;
        self.world.count(|c| c.index_dropped += 1);
        Ok(())
    }

    /// Notes another definition of a table that was there.
    fn changed(
        &mut self,
        is_right: bool,
        table: TableDef,
        expected: &TableDef,
        number: i32,
    ) -> Result<(), Trouble> {
        if !is_right || table != *expected {
            return wrong(format!("a table is {table:?} now, not {expected:?}"));
        }
        self.steps.push(Step::Set(Entry { table, number }));
        Ok(())
    }

    /// Checks that a refusal has a reason, in a state that the transaction
    /// says it depends on: the client may hear of it when that is durable.
    fn refused(&mut self, e: CatalogError, ddl: &Ddl<'_>) -> Result<(), Trouble> {
        let (failed, target) = (self.t.has_failed(), ddl.target);
        let depends = self.t.txn().depends_on();
        let since = self.states_since(ddl.from);
        // What its statements can have seen.
        let seen = match &self.snapshot {
            Some((end, _)) => vec![(*end, ddl.before.clone())],
            None => since.clone(),
        };
        let any = |states: &[(Lsn, Model)], is: &dyn Fn(&Model) -> bool| {
            states
                .iter()
                .any(|(end, model)| *end <= depends && is(model))
        };
        let has_reason = match &e {
            CatalogError::Duplicate(name) => {
                let is_there = |model: &Model| kind(model, name).is_some();
                self.world.count(|c| {
                    c.duplicate += 1;
                    c.raced += u32::from(!is_there(&ddl.before));
                });
                // Found by a lookup, it is nothing to do. The unique index knows
                // also what no statement has seen, but only at the end.
                let is_early = any(&seen, &is_there);
                let has_right_end = match target {
                    None => failed != is_there(&ddl.before),
                    Some(_) => failed || is_early,
                };
                ddl.new.contains(&name.as_str())
                    && has_right_end
                    && (is_early || any(&since, &is_there))
            }
            CatalogError::NoTable(name) | CatalogError::NoIndex(name) => {
                self.world.count(|c| {
                    c.missing += 1;
                    c.vanished += u32::from(kind(&ddl.before, name).is_some());
                });
                let wanted = match e {
                    CatalogError::NoTable(_) => Kind::Table,
                    _ => Kind::Index,
                };
                !failed
                    && target == Some((wanted, name))
                    && any(&seen, &|model| kind(model, name).is_none())
            }
            CatalogError::WrongKind(name) => {
                self.world.count(|c| c.wrong_kind += 1);
                // The client gets an error.
                self.t.fail();
                target.is_some_and(|(wanted, target)| {
                    let is_other =
                        |model: &Model| kind(model, name).is_some_and(|kind| kind != wanted);
                    target == name && any(&seen, &is_other)
                })
            }
            CatalogError::IsPrimary(name) => {
                let is_primary = |model: &Model| {
                    let indexes = owner(model, name).map(|entry| &entry.table.indexes);
                    let mut indexes = indexes.into_iter().flatten();
                    indexes.any(|index| index.name == *name && index.primary)
                };
                // Its own table was locked before, so this need not have failed it.
                self.t.fail();
                target == Some((Kind::Index, name)) && any(&seen, &is_primary)
            }
            CatalogError::Storage(TableError::Serialization) => {
                self.world.count(|c| c.serialization += 1);
                // The table that it sees is not so any more.
                let newest = self.newest();
                let old = ddl.table();
                let now = old.and_then(|old| newest.get(&old.table.name));
                failed && self.level == Level::RepeatableRead && old.is_some() && old != now
            }
            _ => return Err(e.into()),
        };
        if !has_reason {
            return wrong(format!(
                "{e:?}, failed: {failed}, depends on {depends}, seen: {seen:?}, since: {since:?}"
            ));
        }
        Ok(())
    }

    async fn commit(self) -> Result<(), Trouble> {
        let (world, steps) = (self.world, self.steps);
        let done = self.t.commit().await?;
        if !steps.is_empty() {
            let mut now = world.now();
            apply(&mut now, &steps);
            world.states.borrow_mut().push((done.end, now));
            world.count(|c| c.committed += 1);
        }
        let wal = self.catalog.database().store().wal();
        let durable = wal.wait_durable(done.end).await;
        durable.map_err(|e| Trouble::from(TableError::Store(e.into())))?;
        world.acked.set(world.acked.get().max(done.end));
        Ok(())
    }
}

/// Opens the catalog, compares it and lets clients work.
async fn round(world: Rc<World>, p: Params, may_fail: bool) -> Result<(), String> {
    let io_errors = world.env.sim_disk().io_errors();
    let env = world.env.clone();
    let catalog = match Catalog::open(env.clone(), world.config.clone()).await {
        Ok(catalog) => Rc::new(catalog),
        Err(e) => {
            let explained = world.explain(e.into(), may_fail);
            return explained.map_err(|e| format!("opening: {e}"));
        }
    };
    let mut done = world.recovered(&catalog).await;
    if done.is_ok() {
        let mut tasks = Vec::new();
        for _ in 0..p.clients {
            let (world, catalog) = (Rc::clone(&world), Rc::clone(&catalog));
            tasks.push(env.spawn(async move {
                for _ in 0..p.transactions {
                    match transaction(&world, &catalog).await {
                        Ok(()) => {}
                        Err(Trouble::Deadlock) => world.count(|c| c.deadlocks += 1),
                        Err(Trouble::Memory) if world.tight => {
                            let counts = catalog.database().version_counts();
                            if counts.unprotected + counts.own + counts.refused == 0 {
                                return Err("versions are gone without need".into());
                            }
                            world.count(|c| c.memory += 1);
                        }
                        Err(Trouble::Full) if may_fail => world.count(|c| c.full += 1),
                        Err(e) => return world.explain(e, may_fail),
                    }
                    catalog.database().check_versions()?;
                    // A page that an I/O error or a crash hides is left alone.
                    let disk = world.env.sim_disk();
                    let is_read = !disk.has_crashed() && disk.io_errors() == io_errors;
                    if is_read && catalog.database().store().pool().distrusted() > 0 {
                        return Err("a free page seems to be in use".into());
                    }
                }
                Ok(())
            }));
        }
        for task in tasks {
            task.await?;
        }
        if !may_fail {
            catalog.database().quiet().await;
            done = match world.read_all(&catalog).await {
                Ok(found) if found != world.now() => {
                    wrong(format!("there is {found:?}, not {:?}", world.now()))
                }
                Ok(_) if catalog.database().version_counts().used > 0 => {
                    // Its own snapshot has ended.
                    wrong("versions are left that nobody needs")
                }
                Ok(_) => match catalog.database().check_owners().await {
                    Ok(None) => Ok(()),
                    Ok(Some(difference)) => wrong(difference),
                    Err(e) => Err(e.into()),
                },
                Err(e) => Err(e),
            };
        }
    }
    let mut files = None;
    if !may_fail && done.is_ok() {
        // Reading may have found old index entries.
        let db = catalog.database();
        db.quiet().await;
        done = db.checkpoint().await.map_err(Trouble::from);
        let store = db.store();
        files = Some((store.log().cluster_id, store.wal().insert_position()));
    }
    let closed = match Rc::into_inner(catalog) {
        Some(catalog) => catalog.close().await,
        None => return Err("a client still uses the catalog".into()),
    };
    done.or_else(|e| world.explain(e, may_fail))?;
    closed.or_else(|e| world.explain(e.into(), may_fail))?;
    if let Some((id, end)) = files {
        let report = verify(&env, id, end).await;
        let report = report.map_err(|e| format!("the closed database: {e}"))?;
        let tables = report.tables;
        if (tables.dropped, tables.dropped_indexes) != (0, 0) {
            return Err("dropped trees are left in the closed database".into());
        }
        world.count(|c| c.verified += u32::from(report.free > 0));
    }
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
        scenario: "catalog",
        seed: p.seed,
        rounds: 0,
        message,
    };
    let stuck = |e| fail(format!("the simulator stopped: {e:?}"));
    let geometry = Geometry::new(1 << 20).ok_or_else(|| fail("bad segment size".into()))?;
    let tight = env.below(4) == 0;
    let world = Rc::new(World {
        env: env.clone(),
        config: Config {
            geometry,
            log_buffer: MIN_LOG_BUFFER,
            versions: if tight { MIN_VERSIONS } else { 16 << 20 },
            budget: MemoryBudget::root("catalog", Limit::Unlimited),
            max_frames: MAX_PINS + usize::try_from(env.below(40)).unwrap_or(0),
            grow_by: 16 * PAGE_SIZE as u64,
            apply: |_, _| false,
            check: |_| None,
            undo: |_| None,
            checkpoints: crate::checkpoints(&env),
            free_trees: true,
        },
        tight,
        states: RefCell::new(vec![(Lsn::ZERO, Model::new())]),
        acked: Cell::new(Lsn::ZERO),
        number: Cell::new(0),
        created: Cell::new(0),
        indexed: Cell::new(0),
        coverage: Cell::default(),
    });
    let (e, budget) = (env.clone(), world.config.budget.clone());
    let created = env.block_on(async move { create(e, geometry, &budget).await });
    created.map_err(stuck)?.map_err(|e| fail(e.to_string()))?;
    // The last one reads what the one before has left.
    for n in 0..=p.rounds + 1 {
        let may_fail = n < p.rounds;
        if may_fail {
            // Also during the opening: the first one makes the catalog.
            env.sim_disk().set_faults(world.faults());
        }
        let clients = if n > p.rounds { 0 } else { p.clients };
        let p = Params {
            clients,
            ..p.clone()
        };
        let ended = env.block_on(round(Rc::clone(&world), p, may_fail));
        let ended = ended.map_err(stuck)?;
        ended.map_err(|e| fail(format!("round {n}: {e}")))?;
        if env.below(3) == 0 {
            env.kill();
        } else {
            env.crash();
        }
        env.sim_disk().set_faults(DiskFaults::default());
    }
    Ok(world.coverage.get())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The scenario finds nothing, and reaches everything that it is for.
    #[test]
    fn names_lead_to_their_tables() {
        let mut all = Vec::new();
        for seed in 0..200 {
            all.push(run_counted(&Params::new(seed)).unwrap_or_else(|f| panic!("{f}")));
        }
        let sum = |f: fn(&Coverage) -> u32| all.iter().map(f).sum::<u32>();
        let sums = [
            ("opened", sum(|c| c.opened)),
            ("lost", sum(|c| c.lost)),
            ("committed", sum(|c| c.committed)),
            ("created", sum(|c| c.created)),
            ("dropped", sum(|c| c.dropped)),
            ("indexed", sum(|c| c.indexed)),
            ("index_dropped", sum(|c| c.index_dropped)),
            ("duplicate", sum(|c| c.duplicate)),
            ("raced", sum(|c| c.raced)),
            ("missing", sum(|c| c.missing)),
            ("vanished", sum(|c| c.vanished)),
            ("wrong_kind", sum(|c| c.wrong_kind)),
            ("serialization", sum(|c| c.serialization)),
            ("found", sum(|c| c.found)),
            ("old", sum(|c| c.old)),
            ("cut", sum(|c| c.cut)),
            ("half", sum(|c| c.half)),
            ("back", sum(|c| c.back)),
            ("full", sum(|c| c.full)),
            ("memory", sum(|c| c.memory)),
            ("deadlocks", sum(|c| c.deadlocks)),
            ("verified", sum(|c| c.verified)),
        ];
        println!("{sums:?}");
        for (what, n) in sums {
            assert!(n >= 10, "{what}: {n}");
        }
    }
}
