// SPDX-License-Identifier: AGPL-3.0-only

//! The anomaly checker on real tables (P2-D14, P2-A3 "Done when").
//!
//! Every key is a row with a list, and clients run the list-append workload:
//! they read lists and append elements that are unique, in transactions at
//! both levels, while the disk may stop at any time. After each crash the
//! lists are read again. What the clients were told goes to
//! [`anomaly::check`], which knows nothing of the engine, nor of the model of
//! the scenario `table`.
//!
//! A list is found by an index or by a scan. It is changed in place, or its
//! row moves because it has grown, or it is deleted and inserted again with
//! the same unique key.
//!
//! The scenario also judges deadlocks (P2-A15): it notes which transaction
//! wants and which holds each key, and a `40P01` must be that of the youngest in
//! a circle. And it notices a waiter that is not woken when a transaction gives
//! up a lock by going back to a savepoint: that transaction stays open until the
//! waiter has gone on.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::Duration;

use columnite_base::error::{SqlError, SqlState};
use columnite_base::id::RowId;
use columnite_base::memory::{Limit, MemoryBudget};
use columnite_buffer::page::PAGE_SIZE;
use columnite_hot::page::{Column, numbered};
use columnite_storage::create::create;
use columnite_storage::database::{Database, MIN_LOG_BUFFER};
use columnite_storage::store::Config;
use columnite_storage::table::within::Outcome as Changed;
use columnite_storage::table::{FIRST_ROW, IndexSchema, MAX_PINS, Row, Schema, Table, TableError};
use columnite_storage::transaction::{self, Statement, Transaction};
use columnite_sys::Env;
use columnite_sys::rng::Rng;
use columnite_sys::sim::{DiskFaults, SimConfig, SimEnv};
use columnite_types::key::{KeyColumn, encode};
use columnite_types::{DataType, Datum};
use columnite_wal::segment::Geometry;

use crate::Failure;
use crate::anomaly::{self, History, Level, Op, Outcome, Recovery, Txn};

/// Scenario parameters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Params {
    /// Seed of the environment.
    pub seed: u64,
    /// Openings with clients.
    pub rounds: u32,
    /// Clients at the same time.
    pub clients: u32,
    /// Transactions of a client in a round.
    pub transactions: u32,
    /// Lists.
    pub keys: i32,
}

impl Params {
    /// Default parameters for `seed`.
    #[must_use]
    pub const fn new(seed: u64) -> Self {
        Self {
            seed,
            rounds: 3,
            clients: 4,
            transactions: 10,
            keys: 5,
        }
    }
}

struct World {
    env: SimEnv,
    config: Config,
    keys: i32,
    /// The logical time.
    now: Cell<u64>,
    elements: Cell<u64>,
    history: RefCell<History>,
    waits: RefCell<Waits>,
}

/// Who waits for whom, by what the clients do. A transaction wants one key at a
/// time. It is named by a number that rises from one that began to the next.
#[derive(Debug, Default)]
struct Waits {
    begun: usize,
    wants: BTreeMap<usize, i32>,
    /// The last one that was told that it has changed the row of a key.
    holds: BTreeMap<i32, usize>,
    /// Deadlocks by the number of transactions in the circle.
    circles: BTreeMap<usize, u32>,
    /// Waiters that a rollback to a savepoint had to wake.
    woken: u32,
}

impl Waits {
    fn begin(&mut self) -> usize {
        self.begun += 1;
        self.begun
    }

    fn holds(&mut self, txn: usize, key: i32) {
        self.wants.remove(&txn);
        self.holds.insert(key, txn);
    }

    /// The transaction has ended. Others may have its keys already.
    fn end(&mut self, txn: usize) {
        self.wants.remove(&txn);
        self.holds.retain(|_, &mut holder| holder != txn);
    }

    /// Judges a deadlock. The others in the circle cannot have moved since:
    /// each waits for the next one, and the locks of `victim` are still there.
    fn deadlock(&mut self, victim: usize) -> Result<(), String> {
        let mut circle = vec![victim];
        loop {
            let last = circle[circle.len() - 1];
            let next = self.wants.get(&last).and_then(|key| self.holds.get(key));
            match next {
                Some(&next) if next == victim => break,
                Some(&next) if !circle.contains(&next) => circle.push(next),
                _ => return Err(format!("{victim} is in no circle: {circle:?}, {self:?}")),
            }
        }
        if circle.iter().any(|&other| other > victim) {
            return Err(format!("{victim} is not the youngest in {circle:?}"));
        }
        *self.circles.entry(circle.len()).or_default() += 1;
        Ok(())
    }
}

