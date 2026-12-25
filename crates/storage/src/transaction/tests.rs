// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;
use std::pin::pin;

use columnite_base::id::TableId;
use columnite_base::memory::Limit;
use columnite_buffer::change::{TXN_LEN, change_len};
use columnite_buffer::page::Owner;
use columnite_buffer::pool::ALLOCATION_PINS;
use columnite_hot::page::{
    self as hot, Column, DELETE, HotPage, INIT, INSERT, UPDATE, delete_body, init_body,
    insert_body, numbered, update_body, variable_bytes,
};
use columnite_sys::rng::Rng;
use columnite_sys::sim::{DiskFaults, SimConfig, SimEnv};
use columnite_txn::manager::Status;
use columnite_types::{DataType, Datum};
use columnite_wal::segment::Geometry;

use super::*;
use crate::create::create;
use crate::database::{Database, MIN_LOG_BUFFER};
use crate::store::{Checkpoints, Config};
use crate::table::{MAX_PINS, Row};
use crate::versions::{Verdict, View};

/// Rows that a page can have.
const CAPACITY: u16 = 200;
const PAGES: u64 = 2;

fn config() -> Config {
    Config {
        geometry: Geometry::new(1 << 20).unwrap(),
        log_buffer: MIN_LOG_BUFFER,
        // As much as any test here needs.
        versions: 64 << 20,
        budget: MemoryBudget::root("test", Limit::Unlimited),
        max_frames: MAX_PINS,
        grow_by: 1 << 18,
        apply: |_, _| false,
        check: |_| None,
        undo: |_| None,
        checkpoints: Checkpoints::DEFAULT,
        free_trees: true,
    }
}

/// A database with two pages of rows, which no table knows.
struct World {
    e: SimEnv,
    db: Database<SimEnv>,
    first: PageId,
    versions: Rc<RefCell<Versions>>,
    budget: MemoryBudget,
}

/// What is on the pages.
type Rows = BTreeMap<u64, Row>;

fn row(number: i32, text: &str) -> Row {
    vec![Datum::Int4(number), Datum::Text(text.to_owned().into())]
}

fn page_of(id: u64) -> (u64, usize) {
    let at = id - 1;
    let slot = usize::try_from(at % u64::from(CAPACITY)).unwrap();
    (at / u64::from(CAPACITY), slot)
}

impl World {
    async fn new(e: &SimEnv) -> Self {
        let c = config();
        let budget = c.budget.clone();
        create(e.clone(), c.geometry, &budget).await.unwrap();
        let db = Database::open(e.clone(), c).await.unwrap();
        let first = Self::pages(&db, PAGES).await;
        Self {
            e: e.clone(),
            db,
            first,
            versions: Rc::default(),
            budget,
        }
    }

    /// Makes pages of rows.
    async fn pages(db: &Database<SimEnv>, count: u64) -> PageId {
        let columns = [(DataType::Int4, false), (DataType::Text, true)];
        let columns = columns.map(|(data_type, nullable)| Column {
            id: 1,
            data_type,
            nullable,
        });
        let columns = numbered(columns);
        let pool = db.store().pool();
        let pages = usize::try_from(count).unwrap();
        let permit = pool.permit(pages + ALLOCATION_PINS).await.unwrap();
        let new = permit.allocate(pages).await.unwrap();
        let first = new.id(0);
        let bodies = (0..count).map(|n| {
            let base = RowId::new(1 + n * u64::from(CAPACITY));
            init_body(
                Owner::table(TableId::new(1)).unwrap(),
                1,
                base,
                CAPACITY,
                &columns,
            )
        });
        let bodies: Vec<_> = bodies.collect();
        let bytes = bodies.iter().map(|b| change_len(b.len()).unwrap()).sum();
        let credit = pool.credit_new(bytes, 0, &new).await.unwrap();
        let done = pool.with_new(&[], new, credit, |w| {
            for (n, body) in bodies.iter().enumerate() {
                w.init(n, RM_HOT, INIT, body);
            }
            Ok::<_, ()>(())
        });
        let ((), end) = done.unwrap().unwrap();
        db.store().wal().wait_durable(end.unwrap()).await.unwrap();
        first
    }

    fn page(&self, id: u64) -> (PageId, usize) {
        let (page, slot) = page_of(id);
        (PageId::new(self.first.get() + page), slot)
    }

    fn all(&self) -> &Inner<SimEnv> {
        &self.db.transactions().0
    }

    async fn rows(&self) -> Rows {
        let mut rows = Rows::new();
        for n in 0..PAGES {
            let permit = self.db.store().pool().permit(1).await.unwrap();
            let page = PageId::new(self.first.get() + n);
            let pin = permit.page(page).await.unwrap();
            pin.read(|page| {
                let hot = HotPage::open(page).unwrap();
                assert_eq!(hot.problem(), None);
                for slot in 0..hot.count() {
                    if hot.state(slot) == Some(Some(hot::State::Live)) {
                        let id = hot.base().get() + slot as u64;
                        rows.insert(id, hot.row(slot).unwrap());
                    }
                }
            })
            .unwrap();
        }
        rows
    }

