// SPDX-License-Identifier: AGPL-3.0-only

//! Clients that create and drop tables in transactions (P2-A6), beside those
//! that work with the main one.
//!
//! These tables have one column with a unique index, and no number is given
//! out twice. The model has their numbers after each commit, in the same
//! list as the changes of the main table: after a crash both have to be as
//! after the same commit.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use columnite_base::id::TableId;
use columnite_hot::page::Column;
use columnite_storage::table::{IndexSchema, Schema};
use columnite_storage::transaction::{Savepoint, Statement, Transaction, TransactionError};
use columnite_sys::Env;
use columnite_types::{DataType, Datum};

use super::clients::cut;
use super::{
    Change, Database, FIRST_ROW, Level, Rng, SimEnv, Table, TableError, Trouble, World, pick, wrong,
};

/// The tables, each with its numbers.
pub(super) type Tables = BTreeMap<TableId, BTreeSet<i32>>;

/// What a transaction did to a table.
#[derive(Clone, Copy, Debug)]
pub(super) enum Step {
    Created,
    Added(i32),
    Dropped,
}

/// The most that one seed creates: a dropped table keeps its place in the
/// system root.
const MOST: u32 = 60;
/// The most that a client wants to see. With few of them clients meet.
const FEW: usize = 3;

#[derive(Default)]
pub(super) struct Side {
    pub now: RefCell<Tables>,
    pub base: RefCell<Tables>,
    /// The last number that was given out.
    number: Cell<i32>,
    created: Cell<u32>,
}

pub(super) fn apply(tables: &mut Tables, steps: &[(TableId, Step)]) {
    for (id, step) in steps {
        match step {
            Step::Created => {
                tables.insert(*id, BTreeSet::new());
            }
            Step::Added(number) => {
                // An older snapshot may not have the table.
                if let Some(numbers) = tables.get_mut(id) {
                    numbers.insert(*number);
                }
            }
            Step::Dropped => {
                tables.remove(id);
            }
        }
    }
}

pub(super) fn count_rows(tables: &Tables) -> u64 {
    tables.values().map(|numbers| numbers.len() as u64).sum()
}

fn schema() -> Schema {
    Schema {
        version: 1,
        columns: vec![Column {
            data_type: DataType::Int4,
            nullable: false,
        }],
        indexes: vec![IndexSchema {
            columns: vec![(0, false)],
            unique: true,
        }],
    }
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

/// Reads all these tables after an opening.
pub(super) async fn read_all(
    db: &Database<SimEnv>,
    ids: impl Iterator<Item = TableId>,
) -> Result<Tables, Trouble> {
    let mut tables = Tables::new();
    for id in ids {
        let table = db.table(id, &schema()).await?;
        let (mut found, mut from) = (BTreeSet::new(), Some(FIRST_ROW));
        while let Some(first) = from {
            let part = table.confirm(table.scan(first).await?).await?;
            numbers(&part, &mut found)?;
            from = part.next;
        }
        tables.insert(id, found);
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
        if env.below(4) == 0 {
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
        let what = env.below(10);
        let Some(id) = some.filter(|_| what > 1) else {
            if side.created.get() == MOST || self.newest().len() >= FEW {
                return Ok(());
            }
            side.created.set(side.created.get() + 1);
            let table = self.db.create_table_in(&mut self.t, schema()).await?;
            let id = table.id();
            if self.newest().contains_key(&id) {
                return wrong(format!("table {id} was created twice"));
            }
            self.steps.push((id, Step::Created));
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
            None => self.db.table(id, &schema()).await,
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
            6..=8 => {
                let number = side.number.get() + 1;
                side.number.set(number);
                let done = table.insert_in(&mut self.t, &[Datum::Int4(number)]).await;
                self.changed(id, done.map(|_| ()), Step::Added(number))
            }
            _ => {
                let done = self.db.drop_table_in(&mut self.t, &table).await;
                self.changed(id, done, Step::Dropped)
            }
        }
    }

    /// Compares what a change has found with the model.
    fn changed(
        &mut self,
        id: TableId,
        done: Result<(), TableError>,
        step: Step,
    ) -> Result<(), Trouble> {
        let there = self.newest().contains_key(&id);
        // Whether the next statement would find the table again.
        let keeps = self.snapshot.clone().is_some_and(|mut tables| {
            apply(&mut tables, &self.steps);
            tables.contains_key(&id)
        });
        // Without the versions nobody can tell.
        let may_keep = keeps || (self.world.tight && self.snapshot.is_some());
        match done {
            Ok(()) if there => {
                self.steps.push((id, step));
                let drops = matches!(step, Step::Dropped);
                self.world.count(|c| c.dropped += u32::from(drops));
                Ok(())
            }
            Ok(()) => wrong(format!("{step:?} in table {id}, which is not there")),
            Err(TableError::NoTable(_)) if !there && !self.t.has_failed() && !keeps => {
                self.world.count(|c| c.no_table += 1);
                Ok(())
            }
            Err(TableError::Serialization) if !there && self.t.has_failed() && may_keep => {
                self.world.count(|c| c.table_changed += 1);
                Ok(())
            }
            Err(e @ (TableError::NoTable(_) | TableError::Serialization)) => {
                wrong(format!("{step:?} in table {id}, there: {there}: {e}"))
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
        if Some(&found) != expected {
            return wrong(format!("table {id} has {found:?}, not {expected:?}"));
        }
        Ok(())
    }

    /// Compares the list of the tables, if none was committed or dropped
    /// while it was made.
    async fn list(&self) -> Result<(), Trouble> {
        let ids = || self.world.side.now.borrow().keys().copied().collect();
        let (before, commits): (Vec<TableId>, _) = (ids(), self.world.since.borrow().len());
        let found = self.db.tables().await?;
        // The first one is the main one.
        let found: Vec<TableId> = found.iter().skip(1).map(|roots| roots.table).collect();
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