/// Why a client stops.
enum Stop {
    /// The disk has stopped. Nobody knows what became of the transaction.
    Fault,
    /// The transaction was refused, and is rolled back.
    Refused,
    /// A violation that needs no history.
    Wrong(String),
}

impl From<TableError> for Stop {
    fn from(e: TableError) -> Self {
        match e.sqlstate() {
            SqlState::IO_ERROR => Self::Fault,
            SqlState::SERIALIZATION_FAILURE => Self::Refused,
            // Also a deadlock that `World::judged` has not seen.
            _ => Self::Wrong(e.to_string()),
        }
    }
}

impl From<transaction::TransactionError> for Stop {
    fn from(e: transaction::TransactionError) -> Self {
        TableError::from(e).into()
    }
}

fn wrong<T>(message: impl Into<String>) -> Result<T, Stop> {
    Err(Stop::Wrong(message.into()))
}

/// The key, unique; the list; and something that makes pages full.
fn schema() -> Schema {
    let column = |data_type| Column {
        id: 1,
        data_type,
        nullable: false,
    };
    Schema {
        version: 1,
        columns: numbered([
            column(DataType::Int4),
            column(DataType::Text),
            column(DataType::Text),
        ]),
        indexes: vec![IndexSchema {
            columns: vec![(0, false)],
            unique: true,
        }],
    }
}

fn row(key: i32, list: &str, padding: usize) -> Row {
    vec![
        Datum::Int4(key),
        Datum::Text(list.to_owned().into()),
        Datum::Text("x".repeat(padding).into()),
    ]
}

/// The key and the list of a row.
fn decode(row: &Row) -> Result<(i32, Vec<u64>), Stop> {
    let [Datum::Int4(key), Datum::Text(list), _] = &row[..] else {
        return wrong(format!("this is no row of the table: {row:?}"));
    };
    let list = list.split_terminator(',').map(str::parse).collect();
    match list {
        Ok(list) => Ok((*key, list)),
        Err(_) => wrong(format!("this is no list: {row:?}")),
    }
}

fn unsigned(key: i32) -> u64 {
    u64::try_from(key).unwrap_or(u64::MAX)
}

impl World {
    fn tick(&self) -> u64 {
        self.now.set(self.now.get() + 1);
        self.now.get()
    }

    fn below(&self, n: i32) -> i32 {
        let n = u64::try_from(n).unwrap_or(1);
        i32::try_from(self.env.below(n)).unwrap_or(0)
    }

    /// The row of a key, as a statement sees it.
    async fn find(
        &self,
        table: &Table<SimEnv>,
        statement: &Statement<SimEnv>,
        key: i32,
    ) -> Result<(RowId, Row), Stop> {
        let encoded = |key| {
            let column = KeyColumn {
                data_type: DataType::Int4,
                descending: false,
            };
            let mut bytes = Vec::new();
            let done = encode(&[column], &[Datum::Int4(key)], &mut bytes);
            done.map(|()| bytes)
        };
        let (Ok(from), Ok(to)) = (encoded(key), encoded(key + 1)) else {
            return wrong("the key has no encoding");
        };
        let mut found = Vec::new();
        if self.env.below(3) != 0 {
            let mut next = Some(from);
            let index = table.current_indexes()[0].0;
            while let Some(from) = next {
                let part = table
                    .scan_index_in(statement, index, &from, Some(&to))
                    .await?;
                found.extend(part.rows);
                next = part.next;
            }
        } else {
            found = self.all(table, statement).await?;
            found.retain(|(_, row)| row[0] == Datum::Int4(key));
        }
        match found.pop() {
            Some(row) if found.is_empty() => Ok(row),
            _ => wrong(format!("key {key} has not one row")),
        }
    }

    async fn all(
        &self,
        table: &Table<SimEnv>,
        statement: &Statement<SimEnv>,
    ) -> Result<Vec<(RowId, Row)>, Stop> {
        let (mut found, mut next) = (Vec::new(), Some(FIRST_ROW));
        while let Some(from) = next {
            let part = table.scan_in(statement, from).await?;
            found.extend(part.rows);
            next = part.next;
        }
        Ok(found)
    }

