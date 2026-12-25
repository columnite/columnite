// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;

use columnite_base::id::{Lsn, Ts};
use columnite_base::memory::{Limit, MemoryBudget};
use columnite_sys::sim::{SimConfig, SimEnv};
use columnite_sys::{Disk, Env};
use columnite_txn::manager::{COMMIT_LEN, Manager};
use columnite_wal::open::{Config, Opening, create};
use columnite_wal::record::{Record, RecordHeader};
use columnite_wal::scan::Anchor;
use columnite_wal::segment::{DIRECTORY, Geometry, LogId};
use columnite_wal::writer::Wal;
use proptest::prelude::*;

use super::*;

/// Runs `f` with the transactions of a new log.
fn run<F: Future<Output = ()> + 'static>(f: impl FnOnce(Manager, Wal<SimEnv>) -> F + 'static) {
    let env = SimEnv::new(1, SimConfig::default());
    let e = env.clone();
    env.block_on(async move {
        let log = LogId {
            cluster_id: [7; 16],
            timeline: 1,
            geometry: Geometry::new(128 << 10).unwrap(),
        };
        let budget = MemoryBudget::root("wal", Limit::Unlimited);
        let anchor = Anchor::new_log(log.geometry.segment_start(1).unwrap());
        e.disk().create_dir(DIRECTORY).await.unwrap();
        create(&e, &log, &budget).await.unwrap();
        let config = Config {
            log,
            buffer_limit: 64 << 10,
            budget,
        };
        let mut skip = |_: &Record<'_>| {};
        let start = Opening::start(e, config, anchor, anchor.redo, &mut skip);
        let wal = start.await.unwrap().into_wal();
        f(Manager::new(1, wal.insert_position()), wal.clone()).await;
        wal.close().await.unwrap();
    })
    .unwrap();
}

/// Logs a change, so that the transaction commits with a timestamp.
async fn log(txn: &Txn, wal: &Wal<SimEnv>) {
    let header = RecordHeader {
        rm: 3,
        kind: 2,
        txn: Some(txn.forward().unwrap()),
        ..RecordHeader::OPEN
    };
    let mut group = wal.begin(wal.credit(64).await.unwrap()).unwrap();
    group.append(&header, &[0; 24]).unwrap();
    let placed = group.finish();
    txn.logged(placed.start(), placed.start_of(0));
}

async fn commit(txn: Txn, wal: &Wal<SimEnv>) -> Option<Ts> {
    let credit = wal.credit(COMMIT_LEN).await.unwrap();
    txn.commit(wal, Some(credit)).unwrap().ts
}

fn row(values: [i32; 2]) -> Row {
    values.map(Datum::Int4).to_vec()
}

/// What a snapshot shows.
type Table = BTreeMap<u64, [i32; 2]>;

/// What a transaction has done to a row, if it is no lock.
struct Item {
    row: u64,
    change: Option<Step>,
    /// The statement that did it.
    statement: u64,
}

struct Step {
    before: Option<[i32; 2]>,
    after: Option<[i32; 2]>,
    /// `undo_position` before it.
    prev: Lsn,
    moved: Option<RowId>,
    hold: usize,
}

struct Session {
    txn: Txn,
    repeatable: bool,
    items: Vec<Item>,
    snapshot: Snapshot,
    shows: Table,
    before: usize,
    statement: u64,
    /// Statements so far.
    statements: u64,
}

impl Session {
    fn new(all: &Manager, now: &Table, repeatable: bool) -> Self {
        let txn = all.begin();
        Self {
            snapshot: txn.snapshot(),
            txn,
            repeatable,
            items: Vec::new(),
            shows: now.clone(),
            before: 0,
            statement: 0,
            statements: 0,
        }
    }

    fn view(&self) -> View<'_> {
        View {
            snapshot: &self.snapshot,
            txn: &self.txn,
            before: self.before,
            statement: self.statement,
        }
    }

    /// What its statement has to see.
    fn sees(&self, id: u64) -> Option<[i32; 2]> {
        let own = self.items[..self.before].iter().rev();
        let mut own = own.filter(|item| item.row == id);
        let own = own.find_map(|item| item.change.as_ref());
        own.map_or_else(|| self.shows.get(&id).copied(), |step| step.after)
    }
}

const PAGE: u64 = 4;

