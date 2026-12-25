// SPDX-License-Identifier: AGPL-3.0-only

//! Clients with transactions of several statements, beside the operations
//! that are transactions of their own (P2-A3, "Done when").
//!
//! The model is the map of rows after each commit, in the order of the log.
//! A statement has to see the map as it was when its snapshot was taken, with
//! what its transaction did before it; a client may go on with an older
//! statement after a newer one. What a change answers is compared with the
//! commits since the snapshot: a row that somebody else has changed must not
//! be changed as if it were still the same.
//!
//! Clients set savepoints and go back, wait, go away in the middle of a
//! statement or a commit, and forget transactions.

use std::future::{Future, poll_fn};
use std::pin::pin;
use std::task::Poll;

use columnite_storage::table::within::Outcome;
use columnite_storage::transaction::{Savepoint, Statement, Transaction, TransactionError};

use super::{
    BTreeMap, Change, Database, Duration, Env, FIRST_ROW, Level, Rng, Row, RowId, Rows, SimEnv,
    SqlError, SqlState, Table, TableError, Trouble, World, pick, place_of, wrong,
};

const LOCK: u64 = 7;

/// A statement, and what it has to see.
struct Seen {
    statement: Statement<SimEnv>,
    rows: Rows,
    /// Commits in its snapshot.
    commits: usize,
    /// What its transaction had written when it began.
    writes: usize,
    /// Rows that it was told of after somebody else had changed them, by the
    /// ID that it knew: where each is, its values, and when that was.
    told: BTreeMap<RowId, (RowId, Row, u64)>,
    /// When it began.
    begun: u64,
}

struct Client<'a> {
    world: &'a World,
    table: &'a Table<SimEnv>,
    t: Transaction<SimEnv>,
    level: Level,
    /// That of the first statement, in REPEATABLE READ.
    snapshot: Option<(Rows, usize)>,
    writes: Vec<(RowId, Option<Row>)>,
    /// Rows that it has moved, each with the length of `writes` before it.
    moves: Vec<(RowId, RowId, usize)>,
    /// A statement that it has not finished.
    old: Option<Seen>,
    /// Commits that it may have seen.
    met: usize,
    /// Counts what a savepoint can come before.
    steps: u64,
    /// It has undone all of its changes, and gone on.
    restarted: bool,
    /// A call that changes something has begun and not returned.
    changing: bool,
}

/// A savepoint, with the number of writes and of steps before it.
type Point = (Savepoint, usize, u64);

fn apply(rows: &mut Rows, writes: &[(RowId, Option<Row>)]) {
    for (id, row) in writes {
        match row {
            Some(row) => rows.insert(*id, row.clone()),
            None => rows.remove(id),
        };
    }
}

/// Polls a future so many times at most, and drops it then.
pub(crate) async fn cut<T>(polls: u64, future: impl Future<Output = T>) -> Option<T> {
    let mut future = pin!(future);
    let mut left = polls;
    poll_fn(|cx| match future.as_mut().poll(cx) {
        Poll::Ready(done) => Poll::Ready(Some(done)),
        Poll::Pending if left <= 1 => Poll::Ready(None),
        Poll::Pending => {
            left -= 1;
            Poll::Pending
        }
    })
    .await
}

/// Runs one transaction.
pub(super) async fn transaction(
    world: &World,
    db: &Database<SimEnv>,
    table: &Table<SimEnv>,
) -> Result<(), Trouble> {
    let done = run(world, db, table).await;
    if matches!(done, Err(Trouble::Evicted)) {
        world.count(|c| c.evicted += 1);
        // For the others that is a full disk.
        return Err(Trouble::Full);
    }
    done
}

fn failed(e: TransactionError) -> Trouble {
    TableError::from(e).into()
}