    /// Changes a row, as a table will: `None` deletes it.
    async fn change(
        &self,
        transaction: &mut Transaction<SimEnv>,
        id: u64,
        new: Option<Row>,
    ) -> Result<(), TransactionError> {
        let mut call = transaction.call()?;
        let pool = self.db.store().pool();
        let (page, slot) = self.page(id);
        let permit = pool.permit(1).await.map_err(StoreError::Pages)?;
        // Pages and log space are there at once mostly. The caller may be gone
        // at each wait nevertheless.
        yield_now().await;
        let pin = permit.page(page).await.map_err(StoreError::Pages)?;
        let old = pin.read(|page| {
            let hot = HotPage::open(page).unwrap();
            let live = hot.state(slot) == Some(Some(hot::State::Live));
            live.then(|| hot.row(slot).unwrap())
        });
        let bytes = |row: &Row| row.iter().map(variable_bytes).sum::<usize>();
        let (change, kind, body, hold) = match (old.unwrap(), new) {
            (None, Some(new)) => {
                let body = insert_body(slot, &new);
                (versions::Change::Inserted, INSERT, body, 0)
            }
            (Some(row), None) => {
                let (body, hold) = (delete_body(slot, &row), bytes(&row));
                let change = versions::Change::Deleted { row, moved: None };
                (change, DELETE, body, hold)
            }
            (Some(old), Some(new)) => {
                let changed = (0..new.len()).filter(|&c| old[c] != new[c]);
                let changed: Vec<_> = changed.collect();
                let pick = |row: &Row| changed.iter().map(|&c| (c, row[c].clone())).collect();
                let values: Vec<(usize, Datum<'static>)> = pick(&new);
                let hold = bytes(&old).saturating_sub(bytes(&new));
                let body = update_body(slot, &values, &old);
                (
                    versions::Change::Updated {
                        old: pick(&old),
                        keys: vec![],
                    },
                    UPDATE,
                    body,
                    hold,
                )
            }
            (None, None) => panic!("there is no row {id}"),
        };
        let memory = call.has_memory(change.charge());
        // Who is evicted gets none any more.
        call.check()?;
        assert!(memory);
        let reserved = change_len(body.len()).unwrap();
        let undo = call.undo_need(&[(page, reserved)]);
        let credit = pool.credit_in(call.space(), reserved + TXN_LEN, 1, undo);
        let credit = credit.await.map_err(StoreError::Pages)?;
        yield_now().await;
        call.check()?;
        let done = pool.with_transaction(&[&pin], credit, |w| {
            let change = Change {
                rm: RM_HOT,
                kind,
                body: &body,
            };
            Ok::<_, ()>(w.change_in(0, change, call.txn().forward().unwrap()))
        });
        let (record, placed) = done.map_err(StoreError::Pages)?.unwrap();
        let changed = Changed {
            versions: Rc::clone(&self.versions),
            row: id.into(),
            change,
            at: Place {
                page,
                slot,
                record,
                reserved,
                hold,
            },
        };
        call.changed(&placed.unwrap(), vec![changed]);
        call.done();
        Ok(())
    }

    fn lock(&self, transaction: &mut Transaction<SimEnv>, id: u64) {
        let statement = transaction.statement().unwrap();
        let mut call = transaction.call().unwrap();
        assert!(call.has_memory(versions::LOCK_CHARGE));
        call.locked(&statement, Rc::clone(&self.versions), id.into());
        call.done();
    }

    async fn commit(&self, transaction: Transaction<SimEnv>) {
        let end = transaction.commit().await.unwrap().end;
        self.db.store().wal().wait_durable(end).await.unwrap();
    }

    /// Waits until everything in the background is done.
    async fn quiet(&self) {
        while self.all().undoing.get() > 0 || self.all().freeing.get() {
            self.e.sleep(Duration::from_millis(1)).await;
        }
    }

    /// Nothing is left of any transaction.
    async fn check_empty(&self) {
        self.quiet().await;
        let versions = self.versions.borrow();
        assert!(versions.is_empty(), "{versions:?}");
        assert_eq!(self.db.transactions().check_room((0, 0)), Ok(()));
        assert!(self.all().ended.borrow().is_empty());
        assert!(self.all().locks.borrow().is_empty());
        let redo = Lsn::new(1 << 40);
        assert_eq!(self.db.store().transactions().undo_from(redo), redo);
    }

    /// Opens the database again, and tells what is there.
    async fn again(e: SimEnv, first: PageId) -> Rows {
        let world = Self {
            db: Database::open(e.clone(), config()).await.unwrap(),
            e,
            first,
            versions: Rc::default(),
            budget: config().budget,
        };
        let rows = world.rows().await;
        world.db.close().await.unwrap();
        rows
    }
}

/// Polls a future so many times at most, and drops it then.
async fn cut<T>(polls: u64, future: impl Future<Output = T>) -> Option<T> {
    let mut future = pin!(future);
    let mut left = polls;
    poll_fn(|cx| match future.as_mut().poll(cx) {
        Poll::Ready(result) => Poll::Ready(Some(result)),
        Poll::Pending => {
            left = left.saturating_sub(1);
            if left == 0 {
                Poll::Ready(None)
            } else {
                Poll::Pending
            }
        }
    })
    .await
}

/// Polls a future to its end, and does something after so many polls.
///
/// # Returns
/// Whether it did that before the end.
async fn meanwhile<T>(
    polls: u64,
    future: impl Future<Output = T>,
    act: impl FnOnce(),
) -> (T, bool) {
    let mut future = pin!(future);
    let (mut left, mut act) = (polls, Some(act));
    let result = poll_fn(|cx| {
        let done = future.as_mut().poll(cx);
        left = left.saturating_sub(1);
        if done.is_pending()
            && left == 0
            && let Some(act) = act.take()
        {
            act();
        }
        done
    });
    (result.await, act.is_none())
}

/// The database may roll a transaction back at every wait of a change.
/// Nothing is left of it, and the client is told.
#[test]
fn evicted_at_any_wait() {
    let env = SimEnv::new(1, SimConfig::default());
    let e = env.clone();
    env.block_on(async move {
        let world = World::new(&e).await;
        let mut a = world.db.begin(Level::ReadCommitted);
        world.change(&mut a, 1, Some(row(1, "one"))).await.unwrap();
        world.commit(a).await;
        let before = world.rows().await;
        // An inserted row's slot is not used again, also when it is undone.
        let (mut evicted, mut id) = (0, 2);
        for polls in 1..20 {
            let mut a = world.db.begin(Level::ReadCommitted);
            world.change(&mut a, 1, Some(row(2, "two"))).await.unwrap();
            let core = Rc::clone(&a.core);
            let change = world.change(&mut a, id, Some(row(2, "")));
            let (done, acted) = meanwhile(polls, change, || core.evict()).await;
            if acted {
                evicted += 1;
                assert_eq!(done, Err(TransactionError::Evicted));
            } else {
                assert_eq!(done, Ok(()));
                id += 1;
                core.evict();
            }
            assert!(a.has_failed());
            let error = a.commit().await.unwrap_err();
            assert_eq!(error, TransactionError::Evicted);
            world.check_empty().await;
            assert!(world.all().keepers.borrow().is_empty());
            assert_eq!(world.rows().await, before);
        }
        assert!(evicted >= 2, "{evicted}");
        world.db.close().await.unwrap();
    })
    .unwrap();
}

/// A commit that waits for the log buffer is not rolled back any more.
#[test]
fn a_commit_under_way_is_left_alone() {
    let env = SimEnv::new(1, SimConfig::default());
    let e = env.clone();
    env.block_on(async move {
        let world = World::new(&e).await;
        let mut a = world.db.begin(Level::ReadCommitted);
        world.change(&mut a, 1, Some(row(1, "one"))).await.unwrap();
        let core = Rc::clone(&a.core);
        let limit = usize::try_from(MIN_LOG_BUFFER).unwrap();
        let all = world.db.store().wal().credit(limit - 5000).await.unwrap();
        let act = move || {
            core.evict();
            drop(all);
        };
        let (done, acted) = meanwhile(1, a.commit(), act).await;
        assert!(acted, "it has not waited");
        done.unwrap();
        assert_eq!(world.rows().await.len(), 1);
        world.check_empty().await;
        world.db.close().await.unwrap();
    })
    .unwrap();
}

/// A read of an old statement can fail a transaction whose commit waits for
/// the log. Undo and the commit ask for the same space then.
#[test]
fn a_commit_under_way_can_fail() {
    let env = SimEnv::new(1, SimConfig::default());
    let e = env.clone();
    env.block_on(async move {
        let world = World::new(&e).await;
        let mut a = world.db.begin(Level::ReadCommitted);
        world.change(&mut a, 1, Some(row(1, "one"))).await.unwrap();
        let core = Rc::clone(&a.core);
        let limit = usize::try_from(MIN_LOG_BUFFER).unwrap();
        let all = world.db.store().wal().credit(limit - 5000).await.unwrap();
        let mut commit = Box::pin(a.commit());
        let mut context = Context::from_waker(Waker::noop());
        assert!(commit.as_mut().poll(&mut context).is_pending());
        core.fail();
        // Undo gets as far as its own request.
        e.sleep(Duration::from_millis(50)).await;
        assert!(matches!(core.state.get(), State::Undoing(_)));
        drop(all);
        assert_eq!(commit.await.err(), Some(TransactionError::Failed));
        world.db.quiet().await;
        assert!(world.rows().await.is_empty());
        world.check_empty().await;
        world.db.close().await.unwrap();
    })
    .unwrap();
}

/// Something that a client did.
struct Work {
    row: u64,
    did: Did,
}

enum Did {
    Lock,
    /// With what was there before.
    Change(Option<Row>),
}

struct Client {
    transaction: Transaction<SimEnv>,
    work: Vec<Work>,
    savepoints: Vec<(Savepoint, usize)>,
}

struct Reader {
    transaction: Transaction<SimEnv>,
    snapshot: Seen<SimEnv>,
    shows: Rows,
}

struct Model {
    world: World,
    /// What the pages show when no undo is under way.
    now: Rows,
    committed: Rows,
    /// Rows used so far, of each page.
    used: [u64; 2],
    clients: Vec<Client>,
    readers: Vec<Reader>,
    /// How often something was cut off.
    cuts: u32,
}

impl Model {
    fn below(&self, n: usize) -> usize {
        let n = u64::try_from(n).unwrap();
        usize::try_from(self.world.e.below(n)).unwrap()
    }