struct Model {
    all: Manager,
    wal: Wal<SimEnv>,
    versions: Versions,
    /// What is on the pages.
    page: Table,
    committed: Table,
    /// Of each row its last committed change: when, and where it moved.
    changed: BTreeMap<u64, (Ts, Option<RowId>)>,
    next: u64,
    sessions: Vec<Session>,
    readers: Vec<(Txn, Snapshot, Table)>,
    /// What is to be freed, in the order of the commits.
    queue: VecDeque<(Ts, Writer, Vec<u64>)>,
    /// Of those that have only locked rows.
    locks: Vec<(Writer, Vec<u64>)>,
}

impl Model {
    /// What [`Versions::judge`] has to say.
    fn expected(&self, who: usize, id: u64) -> Verdict {
        let me = &self.sessions[who];
        for (other, session) in self.sessions.iter().enumerate() {
            if other != who && session.items.iter().any(|item| item.row == id) {
                return Verdict::Locked(session.txn.writer().unwrap());
            }
        }
        let since = me.items[me.before..].iter();
        if since
            .clone()
            .any(|item| item.row == id && item.change.is_some())
        {
            return Verdict::Done;
        }
        let told = |item: &Item| item.change.is_some() || item.statement == me.statement;
        let own = me.items.iter().any(|item| item.row == id && told(item));
        match self.changed.get(&id) {
            Some(&(ts, moved)) if !own && ts > me.snapshot.ts() => match moved {
                Some(to) => Verdict::Moved(to),
                None if !self.page.contains_key(&id) => Verdict::Gone { unseen: true },
                None => Verdict::Changed,
            },
            _ if !self.page.contains_key(&id) => Verdict::Gone { unseen: false },
            _ => Verdict::Free,
        }
    }

    /// Asks, and compares.
    fn judge(&self, who: usize, id: u64) -> Verdict {
        let expected = self.expected(who, id);
        let mut found = self.versions.judge(id.into(), self.sessions[who].view());
        if matches!(found, Verdict::Free) && !self.page.contains_key(&id) {
            // Nobody needs the deletion any more: the page tells it.
            found = Verdict::Gone { unseen: false };
        }
        let same = match (&found, &expected) {
            (Verdict::Locked(a), Verdict::Locked(b)) => a.is(b),
            (Verdict::Moved(a), Verdict::Moved(b)) => a == b,
            (Verdict::Gone { unseen: a }, Verdict::Gone { unseen: b }) => a == b,
            (a, b) => std::mem::discriminant(a) == std::mem::discriminant(b),
        };
        assert!(same, "row {id} for {who}: {found:?}, not {expected:?}");
        found
    }

    async fn change(
        &mut self,
        who: usize,
        id: u64,
        step: (Option<[i32; 2]>, Option<RowId>),
        hold: usize,
    ) {
        let (after, moved) = step;
        let before = self.page.get(&id).copied();
        let change = match (before, after) {
            (None, _) => Change::Inserted,
            (Some(old), None) => Change::Deleted {
                row: row(old),
                moved,
            },
            (Some(old), Some(new)) => {
                let columns = (0..2).filter(|&c| old[c] != new[c]);
                Change::Updated {
                    old: columns.map(|c| (c, Datum::Int4(old[c]))).collect(),
                    keys: vec![],
                }
            }
        };
        let session = &mut self.sessions[who];
        let prev = session.txn.undo_position();
        log(&session.txn, &self.wal).await;
        match after {
            Some(after) => self.page.insert(id, after),
            None => self.page.remove(&id),
        };
        let writer = session.txn.writer().unwrap();
        self.versions.hold((id / PAGE).into(), &writer, hold);
        self.versions
            .push(id.into(), writer, session.items.len(), change);
        let step = Step {
            before,
            after,
            prev,
            moved,
            hold,
        };
        session.items.push(Item {
            row: id,
            change: Some(step),
            statement: session.statement,
        });
    }

    fn lock(&mut self, who: usize, id: u64, statement: u64) {
        let session = &mut self.sessions[who];
        let writer = session.txn.writer().unwrap();
        let number = session.items.len();
        self.versions
            .push(id.into(), writer, number, Change::Locked(statement));
        session.items.push(Item {
            row: id,
            change: None,
            statement,
        });
    }

