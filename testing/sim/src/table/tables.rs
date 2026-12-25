// SPDX-License-Identifier: AGPL-3.0-only

//! Clients that create and drop tables and indexes in transactions (P2-A6,
//! P2-A7), beside those that work with the main one.
//!
//! These tables have one column, and no number is given out twice. The model
//! has their numbers and indexes after each commit, in the same
//! list as the changes of the main table: after a crash both have to be as
//! after the same commit.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use columnite_base::id::{IndexId, TableId};
use columnite_hot::page::Column;
use columnite_storage::system::Roots;
use columnite_storage::table::within::Outcome;
use columnite_storage::table::{IndexSchema, Schema};
use columnite_storage::transaction::{Savepoint, Statement, Transaction, TransactionError};
use columnite_sys::Env;
use columnite_types::{DataType, Datum};

use super::clients::cut;
use super::{
    Change, Database, FIRST_ROW, Level, Rng, SimEnv, Table, TableError, Trouble, World, pick, wrong,
};

/// The tables.
pub(super) type Tables = BTreeMap<TableId, Content>;

/// What a table has.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Content {
    numbers: BTreeSet<i32>,
    indexes: BTreeSet<IndexId>,
}

/// What a transaction did to a table.
#[derive(Clone, Copy, Debug)]
pub(super) enum Step {
    Created,
    Added(i32),
    Removed(i32),
    Dropped,
    Indexed(IndexId),
    IndexDropped(IndexId),
}

/// The most that one seed creates.
const MOST: u32 = 60;
/// The most that a client wants to see. With few of them clients meet.
const FEW: usize = 3;
/// The same for indexes, of all tables and of one.
const MOST_INDEXES: u32 = 200;
const FEW_INDEXES: usize = 3;
/// An index is filled with so many rows at a time.
const PORTION: usize = 32;

#[derive(Default)]
pub(super) struct Side {
    pub now: RefCell<Tables>,
    pub base: RefCell<Tables>,
    /// The last number that was given out.
    number: Cell<i32>,
    created: Cell<u32>,
    indexed: Cell<u32>,
    /// The definitions of all indexes that ever were.
    definitions: RefCell<BTreeMap<IndexId, IndexSchema>>,
}

impl Side {
    fn define(&self, id: IndexId, index: IndexSchema) {
        self.definitions.borrow_mut().insert(id, index);
    }

    /// Opens a table. All definitions are given, also those of other tables.
    async fn open(&self, db: &Database<SimEnv>, id: TableId) -> Result<Table<SimEnv>, TableError> {
        let (ids, indexes): (Vec<_>, Vec<_>) = {
            let definitions = self.definitions.borrow();
            definitions.iter().map(|(id, i)| (*id, i.clone())).unzip()
        };
        db.table(id, &schema(indexes), &ids).await
    }
}

pub(super) fn apply(tables: &mut Tables, steps: &[(TableId, Step)]) {
    for (id, step) in steps {
        match step {
            Step::Created => {
                tables.insert(*id, Content::default());
            }
            Step::Added(number) => {
                // An older snapshot may not have the table.
                if let Some(table) = tables.get_mut(id) {
                    table.numbers.insert(*number);
                }
            }
            Step::Removed(number) => {
                if let Some(table) = tables.get_mut(id) {
                    table.numbers.remove(number);
                }
            }
            Step::Indexed(index) => {
                if let Some(table) = tables.get_mut(id) {
                    table.indexes.insert(*index);
                }
            }
            Step::IndexDropped(index) => {
                if let Some(table) = tables.get_mut(id) {
                    table.indexes.remove(index);
                }
            }
            Step::Dropped => {
                tables.remove(id);
            }
        }
    }
}

pub(super) fn count_rows(tables: &Tables) -> u64 {
    let numbers = tables.values().map(|table| table.numbers.len() as u64);
    numbers.sum()
}

