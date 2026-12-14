// SPDX-License-Identifier: AGPL-3.0-only

//! A model of the transactions of Phase 2, and the proof that the anomaly
//! checker sees what it must (P2-D14).
//!
//! The model keeps lists of the list-append workload in memory with the
//! rules of P2-D3 and P2-D5: versions with commit timestamps, snapshots per
//! statement (READ COMMITTED) or per transaction (REPEATABLE READ), row
//! locks held by the writer of an uncommitted version, first-updater-wins
//! with `40001`, deadlocks broken with `40P01`, commits visible once
//! appended and acknowledged once durable, results returned only when what
//! they depend on is durable, and crashes that lose what was not durable.
//! Clients run concurrently, interleaved by the seed. A deliberate [`Bug`]
//! breaks one rule; the checker must report each within a bounded number of
//! seeds, and nothing when there is none.

use std::collections::{BTreeMap, HashMap};

use columnite_sys::rng::{Rng, Xoshiro256};

use crate::Failure;
use crate::anomaly::{self, Anomaly, History, Level, Op, Outcome, Recovery, Txn};

/// A deliberate defect of the model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bug {
    /// The rules as P2-D3 and P2-D5 state them.
    None,
    /// Reads see uncommitted versions of other transactions.
    DirtyRead,
    /// REPEATABLE READ appends over a version committed after its snapshot.
    LostUpdate,
    /// REPEATABLE READ snapshots lag one commit behind.
    StaleSnapshot,
    /// READ COMMITTED appends to the version of the transaction's start, not
    /// the newest one.
    WrongReevaluation,
    /// Results and acknowledgements do not wait for durability.
    EarlyReturn,
    /// A rollback leaves one of its appends committed.
    PartialRollback,
    /// A crash keeps one uncommitted append of an active transaction.
    UndoLostByCrash,
}

/// The parameters of one run.
#[derive(Clone, Debug)]
pub struct Params {
    /// The seed.
    pub seed: u64,
    /// The isolation level of every transaction.
    pub level: Level,
    /// Concurrent clients.
    pub clients: usize,
    /// Keys.
    pub keys: u64,
    /// Steps of the scheduler.
    pub steps: u32,
    /// The defect, if any.
    pub bug: Bug,
}

impl Params {
    /// The parameters of `seed`: the level alternates with the seed.
    #[must_use]
    pub const fn new(seed: u64) -> Self {
        Self {
            seed,
            level: if seed.is_multiple_of(2) {
                Level::RepeatableRead
            } else {
                Level::ReadCommitted
            },
            clients: 3,
            keys: 4,
            steps: 400,
            bug: Bug::None,
        }
    }
}

/// A commit of the model.
#[derive(Clone, Copy)]
struct Commit {
    ts: u64,
    durable: bool,
}

/// What a client is doing.
#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    /// No transaction.
    Idle,
    /// Running statements.
    Active,
    /// Waiting for the transaction with this index to end.
    Waiting(usize),
    /// Committed at this timestamp, not yet durable.
    Committing(u64),
}

/// A client and its current transaction.
struct Client {
    state: State,
    /// Index of the transaction in the history.
    txn: usize,
    /// Snapshot timestamp of a REPEATABLE READ transaction.
    snapshot: u64,
    /// Logical time of its start.
    start: u64,
    /// Its uncommitted lists.
    writes: BTreeMap<u64, Vec<u64>>,
    /// Statements left.
    left: u32,
    /// The highest commit timestamp behind what it used (P2-D5).
    depends: u64,
    /// Reads waiting for durability before they are returned: the op index.
    pending: Vec<usize>,
}

/// The model.
struct Model {
    p: Params,
    rng: Xoshiro256,
    now: u64,
    next_elem: u64,
    next_ts: u64,
    /// Versions of each key: commit timestamp and list, oldest first.
    versions: BTreeMap<u64, Vec<(u64, Vec<u64>)>>,
    commits: Vec<Commit>,
    /// The owner of each locked key: a client index.
    locks: HashMap<u64, usize>,
    clients: Vec<Client>,
    history: History,
}