    /// The result of something that may wait, with a deadlock judged.
    fn judged<T>(&self, me: usize, done: Result<T, TableError>) -> Result<T, Stop> {
        match done {
            Err(e) if e.sqlstate() == SqlState::DEADLOCK_DETECTED => {
                let judged = self.waits.borrow_mut().deadlock(me);
                Err(judged.map_or_else(Stop::Wrong, |()| Stop::Refused))
            }
            done => Ok(done?),
        }
    }

    /// Appends an element to a list.
    ///
    /// # Arguments
    /// * `me` - the number of the transaction in [`Waits`].
    ///
    /// # Returns
    /// It, or `None` if the statement has found no row to change.
    async fn append(
        &self,
        table: &Table<SimEnv>,
        t: &mut Transaction<SimEnv>,
        me: usize,
        key: i32,
    ) -> Result<Option<u64>, Stop> {
        let statement = t.statement()?;
        let (mut id, mut row) = self.find(table, &statement, key).await?;
        let again = self.env.below(6) == 0;
        let elem = self.elements.get() + 1;
        self.elements.set(elem);
        loop {
            let Datum::Text(list) = &row[1] else {
                return wrong("a list is no text");
            };
            let padding = usize::try_from(self.env.below(1500)).unwrap_or(0);
            let new = self::row(key, &format!("{list}{elem},"), padding);
            self.waits.borrow_mut().wants.insert(me, key);
            let done = if again {
                table.delete_in(t, &statement, id).await
            } else {
                let values = [(1, new[1].clone()), (2, new[2].clone())];
                table.update_in(t, &statement, id, &values).await
            };
            let done = self.judged(me, done)?;
            self.waits.borrow_mut().wants.remove(&me);
            match done {
                Changed::Done(_) => {
                    self.waits.borrow_mut().holds(me, key);
                    if again {
                        let done = table.insert_in(t, &new).await;
                        self.judged(me, done)?;
                    }
                    return Ok(Some(elem));
                }
                // Somebody has put another row in its place.
                Changed::Gone => return Ok(None),
                Changed::Changed {
                    id: now,
                    row: newer,
                } => (id, row) = (now, newer),
                Changed::Passed => return wrong("a statement meets its own change"),
            }
        }
    }

    /// Takes a key that nobody else knows, lets another transaction wait for
    /// it, and goes back to a savepoint. That has to wake the other one: this
    /// transaction stays open until it has gone on. If it is not woken, nothing
    /// moves any more, and the simulator stops.
    async fn give_up(
        self: &Rc<Self>,
        db: &Rc<Database<SimEnv>>,
        table: &Table<SimEnv>,
        t: &mut Transaction<SimEnv>,
        me: usize,
    ) -> Result<(), Stop> {
        // Unlike the keys of the lists, and of others that do this.
        let key = self.keys + i32::try_from(me).unwrap_or(0);
        let savepoint = t.savepoint()?;
        let done = table.insert_in(t, &row(key, "", 0)).await;
        self.judged(me, done)?;
        self.waits.borrow_mut().holds(me, key);
        let (world, other_db, other_table) = (Rc::clone(self), Rc::clone(db), table.clone());
        let has_key = Rc::new(Cell::new(None));
        let other_has = Rc::clone(&has_key);
        let other = self.env.spawn(async move {
            let mut t = other_db.begin(transaction::Level::ReadCommitted);
            let other = world.waits.borrow_mut().begin();
            world.waits.borrow_mut().wants.insert(other, key);
            other_has.set(Some(false));
            let done = other_table.insert_in(&mut t, &row(key, "", 0)).await;
            other_has.set(Some(true));
            world.judged(other, done)?;
            world.waits.borrow_mut().holds(other, key);
            t.rollback().await?;
            world.waits.borrow_mut().end(other);
            Ok::<_, Stop>(())
        });
        let pause = Duration::from_micros(self.env.below(1000));
        self.env.sleep(pause).await;
        let waits = has_key.get() == Some(false);
        let done = t.rollback_to(savepoint).await;
        // Also after an error: it uses the database.
        other.await?;
        done?;
        self.waits.borrow_mut().woken += u32::from(waits);
        Ok(())
    }

    /// Notes an operation of a transaction.
    fn note(&self, txn: usize, op: Op) {
        self.history.borrow_mut().txns[txn].ops.push(op);
    }