    fn client(&self) -> Client {
        Client {
            transaction: self.world.db.begin(Level::ReadCommitted),
            work: Vec::new(),
            savepoints: Vec::new(),
        }
    }

    /// Ends the work of a client from here on.
    fn back(&mut self, who: usize, length: usize) {
        for work in self.clients[who].work.drain(length..).rev() {
            match work.did {
                Did::Change(Some(row)) => self.now.insert(work.row, row),
                Did::Change(None) => self.now.remove(&work.row),
                Did::Lock => None,
            };
        }
    }

    fn failed(&mut self, who: usize) {
        let last = self.clients[who].savepoints.last();
        self.back(who, last.map_or(0, |&(_, length)| length));
    }

    /// A row that nobody else has locked.
    fn pick(&self, who: usize) -> Option<u64> {
        let ids: Vec<_> = self.now.keys().copied().collect();
        let id = *ids.get(self.below(ids.len().max(1)))?;
        let transaction = &self.clients[who].transaction;
        let snapshot = transaction.snapshot();
        let view = View {
            snapshot: &snapshot,
            txn: transaction.txn(),
            before: usize::MAX,
            statement: 0,
        };
        let verdict = self.world.versions.borrow().judge(id.into(), view);
        match verdict {
            Verdict::Locked(writer) => {
                assert_eq!(writer.status(), Status::Active);
                None
            }
            Verdict::Free => Some(id),
            other => panic!("row {id}: {other:?}"),
        }
    }