impl Model {
    fn new(p: Params) -> Self {
        let rng = Xoshiro256::seed(p.seed);
        let clients = (0..p.clients)
            .map(|_| Client {
                state: State::Idle,
                txn: 0,
                snapshot: 0,
                start: 0,
                writes: BTreeMap::new(),
                left: 0,
                depends: 0,
                pending: Vec::new(),
            })
            .collect();
        Self {
            p,
            rng,
            now: 0,
            next_elem: 1,
            next_ts: 1,
            versions: BTreeMap::new(),
            commits: Vec::new(),
            locks: HashMap::new(),
            clients,
            history: History::default(),
        }
    }

    fn tick(&mut self) -> u64 {
        self.now += 1;
        self.now
    }

    fn durable(&self, ts: u64) -> bool {
        ts == 0 || self.commits.iter().any(|c| c.ts == ts && c.durable)
    }

    /// The newest timestamp of a commit, durable or not.
    fn newest(&self) -> u64 {
        self.next_ts - 1
    }

    /// The version of `key` visible at `snapshot`: (timestamp, list).
    fn visible(&self, key: u64, snapshot: u64) -> (u64, Vec<u64>) {
        let versions = self.versions.get(&key).map_or(&[][..], Vec::as_slice);
        versions
            .iter()
            .rev()
            .find(|(ts, _)| *ts <= snapshot)
            .cloned()
            .unwrap_or((0, Vec::new()))
    }

    fn run(mut self) -> History {
        for _ in 0..self.p.steps {
            match self.rng.below(100) {
                0..=7 => self.fsync(),
                8 if self.history.recoveries.len() < 3 => self.crash(),
                _ => {
                    let c = usize::try_from(self.rng.below(self.p.clients as u64)).unwrap_or(0);
                    self.step(c);
                }
            }
        }
        // Settle: every commit durable, every waiting result returned, a
        // final read of every key.
        self.fsync();
        for c in 0..self.clients.len() {
            if self.clients[c].state != State::Idle {
                self.abort(c);
            }
        }
        let at = self.tick();
        let lists = self.lists();
        self.history.recoveries.push(Recovery { at, lists });
        self.history
    }

    /// The newest list of every key.
    fn lists(&self) -> BTreeMap<u64, Vec<u64>> {
        self.versions
            .iter()
            .filter_map(|(k, v)| v.last().map(|(_, l)| (*k, l.clone())))
            .collect()
    }

    fn step(&mut self, c: usize) {
        match self.clients[c].state {
            State::Idle => self.begin(c),
            State::Committing(_) => {}
            State::Waiting(owner) => {
                if self
                    .clients
                    .iter()
                    .all(|o| o.state == State::Idle || o.txn != owner)
                {
                    self.clients[c].state = State::Active;
                }
            }
            State::Active if !self.clients[c].pending.is_empty() => {}
            State::Active if self.clients[c].left == 0 => self.commit(c),
            State::Active if self.rng.below(20) == 0 => self.abort(c),
            State::Active => {
                let key = self.rng.below(self.p.keys);
                if self.rng.below(2) == 0 {
                    self.read(c, key);
                } else {
                    self.append(c, key);
                }
            }
        }
    }

    fn begin(&mut self, c: usize) {
        let start = self.tick();
        let lag = u64::from(self.p.bug == Bug::StaleSnapshot);
        let snapshot = self.newest().saturating_sub(lag);
        let left = 1 + u32::try_from(self.rng.below(4)).unwrap_or(0);
        let txn = self.history.txns.len();
        self.history.txns.push(Txn {
            level: self.p.level,
            ops: Vec::new(),
            outcome: Outcome::Unknown,
        });
        self.clients[c] = Client {
            state: State::Active,
            txn,
            snapshot,
            start,
            writes: BTreeMap::new(),
            left,
            depends: 0,
            pending: Vec::new(),
        };
    }