    /// One transaction, up to its commit.
    async fn work(
        self: &Rc<Self>,
        db: &Rc<Database<SimEnv>>,
        table: &Table<SimEnv>,
        (txn, me): (usize, usize),
        t: &mut Transaction<SimEnv>,
        level: Level,
    ) -> Result<(), Stop> {
        let mut first = None;
        for _ in 0..=self.env.below(4) {
            if self.env.below(5) == 0 {
                self.env
                    .sleep(Duration::from_micros(self.env.below(2000)))
                    .await;
            }
            if self.env.below(12) == 0 {
                self.give_up(db, table, t, me).await?;
            }
            let begun = self.tick();
            let snapshot = match level {
                Level::ReadCommitted => begun,
                Level::RepeatableRead => *first.get_or_insert(begun),
            };
            let key = self.below(self.keys);
            if self.env.below(2) == 0 {
                if let Some(elem) = self.append(table, t, me, key).await? {
                    let key = unsigned(key);
                    self.note(txn, Op::Append { key, elem });
                }
                continue;
            }
            let statement = t.statement()?;
            let rows = if self.env.below(2) == 0 {
                self.all(table, &statement).await?
            } else {
                vec![self.find(table, &statement, key).await?]
            };
            let at = self.history.borrow().txns[txn].ops.len();
            for (_, row) in &rows {
                let (key, seen) = decode(row)?;
                let read = Op::Read {
                    key: unsigned(key),
                    seen,
                    snapshot,
                    returned: None,
                };
                self.note(txn, read);
            }
            // The client gets the result when what it rests on is durable.
            let depends = t.txn().depends_on();
            let durable = db.store().wal().wait_durable(depends).await;
            durable.map_err(|e| Stop::from(TableError::Store(e.into())))?;
            let now = self.tick();
            for op in &mut self.history.borrow_mut().txns[txn].ops[at..] {
                if let Op::Read { returned, .. } = op {
                    *returned = Some(now);
                }
            }
        }
        Ok(())
    }

    /// Runs one transaction and notes how it has ended.
    async fn transaction(
        self: &Rc<Self>,
        db: &Rc<Database<SimEnv>>,
        table: &Table<SimEnv>,
    ) -> Result<(), Stop> {
        let (level, engine) = if self.env.below(2) == 0 {
            (Level::ReadCommitted, transaction::Level::ReadCommitted)
        } else {
            (Level::RepeatableRead, transaction::Level::RepeatableRead)
        };
        let txn = {
            let txns = &mut self.history.borrow_mut().txns;
            txns.push(Txn {
                level,
                ops: Vec::new(),
                outcome: Outcome::Unknown,
            });
            txns.len() - 1
        };
        let ended = |outcome| self.history.borrow_mut().txns[txn].outcome = outcome;
        let mut t = db.begin(engine);
        let me = self.waits.borrow_mut().begin();
        let done = self.work(db, table, (txn, me), &mut t, level).await;
        match done {
            Ok(()) if self.env.below(8) != 0 => {}
            Ok(()) | Err(Stop::Refused) => {
                self.waits.borrow_mut().end(me);
                // The client knows it, whatever becomes of the undo.
                ended(Outcome::Aborted);
                if self.env.below(2) == 0 {
                    t.rollback().await?;
                }
                return Ok(());
            }
            Err(e) => return Err(e),
        }
        let done = t.commit().await?;
        self.waits.borrow_mut().end(me);
        let durable = db.store().wal().wait_durable(done.end).await;
        durable.map_err(|e| Stop::from(TableError::Store(e.into())))?;
        let acked = self.tick();
        ended(Outcome::Committed { acked });
        Ok(())
    }

    /// Reads all lists after an opening.
    async fn recovered(&self, db: &Database<SimEnv>, table: &Table<SimEnv>) -> Result<(), Stop> {
        let mut t = db.begin(transaction::Level::ReadCommitted);
        let statement = t.statement()?;
        let rows = self.all(table, &statement).await?;
        if rows.len() != usize::try_from(self.keys).unwrap_or(0) {
            return wrong(format!("{} rows", rows.len()));
        }
        let mut lists = BTreeMap::new();
        for (_, row) in rows {
            let (key, list) = decode(&row)?;
            lists.insert(unsigned(key), list);
        }
        let at = self.tick();
        let recovery = Recovery { at, lists };
        self.history.borrow_mut().recoveries.push(recovery);
        Ok(())
    }
}