fn schema(indexes: Vec<IndexSchema>) -> Schema {
    Schema {
        version: 1,
        columns: vec![Column {
            id: 1,
            data_type: DataType::Int4,
            nullable: false,
        }],
        indexes,
    }
}

/// Some index.
fn definition(env: &SimEnv) -> IndexSchema {
    IndexSchema {
        columns: vec![(0, env.below(2) == 0)],
        unique: env.below(2) == 0,
    }
}

fn indexes_of(tables: &Tables, id: TableId) -> BTreeSet<IndexId> {
    let table = tables.get(&id);
    table.map(|table| table.indexes.clone()).unwrap_or_default()
}

fn numbers(
    rows: &columnite_storage::table::Rows,
    found: &mut BTreeSet<i32>,
) -> Result<(), Trouble> {
    for (id, row) in &rows.rows {
        match row[..] {
            [Datum::Int4(number)] if found.insert(number) => {}
            _ => return wrong(format!("row {id} is {row:?}")),
        }
    }
    Ok(())
}

/// Reads the numbers by an index.
async fn by_index(
    table: &Table<SimEnv>,
    statement: &Statement<SimEnv>,
    index: IndexId,
) -> Result<BTreeSet<i32>, Trouble> {
    let (mut found, mut from) = (BTreeSet::new(), Some(Vec::new()));
    while let Some(first) = from {
        let part = table.scan_index_in(statement, index, &first, None).await?;
        let rows = columnite_storage::table::Rows {
            rows: part.rows,
            next: None,
        };
        numbers(&rows, &mut found)?;
        from = part.next;
    }
    Ok(found)
}

/// Reads all these tables after an opening, also by their indexes.
pub(super) async fn read_all(
    world: &World,
    db: &Database<SimEnv>,
    all: &[Roots],
) -> Result<Tables, Trouble> {
    let mut tables = Tables::new();
    for roots in all {
        let id = roots.table;
        let table = world.side.open(db, id).await?;
        let (mut found, mut from) = (BTreeSet::new(), Some(FIRST_ROW));
        while let Some(first) = from {
            let part = table.confirm(table.scan(first).await?).await?;
            numbers(&part, &mut found)?;
            from = part.next;
        }
        let mut t = db.begin(Level::ReadCommitted);
        let statement = t.statement().map_err(failed)?;
        let usable = table.indexes(&statement)?.into_iter().map(|index| index.0);
        let indexes: Vec<_> = usable.collect();
        if indexes != roots.index_ids() {
            return wrong(format!("table {id} has the indexes {indexes:?}: {roots:?}"));
        }
        for index in &indexes {
            let other = by_index(&table, &statement, *index).await?;
            if other != found {
                return wrong(format!(
                    "{index:?} of table {id} has {other:?}, not {found:?}"
                ));
            }
        }
        let content = Content {
            numbers: found,
            indexes: indexes.into_iter().collect(),
        };
        tables.insert(id, content);
    }
    Ok(tables)
}

struct Client<'a> {
    world: &'a World,
    db: &'a Database<SimEnv>,
    t: Transaction<SimEnv>,
    level: Level,
    /// That of the first statement, in REPEATABLE READ.
    snapshot: Option<Tables>,
    steps: Vec<(TableId, Step)>,
    /// The tables that it has met, also if their creation was undone.
    handles: BTreeMap<TableId, Table<SimEnv>>,
}

fn failed(e: TransactionError) -> Trouble {
    TableError::from(e).into()
}

/// Runs one transaction.
pub(super) async fn transaction(world: &World, db: &Database<SimEnv>) -> Result<(), Trouble> {
    match run(world, db).await {
        // For the others that is a full disk.
        Err(Trouble::Evicted) => {
            world.count(|c| c.evicted += 1);
            Err(Trouble::Full)
        }
        done => done,
    }
}