    /// The snapshot of a statement starting now: (timestamp, logical time).
    fn statement(&mut self, c: usize) -> (u64, u64) {
        let now = self.tick();
        match self.p.level {
            Level::RepeatableRead => (self.clients[c].snapshot, self.clients[c].start),
            Level::ReadCommitted => (self.newest(), now),
        }
    }

    fn read(&mut self, c: usize, key: u64) {
        let (snapshot, at) = self.statement(c);
        let seen = if let Some(own) = self.clients[c].writes.get(&key) {
            own.clone()
        } else if let Some(other) = self.dirty(c, key) {
            other
        } else {
            let (ts, list) = self.visible(key, snapshot);
            let depends = &mut self.clients[c].depends;
            *depends = (*depends).max(ts);
            list
        };
        let client = &mut self.clients[c];
        client.left -= 1;
        let ops = &mut self.history.txns[client.txn].ops;
        ops.push(Op::Read {
            key,
            seen,
            snapshot: at,
            returned: None,
        });
        client.pending.push(ops.len() - 1);
        self.deliver(c);
    }

    /// Under [`Bug::DirtyRead`], the uncommitted list of another client.
    fn dirty(&self, c: usize, key: u64) -> Option<Vec<u64>> {
        let owner = *self.locks.get(&key)?;
        (self.p.bug == Bug::DirtyRead && owner != c)
            .then(|| self.clients[owner].writes[&key].clone())
    }

    /// Returns the results of `c` whose dependencies are durable.
    fn deliver(&mut self, c: usize) {
        let depends = self.clients[c].depends;
        if self.p.bug != Bug::EarlyReturn && !self.durable(depends) {
            return;
        }
        let now = self.tick();
        let client = &mut self.clients[c];
        for at in std::mem::take(&mut client.pending) {
            if let Op::Read { returned, .. } = &mut self.history.txns[client.txn].ops[at] {
                *returned = Some(now);
            }
        }
    }

    fn append(&mut self, c: usize, key: u64) {
        if let Some(&owner) = self.locks.get(&key)
            && owner != c
        {
            let waits_for = self.clients[owner].txn;
            if self.deadlock(c, owner) {
                self.abort(c); // 40P01
            } else {
                self.clients[c].state = State::Waiting(waits_for);
            }
            return;
        }
        let (snapshot, _) = self.statement(c);
        let newest = self.visible(key, self.newest());
        if self.p.level == Level::RepeatableRead
            && newest.0 > self.clients[c].snapshot
            && self.p.bug != Bug::LostUpdate
            && !self.clients[c].writes.contains_key(&key)
        {
            self.abort(c); // 40001
            return;
        }
        let base = if let Some(own) = self.clients[c].writes.get(&key) {
            own.clone()
        } else {
            let (ts, list) = match (self.p.level, self.p.bug) {
                (Level::ReadCommitted, Bug::WrongReevaluation) => {
                    self.visible(key, self.clients[c].snapshot)
                }
                (Level::RepeatableRead, _) => self.visible(key, snapshot.max(newest.0)),
                _ => newest,
            };
            let depends = &mut self.clients[c].depends;
            *depends = (*depends).max(ts);
            list
        };
        let elem = self.next_elem;
        self.next_elem += 1;
        let mut list = base;
        list.push(elem);
        let client = &mut self.clients[c];
        client.writes.insert(key, list);
        client.left -= 1;
        self.locks.insert(key, c);
        self.history.txns[client.txn]
            .ops
            .push(Op::Append { key, elem });
    }

    /// Whether `c` waiting for `owner` closes a cycle of waits.
    fn deadlock(&self, c: usize, owner: usize) -> bool {
        let mut at = owner;
        for _ in 0..self.clients.len() {
            let State::Waiting(txn) = self.clients[at].state else {
                return false;
            };
            let Some(next) = self
                .clients
                .iter()
                .position(|o| o.txn == txn && o.state != State::Idle)
            else {
                return false;
            };
            if next == c {
                return true;
            }
            at = next;
        }
        false
    }

    fn release(&mut self, c: usize) {
        self.locks.retain(|_, owner| *owner != c);
    }