fn explain(stop: Stop, may_fail: bool) -> Result<(), String> {
    match stop {
        Stop::Fault if may_fail => Ok(()),
        Stop::Fault => Err("an I/O error without faults".into()),
        Stop::Refused => Err("a transaction alone was refused".into()),
        Stop::Wrong(e) => Err(e),
    }
}

/// Creates the lists.
async fn begin(world: Rc<World>) -> Result<(), String> {
    let (env, c) = (world.env.clone(), world.config.clone());
    let text = |e: &dyn std::error::Error| e.to_string();
    let created = create(env.clone(), c.geometry, &c.budget).await;
    created.map_err(|e| text(&e))?;
    let db = Database::open(env, c).await.map_err(|e| text(&e))?;
    let table = db.create_table(schema()).await.map_err(|e| text(&e))?;
    for key in 0..world.keys {
        let done = table.insert(&row(key, "", 1000)).await;
        let done = done.map_err(|e| text(&e))?;
        table.confirm(done).await.map_err(|e| text(&e))?;
    }
    drop(table);
    db.close().await.map_err(|e| text(&e))
}

/// Opens the database, reads the lists and lets clients work.
async fn round(world: Rc<World>, p: Params, crash: Option<u64>) -> Result<(), String> {
    let env = world.env.clone();
    let db = Database::open(env.clone(), world.config.clone()).await;
    let db = Rc::new(db.map_err(|e| format!("opening: {e}"))?);
    let roots = db.tables().await.map_err(|e| e.to_string())?;
    let Some(roots) = roots.first() else {
        return Err("the table is gone".into());
    };
    let table = db.table(roots.table, &schema(), &roots.index_ids()).await;
    let table = table.map_err(|e| e.to_string())?;
    let read = world.recovered(&db, &table).await;
    read.or_else(|e| explain(e, false))?;
    let clients = if crash.is_some() { p.clients } else { 0 };
    env.sim_disk().set_faults(DiskFaults {
        crash_after_io: crash.map(|after| env.sim_disk().io_count() + after),
        torn_ppm: 600_000,
        ..DiskFaults::default()
    });
    // What the disk stopped has left its keys behind.
    world.waits.borrow_mut().wants.clear();
    world.waits.borrow_mut().holds.clear();
    let mut tasks = Vec::new();
    for _ in 0..clients {
        let (world, db, table) = (Rc::clone(&world), Rc::clone(&db), table.clone());
        let count = p.transactions;
        tasks.push(env.spawn(async move {
            for _ in 0..count {
                if let Err(e) = world.transaction(&db, &table).await {
                    return explain(e, true);
                }
            }
            Ok(())
        }));
    }
    for task in tasks {
        task.await?;
    }
    drop(table);
    let closed = match Rc::into_inner(db) {
        Some(db) => db.close().await,
        None => return Err("a client still uses the database".into()),
    };
    closed.or_else(|e| explain(e.into(), crash.is_some()))
}

/// Runs the scenario for one seed.
///
/// # Returns
/// What the clients were told.
///
/// # Errors
/// A violation that needs no history.
pub fn history(p: &Params) -> Result<History, Failure> {
    Ok(play(p)?.0)
}

/// Runs the scenario, also for what it knows of waits.
fn play(p: &Params) -> Result<(History, Waits), Failure> {
    let env = SimEnv::new(p.seed, SimConfig::default());
    let fail = |message: String| Failure {
        scenario: "lists",
        seed: p.seed,
        rounds: 0,
        message,
    };
    let stuck = |e| fail(format!("the simulator stopped: {e:?}"));
    let geometry = Geometry::new(1 << 20).ok_or_else(|| fail("bad segment size".into()))?;
    let world = Rc::new(World {
        env: env.clone(),
        config: Config {
            geometry,
            log_buffer: MIN_LOG_BUFFER,
            versions: 16 << 20,
            budget: MemoryBudget::root("lists", Limit::Unlimited),
            max_frames: MAX_PINS + usize::try_from(env.below(40)).unwrap_or(0),
            grow_by: 16 * PAGE_SIZE as u64,
            apply: |_, _| false,
            check: |_| None,
            undo: |_| None,
            checkpoints: crate::checkpoints(&env),
            free_trees: true,
        },
        keys: p.keys,
        now: Cell::new(0),
        elements: Cell::new(0),
        history: RefCell::default(),
        waits: RefCell::default(),
    });
    let begun = env.block_on(begin(Rc::clone(&world)));
    begun.map_err(stuck)?.map_err(fail)?;
    for n in 0..=p.rounds {
        // The last one only reads.
        let crash = (n < p.rounds).then(|| 1 + env.below(300));
        let ended = env.block_on(round(Rc::clone(&world), p.clone(), crash));
        let ended = ended.map_err(stuck)?;
        ended.map_err(|e| fail(format!("round {n}: {e}")))?;
        env.crash();
        env.sim_disk().set_faults(DiskFaults::default());
    }
    Ok((world.history.take(), world.waits.take()))
}