#[expect(clippy::too_many_lines, reason = "one transaction, step by step")]
async fn run(world: &World, db: &Database<SimEnv>, table: &Table<SimEnv>) -> Result<(), Trouble> {
    let env = &world.env;
    let level = if env.below(2) == 0 {
        Level::ReadCommitted
    } else {
        Level::RepeatableRead
    };
    let mut client = Client {
        world,
        table,
        t: db.begin(level),
        level,
        snapshot: None,
        writes: Vec::new(),
        moves: Vec::new(),
        old: None,
        met: 0,
        steps: 0,
        restarted: false,
        changing: false,
    };
    let mut savepoints: Vec<Point> = Vec::new();
    if env.below(8) == 0 {
        // A client that writes something and then does nothing for long. On
        // a full disk its transaction must not keep the others from writing.
        client.insert().await?;
        if client.t.has_failed() {
            return Ok(());
        }
        env.sleep(Duration::from_millis(env.below(400))).await;
    }
    if world.tight && env.below(4) == 0 {
        // A client that looks at the table and comes back later. It may find
        // its snapshot too old then, but never something wrong.
        let seen = client.begin()?;
        env.sleep(Duration::from_millis(env.below(400))).await;
        let done = client.read(&seen).await;
        if client.has_no_versions(done)? {
            return refused(client.t).await;
        }
        client.old = Some(seen);
    }
    if world.tight && env.below(4) == 0 {
        // One that changes much, and may need all memory.
        let made = client.t.savepoint().map_err(failed)?;
        let point = (made, client.writes.len(), client.steps);
        savepoints.push(point);
        let done = client.many(20 + env.below(80)).await;
        if client.has_no_versions(done)? && env.below(2) == 0 {
            return refused(client.t).await;
        }
        if client.t.has_failed() {
            client.back(point).await?;
        }
    }
    for n in 0..=env.below(6) {
        // Often at the start: a rollback to there, new work and a full
        // rollback is the sequence of P2-A1.
        if env.below(if n == 0 { 2 } else { 4 }) == 0 {
            let made = client.t.savepoint().map_err(failed)?;
            savepoints.push((made, client.writes.len(), client.steps));
        }
        if !savepoints.is_empty() && env.below(6) == 0 {
            // It and those after it are forgotten. What was done stays, and
            // the earlier ones can still be used.
            let at = pick(env, savepoints.len());
            client.t.release(savepoints[at].0).map_err(failed)?;
            savepoints.truncate(at);
            world.count(|c| c.released += 1);
        }
        let done = if env.below(4) == 0 {
            // The client goes away in the middle.
            let done = cut(1 + env.below(12), client.statement()).await;
            if done.is_none() {
                world.count(|c| c.cut += 1);
            }
            if client.changing {
                client.changing = false;
                world.count(|c| c.half += 1);
                if env.below(2) == 0 {
                    // Part of a statement must not be committed.
                    return refused(client.t).await;
                }
            }
            done.unwrap_or(Ok(()))
        } else {
            client.statement().await
        };
        if client.has_no_versions(done)? && env.below(2) == 0 {
            return refused(client.t).await;
        }
        if env.below(6) == 0 {
            env.sleep(Duration::from_micros(env.below(3000))).await;
        }
        if client.t.has_failed() || env.below(8) == 0 {
            if savepoints.is_empty() {
                break;
            }
            // Not always the last one.
            let at = pick(env, savepoints.len());
            client.back(savepoints[at]).await?;
            savepoints.truncate(at + 1);
        }
    }
    if client.t.has_failed() || env.below(6) == 0 {
        let restarted = client.restarted && !client.writes.is_empty();
        world.count(|c| {
            c.undone += 1;
            c.restarted += u32::from(restarted);
        });
        if env.below(2) == 0 {
            client.old = None;
            client.t.rollback().await.map_err(failed)?;
        }
        return Ok(());
    }
    client.commit(db).await
}

/// Tries to commit a transaction that has failed.
async fn refused(t: Transaction<SimEnv>) -> Result<(), Trouble> {
    match t.commit().await {
        Err(TransactionError::Failed) => Ok(()),
        Err(e) => Err(failed(e)),
        Ok(_) => wrong("half a statement was committed"),
    }
}