    fn commit(&mut self, c: usize) {
        if self.clients[c].writes.is_empty() {
            // Read-only: its results were returned once durable.
            let acked = self.tick();
            let txn = self.clients[c].txn;
            self.history.txns[txn].outcome = Outcome::Committed { acked };
            self.clients[c].state = State::Idle;
            return;
        }
        let ts = self.next_ts;
        self.next_ts += 1;
        self.commits.push(Commit { ts, durable: false });
        for (key, list) in std::mem::take(&mut self.clients[c].writes) {
            self.versions.entry(key).or_default().push((ts, list));
        }
        self.release(c);
        self.clients[c].state = State::Committing(ts);
        if self.p.bug == Bug::EarlyReturn {
            self.acknowledge(c);
        }
    }

    fn acknowledge(&mut self, c: usize) {
        let acked = self.tick();
        let txn = self.clients[c].txn;
        self.history.txns[txn].outcome = Outcome::Committed { acked };
        self.clients[c].state = State::Idle;
    }

    fn abort(&mut self, c: usize) {
        let txn = self.clients[c].txn;
        let writes = std::mem::take(&mut self.clients[c].writes);
        if self.p.bug == Bug::PartialRollback
            && let Some((key, list)) = writes.into_iter().next()
        {
            let ts = self.next_ts;
            self.next_ts += 1;
            self.commits.push(Commit { ts, durable: true });
            self.versions.entry(key).or_default().push((ts, list));
        }
        self.release(c);
        self.history.txns[txn].outcome = Outcome::Aborted;
        self.clients[c].pending.clear();
        self.clients[c].state = State::Idle;
    }

    /// The group commit: every commit becomes durable.
    fn fsync(&mut self) {
        for commit in &mut self.commits {
            commit.durable = true;
        }
        for c in 0..self.clients.len() {
            if matches!(self.clients[c].state, State::Committing(_)) {
                self.acknowledge(c);
            } else if !self.clients[c].pending.is_empty() {
                self.deliver(c);
            }
        }
    }

    /// Loses what is not durable; clients lose their connections.
    fn crash(&mut self) {
        let lost: Vec<u64> = self
            .commits
            .iter()
            .filter(|c| !c.durable)
            .map(|c| c.ts)
            .collect();
        for versions in self.versions.values_mut() {
            versions.retain(|(ts, _)| !lost.contains(ts));
        }
        self.commits.retain(|c| c.durable);
        let mut kept = None;
        for c in 0..self.clients.len() {
            let client = &mut self.clients[c];
            if client.state == State::Idle {
                continue;
            }
            if self.p.bug == Bug::UndoLostByCrash && kept.is_none() {
                kept = client.writes.iter().next().map(|(k, l)| (*k, l.clone()));
            }
            // The outcome stays unknown; results not returned stay so.
            client.writes.clear();
            client.pending.clear();
            client.state = State::Idle;
        }
        self.locks.clear();
        if let Some((key, list)) = kept {
            let ts = self.next_ts;
            self.next_ts += 1;
            self.commits.push(Commit { ts, durable: true });
            self.versions.entry(key).or_default().push((ts, list));
        }
        let at = self.tick();
        let lists = self.lists();
        self.history.recoveries.push(Recovery { at, lists });
    }
}

/// Runs the model for one seed and returns its history.
#[must_use]
pub fn history(p: &Params) -> History {
    Model::new(p.clone()).run()
}

/// Runs the model for one seed and checks its history.
///
/// # Errors
/// The anomalies found, as a [`Failure`] of the scenario `isolation`.
pub fn run(p: &Params) -> Result<(), Failure> {
    let found = anomaly::check(&history(p));
    if found.is_empty() {
        return Ok(());
    }
    Err(Failure {
        scenario: "isolation",
        seed: p.seed,
        rounds: 0,
        message: format!("{:?}: {}", p.level, describe(&found)),
    })
}

fn describe(found: &[Anomaly]) -> String {
    found
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

#[cfg(test)]
mod tests;
