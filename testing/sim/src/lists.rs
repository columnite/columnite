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
            SqlState::DEADLOCK_DETECTED | SqlState::SERIALIZATION_FAILURE => Self::Refused,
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

    /// Appends an element to a list.
    ///
    /// # Returns
    /// It, or `None` if the statement has found no row to change.
    async fn append(
        &self,
        table: &Table<SimEnv>,
        t: &mut Transaction<SimEnv>,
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
            let done = if again {
                table.delete_in(t, &statement, id).await?
            } else {
                let values = [(1, new[1].clone()), (2, new[2].clone())];
                table.update_in(t, &statement, id, &values).await?
            };
            match done {
                Changed::Done(_) => {
                    if again {
                        table.insert_in(t, &new).await?;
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

    /// Notes an operation of a transaction.
    fn note(&self, txn: usize, op: Op) {
        self.history.borrow_mut().txns[txn].ops.push(op);
    }

    /// One transaction, up to its commit.
    async fn work(
        &self,
        db: &Database<SimEnv>,
        table: &Table<SimEnv>,
        txn: usize,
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
            let begun = self.tick();
            let snapshot = match level {
                Level::ReadCommitted => begun,
                Level::RepeatableRead => *first.get_or_insert(begun),
            };
            let key = self.below(self.keys);
            if self.env.below(2) == 0 {
                if let Some(elem) = self.append(table, t, key).await? {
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
    async fn transaction(&self, db: &Database<SimEnv>, table: &Table<SimEnv>) -> Result<(), Stop> {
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
        match self.work(db, table, txn, &mut t, level).await {
            Ok(()) if self.env.below(8) != 0 => {}
            Ok(()) | Err(Stop::Refused) => {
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
    Ok(world.history.take())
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
        // Few of the unknown ones survive a crash: 20 here.
        for seed in 0..300 {
            let history = history(&Params::new(seed)).unwrap_or_else(|f| panic!("{f}"));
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
        println!("{committed:?} {aborted:?} {unknown} {survived} {longest}");
        assert!(committed.iter().all(|&n| n > 2000), "{committed:?}");
        assert!(aborted.iter().all(|&n| n > 300), "{aborted:?}");
        assert!(unknown > 300 && survived > 10, "{unknown} {survived}");
        assert!(longest > 15, "{longest}");
    }
}