    fn undo(&mut self, who: usize) {
        let session = &mut self.sessions[who];
        let Some(item) = session.items.pop() else {
            return;
        };
        let (id, number) = (RowId::new(item.row), session.items.len());
        let writer = session.txn.writer().unwrap();
        let change = self.versions.last(id, &writer, number).unwrap();
        assert_eq!(matches!(change, Change::Locked(_)), item.change.is_none());
        self.versions.undone(id, &writer, number);
        if let Some(step) = item.change {
            match step.before {
                Some(before) => self.page.insert(item.row, before),
                None => self.page.remove(&item.row),
            };
            session.txn.compensated(step.prev);
            let page = item.row / PAGE;
            self.versions.unhold(page.into(), &writer, step.hold);
        }
        session.before = session.before.min(session.items.len());
    }

    async fn end(&mut self, who: usize, commits: bool) {
        if !commits {
            while !self.sessions[who].items.is_empty() {
                self.undo(who);
            }
        }
        let repeatable = !self.sessions[who].repeatable;
        // The new one gets its snapshot afterwards.
        let old = Session::new(&self.all, &Table::new(), repeatable);
        let old = std::mem::replace(&mut self.sessions[who], old);
        let writer = old.txn.writer().unwrap();
        let ts = commit(old.txn, &self.wal).await;
        for item in &old.items {
            let (Some(step), Some(ts)) = (&item.change, ts) else {
                continue;
            };
            match step.after {
                Some(after) => self.committed.insert(item.row, after),
                None => self.committed.remove(&item.row),
            };
            self.changed.insert(item.row, (ts, step.moved));
        }
        let rows = old.items.iter().map(|item| item.row).collect();
        match ts {
            Some(ts) => self.queue.push_back((ts, writer, rows)),
            None => self.locks.push((writer, rows)),
        }
        self.sessions[who] = Session::new(&self.all, &self.committed, repeatable);
    }

    fn free(&mut self) {
        // Whatever snapshots there are.
        for (writer, rows) in self.locks.drain(..) {
            for (number, id) in rows.into_iter().enumerate() {
                self.versions.unlocked(id.into(), &writer, number);
            }
        }
        while let Some((_, writer, rows)) = self
            .queue
            .pop_front_if(|(ts, ..)| *ts <= self.all.horizon())
        {
            for (number, id) in rows.into_iter().enumerate() {
                self.versions.free(id.into(), &writer, number);
            }
        }
    }

    fn check(&self) {
        for id in 1..=self.next {
            let now = self.page.get(&id).copied().map(row);
            let see = |view| self.versions.see(id.into(), view, now.clone());
            for session in &self.sessions {
                assert_eq!(see(session.view()), session.sees(id).map(row), "row {id}");
            }
            for (txn, snapshot, shows) in &self.readers {
                let view = View {
                    snapshot,
                    txn,
                    before: 0,
                    statement: 0,
                };
                let seen = see(view);
                assert_eq!(seen, shows.get(&id).copied().map(row), "row {id}");
                let one = RowId::new(id)..RowId::new(id + 1);
                assert!(seen == now || self.versions.any(one), "row {id} has none");
            }
        }
        for page in 0..=self.next / PAGE {
            let on = |item: &&Item| item.row / PAGE == page && item.change.is_some();
            let items = self.sessions.iter().flat_map(|s| s.items.iter().filter(on));
            let holds: Vec<_> = items.flat_map(|i| &i.change).map(|s| s.hold).collect();
            assert_eq!(self.versions.held(page.into()), holds.iter().sum::<usize>());
            assert_eq!(self.versions.in_use(page.into()), !holds.is_empty());
        }
    }