    /// Returns whether it was done, and not cut off.
    async fn change(&mut self, who: usize, id: u64, new: Option<Row>) -> bool {
        let polls = if self.below(5) == 0 {
            1 + self.world.e.below(4)
        } else {
            u64::MAX
        };
        let client = &mut self.clients[who];
        let done = self.world.change(&mut client.transaction, id, new.clone());
        let done = cut(polls, done).await;
        if let Some(done) = done {
            done.unwrap();
            let before = match new {
                Some(new) => self.now.insert(id, new),
                None => self.now.remove(&id),
            };
            client.work.push(Work {
                row: id,
                did: Did::Change(before),
            });
            return true;
        }
        assert!(client.transaction.has_failed());
        self.cuts += 1;
        self.failed(who);
        false
    }

    #[expect(clippy::too_many_lines, reason = "one arm for each thing to do")]
    async fn step(&mut self) {
        let who = self.below(self.clients.len());
        let number = i32::try_from(self.below(1000)).unwrap();
        let text = "x".repeat(self.below(20));
        let failed = self.clients[who].transaction.has_failed();
        match self.below(24) {
            0..=4 if !failed => {
                let page = self.below(2);
                if self.used[page] < u64::from(CAPACITY) {
                    let first = u64::try_from(page).unwrap() * u64::from(CAPACITY) + 1;
                    let id = first + self.used[page];
                    let new = Some(row(number, &text));
                    self.used[page] += u64::from(self.change(who, id, new).await);
                }
            }
            what @ 5..=12 if !failed => {
                let Some(id) = self.pick(who) else { return };
                match what {
                    5 | 6 => {
                        self.change(who, id, None).await;
                    }
                    7 | 8 => {
                        let client = &mut self.clients[who];
                        self.world.lock(&mut client.transaction, id);
                        let work = Work {
                            row: id,
                            did: Did::Lock,
                        };
                        client.work.push(work);
                    }
                    _ => {
                        self.change(who, id, Some(row(number, &text))).await;
                    }
                }
            }
            13 | 14 if !failed => {
                let client = &mut self.clients[who];
                let savepoint = client.transaction.savepoint().unwrap();
                client.savepoints.push((savepoint, client.work.len()));
            }
            15 if !failed => {
                self.clients[who].transaction.fail();
                self.failed(who);
            }
            16 if !failed && !self.clients[who].savepoints.is_empty() => {
                let at = self.below(self.clients[who].savepoints.len());
                let client = &mut self.clients[who];
                let (savepoint, _) = client.savepoints[at];
                client.transaction.release(savepoint).unwrap();
                client.savepoints.truncate(at);
            }
            17..=19 if !self.clients[who].savepoints.is_empty() => {
                let at = self.below(self.clients[who].savepoints.len());
                let polls = [1, 3, u64::MAX, u64::MAX][self.below(4)];
                let client = &mut self.clients[who];
                let (savepoint, length) = client.savepoints[at];
                client.savepoints.truncate(at + 1);
                let done = cut(polls, client.transaction.rollback_to(savepoint)).await;
                let failed = client.transaction.has_failed();
                assert_eq!(failed, done.is_none());
                done.unwrap_or(Ok(())).unwrap();
                self.cuts += u32::from(failed);
                self.back(who, length);
            }
            20 | 21 => {
                let new = self.client();
                let client = std::mem::replace(&mut self.clients[who], new);
                if failed {
                    let error = client.transaction.commit().await.unwrap_err();
                    assert_eq!(error, TransactionError::Failed);
                    // Back to its start, not only to its savepoint.
                    self.gone(client.work);
                    return;
                }
                self.world.commit(client.transaction).await;
                for Work { row, did } in client.work {
                    if let Did::Change(_) = did {
                        match self.now.get(&row) {
                            Some(now) => self.committed.insert(row, now.clone()),
                            None => self.committed.remove(&row),
                        };
                    }
                }
            }
            22 => {
                let new = self.client();
                let client = std::mem::replace(&mut self.clients[who], new);
                match self.below(3) {
                    0 => drop(client.transaction),
                    1 => {
                        cut(2, client.transaction.rollback()).await;
                    }
                    _ => {
                        client.transaction.rollback().await.unwrap();
                    }
                }
                self.gone(client.work);
            }
            23 if self.readers.len() < 3 => {
                let transaction = self.world.db.begin(Level::ReadCommitted);
                self.readers.push(Reader {
                    snapshot: transaction.snapshot(),
                    transaction,
                    shows: self.committed.clone(),
                });
            }
            _ if !self.readers.is_empty() => {
                self.readers.remove(self.below(self.readers.len()));
            }
            _ => {}
        }
    }

    /// All of this is undone, or will be.
    fn gone(&mut self, work: Vec<Work>) {
        let mut client = self.client();
        client.work = work;
        self.clients.push(client);
        self.back(self.clients.len() - 1, 0);
        self.clients.pop();
    }