impl Client<'_> {
    /// Whether the last call has failed because versions were gone or had no
    /// memory. The transaction can only go back then.
    fn has_no_versions(&self, done: Result<(), Trouble>) -> Result<bool, Trouble> {
        let world = self.world;
        match done {
            Err(Trouble::TooOld) if world.tight => world.count(|c| c.too_old += 1),
            Err(Trouble::Crowded) if world.tight => world.count(|c| c.crowded += 1),
            done => return done.map(|()| false),
        }
        if self.t.has_failed() {
            Ok(true)
        } else {
            wrong("it goes on without versions")
        }
    }

    fn begin(&mut self) -> Result<Seen, Trouble> {
        let statement = self.t.statement().map_err(failed)?;
        // The snapshot was taken in this step.
        let now = || {
            let rows = self.world.now.borrow().clone();
            (rows, self.world.since.borrow().len())
        };
        let (mut rows, commits) = match self.level {
            Level::ReadCommitted => now(),
            Level::RepeatableRead => self.snapshot.get_or_insert_with(now).clone(),
        };
        apply(&mut rows, &self.writes);
        self.met = self.met.max(commits);
        self.steps += 1;
        Ok(Seen {
            statement,
            rows,
            commits,
            writes: self.writes.len(),
            told: BTreeMap::new(),
            begun: self.steps,
        })
    }

    /// One statement, or something more of an older one. If it fails as a
    /// statement may, the transaction has failed.
    async fn statement(&mut self) -> Result<(), Trouble> {
        let env = &self.world.env;
        let old = if env.below(3) == 0 {
            self.old.take()
        } else {
            None
        };
        let mut seen = match old {
            Some(mut old) => {
                self.world.count(|c| c.older += 1);
                if env.below(2) == 0
                    && let Some(id) = self.pick(&old)
                {
                    // A newer one locks the row before.
                    let mut newer = self.begin()?;
                    self.change(&mut newer, id, LOCK).await?;
                    if !self.t.has_failed() {
                        self.change(&mut old, id, env.below(LOCK)).await?;
                    }
                    if self.t.has_failed() {
                        return Ok(());
                    }
                }
                old
            }
            None => self.begin()?,
        };
        match env.below(10) {
            0..=2 => {
                for _ in 0..=env.below(2) {
                    self.insert().await?;
                    if self.t.has_failed() {
                        return Ok(());
                    }
                }
            }
            3 => self.read(&seen).await?,
            _ => {
                for _ in 0..=env.below(3) {
                    let Some(id) = self.pick(&seen) else {
                        break;
                    };
                    // Some of them twice.
                    for _ in 0..=u64::from(env.below(6) == 0) {
                        self.change(&mut seen, id, env.below(LOCK + 1)).await?;
                        if self.t.has_failed() {
                            return Ok(());
                        }
                    }
                }
            }
        }
        // It has not seen what it did itself since, nor what others did.
        if env.below(3) == 0 {
            self.read(&seen).await?;
        }
        if env.below(2) == 0 {
            self.old = Some(seen);
        }
        Ok(())
    }

    /// Statements that insert or change a row each.
    async fn many(&mut self, count: u64) -> Result<(), Trouble> {
        let env = &self.world.env;
        for _ in 0..count {
            let mut seen = self.begin()?;
            match self.pick(&seen).filter(|_| env.below(4) != 0) {
                Some(id) => self.change(&mut seen, id, env.below(LOCK + 1)).await?,
                None => self.insert().await?,
            }
            if self.t.has_failed() {
                break;
            }
        }
        Ok(())
    }

    /// A row that the statement sees, often one that somebody has changed
    /// since.
    fn pick(&self, seen: &Seen) -> Option<RowId> {
        let env = &self.world.env;
        let since = self.world.since.borrow();
        let since = since[seen.commits..].iter().flat_map(|c| &c.rows);
        let since = since.map(|&(id, _)| id);
        let mut ids: Vec<_> = since.filter(|id| seen.rows.contains_key(id)).collect();
        if ids.is_empty() || env.below(2) == 0 {
            ids = seen.rows.keys().copied().collect();
        }
        ids.get(pick(env, ids.len().max(1))).copied()
    }

    /// Reads all rows, in one of the ways that there are.
    async fn read(&self, seen: &Seen) -> Result<(), Trouble> {
        let (env, statement) = (&self.world.env, &seen.statement);
        let indexes = self.world.schema.indexes.len();
        let mut found = Rows::new();
        if indexes > 0 && env.below(2) == 0 {
            let index = pick(env, indexes);
            let by_index = self.world.by_index(self.table, statement, index);
            (found, _) = by_index.await?;
        } else {
            let mut from = Some(FIRST_ROW);
            while let Some(first) = from {
                let part = self.table.scan_in(statement, first).await?;
                found.extend(part.rows);
                from = part.next;
            }
        }
        if found != seen.rows {
            return wrong(format!("{:?}: a statement sees other rows", self.level));
        }
        let any = RowId::new(env.below(self.world.highest.get().get() + 3));
        if self.table.get_in(statement, any).await?.as_ref() != seen.rows.get(&any) {
            return wrong(format!("{:?}: a statement sees another row", self.level));
        }
        Ok(())
    }

    /// The rows as they are on the pages for this transaction now.
    fn newest(&self) -> Rows {
        let mut rows = self.world.now.borrow().clone();
        apply(&mut rows, &self.writes);
        rows
    }

    /// Checks a row that was written in this step, or a key that was refused.
    fn check_keys(
        &self,
        id: Option<RowId>,
        row: &Row,
        refused: Option<usize>,
    ) -> Result<(), Trouble> {
        let (world, rows) = (self.world, self.newest());
        let mut indexes = 0..world.schema.indexes.len();
        let twice = |index: usize| world.conflicts(index, id, row, rows.iter());
        match refused {
            None => match indexes.find(|&index| twice(index)) {
                Some(index) => wrong(format!("a transaction wrote a key of index {index} twice")),
                None => Ok(()),
            },
            Some(index) if !twice(index) => {
                wrong(format!("a transaction was refused a key of index {index}"))
            }
            Some(_) => {
                // The client is told when the log is durable up to here.
                world.rests_on_commits(self.t.txn().depends_on())?;
                world.count(|c| c.refused += 1);
                Ok(())
            }
        }
    }

    /// What may end a transaction without being wrong.
    fn may_fail(&self, e: TableError) -> Result<(), Trouble> {
        if !self.t.has_failed() {
            return wrong(format!("it goes on after {e}"));
        }
        if e.sqlstate() == SqlState::DEADLOCK_DETECTED {
            self.world.count(|c| c.deadlocks += 1);
            return Ok(());
        }
        Err(e.into())
    }

    async fn insert(&mut self) -> Result<(), Trouble> {
        let world = self.world;
        let columns = 0..world.schema.columns.len();
        let row = world.values(columns, world.env.below(5) == 0).into_iter();
        let row: Row = row.map(|(_, value)| value).collect();
        self.changing = true;
        let done = self.table.insert_in(&mut self.t, &row).await;
        self.changing = false;
        match done {
            Ok(id) => {
                self.check_keys(None, &row, None)?;
                world.new_id(id)?;
                self.writes.push((id, Some(row)));
                Ok(())
            }
            Err(TableError::Unique { index }) => {
                let index = place_of(self.table, index)?;
                self.check_keys(None, &row, Some(index))
            }
            Err(e) => self.may_fail(e),
        }
    }

    /// Updates, deletes or locks a row that a statement sees, as an executor
    /// will.
    ///
    /// # Arguments
    /// * `what` - below 5 an update, [`LOCK`] a lock, else a deletion.
    async fn change(&mut self, seen: &mut Seen, first: RowId, what: u64) -> Result<(), Trouble> {
        let (world, env) = (self.world, &self.world.env);
        let wide = env.below(4) == 0;
        let columns = (0..world.schema.columns.len()).filter(|_| wide || env.below(2) == 0);
        let values = world.values(columns.collect::<Vec<_>>().into_iter(), wide);
        loop {
            let told = seen.told.get(&first).cloned();
            let known = told.is_some();
            let Some((id, row)) = told
                .map(|(id, row, _)| (id, row))
                .or_else(|| Some((first, seen.rows.get(&first)?.clone())))
            else {
                return Ok(());
            };
            let mut new = row;
            if what < 5 {
                for (column, value) in &values {
                    new[*column] = value.clone();
                }
            }
            let (t, s) = (&mut self.t, &seen.statement);
            self.changing = true;
            let done = match what {
                0..=4 => self.table.update_in(t, s, id, &values).await,
                5 | 6 => self.table.delete_in(t, s, id).await,
                _ => self.table.lock_in(t, s, id).await,
            };
            self.changing = false;
            // Nothing has happened since it was decided.
            let trail = world.trail(id, seen.commits);
            let last = *trail.last().unwrap_or(&id);
            let mine = &self.writes[seen.writes..];
            let mine = mine.iter().any(|(id, _)| trail.contains(id));
            let since = world.since.borrow()[seen.commits..]
                .iter()
                .any(|c| c.rows.iter().any(|(other, _)| *other == id));
            let unseen = since && !known;
            let committed = self.level == Level::ReadCommitted;
            match done {
                Ok(Outcome::Done(now)) if !mine && !unseen => {
                    let moved = now != id;
                    if moved && what >= 5 {
                        return wrong(format!("row {id} is now {now}"));
                    }
                    let before = self.writes.len();
                    if what < 5 {
                        self.check_keys(Some(id), &new, None)?;
                    }
                    if moved {
                        world.new_id(now)?;
                        world.count(|c| c.moved += 1);
                        self.moves.push((id, now, before));
                        self.writes.push((id, None));
                    }
                    match what {
                        0..=4 => self.writes.push((now, Some(new))),
                        5 | 6 => self.writes.push((id, None)),
                        _ => {}
                    }
                    return Ok(());
                }
                Ok(Outcome::Passed) if mine => {
                    world.count(|c| c.passed += 1);
                    return Ok(());
                }
                Ok(Outcome::Changed { id: now, row }) if !mine && unseen && committed => {
                    if now != last || world.now.borrow().get(&now) != Some(&row) {
                        return wrong(format!("row {id} is not {row:?} at {now}"));
                    }
                    world.count(|c| c.told += 1);
                    self.steps += 1;
                    seen.told.insert(first, (now, row, self.steps));
                }
                Ok(Outcome::Gone) if !mine && unseen && committed => {
                    if world.now.borrow().contains_key(&last) {
                        return wrong(format!("row {id} is still there"));
                    }
                    return Ok(());
                }
                Err(TableError::Serialization) if !mine && unseen && !committed => {
                    world.rests_on_commits(self.t.txn().depends_on())?;
                    world.count(|c| c.serialization += 1);
                    return Ok(());
                }
                Err(TableError::Unique { index }) if !mine && !unseen && what < 5 => {
                    let index = place_of(self.table, index)?;
                    return self.check_keys(Some(id), &new, Some(index));
                }
                Err(e) if !matches!(e, TableError::Serialization | TableError::Unique { .. }) => {
                    return self.may_fail(e);
                }
                done => {
                    return wrong(format!(
                        "{:?}: a change of row {id} gives {done:?}: changed by itself {mine}, \
                         by others {unseen}",
                        self.level
                    ));
                }
            }
        }
    }

    /// Goes back to a savepoint.
    async fn back(&mut self, (savepoint, writes, steps): Point) -> Result<(), Trouble> {
        self.t.rollback_to(savepoint).await.map_err(failed)?;
        self.restarted |= writes == 0 && !self.writes.is_empty();
        self.writes.truncate(writes);
        self.moves.retain(|&(_, _, before)| before < writes);
        self.world.count(|c| c.back += 1);
        // A statement from before it can go on, with the locks from then.
        self.old = self.old.take().filter(|old| old.begun <= steps);
        if let Some(old) = &mut self.old {
            old.told.retain(|_, &mut (_, _, at)| at <= steps);
        }
        Ok(())
    }

    async fn commit(self, db: &Database<SimEnv>) -> Result<(), Trouble> {
        let (world, env) = (self.world, &self.world.env);
        let done = if env.below(10) == 0 {
            let Some(done) = cut(1, self.t.commit()).await else {
                // Nothing is in the log, and all of it is undone.
                world.count(|c| c.cut += 1);
                return Ok(());
            };
            done
        } else {
            self.t.commit().await
        };
        let done = done.map_err(failed)?;
        if done.ts.is_some() == self.writes.is_empty() {
            return wrong(format!(
                "{} changes commit at {:?}",
                self.writes.len(),
                done.ts
            ));
        }
        // What it has seen is durable when the client is told.
        let met = self.met.checked_sub(1);
        if met.is_some_and(|met| world.since.borrow()[met].end > done.end) {
            return wrong("a commit does not wait for what it has seen");
        }
        let change = !self.writes.is_empty();
        if change {
            let at = world.since.borrow().len();
            let mut moved = world.moved.borrow_mut();
            moved.extend(self.moves.iter().map(|&(from, to, _)| (from, (to, at))));
            drop(moved);
            apply(&mut world.now.borrow_mut(), &self.writes);
            world.since.borrow_mut().push(Change {
                end: done.end,
                rows: self.writes,
                tables: Vec::new(),
            });
        }
        let durable = db.store().wal().wait_durable(done.end).await;
        durable.map_err(|e| Trouble::from(TableError::Store(e.into())))?;
        world.acked.set(world.acked.get().max(done.end));
        world.count(|c| c.committed += u32::from(change));
        Ok(())
    }
}