    async fn step(&mut self, (what, who, at, value): (u8, usize, u64, i32)) {
        let id = 1 + at % self.next;
        let hold = usize::try_from(value % 3).unwrap() * 10;
        match what {
            0..=2 => {
                let shows = self.committed.clone();
                let session = &mut self.sessions[who];
                session.before = session.items.len();
                session.statements += 1;
                session.statement = session.statements;
                if !session.repeatable {
                    session.snapshot = session.txn.snapshot();
                    session.shows = shows;
                }
            }
            3 | 4 => {
                let new = self.next;
                self.next += 1;
                self.change(who, new, (Some([value, 0]), None), hold).await;
            }
            5..=11 => {
                let verdict = self.judge(who, id);
                match (verdict, what) {
                    (Verdict::Free, 5 | 6) => self.change(who, id, (None, None), hold).await,
                    (Verdict::Free, 7) => {
                        // It moves: two changes in one step.
                        let (new, old) = (self.next, self.page[&id]);
                        self.next += 1;
                        self.change(who, id, (None, Some(new.into())), hold).await;
                        self.change(who, new, (Some([value, old[1]]), None), 0)
                            .await;
                    }
                    (Verdict::Free, 8) => self.lock(who, id, self.sessions[who].statement),
                    (Verdict::Free, _) => {
                        let mut new = self.page[&id];
                        new[usize::from(what == 9)] = value;
                        self.change(who, id, (Some(new), None), hold).await;
                    }
                    (Verdict::Changed, _) if !self.sessions[who].repeatable => {
                        self.lock(who, id, self.sessions[who].statement);
                        assert!(matches!(self.judge(who, id), Verdict::Free));
                    }
                    _ => {}
                }
            }
            12 | 13 => self.undo(who),
            14 | 15 => self.end(who, true).await,
            16 => self.end(who, false).await,
            17 | 18 => {
                let txn = self.all.begin();
                let snapshot = txn.snapshot();
                self.readers.push((txn, snapshot, self.committed.clone()));
            }
            // A newer statement locks a row, and the older one goes on.
            21 => {
                let locked = |s: &Session| s.items.iter().any(|item| item.row == id);
                let mut others = self.sessions.iter().enumerate();
                let free = !others.any(|(other, s)| other != who && locked(s));
                if free && !self.sessions[who].repeatable && self.page.contains_key(&id) {
                    self.sessions[who].statements += 1;
                    self.lock(who, id, self.sessions[who].statements);
                    self.judge(who, id);
                }
            }
            _ if !self.readers.is_empty() => {
                let at = usize::try_from(at).unwrap() % self.readers.len();
                self.readers.remove(at).0.end();
            }
            _ => {}
        }
        self.free();
        self.check();
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    /// Every statement and every reader sees what was committed when its
    /// snapshot was taken, with its transaction's own earlier changes,
    /// whatever the others do; and nothing is left at the end.
    #[test]
    fn everybody_sees_a_snapshot(
        steps in proptest::collection::vec((0..22_u8, 0..3_usize, 0..1000_u64, 0..1000_i32), 0..120),
    ) {
        run(move |all, wal| async move {
            let sessions = [false, true, false].map(|r| Session::new(&all, &Table::new(), r));
            let mut model = Model {
                all, wal,
                versions: Versions::default(),
                page: Table::new(),
                committed: Table::new(),
                changed: BTreeMap::new(),
                next: 1,
                sessions: sessions.into(),
                readers: Vec::new(),
                queue: VecDeque::new(),
                locks: Vec::new(),
            };
            for step in steps {
                model.step(step).await;
            }
            for who in 0..3 {
                model.end(who, who != 1).await;
            }
            assert_eq!(model.page, model.committed);
            model.sessions.clear();
            model.readers.clear();
            model.free();
            for page in 0..=model.next / PAGE {
                model.versions.settle(page.into());
            }
            assert!(model.versions.is_empty(), "{:?}", model.versions);
        });
    }
}

/// A unique key waits for changes, not for locks.
#[test]
fn a_lock_does_not_change_a_row() {
    run(|all, _| async move {
        let (a, b) = (all.begin(), all.begin());
        let mut versions = Versions::default();
        let id = RowId::new(1);
        let writer = a.writer().unwrap();
        assert!(versions.changing(id, &b).is_none());
        versions.push(id, writer.clone(), 0, Change::Locked(0));
        assert!(versions.changing(id, &b).is_none());
        versions.push(
            id,
            writer.clone(),
            1,
            Change::Updated {
                old: vec![],
                keys: vec![],
            },
        );
        versions.push(id, writer.clone(), 2, Change::Locked(0));
        assert!(versions.changing(id, &b).is_some_and(|w| w.is(&writer)));
        assert!(versions.changing(id, &a).is_none());
        a.end();
        assert!(versions.changing(id, &b).is_none());
    });
}

/// A mistake of the caller is found at once, and not by a wrong answer later.
#[test]
fn mistakes_are_noticed() {
    let wrong: [fn(&mut Versions, &Writer, &Writer) -> usize; 8] = [
        // A row that is locked by another one.
        |v, _, b| v.push(1.into(), b.clone(), 0, Change::Locked(0)),
        // The same number again.
        |v, a, _| v.push(1.into(), a.clone(), 3, Change::Locked(0)),
        |v, a, _| v.undone(1.into(), a, 2).0,
        |v, _, b| v.undone(1.into(), b, 3).0,
        // It has not ended.
        |v, a, _| v.free(1.into(), a, 3).0,
        // Nor is it a lock.
        |v, a, _| v.unlocked(1.into(), a, 3),
        |v, a, _| {
            v.unhold(9.into(), a, 6);
            0
        },
        // Something is left.
        |v, a, _| {
            v.unhold(9.into(), a, 4);
            0
        },
    ];
    for (n, wrong) in wrong.into_iter().enumerate() {
        let done = std::panic::catch_unwind(|| {
            let all = Manager::new(1, Lsn::ZERO);
            let (a, b) = (all.begin(), all.begin());
            let (a, b) = (a.writer().unwrap(), b.writer().unwrap());
            let mut versions = Versions::default();
            versions.push(1.into(), a.clone(), 3, Change::Inserted);
            versions.hold(9.into(), &a, 5);
            wrong(&mut versions, &a, &b);
        });
        assert!(done.is_err(), "mistake {n}");
    }
}

/// What the versions take, from the capacities of their lists. For the nodes
/// of the maps and the undo lists it is assumed that they are half empty.
fn allocated(versions: &Versions) -> usize {
    let key = |(_, key): &IndexKey| key.capacity();
    let entry = |entry: &Entry| match &entry.change {
        Change::Inserted | Change::Locked(_) | Change::Created(_) | Change::Dropped(_) => 0,
        Change::Updated { old, keys } => {
            let texts: usize = old.iter().map(|(_, v)| variable_bytes(v)).sum();
            let keys_there: usize = keys.iter().map(key).sum();
            let lists = old.capacity() * size_of::<(usize, Datum<'_>)>();
            texts + keys_there + lists + keys.capacity() * size_of::<IndexKey>()
        }
        Change::Deleted { row, .. } => {
            let texts: usize = row.iter().map(variable_bytes).sum();
            texts + row.capacity() * size_of::<Datum<'_>>()
        }
    };
    let chain = |chain: &VecDeque<Entry>| {
        let entries: usize = chain.iter().map(entry).sum();
        entries
            + chain.capacity() * size_of::<Entry>()
            + chain.len() * 2 * ITEM
            + 2 * size_of::<(RowId, VecDeque<Entry>)>()
    };
    let holds = |holds: &Vec<Hold>| {
        holds.capacity() * size_of::<Hold>() + 2 * size_of::<(PageId, Vec<Hold>)>()
    };
    let chains: usize = versions.chains.values().map(chain).sum();
    chains + versions.holds.values().map(holds).sum::<usize>()
}

/// A change, how often each row has it, and whether that is on a page.
type Shape = (fn() -> Change, u64, bool);

/// The charge covers what is allocated, and is not far above it.
#[test]
fn a_charge_covers_what_is_allocated() {
    let update = || Change::Updated {
        old: vec![(1, Datum::Int4(1))],
        keys: vec![],
    };
    let deletion = || Change::Deleted {
        row: vec![Datum::Int4(1); MAX_COLUMNS],
        moved: None,
    };
    let keys = || Change::Updated {
        old: vec![(0, Datum::Text("t".repeat(2000).into()))],
        keys: (1..)
            .take(MAX_INDEXES)
            .map(|n| (IndexId::new(n), vec![0; 300]))
            .collect(),
    };
    let shapes: [Shape; 6] = [
        (|| Change::Locked(0), 1, false),
        (update, 1, true),
        (update, 5, true),
        (update, 100, true),
        (deletion, 1, true),
        (keys, 1, true),
    ];
    for (n, (change, changes, holds)) in shapes.into_iter().enumerate() {
        let all = Manager::new(1, Lsn::ZERO);
        let writer = all.begin().writer().unwrap();
        let mut versions = Versions::default();
        let (mut charged, mut number) = (0, 0);
        for row in 1..=20_u64 {
            for _ in 0..changes {
                charged += versions.push(row.into(), writer.clone(), number, change());
                number += 1;
                if holds {
                    versions.hold(row.into(), &writer, 0);
                }
            }
        }
        assert_eq!(versions.charges(), (charged, 0));
        let bytes = allocated(&versions);
        assert!(
            (bytes..=3 * bytes).contains(&charged),
            "shape {n}: {charged} for {bytes} bytes"
        );
    }
}