    async fn check(&self) {
        let rows = self.world.rows().await;
        // A task may have done something during the wait for the pages, but
        // not since the last one was read: the driver goes on in that step.
        let versions = self.world.versions.borrow();
        if self.world.all().undoing.get() == 0 {
            assert_eq!(rows, self.now);
            for page in 0..PAGES {
                let mut work = self.clients.iter().flat_map(|client| &client.work);
                let used =
                    work.any(|w| matches!(w.did, Did::Change(_)) && page_of(w.row).0 == page);
                let id = PageId::new(self.world.first.get() + page);
                assert_eq!(versions.in_use(id), used, "page {page}");
            }
            for reader in &self.readers {
                let view = View {
                    snapshot: &reader.snapshot,
                    txn: reader.transaction.txn(),
                    before: 0,
                    statement: 0,
                };
                for page in 0..PAGES {
                    let first = page * u64::from(CAPACITY) + 1;
                    for id in first..first + self.used[usize::try_from(page).unwrap()] {
                        let seen = versions.see(id.into(), view, rows.get(&id).cloned());
                        assert_eq!(seen.as_ref(), reader.shows.get(&id), "row {id}");
                    }
                }
            }
        }
    }
}

/// Clients change, lock, set savepoints, go back, commit and disappear, and
/// calls are dropped at any wait. The pages and every snapshot show what they
/// should, and nothing is left. After a crash, or if transactions are still
/// open at closing, the next opening finds what was committed.
#[test]
fn whatever_clients_do_only_commits_stay() {
    let mut cuts = 0;
    for seed in 0..60 {
        let env = SimEnv::new(seed, SimConfig::default());
        let e = env.clone();
        let run = env.block_on(async move {
            let world = World::new(&e).await;
            let mut model = Model {
                world,
                now: Rows::new(),
                committed: Rows::new(),
                used: [0; 2],
                clients: Vec::new(),
                readers: Vec::new(),
                cuts: 0,
            };
            model.clients = (0..4).map(|_| model.client()).collect();
            for _ in 0..150 {
                model.step().await;
                model.check().await;
            }
            let Model {
                world,
                clients,
                readers,
                committed,
                cuts,
                ..
            } = model;
            let first = world.first;
            match seed % 3 {
                0 => {
                    drop((clients, readers));
                    world.check_empty().await;
                    assert_eq!(world.rows().await, committed);
                    world.db.close().await.unwrap();
                }
                1 => {
                    // Some are undone, and others stay open.
                    let mut clients = clients;
                    let held = clients.split_off(2);
                    drop(clients);
                    world.db.close().await.unwrap();
                    drop((held, readers));
                }
                // The crash comes at any point of these undos.
                _ => {
                    drop(clients);
                    let time = e.below(3_000_000);
                    e.sleep(Duration::from_nanos(time)).await;
                }
            }
            (first, committed, cuts)
        });
        let (first, committed, cut) = run.unwrap();
        cuts += cut;
        env.crash();
        let found = env.block_on(World::again(env.clone(), first)).unwrap();
        assert_eq!(found, committed, "seed {seed}");
    }
    assert!(cuts > 200, "{cuts}");
}

fn run<F: Future<Output = ()> + 'static>(f: impl FnOnce(World) -> F + 'static) {
    let env = SimEnv::new(1, SimConfig::default());
    let e = env.clone();
    env.block_on(async move { f(World::new(&e).await).await })
        .unwrap();
}

/// The locks that a failed statement has taken since the last savepoint are
/// free without the client, the others are not.
#[test]
fn a_failure_lets_others_go_on() {
    run(|world| async move {
        let mut a = world.db.begin(Level::ReadCommitted);
        world.lock(&mut a, 50);
        let savepoint = a.savepoint().unwrap();
        world.change(&mut a, 1, Some(row(1, "a"))).await.unwrap();
        let mut b = world.db.begin(Level::ReadCommitted);
        let writer = a.txn().writer().unwrap();
        let call = b.call().unwrap();
        {
            let mut wait = pin!(call.txn().wait(&writer));
            assert!(cut(1, wait.as_mut()).await.is_none());
            a.fail();
            // Nothing can follow.
            assert_eq!(a.call().err(), Some(TransactionError::Failed));
            assert_eq!(a.savepoint(), Err(TransactionError::Failed));
            assert_eq!(a.release(savepoint), Err(TransactionError::Failed));
            wait.await.unwrap();
        }
        call.done();
        assert_eq!(writer.status(), Status::Active);
        assert!(world.rows().await.is_empty());
        let snapshot = b.snapshot();
        let view = View {
            snapshot: &snapshot,
            txn: b.txn(),
            before: 0,
            statement: 0,
        };
        let judge = |id: u64| world.versions.borrow().judge(id.into(), view);
        assert!(matches!(judge(50), Verdict::Locked(_)));
        assert!(matches!(judge(1), Verdict::Free));
        a.rollback_to(savepoint).await.unwrap();
        world.change(&mut a, 2, Some(row(2, "a"))).await.unwrap();
        world.commit(a).await;
        assert_eq!(world.rows().await.len(), 1);
        drop((snapshot, b));
        world.check_empty().await;
        world.db.close().await.unwrap();
    });
}