/// Runs the scenario for one seed and lets the checker judge it.
///
/// # Errors
/// The violation or the anomalies found.
pub fn run(p: &Params) -> Result<(), Failure> {
    let found = anomaly::check(&history(p)?);
    if found.is_empty() {
        return Ok(());
    }
    let found: Vec<_> = found.iter().take(5).map(ToString::to_string).collect();
    Err(Failure {
        scenario: "lists",
        seed: p.seed,
        rounds: 0,
        message: found.join("; "),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The checker finds nothing, and the histories have what it looks for:
    /// all outcomes, at both levels, and long lists.
    #[test]
    fn real_tables_have_no_anomalies() {
        let (mut committed, mut aborted, mut unknown) = ([0, 0], [0, 0], 0);
        let (mut longest, mut survived) = (0, 0);
        // Deadlocks of two and of more.
        let (mut circles, mut woken) = ([0, 0], 0);
        // Few of the unknown ones survive a crash: 20 here.
        for seed in 0..300 {
            let (history, waits) = play(&Params::new(seed)).unwrap_or_else(|f| panic!("{f}"));
            woken += waits.woken;
            for (length, n) in waits.circles {
                circles[usize::from(length > 2)] += n;
            }
            let found = anomaly::check(&history);
            assert!(found.is_empty(), "seed {seed}: {found:?}");
            let lists = &history.recoveries.last().unwrap().lists;
            longest = lists.values().map(Vec::len).fold(longest, usize::max);
            for t in &history.txns {
                let level = usize::from(t.level == Level::RepeatableRead);
                match t.outcome {
                    Outcome::Committed { .. } => committed[level] += 1,
                    Outcome::Aborted => aborted[level] += 1,
                    Outcome::Unknown => {
                        unknown += 1;
                        survived += u32::from(t.ops.iter().any(|op| match op {
                            Op::Append { key, elem } => lists[key].contains(elem),
                            Op::Read { .. } => false,
                        }));
                    }
                }
            }
        }
        println!("{committed:?} {aborted:?} {unknown} {survived} {longest} {circles:?} {woken}");
        assert!(committed.iter().all(|&n| n > 2000), "{committed:?}");
        assert!(aborted.iter().all(|&n| n > 300), "{aborted:?}");
        assert!(unknown > 300 && survived > 10, "{unknown} {survived}");
        assert!(longest > 15, "{longest}");
        assert!(circles[0] > 100 && circles[1] > 5, "{circles:?}");
        assert!(woken > 2000, "{woken}");
    }
    /// The judge of deadlocks accepts the youngest in a circle, and nobody else.
    #[test]
    fn only_the_youngest_in_a_circle_gives_way() {
        // 1 waits for 2, 2 for 3, 3 for 1; 4 waits for 1 and is in no circle.
        let waits = || Waits {
            wants: [(1, 20), (2, 30), (3, 10), (4, 10)].into(),
            holds: [(10, 1), (20, 2), (30, 3), (40, 4)].into(),
            ..Waits::default()
        };
        let mut right = waits();
        assert_eq!(right.deadlock(3), Ok(()));
        assert_eq!(right.circles, [(3, 1)].into());
        for wrong in [1, 2] {
            let refused = waits().deadlock(wrong).unwrap_err();
            assert!(refused.contains("not the youngest"), "{refused}");
        }
        // Its way leads into the circle, but not back to it.
        let refused = waits().deadlock(4).unwrap_err();
        assert!(refused.contains("in no circle"), "{refused}");
        // Nobody holds what 3 wants any more.
        let mut ended = waits();
        ended.end(1);
        let refused = ended.deadlock(3).unwrap_err();
        assert!(refused.contains("in no circle"), "{refused}");
    }
}