async fn run(world: &World, db: &Database<SimEnv>) -> Result<(), Trouble> {
    let env = &world.env;
    let level = if env.below(2) == 0 {
        Level::ReadCommitted
    } else {
        Level::RepeatableRead
    };
    let mut client = Client {
        world,
        db,
        t: db.begin(level),
        level,
        snapshot: None,
        steps: Vec::new(),
        handles: BTreeMap::new(),
    };
    let mut point: Option<(Savepoint, usize)> = None;
    for _ in 0..=env.below(7) {
        if env.below(3) == 0 {
            point = Some((client.t.savepoint().map_err(failed)?, client.steps.len()));
        }
        if env.below(5) == 0 {
            // The client goes away in the middle.
            match cut(1 + env.below(15), client.step()).await {
                Some(done) => done?,
                None => world.count(|c| c.cut += 1),
            }
        } else {
            client.step().await?;
        }
        if env.below(3) == 0 {
            // Others drop what it has seen.
            env.sleep(Duration::from_micros(env.below(5000))).await;
        }
        if client.t.has_failed() || env.below(8) == 0 {
            let Some((savepoint, steps)) = point else {
                break;
            };
            client.t.rollback_to(savepoint).await.map_err(failed)?;
            client.steps.truncate(steps);
        }
    }
    if client.t.has_failed() || env.below(5) == 0 {
        if env.below(2) == 0 {
            client.t.rollback().await.map_err(failed)?;
        }
        return Ok(());
    }
    client.commit().await
}