/// A savepoint that is gone fails the transaction, and an error without a
/// savepoint ends it at once.
#[test]
fn a_savepoint_can_be_gone() {
    run(|world| async move {
        let mut a = world.db.begin(Level::ReadCommitted);
        let outer = a.savepoint().unwrap();
        let inner = a.savepoint().unwrap();
        a.release(outer).unwrap();
        let gone = Err(TransactionError::NoSavepoint);
        assert_eq!(a.rollback_to(inner).await, gone);
        assert!(a.has_failed());
        assert_eq!(
            a.rollback().await,
            Ok(world.all().manager.begin().depends_on())
        );
        let mut b = world.db.begin(Level::ReadCommitted);
        world.change(&mut b, 1, Some(row(1, ""))).await.unwrap();
        let writer = b.txn().writer().unwrap();
        assert_eq!(b.release(outer), gone);
        world.quiet().await;
        assert_eq!(writer.status(), Status::Gone);
        assert_eq!(b.commit().await.unwrap_err(), TransactionError::Failed);
        for (error, state) in [
            (TransactionError::Failed, "25P02"),
            (TransactionError::NoSavepoint, "3B001"),
            (TransactionError::Txn(TxnError::Deadlock), "40P01"),
            (StoreError::Log(WalError::DiskFull).into(), "53100"),
        ] {
            assert_eq!(error.sqlstate().to_string(), state);
            assert!(!error.to_string().is_empty());
            let below = std::error::Error::source(&error).is_some();
            assert_eq!(below, error.hint().is_some(), "{error}");
        }
        world.db.close().await.unwrap();
    });
}

/// Long lists are handled in portions, and a snapshot keeps what it needs.
#[test]
fn versions_go_when_the_last_snapshot_does() {
    run(|world| async move {
        let reader = world.db.begin(Level::ReadCommitted);
        let old = reader.snapshot();
        for commits in [true, false] {
            let mut a = world.db.begin(Level::ReadCommitted);
            for id in 0..1000 {
                world.lock(&mut a, 1000 + id);
            }
            if commits {
                world.commit(a).await;
            } else {
                a.rollback().await.unwrap();
            }
        }
        let rows = RowId::new(1000)..RowId::new(2000);
        let mut b = world.db.begin(Level::ReadCommitted);
        world.change(&mut b, 1, Some(row(1, "b"))).await.unwrap();
        world.commit(b).await;
        world.quiet().await;
        // Nobody needs the locks, but the old snapshot needs the change.
        assert!(!world.versions.borrow().any(rows));
        let changed = RowId::new(1)..RowId::new(2);
        assert!(world.versions.borrow().any(changed.clone()));
        let new = reader.snapshot();
        drop(old);
        world.quiet().await;
        assert!(!world.versions.borrow().any(changed));
        drop(new);
        world.check_empty().await;
        world.db.close().await.unwrap();
    });
}

/// What versions take is counted from the change on until they go, and moves
/// with their transaction. Closing gives back what is still there.
#[test]
fn versions_are_counted_until_they_go() {
    run(|world| async move {
        let sums = |world: &World| {
            let room = &world.all().room;
            (room.active.get(), room.undoing.get(), room.ended.get())
        };
        let check = |world: &World| {
            let there = world.versions.borrow().charges();
            assert_eq!(world.db.transactions().check_room(there), Ok(()));
        };
        let reader = world.db.begin(Level::ReadCommitted);
        let old = reader.snapshot();
        let mut a = world.db.begin(Level::ReadCommitted);
        world.change(&mut a, 1, Some(row(1, "a"))).await.unwrap();
        let (first, _, _) = sums(&world);
        assert!(first > 0);
        let savepoint = a.savepoint().unwrap();
        world.change(&mut a, 2, Some(row(2, "a"))).await.unwrap();
        world.lock(&mut a, 3);
        check(&world);
        let (all, _, _) = sums(&world);
        assert!(all > first);
        a.fail();
        // The whole transaction, though some of it will stay.
        assert_eq!(sums(&world), (0, all, 0));
        a.rollback_to(savepoint).await.unwrap();
        assert_eq!(sums(&world), (first, 0, 0));
        check(&world);
        world.commit(a).await;
        world.quiet().await;
        assert_eq!(sums(&world), (0, 0, first));
        check(&world);
        drop(old);
        world.quiet().await;
        assert_eq!(sums(&world), (0, 0, 0));
        let mut b = world.db.begin(Level::ReadCommitted);
        world.change(&mut b, 1, Some(row(1, "b"))).await.unwrap();
        let budget = world.budget.clone();
        world.db.close().await.unwrap();
        assert_eq!(budget.used(), 0);
        drop((b, reader));
    });
}

/// Who waits for memory gets it as soon as there is enough, not when the last
/// of many old versions is freed.
#[test]
fn memory_comes_with_each_portion() {
    run(|world| async move {
        let limit = config().versions;
        let mut a = world.db.begin(Level::ReadCommitted);
        for id in 0..20_000 {
            world.lock(&mut a, 1000 + id);
        }
        let mut b = world.db.begin(Level::ReadCommitted);
        let mut call = b.call().unwrap();
        // All but what one portion frees.
        let bytes = limit - world.all().room.counts().used + versions::LOCK_CHARGE;
        a.commit().await.unwrap();
        assert!(!call.has_memory(bytes));
        call.wait_for_memory(bytes).await.unwrap();
        assert!(!world.all().locks.borrow().is_empty());
        call.done();
        b.commit().await.unwrap();
        world.check_empty().await;
        world.db.close().await.unwrap();
    });
}

/// A change that uses up its grant can leave too little for the first of
/// those who wait. That one is told at once, and the next one gets its turn.
#[test]
fn a_used_grant_is_no_reason_to_wait() {
    run(|world| async move {
        let limit = config().versions;
        let world = Rc::new(world);
        let mut a = world.db.begin(Level::ReadCommitted);
        let statement = a.statement().unwrap();
        let mut call = a.call().unwrap();
        assert!(call.has_memory(versions::LOCK_CHARGE));
        let mut tasks = Vec::new();
        let waiting = Rc::new(Cell::new(0));
        for (n, bytes) in [limit - BASE, 1000].into_iter().enumerate() {
            let (world, asks) = (Rc::clone(&world), Rc::clone(&waiting));
            tasks.push(world.e.clone().spawn(async move {
                let mut t = world.db.begin(Level::ReadCommitted);
                let mut call = t.call().unwrap();
                assert!(!call.has_memory(bytes));
                asks.set(asks.get() + 1);
                let done = call.wait_for_memory(bytes).await;
                call.done();
                // It stays open: its end would wake the next one too.
                (done, t)
            }));
            // Both wait, in this order.
            while waiting.get() == n {
                yield_now().await;
            }
        }
        assert!(!world.all().room.is_quiet());
        call.locked(&statement, Rc::clone(&world.versions), 1.into());
        let (mut done, mut open) = (Vec::new(), Vec::new());
        for task in tasks {
            let (result, transaction) = task.await;
            done.push(result);
            open.push(transaction);
        }
        drop(open);
        let requested = limit;
        assert_eq!(
            done,
            [
                Err(TransactionError::VersionMemory { requested, limit }),
                Ok(())
            ]
        );
        call.done();
        a.commit().await.unwrap();
        world.check_empty().await;
    });
}

/// A row that was only locked is changed and committed while the locks are
/// still being freed: the change must not be freed before the lock below it.
#[test]
fn a_lock_goes_before_a_later_change() {
    run(|world| async move {
        let mut a = world.db.begin(Level::ReadCommitted);
        for id in 0..20_000 {
            world.lock(&mut a, 1000 + id);
        }
        world.lock(&mut a, 1);
        world.commit(a).await;
        let mut b = world.db.begin(Level::ReadCommitted);
        world.change(&mut b, 1, Some(row(1, "b"))).await.unwrap();
        b.commit().await.unwrap();
        assert!(!world.all().locks.borrow().is_empty());
        assert!(!world.all().ended.borrow().is_empty());
        world.check_empty().await;
        world.db.close().await.unwrap();
    });
}

/// If the log has stopped nothing can be undone. Everybody is told, and the
/// next opening does it.
#[test]
fn undo_is_left_to_the_next_opening_if_the_log_stops() {
    let env = SimEnv::new(1, SimConfig::default());
    let e = env.clone();
    let first = env.block_on(async move {
        let world = World::new(&e).await;
        let mut a = world.db.begin(Level::ReadCommitted);
        let savepoint = a.savepoint().unwrap();
        world.change(&mut a, 1, Some(row(1, "a"))).await.unwrap();
        let mut b = world.db.begin(Level::ReadCommitted);
        world.change(&mut b, 2, Some(row(2, "b"))).await.unwrap();
        let end = world.db.store().wal().last_group_end();
        world.db.store().wal().wait_durable(end).await.unwrap();
        world.db.store().wal().stop("write", "f", SysError::Io);
        let stopped = |e: &TransactionError| e.sqlstate() == SqlState::IO_ERROR;
        assert!(stopped(&a.rollback_to(savepoint).await.unwrap_err()));
        assert!(a.has_failed());
        assert!(stopped(&b.commit().await.unwrap_err()));
        assert!(stopped(&a.rollback().await.unwrap_err()));
        let first = world.first;
        assert!(world.db.close().await.is_err());
        first
    });
    env.crash();
    let rows = env.block_on(World::again(env.clone(), first.unwrap()));
    assert!(rows.unwrap().is_empty());
}

/// Closing waits for an undo, also for one that has to wait itself.
#[test]
fn closing_waits_for_undo() {
    run(|world| async move {
        let mut a = world.db.begin(Level::ReadCommitted);
        world.change(&mut a, 1, Some(row(1, "a"))).await.unwrap();
        let writer = a.txn().writer().unwrap();
        // Somebody needs all the pages that there are.
        let permit = world.db.store().pool().permit(MAX_PINS).await.unwrap();
        let pause = world.e.sleep(Duration::from_secs(1));
        drop(world.e.spawn(async move {
            pause.await;
            drop(permit);
        }));
        drop(a);
        world.db.close().await.unwrap();
        assert_eq!(writer.status(), Status::Gone);
    });
}

/// A page that cannot be read for a moment is tried again. If that does not
/// help the database stops: the locks would stay for ever.
#[test]
fn undo_tries_again_to_read_a_page() {
    for heals in [true, false] {
        run(move |world| async move {
            let mut a = world.db.begin(Level::ReadCommitted);
            world.change(&mut a, 1, Some(row(1, "a"))).await.unwrap();
            // More pages than there is room for.
            for _ in 0..8 {
                let first = World::pages(&world.db, 10).await;
                for n in 0..10 {
                    let permit = world.db.store().pool().permit(1).await.unwrap();
                    permit.page(PageId::new(first.get() + n)).await.unwrap();
                }
            }
            world.e.sleep(Duration::from_secs(1)).await;
            world.e.sim_disk().set_faults(DiskFaults {
                io_error_ppm: 1_000_000,
                ..DiskFaults::default()
            });
            let mut rollback = pin!(a.rollback());
            assert!(cut(1, rollback.as_mut()).await.is_none());
            world.e.sleep(PAUSE * 2).await;
            assert!(cut(1, rollback.as_mut()).await.is_none());
            assert!(world.db.store().wal().check().is_ok());
            if heals {
                world.e.sim_disk().set_faults(DiskFaults::default());
                rollback.await.unwrap();
                assert!(world.rows().await.is_empty());
                world.check_empty().await;
                world.db.close().await.unwrap();
            } else {
                let error = rollback.await.unwrap_err();
                assert_eq!(error.sqlstate(), SqlState::IO_ERROR);
                assert!(world.db.store().wal().check().is_err());
                assert!(world.db.close().await.is_err());
            }
        });
    }
}