impl Client<'_> {
    /// The tables that a change finds in this step.
    fn newest(&self) -> Tables {
        let mut tables = self.world.side.now.borrow().clone();
        apply(&mut tables, &self.steps);
        tables
    }

    async fn step(&mut self) -> Result<(), Trouble> {
        let (world, env) = (self.world, &self.world.env);
        let side = &world.side;
        // Also one that others have dropped since the snapshot.
        let mut known: BTreeSet<TableId> = self.newest().into_keys().collect();
        known.extend(self.snapshot.iter().flat_map(Tables::keys));
        known.extend(self.handles.keys());
        let some = known.iter().nth(pick(env, known.len().max(1))).copied();
        let what = env.below(14);
        let Some(id) = some.filter(|_| what > 1) else {
            if side.created.get() == MOST || self.newest().len() >= FEW {
                return Ok(());
            }
            side.created.set(side.created.get() + 1);
            // Some begin without an index.
            let indexes: Vec<_> = (0..env.below(3)).map(|_| definition(env)).collect();
            let create = self.db.create_table_in(&mut self.t, schema(indexes));
            let table = create.await?;
            let id = table.id();
            if self.newest().contains_key(&id) {
                return wrong(format!("table {id} was created twice"));
            }
            self.steps.push((id, Step::Created));
            for (index, definition) in table.current_indexes() {
                side.define(index, definition);
                self.steps.push((id, Step::Indexed(index)));
            }
            self.handles.insert(id, table);
            world.count(|c| c.created += 1);
            return Ok(());
        };
        if what == 2 {
            return self.list().await;
        }
        let met = self.handles.get(&id).filter(|_| env.below(3) != 0);
        let found = match met.cloned() {
            Some(table) => Ok(table),
            None => side.open(self.db, id).await,
        };
        let table = match found {
            Err(TableError::NoTable(_)) => {
                // Rolled back in the meantime, it has no tables any more.
                self.begin()?;
                let seen = self.snapshot.as_ref().is_some_and(|s| s.contains_key(&id));
                // A snapshot may have lost its versions.
                if self.newest().contains_key(&id) || (seen && !world.tight) {
                    return wrong(format!("table {id} cannot be opened"));
                }
                return Ok(());
            }
            table => table?,
        };
        self.handles.insert(id, table.clone());
        match what {
            3..=5 => self.read(id, &table).await,
            6 if env.below(4) == 0 => {
                // More than one portion for the filling of an index, on one
                // page.
                for _ in 0..PORTION as u64 + env.below(40) {
                    let number = side.number.get() + 1;
                    side.number.set(number);
                    let done = table.insert_in(&mut self.t, &[Datum::Int4(number)]).await;
                    let there = done.is_ok();
                    self.changed(id, done.map(|_| Step::Added(number)))?;
                    if !there {
                        return Ok(());
                    }
                }
                self.create_index(id, &table).await
            }
            6..=8 => {
                let number = side.number.get() + 1;
                side.number.set(number);
                let done = table.insert_in(&mut self.t, &[Datum::Int4(number)]).await;
                let row = done.as_ref().ok().copied();
                self.changed(id, done.map(|_| Step::Added(number)))?;
                if let Some(row) = row {
                    if env.below(3) == 0 {
                        self.change(id, &table, row, number).await?;
                    }
                    if env.below(2) == 0 {
                        // Others may have dropped an index that it still has.
                        self.read(id, &table).await?;
                    }
                }
                Ok(())
            }
            9 => {
                let done = self.db.drop_table_in(&mut self.t, &table).await;
                self.changed(id, done.map(|()| Step::Dropped))
            }
            10 | 11 => {
                self.create_index(id, &table).await?;
                if !self.t.has_failed() && env.below(2) == 0 {
                    self.read(id, &table).await?;
                }
                Ok(())
            }
            _ => self.drop_index(id, &table).await,
        }
    }

    /// Changes a row that it has inserted, or deletes it.
    async fn change(
        &mut self,
        id: TableId,
        table: &Table<SimEnv>,
        row: columnite_base::id::RowId,
        number: i32,
    ) -> Result<(), Trouble> {
        let (statement, _) = self.begin()?;
        let numbers = &self.world.side.number;
        let new = numbers.get() + 1;
        let done = if self.world.env.below(3) == 0 {
            table.delete_in(&mut self.t, &statement, row).await?
        } else {
            numbers.set(new);
            let values = [(0, Datum::Int4(new))];
            let done = table.update_in(&mut self.t, &statement, row, &values);
            let done = done.await?;
            self.steps.push((id, Step::Added(new)));
            done
        };
        self.steps.push((id, Step::Removed(number)));
        match done {
            Outcome::Done(_) => Ok(()),
            other => wrong(format!("a change of the own row {row}: {other:?}")),
        }
    }

    async fn create_index(&mut self, id: TableId, table: &Table<SimEnv>) -> Result<(), Trouble> {
        let side = &self.world.side;
        let there = self.newest().get(&id).map_or(0, |t| t.indexes.len());
        if side.indexed.get() == MOST_INDEXES || there >= FEW_INDEXES {
            return Ok(());
        }
        side.indexed.set(side.indexed.get() + 1);
        let index = definition(&self.world.env);
        let done = self.db.create_index_in(&mut self.t, table, index.clone());
        let done = done.await;
        if let Ok(new) = done {
            side.define(new, index);
            let rows = self.newest().get(&id).map_or(0, |t| t.numbers.len());
            self.world.count(|c| {
                c.indexed += 1;
                c.portions += u32::from(rows > PORTION);
            });
        }
        self.changed(id, done.map(Step::Indexed))
    }

    async fn drop_index(&mut self, id: TableId, table: &Table<SimEnv>) -> Result<(), Trouble> {
        // Also one that others have dropped since the snapshot.
        let mut known = indexes_of(&self.newest(), id);
        known.extend(self.snapshot.iter().flat_map(|s| indexes_of(s, id)));
        known.extend(table.current_indexes().into_iter().map(|index| index.0));
        let some = pick(&self.world.env, known.len().max(1));
        let Some(index) = known.into_iter().nth(some) else {
            return Ok(());
        };
        let done = self.db.drop_index_in(&mut self.t, table, index).await;
        let (newest, kept) = (self.newest(), self.kept());
        let there = |tables: &Tables| tables.get(&id).is_some_and(|t| t.indexes.contains(&index));
        // That of the table comes first.
        if !newest.contains_key(&id) {
            return self.changed(id, done.map(|()| Step::IndexDropped(index)));
        }
        let keeps = kept.as_ref().is_some_and(there);
        let may_keep = keeps || (self.world.tight && self.snapshot.is_some());
        match done {
            Ok(()) if there(&newest) => {
                self.steps.push((id, Step::IndexDropped(index)));
                self.world.count(|c| c.index_dropped += 1);
                Ok(())
            }
            // It cannot use one without the rows that it has changed itself.
            Err(TableError::NoIndex(_))
                if !there(&newest) && !self.t.has_failed() && (!keeps || self.writes(id)) =>
            {
                self.world.rests_on_commits(self.t.txn().depends_on())?;
                self.world.count(|c| c.no_index += 1);
                Ok(())
            }
            Err(TableError::Serialization)
                if !there(&newest) && self.t.has_failed() && may_keep =>
            {
                self.world.rests_on_commits(self.t.txn().depends_on())?;
                self.world.count(|c| c.no_index += 1);
                Ok(())
            }
            Ok(()) | Err(TableError::NoIndex(_) | TableError::Serialization) => wrong(format!(
                "a drop of {index:?} of table {id}, in {newest:?}, {kept:?}: {done:?}"
            )),
            Err(e) => Err(e.into()),
        }
    }

    /// Whether it has changed rows of a table.
    fn writes(&self, id: TableId) -> bool {
        let mut steps = self.steps.iter();
        steps.any(|step| step.0 == id && matches!(step.1, Step::Added(_)))
    }

    /// What its next statement sees, if it keeps its snapshot.
    fn kept(&self) -> Option<Tables> {
        let mut tables = self.snapshot.clone()?;
        apply(&mut tables, &self.steps);
        Some(tables)
    }

    /// Compares what a change has found with the model.
    fn changed(&mut self, id: TableId, done: Result<Step, TableError>) -> Result<(), Trouble> {
        let there = self.newest().contains_key(&id);
        // Whether the next statement would find the table again.
        let keeps = self.kept().is_some_and(|tables| tables.contains_key(&id));
        // Without the versions nobody can tell.
        let may_keep = keeps || (self.world.tight && self.snapshot.is_some());
        match done {
            Ok(step) if there => {
                self.steps.push((id, step));
                let drops = matches!(step, Step::Dropped);
                self.world.count(|c| c.dropped += u32::from(drops));
                Ok(())
            }
            Ok(step) => wrong(format!("{step:?} in table {id}, which is not there")),
            Err(TableError::NoTable(_)) if !there && !self.t.has_failed() && !keeps => {
                self.world.rests_on_commits(self.t.txn().depends_on())?;
                self.world.count(|c| c.no_table += 1);
                Ok(())
            }
            Err(TableError::Serialization) if !there && self.t.has_failed() && may_keep => {
                self.world.rests_on_commits(self.t.txn().depends_on())?;
                self.world.count(|c| c.table_changed += 1);
                Ok(())
            }
            Err(e @ (TableError::NoTable(_) | TableError::Serialization)) => {
                wrong(format!("a change of table {id}, there: {there}: {e}"))
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Begins a statement.
    ///
    /// # Returns
    /// It, and the tables that its snapshot has.
    fn begin(&mut self) -> Result<(Statement<SimEnv>, Tables), Trouble> {
        let statement = self.t.statement().map_err(failed)?;
        // The snapshot is of this step.
        let tables = match &self.snapshot {
            Some(tables) => tables.clone(),
            None => self.world.side.now.borrow().clone(),
        };
        if self.level == Level::RepeatableRead {
            self.snapshot.get_or_insert_with(|| tables.clone());
        }
        Ok((statement, tables))
    }

    async fn read(&mut self, id: TableId, table: &Table<SimEnv>) -> Result<(), Trouble> {
        let (statement, mut expected) = self.begin()?;
        apply(&mut expected, &self.steps);
        let expected = expected.get(&id);
        let (mut found, mut from) = (BTreeSet::new(), Some(FIRST_ROW));
        while let Some(first) = from {
            match table.scan_in(&statement, first).await {
                Ok(part) => {
                    numbers(&part, &mut found)?;
                    from = part.next;
                }
                Err(TableError::NoTable(_)) if expected.is_none() => {
                    self.world.count(|c| c.no_table += 1);
                    return Ok(());
                }
                Err(e) => return Err(e.into()),
            }
        }
        let Some(expected) = expected.filter(|expected| expected.numbers == found) else {
            return wrong(format!("table {id} has {found:?}, not {expected:?}"));
        };
        self.read_by(id, table, &statement, expected).await
    }

    /// Reads by all indexes that the statement can use. Each has to lead to
    /// all rows, and only for a reason may one be missing.
    async fn read_by(
        &self,
        id: TableId,
        table: &Table<SimEnv>,
        statement: &Statement<SimEnv>,
        expected: &Content,
    ) -> Result<(), Trouble> {
        let usable = table.indexes(statement)?.into_iter().map(|index| index.0);
        let usable: BTreeSet<_> = usable.collect();
        let is_own = |index: IndexId| {
            let mut steps = self.steps.iter();
            steps.any(|(_, step)| matches!(step, Step::Indexed(own) if *own == index))
        };
        for index in &expected.indexes {
            if usable.contains(index) {
                continue;
            }
            // It is younger than the snapshot, or others have dropped it
            // before this one has changed rows.
            let now = indexes_of(&self.world.side.now.borrow(), id);
            let old = self.level == Level::RepeatableRead;
            if !old || !(is_own(*index) || (self.writes(id) && !now.contains(index))) {
                return wrong(format!("{index:?} of table {id} cannot be used"));
            }
            self.world.count(|c| c.not_usable += 1);
        }
        for index in usable {
            if !expected.indexes.contains(&index) {
                return wrong(format!("{index:?} of table {id} is not in {expected:?}"));
            }
            let found = by_index(table, statement, index).await?;
            if found != expected.numbers {
                return wrong(format!(
                    "{index:?} of table {id} has {found:?}, not {expected:?}"
                ));
            }
            self.world.count(|c| c.by_index += 1);
        }
        Ok(())
    }

    /// Compares the list of the tables, if none was committed or dropped
    /// while it was made.
    async fn list(&self) -> Result<(), Trouble> {
        let there = || {
            let now = self.world.side.now.borrow();
            let indexes = |table: &Content| table.indexes.iter().copied().collect();
            now.iter()
                .map(|(id, table)| (*id, indexes(table)))
                .collect()
        };
        let before: Vec<(TableId, Vec<IndexId>)> = there();
        let commits = self.world.since.borrow().len();
        let found = self.db.tables().await?;
        // The first one is the main one.
        let found = found.iter().skip(1);
        let found: Vec<_> = found
            .map(|roots| (roots.table, roots.index_ids()))
            .collect();
        let since = self.world.since.borrow();
        if since[commits..].iter().all(|c| c.tables.is_empty()) && found != before {
            return wrong(format!("there are the tables {found:?}, not {before:?}"));
        }
        Ok(())
    }

    async fn commit(self) -> Result<(), Trouble> {
        let world = self.world;
        let done = self.t.commit().await.map_err(failed)?;
        if done.ts.is_some() == self.steps.is_empty() {
            return wrong(format!("{:?} commit at {:?}", self.steps, done.ts));
        }
        if !self.steps.is_empty() {
            apply(&mut world.side.now.borrow_mut(), &self.steps);
            world.since.borrow_mut().push(Change {
                end: done.end,
                rows: Vec::new(),
                tables: self.steps,
            });
            world.count(|c| c.committed += 1);
        }
        let durable = self.db.store().wal().wait_durable(done.end).await;
        durable.map_err(|e| Trouble::from(TableError::Store(e.into())))?;
        world.acked.set(world.acked.get().max(done.end));
        Ok(())
    }
}