/// A page that is not as the transaction left it stops the database, and not
/// the process.
#[test]
fn a_change_that_does_not_fit_any_more_stops_the_database() {
    run(|world| async move {
        let mut a = world.db.begin(Level::ReadCommitted);
        world.change(&mut a, 1, Some(row(1, "a"))).await.unwrap();
        // Somebody deletes the row without a transaction.
        let pool = world.db.store().pool();
        let body = delete_body(0, &row(1, "a"));
        let permit = pool.permit(1).await.unwrap();
        let pin = permit.page(world.first).await.unwrap();
        let credit = pool.credit(change_len(body.len()).unwrap(), 1).await;
        let done = pool.with_write(&[&pin], credit.unwrap(), |w| {
            w.change(0, RM_HOT, DELETE, &body);
            Ok::<_, ()>(())
        });
        done.unwrap().unwrap();
        drop((pin, permit));
        let error = a.rollback().await.unwrap_err();
        assert_eq!(error.sqlstate(), SqlState::DATA_CORRUPTED);
        let error = world.db.close().await.unwrap_err();
        assert_eq!(error.sqlstate(), SqlState::DATA_CORRUPTED);
    });
}

#[test]
fn review_savepoints_fit_the_database_budget() {
    const LIMIT: usize = 16 << 20;
    let env = SimEnv::new(1, SimConfig::default());
    let e = env.clone();
    env.block_on(async move {
        let budget = MemoryBudget::root("review", Limit::Bytes(LIMIT));
        let mut c = config();
        c.versions = crate::database::MIN_VERSIONS;
        c.budget = budget.clone();
        create(e.clone(), c.geometry, &budget).await.unwrap();
        let db = Database::open(e, c).await.unwrap();
        let mut t = db.begin(Level::ReadCommitted);
        let before = budget.used();
        let mut last = None;
        for _ in 0..=LIMIT / size_of::<(Savepoint, usize)>() {
            let Ok(point) = t.savepoint() else { break };
            assert_ne!(last, Some(point));
            last = Some(point);
        }
        let bytes = size_of_val(t.core.savepoints.borrow().as_slice());
        let after = budget.used();
        t.rollback().await.unwrap();
        db.close().await.unwrap();
        assert!(bytes <= LIMIT, "{bytes} bytes, budget {before} -> {after}");
    })
    .unwrap();
}

#[test]
fn review_second_compensation_cannot_skip_an_insert() {
    // To the start, which the count of the records shows, and to the first
    // change, which undo finds.
    for skip in [None, Some(0), Some(1)] {
        let env = SimEnv::new(1, SimConfig::default());
        let e = env.clone();
        let schema = crate::table::Schema {
            version: 1,
            columns: vec![Column {
                id: 1,
                data_type: DataType::Int4,
                nullable: false,
            }],
            indexes: vec![],
        };
        let draft = schema.clone();
        let (table_id, id) = env
            .block_on(async move {
                let c = config();
                create(e.clone(), c.geometry, &c.budget).await.unwrap();
                let db = Database::open(e, c).await.unwrap();
                let table = db.create_table(draft).await.unwrap();
                let mut t = db.begin(Level::ReadCommitted);
                let id = table.insert_in(&mut t, &[Datum::Int4(11)]).await.unwrap();
                table.insert_in(&mut t, &[Datum::Int4(12)]).await.unwrap();
                let s = t.savepoint().unwrap();
                for n in [22, 33] {
                    table.insert_in(&mut t, &[Datum::Int4(n)]).await.unwrap();
                }
                // Have the real WAL writer seal the wrong link in the second compensation.
                if let Some(to) = skip {
                    let mut items = t.core.items.borrow_mut();
                    let prev = items[to].logged.unwrap().prev;
                    items[2].logged.as_mut().unwrap().prev = prev;
                }
                t.rollback_to(s).await.unwrap();
                let wal = db.store().wal();
                wal.wait_durable(wal.last_group_end()).await.unwrap();
                (table.id(), id)
            })
            .unwrap();
        env.crash();
        let e = env.clone();
        env.block_on(async move {
            let db = match Database::open(e, config()).await {
                Err(e) if skip.is_some() => return assert_eq!(e.sqlstate().to_string(), "XX001"),
                other => other.unwrap(),
            };
            assert_eq!(skip, None, "it was not noticed");
            let table = db.table(table_id, &schema, &[]).await.unwrap();
            let mut reader = db.begin(Level::ReadCommitted);
            let found = table
                .get_in(&reader.statement().unwrap(), id)
                .await
                .unwrap();
            reader.rollback().await.unwrap();
            db.close().await.unwrap();
            assert_eq!(found, None, "skip = {skip:?}");
        })
        .unwrap();
    }
}
