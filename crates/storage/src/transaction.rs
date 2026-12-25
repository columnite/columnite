// SPDX-License-Identifier: AGPL-3.0-only

//! The transactions of an open database: savepoints, commit, and undo in the
//! background (P2-A3, "Undo" and "Commit").
//!
//! A transaction keeps a list of what it did, its *undo list*. One routine
//! takes items from its end until a goal is reached: for an error, a call
//! that is dropped, a rollback, and a transaction that is dropped. It runs in
//! a task of its own, so nobody can stop it by going away. Whoever wants the
//! result only waits for it. On a full disk the database itself may roll back
//! the transaction that is in the way of all others.
//!
//! After a commit the list has another use: it names the versions that nobody
//! needs once every snapshot sees the commit.

use std::cell::{Cell, RefCell, RefMut};
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::future::poll_fn;
use std::ops::{Deref, DerefMut};
use std::pin::pin;
use std::rc::{Rc, Weak};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use columnite_base::error::{SqlError, SqlState};
use columnite_base::id::{IndexId, Lsn, PageId, RowId, Ts};
use columnite_base::memory::{MemoryBudget, MemoryReservation};
use columnite_buffer::access::Page;
use columnite_buffer::change::{Apply, Change, IMAGE, MAX_RUN, item_len, run_need};
use columnite_buffer::page::PAGE_SIZE;
use columnite_buffer::pool::{Pin, PoolError};
use columnite_hot::page::{
    HotPage, REMOVE, RESTORE, RM_HOT, UNDELETE, remove_body, restore_body, undelete_body,
};
use columnite_sys::{Env, SysError};
use columnite_txn::manager::{
    COMMIT_LEN, Committed, Manager, Snapshot, TXN_SIZE, Txn, TxnError, Writer,
};
use columnite_types::Datum;
use columnite_wal::error::WalError;
use columnite_wal::writer::{Blocked, Placed, UndoSpace, Wal, WalCredit};

use crate::stale::{self, Queues};
use crate::store::undo::{Step, reverse_one};
use crate::store::{Store, StoreError, yield_now};
use crate::system::{self, RM_SYSTEM, SYSTEM_ROOT, TreeId};
use crate::table::TableError;
use crate::versions::{self, Versions, View};

mod dead;
mod room;
#[cfg(test)]
mod runs;
pub(crate) use dead::{Filling, Tables};
use room::Room;
pub use room::VersionCounts;

/// Items that are handled without letting others run, if none of them waits.
const PORTION: usize = 256;
/// How often undo tries to read a page before the database stops.
const TRIES: u32 = 5;
/// The pause after an attempt that failed.
const PAUSE: Duration = Duration::from_millis(20);

/// What the statements of a transaction see of others (P2-D3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Level {
    /// What was committed when the statement began.
    #[default]
    ReadCommitted,
    /// What was committed when the first statement began. Changing what
    /// somebody else has changed since is an error.
    RepeatableRead,
}

/// Why a transaction cannot go on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransactionError {
    /// Something below the tables.
    Store(StoreError),
    /// The manager of transactions.
    Txn(TxnError),
    /// A statement has failed: only a rollback is possible, whole or to a
    /// savepoint.
    Failed,
    /// The savepoint was released, or is gone with an older one.
    NoSavepoint,
    /// The statement has seen changes that a rollback to a savepoint has
    /// undone.
    Closed,
    /// The database has rolled it back: the disk was full, and it kept old
    /// log or had reserved the space that others need.
    Evicted,
    /// The versions that the statement needs are gone: others needed their
    /// memory. The transaction has failed.
    TooOld,
    /// Open transactions need all of the memory for old versions. The
    /// transaction has failed.
    VersionMemory {
        /// What a change needed.
        requested: usize,
        /// `Config::versions`.
        limit: usize,
    },
}

impl fmt::Display for TransactionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(e) => e.fmt(f),
            Self::Txn(e) => e.fmt(f),
            Self::Failed => f.write_str("the transaction has failed and has to be rolled back"),
            Self::NoSavepoint => f.write_str("there is no such savepoint"),
            Self::Closed => f.write_str("a rollback to a savepoint has closed the statement"),
            Self::TooOld => f.write_str(
                "snapshot too old: rows were changed since and the old versions are gone",
            ),
            Self::VersionMemory { requested, limit } => write!(
                f,
                "open transactions need all {limit} bytes for old row versions, and {requested} more"
            ),
            Self::Evicted => f.write_str(
                "the transaction was rolled back because the disk is full and it held log space",
            ),
        }
    }
}

impl std::error::Error for TransactionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(e) => Some(e),
            Self::Txn(e) => Some(e),
            Self::Failed
            | Self::NoSavepoint
            | Self::Closed
            | Self::Evicted
            | Self::TooOld
            | Self::VersionMemory { .. } => None,
        }
    }
}

impl SqlError for TransactionError {
    fn sqlstate(&self) -> SqlState {
        match self {
            Self::Store(e) => e.sqlstate(),
            Self::Txn(e) => e.sqlstate(),
            Self::Failed => SqlState::IN_FAILED_SQL_TRANSACTION,
            Self::NoSavepoint => SqlState::INVALID_SAVEPOINT_SPECIFICATION,
            Self::Closed => SqlState::INVALID_CURSOR_STATE,
            Self::Evicted => SqlState::DISK_FULL,
            Self::TooOld => SqlState::SNAPSHOT_TOO_OLD,
            Self::VersionMemory { .. } => SqlState::OUT_OF_MEMORY,
        }
    }

    fn hint(&self) -> Option<&str> {
        match self {
            Self::Store(e) => e.hint(),
            Self::Txn(e) => e.hint(),
            Self::TooOld => Some("run the transaction again, or read in shorter transactions"),
            Self::VersionMemory { .. } => Some(
                "change fewer rows in a transaction, end those that are idle, or raise memory.limit",
            ),
            Self::Failed | Self::NoSavepoint | Self::Closed | Self::Evicted => None,
        }
    }
}

impl From<StoreError> for TransactionError {
    fn from(e: StoreError) -> Self {
        Self::Store(e)
    }
}

impl From<TxnError> for TransactionError {
    fn from(e: TxnError) -> Self {
        Self::Txn(e)
    }
}

/// The transactions of a database, and what works for them in the
/// background. Clones are the same ones.
pub struct Transactions<E: Env>(Rc<Inner<E>>);

impl<E: Env> Clone for Transactions<E> {
    fn clone(&self) -> Self {
        Self(Rc::clone(&self.0))
    }
}

struct Inner<E: Env> {
    env: E,
    pool: columnite_buffer::pool::Pool<E>,
    wal: Wal<E>,
    manager: Manager,
    apply: Apply,
    /// Undo tries its changes on it, within one step.
    copy: RefCell<Vec<u8>>,
    /// Of old index entries, one for each table.
    queues: Rc<Queues>,
    /// For `copy`, `queues` and the versions, until the database closes.
    memory: Cell<Option<MemoryReservation>>,
    /// Tasks that undo.
    undoing: Cell<usize>,
    /// Why undo is not possible any more. What is active stays so, and the
    /// next opening undoes it.
    broken: RefCell<Option<StoreError>>,
    /// Those who wait for an undo.
    waiting: RefCell<BTreeMap<u64, Waker>>,
    /// Number of the next one of them.
    next_waiting: Cell<u64>,
    /// Lists of transactions that have committed changes, in that order.
    ended: RefCell<VecDeque<Ended>>,
    /// Lists with nothing but row locks, which no snapshot needs.
    locks: RefCell<VecDeque<Ended>>,
    /// What all versions take.
    room: Room,
    /// The task that takes them runs.
    freeing: Cell<bool>,
    /// Tasks that remove index entries or trees.
    cleaning: Cell<usize>,
    /// Trees whose pages are given back.
    dead: dead::Dead<E>,
    /// The database is being closed.
    closing: Cell<bool>,
    /// Those that keep log, by the group of their first change.
    keepers: RefCell<BTreeMap<Lsn, Weak<Core<E>>>>,
}

/// Bytes of an item of an undo list.
pub(crate) const ITEM: usize = size_of::<Item>();

/// What a transaction with changes or locks takes beside them: its place in
/// the queue, which can be half empty, and what the versions hold as their
/// writer.
pub(crate) const BASE: usize = 2 * size_of::<Ended>() + TXN_SIZE;

struct Ended {
    /// Nobody needs the versions when every snapshot has this timestamp.
    ts: Ts,
    writer: Writer,
    items: std::vec::IntoIter<Item>,
    /// What all of its versions took at the commit.
    bytes: usize,
    /// Number of the next item in the list.
    number: usize,
}

impl Ended {
    fn next(&mut self) -> Option<(usize, Item)> {
        let item = self.items.next()?;
        self.number += 1;
        Some((self.number - 1, item))
    }
}

/// Something that a transaction did. The old values are in the versions.
struct Item {
    /// Never used again, unlike the item's place in the list.
    serial: u64,
    versions: Rc<RefCell<Versions>>,
    row: RowId,
    /// `None` for a lock, which is not in the log.
    logged: Option<Logged>,
}

/// Where a change was made.
#[derive(Clone, Copy)]
struct Logged {
    at: Place,
    /// The undo position before it.
    prev: Lsn,
    /// It begins a run (P2-A11).
    begins: bool,
}

/// Changes of one page that follow each other in the undo list, so far.
#[derive(Clone, Copy)]
struct Run {
    page: PageId,
    /// The sum of `item_len` over them.
    size: usize,
    /// Locks between them, which are taken away in the same step.
    locks: usize,
}

impl Run {
    /// Adds a change.
    ///
    /// # Arguments
    /// * `now` - becomes the run that the change is in.
    /// * `len` - `change_len` or `later_change_len` of it.
    ///
    /// # Returns
    /// Whether it begins a new one.
    fn add(now: &mut Option<Self>, page: PageId, len: usize) -> bool {
        let more = item_len(len);
        let fits = |run: &&mut Self| run.page == page && run.size + more <= MAX_RUN;
        if let Some(run) = now.as_mut().filter(fits) {
            run.size += more;
            return false;
        }
        *now = Some(Self {
            page,
            size: more,
            locks: 0,
        });
        true
    }

    /// Adds a lock. After many the run ends, so that no step is too long.
    fn lock(now: &mut Option<Self>) {
        *now = now.take().filter(|run| run.locks < PORTION);
        if let Some(run) = now {
            run.locks += 1;
        }
    }
}

/// The page of a change, and what its undo needs.
#[derive(Clone, Copy, Debug)]
pub struct Place {
    /// The page.
    pub page: PageId,
    /// The row's slot on it.
    pub slot: usize,
    /// The number that `Writer::change_in` gave to the record.
    pub record: usize,
    /// `change_len` or `later_change_len` of the record: what it has reserved
    /// in the log.
    pub reserved: usize,
    /// Bytes on the page that its undo needs (P2-A2).
    pub hold: usize,
}

/// A change of a row that is in the log and on its page.
pub struct Changed {
    /// The versions of its table.
    pub versions: Rc<RefCell<Versions>>,
    /// The row.
    pub row: RowId,
    /// What was there before.
    pub change: versions::Change,
    /// Where it is.
    pub at: Place,
}

/// The row as it was, if it could be read, and indexes that may have an entry
/// of it that nobody needs.
type Gone = Option<(Option<Vec<Datum<'static>>>, Vec<IndexId>)>;

/// Up to where undo goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Goal {
    /// What stays of the undo list.
    length: usize,
    /// The transaction ends there.
    ends: bool,
}

/// The whole transaction.
const WHOLE: Goal = Goal {
    length: 0,
    ends: true,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Open,
    /// On the way to a goal. The goal may only be moved further back.
    Undoing(Goal),
    /// There. It has to be told what follows.
    Failed,
    /// Committed or undone.
    Ended,
}

/// A transaction with its log space, which only end together: undo needs
/// both.
struct Core<E: Env> {
    all: Transactions<E>,
    txn: Txn,
    space: UndoSpace<E>,
    /// The undo list.
    items: RefCell<Vec<Item>>,
    /// The run that the next change may continue. A savepoint and an undo
    /// end it.
    run: Cell<Option<Run>>,
    /// Of the last item that there ever was.
    serial: Cell<u64>,
    state: Cell<State>,
    /// Its place in [`Inner::keepers`].
    first: Cell<Option<Lsn>>,
    /// It waits for the space of its commit record.
    committing: Cell<bool>,
    /// See [`TransactionError::Evicted`].
    evicted: Cell<bool>,
    /// What its versions take. It is part of one sum of [`Room`], as its
    /// state says.
    charged: Cell<usize>,
    /// Whether [`BASE`] is a part of that.
    based: Cell<bool>,
    /// The savepoints that there are.
    savepoints: RefCell<Vec<Point>>,
    /// Bytes that its call may use for versions.
    grant: Cell<usize>,
    /// The place of its call in the queue for memory. Both end with the call,
    /// or before it if the transaction has to go: nobody may poll it.
    ticket: Cell<Option<u64>>,
}

impl<E: Env + Clone + 'static> Transactions<E> {
    /// # Arguments
    /// * `apply` - how the pages are changed.
    /// * `memory` - from [`Transactions::reserve`].
    pub(crate) fn new(env: E, store: &Store<E>, apply: Apply, memory: MemoryReservation) -> Self {
        let room = Room::new(memory.size().saturating_sub(PAGE_SIZE + stale::LIMIT));
        Self(Rc::new(Inner {
            env,
            pool: store.pool().clone(),
            wal: store.wal().clone(),
            manager: store.transactions().clone(),
            apply,
            copy: RefCell::new(vec![0; PAGE_SIZE]),
            queues: Rc::default(),
            memory: Cell::new(Some(memory)),
            undoing: Cell::new(0),
            broken: RefCell::default(),
            waiting: RefCell::default(),
            next_waiting: Cell::new(0),
            ended: RefCell::default(),
            locks: RefCell::default(),
            room,
            freeing: Cell::new(false),
            cleaning: Cell::new(0),
            dead: dead::Dead::default(),
            closing: Cell::new(false),
            keepers: RefCell::default(),
        }))
    }

    /// Reserves the memory for versions, for the queues of old index entries
    /// and for the page that undo needs. Has
    /// to happen before the store is opened: the pool takes what it can get,
    /// in recovery already.
    ///
    /// # Arguments
    /// * `versions` - see `Config::versions`.
    ///
    /// # Errors
    /// [`PoolError::OutOfMemory`].
    pub(crate) fn reserve(
        budget: &MemoryBudget,
        versions: usize,
    ) -> Result<MemoryReservation, StoreError> {
        let memory = budget.try_reserve(versions.saturating_add(PAGE_SIZE + stale::LIMIT));
        Ok(memory.map_err(PoolError::OutOfMemory)?)
    }

    /// Compares what the versions are said to take with what is there.
    ///
    /// # Arguments
    /// * `there` - [`Versions::charges`] of all tables together.
    ///
    /// # Returns
    /// The difference, if there is one.
    pub(crate) fn check_room(&self, (active, ended): (usize, usize)) -> Result<(), String> {
        let room = &self.0.room;
        let (active_bases, ended_bases) = &room.bases;
        let lists = self.0.ended.borrow().len() + self.0.locks.borrow().len();
        if room.active.get() + room.undoing.get() == active + active_bases.get()
            && room.ended.get() == ended + ended_bases.get()
            && ended_bases.get() == BASE * lists
        {
            return Ok(());
        }
        Err(format!(
            "{active} and {ended} bytes of versions, but {room:?}"
        ))
    }

    pub(crate) fn queues(&self) -> Rc<Queues> {
        Rc::clone(&self.0.queues)
    }

    pub(crate) fn env(&self) -> &E {
        &self.0.env
    }

    /// Begins a transaction.
    pub fn begin(&self, level: Level) -> Transaction<E> {
        Transaction {
            core: Rc::new(Core {
                all: self.clone(),
                txn: self.0.manager.begin(),
                space: self.0.wal.undo_space(None),
                items: RefCell::default(),
                run: Cell::new(None),
                serial: Cell::new(0),
                state: Cell::new(State::Open),
                first: Cell::new(None),
                committing: Cell::new(false),
                evicted: Cell::new(false),
                charged: Cell::new(0),
                based: Cell::new(false),
                savepoints: RefCell::default(),
                grant: Cell::new(0),
                ticket: Cell::new(None),
            }),
            level,
            snapshot: None,
        }
    }

    /// Ends all waits for transactions, and waits for the undo under way. A
    /// transaction that is still held is left to the next opening, as after
    /// a crash. Then the store can be closed.
    ///
    /// # Errors
    /// Why undo was not possible.
    pub(crate) async fn close(&self) -> Result<(), StoreError> {
        self.0.manager.stop(&WalError::Closed);
        self.0.closing.set(true);
        self.wake();
        self.until(|| self.0.undoing.get() == 0 && self.0.cleaning.get() == 0)
            .await;
        // In the same step: nothing new begins.
        let broken = self.0.broken.borrow().clone();
        self.give_up(WalError::Closed.into());
        self.0.copy.take();
        self.0.memory.take();
        broken.map_or(Ok(()), Err)
    }

    /// Waits until nothing is done in the background any more: no undo, no
    /// version to be freed, no index entry to be removed, no tree to be given
    /// back. On a full disk that may be never.
    pub(crate) async fn quiet(&self) {
        self.until(|| {
            self.0.undoing.get() == 0 && !self.0.freeing.get() && self.0.cleaning.get() == 0
        })
        .await;
    }

    /// Lets a task begin that removes index entries or trees.
    ///
    /// # Returns
    /// What it has to hold while it runs, or `None` if the database is being
    /// closed.
    pub(crate) fn clean(&self) -> Option<Cleaning<E>> {
        if self.0.closing.get() {
            return None;
        }
        self.0.cleaning.set(self.0.cleaning.get() + 1);
        Some(Cleaning(self.clone()))
    }

    /// Undo is not possible any more. The first reason counts.
    fn give_up(&self, error: StoreError) {
        self.0.broken.borrow_mut().get_or_insert(error);
        self.wake();
        self.0.room.wake();
    }

    /// Lets those look again who wait for an undo.
    fn wake(&self) {
        self.0.waiting.take().into_values().for_each(Waker::wake);
    }

    async fn until(&self, done: impl Fn() -> bool) {
        let number = self.0.next_waiting.get();
        self.0.next_waiting.set(number + 1);
        let _registered = Registered(&self.0.waiting, number);
        poll_fn(|cx| {
            if done() {
                return Poll::Ready(());
            }
            let mut waiting = self.0.waiting.borrow_mut();
            waiting.insert(number, cx.waker().clone());
            Poll::Pending
        })
        .await;
    }

    /// Has to be called when a request was refused because the disk is full.
    /// If transactions keep everybody from writing, one of them is rolled
    /// back, whatever its client does (P2-A3, "Log space"): the one that
    /// keeps the oldest log, or the one that has reserved most.
    ///
    /// Only one at a time: while that one is being undone, or commits, this
    /// does nothing. If another one is in the way then, somebody is refused
    /// again.
    pub(crate) fn make_room(&self) {
        let keeper = match self.0.wal.blocked() {
            None => return,
            Some(Blocked::Log(first)) => self.0.keepers.borrow().get(&first).cloned(),
            Some(Blocked::Reserved) => {
                let keepers = self.0.keepers.borrow();
                let all = || keepers.values().filter_map(Weak::upgrade);
                // What is given back already may be enough.
                if all().any(|core| core.gives_back()) {
                    return;
                }
                let most = all().max_by_key(|core| core.space.reserved());
                most.as_ref().map(Rc::downgrade)
            }
        };
        if let Some(keeper) = keeper.and_then(|keeper| keeper.upgrade()) {
            keeper.evict();
        }
    }

    /// Frees all versions, also those that old snapshots need.
    #[cfg(test)]
    pub(crate) fn unprotect(&self) {
        self.0.manager.unprotect(self.0.manager.last());
        self.free();
    }

    /// What the bounded memory for versions has led to.
    pub(crate) fn version_counts(&self) -> VersionCounts {
        self.0.room.counts()
    }

    /// Makes room for new versions, for the first of those who wait (P2-A5,
    /// "Making room").
    ///
    /// # Returns
    /// Ready when so many bytes are granted.
    ///
    /// # Errors
    /// [`TransactionError::VersionMemory`] or [`TransactionError::TooOld`] if
    /// the one that asks has to give way itself; why it has failed, or why
    /// undo was not possible.
    fn room_for(&self, core: &Core<E>, bytes: usize) -> Poll<Result<(), TransactionError>> {
        core.check()?;
        let room = &self.0.room;
        if room.grant(bytes) {
            room.count(|c| c.waited += 1);
            return Poll::Ready(Ok(()));
        }
        // No reader is touched if that cannot help.
        if room.active.get() + bytes > room.limit() {
            room.count(|c| c.refused += 1);
            return Poll::Ready(Err(TransactionError::VersionMemory {
                requested: bytes,
                limit: room.limit(),
            }));
        }
        if let Some(error) = self.0.broken.borrow().clone() {
            return Poll::Ready(Err(error.into()));
        }
        let soon = room.granted.get() + room.undoing.get() > 0;
        if soon || self.has_locks() || self.can_free() {
            self.free();
            return Poll::Pending;
        }
        // The rest is of transactions that have ended, and they are freed in
        // this order.
        let first = self.0.ended.borrow().front().map(|first| first.ts);
        assert!(first.is_some(), "{room:?} without a list");
        let first = first.unwrap_or_default();
        // What its own snapshot keeps can be too much, now or when the older
        // ones are gone. Then those would lose their protection for nothing.
        if let Some(own) = core.txn.oldest_protected()
            && room.active.get() + self.kept_since(own) + bytes > room.limit()
        {
            room.count(|c| c.own += 1);
            core.txn.met_commits();
            return Poll::Ready(Err(TransactionError::TooOld));
        }
        room.count(|c| c.unprotected += 1);
        self.0.manager.unprotect(first);
        // It is worth it.
        assert!(self.can_free(), "a snapshot is still in the way");
        self.free();
        Poll::Pending
    }

    /// Bytes of versions that a snapshot keeps. None of them is freed yet.
    ///
    /// # Complexity
    /// O(transactions that have ended since).
    fn kept_since(&self, ts: Ts) -> usize {
        let ended = self.0.ended.borrow();
        let since = ended.iter().rev().take_while(|list| list.ts > ts);
        since.map(|list| list.bytes).sum()
    }

    #[cfg(test)]
    pub(crate) fn nobody_waits(&self) -> bool {
        self.0.room.is_quiet()
    }

    /// Whether nobody needs the versions of the first list any more.
    fn can_free(&self) -> bool {
        let ended = self.0.ended.borrow();
        let first = ended.front();
        first.is_some_and(|first| first.ts <= self.0.manager.horizon())
    }

    fn has_locks(&self) -> bool {
        !self.0.locks.borrow().is_empty()
    }

    /// Begins to free versions if there are any that nobody needs. Has to be
    /// called when a snapshot or a transaction ends.
    fn free(&self) {
        if self.0.freeing.get() {
            // The task may wait for room for keys, which locks do not need.
            if self.has_locks() {
                self.wake();
            }
            return;
        }
        if !self.has_locks() && !self.can_free() {
            return;
        }
        self.0.freeing.set(true);
        let all = self.clone();
        // Dropped, the handle leaves the task alone.
        drop(self.0.env.spawn(async move {
            while all.free_some() {
                all.0.room.wake();
                yield_now().await;
                all.until(|| all.has_locks() || all.can_note()).await;
            }
            all.wake();
            all.0.room.wake();
        }));
    }

    /// Whether the keys of the next version to be freed can be noted. If not,
    /// it waits: a large deletion would leave most of its index entries.
    fn can_note(&self) -> bool {
        let ended = self.0.ended.borrow();
        let next = ended
            .front()
            .and_then(|first| first.items.as_slice().first());
        self.0.closing.get() || next.is_none_or(|item| item.versions.borrow().takes_keys())
    }

    /// Takes a row lock of a transaction that has ended out of its chain.
    ///
    /// # Returns
    /// Whether there was anything to do.
    fn free_lock(&self) -> bool {
        let mut locks = self.0.locks.borrow_mut();
        let Some(first) = locks.front_mut() else {
            return false;
        };
        if let Some((number, item)) = first.next() {
            let mut versions = item.versions.borrow_mut();
            let bytes = versions.unlocked(item.row, &first.writer, number);
            self.0.room.ended.sub(bytes);
        } else {
            self.drop_first(&mut locks);
        }
        true
    }

    /// Takes the empty list at the front of a queue away.
    fn drop_first(&self, queue: &mut VecDeque<Ended>) {
        queue.pop_front();
        if let Some(capacity) = versions::smaller(queue.len(), queue.capacity()) {
            queue.shrink_to(capacity);
        }
        self.end_base();
    }

    /// Returns [`BASE`] of a transaction that has ended.
    fn end_base(&self) {
        self.0.room.ended.sub(BASE);
        self.0.room.bases.1.sub(BASE);
    }

    /// Frees a portion of them. Locks go first: one that is older than a
    /// change has ended before it, so then the change is the oldest entry.
    ///
    /// # Returns
    /// Whether there are more. If not, the next one to call
    /// [`Transactions::free`] begins again.
    fn free_some(&self) -> bool {
        for _ in 0..PORTION {
            if self.free_lock() {
                continue;
            }
            if !self.can_free() {
                self.0.freeing.set(false);
                return false;
            }
            if !self.can_note() {
                return true;
            }
            if let Some(tree) = self.free_version() {
                self.bury(tree);
            }
        }
        true
    }

    /// Frees the oldest version, or takes an empty list away.
    ///
    /// # Returns
    /// The tree that nobody can see any more without it.
    fn free_version(&self) -> Option<TreeId> {
        let mut ended = self.0.ended.borrow_mut();
        let first = ended.front_mut()?;
        let Some((number, item)) = first.next() else {
            self.drop_first(&mut ended);
            return None;
        };
        let mut versions = item.versions.borrow_mut();
        let (bytes, tree) = versions.free(item.row, &first.writer, number);
        self.0.room.ended.sub(bytes);
        if let Some(Logged { at, .. }) = item.logged {
            versions.settle(at.page);
        }
        tree
    }
}

/// A place among those who wait for an undo. A client can give up and ask again
/// as often as it likes, so nothing may be left of it.
struct Registered<'a>(&'a RefCell<BTreeMap<u64, Waker>>, u64);

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        self.0.borrow_mut().remove(&self.1);
    }
}

/// A task that removes index entries or trees. Closing waits until it is
/// dropped.
pub(crate) struct Cleaning<E: Env + Clone + 'static>(Transactions<E>);

impl<E: Env + Clone + 'static> Cleaning<E> {
    /// Whether the task has to end.
    pub(crate) fn is_over(&self) -> bool {
        self.0.0.closing.get()
    }

    /// Tells that there is room for more, or that nobody should wait for it.
    pub(crate) fn wake(&self) {
        self.0.wake();
    }

    /// Waits for something, but not when the database is being closed.
    ///
    /// # Returns
    /// `None` if it is; the future is dropped then.
    pub(crate) async fn unless_over<T>(&self, future: impl Future<Output = T>) -> Option<T> {
        let mut future = pin!(future);
        let mut over = pin!(self.0.until(|| self.is_over()));
        poll_fn(|cx| {
            if over.as_mut().poll(cx).is_ready() {
                return Poll::Ready(None);
            }
            future.as_mut().poll(cx).map(Some)
        })
        .await
    }
}

impl<E: Env + Clone + 'static> Drop for Cleaning<E> {
    fn drop(&mut self) {
        let cleaning = &self.0.0.cleaning;
        cleaning.set(cleaning.get() - 1);
        self.0.wake();
    }
}

impl<E: Env + Clone + 'static> Core<E> {
    /// Sends undo to a goal, or an undo under way further back. The state
    /// changes now, so from this step on nothing can be added or committed.
    fn undo_to(self: &Rc<Self>, goal: Goal) {
        if goal.ends {
            self.give_up_snapshots();
            // The items that pay for them go. After a commit too, when the
            // handle is dropped: a statement may keep the rest.
            self.savepoints.take();
        }
        match self.state.get() {
            State::Ended => return,
            State::Undoing(before) => {
                // The task looks at it before every run, and none goes over a
                // goal.
                self.state.set(State::Undoing(Goal {
                    length: goal.length.min(before.length),
                    ends: goal.ends || before.ends,
                }));
                return;
            }
            State::Open | State::Failed => self.state.set(State::Undoing(goal)),
        }
        self.run.set(None);
        let room = &self.all.0.room;
        room.active.move_to(&room.undoing, self.charged.get());
        self.return_memory();
        if self.items.borrow().len() <= goal.length {
            self.arrive(goal);
        } else if self.all.0.broken.borrow().is_none() {
            let undoing = &self.all.0.undoing;
            undoing.set(undoing.get() + 1);
            // Dropped, the handle leaves the task alone.
            drop(self.all.0.env.spawn(Rc::clone(self).undo()));
        }
    }

    /// Nothing is read any more: versions that only its statements need are
    /// freed, also if a client keeps them.
    fn give_up_snapshots(&self) {
        self.txn.give_up_snapshots();
        self.all.free();
    }

    /// Something has failed: goes back to the last savepoint, or to the
    /// start. If a change waits meanwhile, that ends: a statement can be read
    /// at the same time.
    fn fail(self: &Rc<Self>) {
        if self.state.get() != State::Open {
            return;
        }
        let last = self.savepoints.borrow().last().map(|point| point.length);
        self.undo_to(last.map_or(WHOLE, |length| Goal {
            length,
            ends: false,
        }));
        // Whoever waits asks the transaction before it looks at this error.
        self.txn.stop_waiting(&WalError::Closed);
    }

    /// Gives back what was granted and not used, and the place in the queue.
    fn return_memory(&self) {
        let room = &self.all.0.room;
        let grant = self.grant.take();
        if grant > 0 {
            room.granted.sub(grant);
            room.wake();
        }
        if let Some(ticket) = self.ticket.take() {
            room.leave(ticket);
        }
    }

    /// Whether it commits, or an undo is under way.
    fn gives_back(&self) -> bool {
        self.committing.get() || matches!(self.state.get(), State::Undoing(_))
    }

    /// Rolls it back though its client has not asked for that.
    fn evict(self: &Rc<Self>) {
        // The space of a commit is there already, on a full disk too.
        let commits = self.committing.get();
        let ends = matches!(self.state.get(), State::Undoing(Goal { ends: true, .. }));
        if commits || ends || self.state.get() == State::Ended {
            return;
        }
        self.evicted.set(true);
        self.undo_to(WHOLE);
        self.txn.stop_waiting(&WalError::DiskFull);
    }

    /// It keeps no log any more.
    fn forget(&self) {
        if let Some(first) = self.first.take() {
            self.all.0.keepers.borrow_mut().remove(&first);
        }
    }

    /// The routine that undoes.
    async fn undo(self: Rc<Self>) {
        let (mut failed, mut handled) = (0, 0);
        while let State::Undoing(goal) = self.state.get() {
            if self.items.borrow().len() <= goal.length {
                self.arrive(goal);
                break;
            }
            match self.undo_some().await {
                Ok(number) => {
                    failed = 0;
                    handled += number;
                }
                Err(error) => {
                    failed += 1;
                    if self.is_final(&error, failed) {
                        self.all.give_up(error);
                        break;
                    }
                    self.all.0.env.sleep(PAUSE).await;
                }
            }
            if handled >= PORTION {
                handled = 0;
                self.all.0.room.wake();
                yield_now().await;
            }
        }
        let undoing = &self.all.0.undoing;
        undoing.set(undoing.get() - 1);
        self.all.wake();
    }

    /// Whether undo has to give up after this error, the last of so many.
    /// The database stops then, if it has not: the locks would stay for ever.
    fn is_final(&self, error: &StoreError, failed: u32) -> bool {
        let cause = match error {
            // Others will give some back.
            StoreError::Pages(
                PoolError::OutOfMemory(_)
                | PoolError::Log(WalError::OutOfMemory(_) | WalError::DiskFull),
            ) => return false,
            StoreError::Pages(PoolError::Redo(..)) => {
                SysError::InvalidInput("a change that does not fit to its page")
            }
            _ if self.all.0.wal.check().is_ok() && failed < TRIES => return false,
            StoreError::Pages(PoolError::Io { cause, .. }) => cause.clone(),
            _ => SysError::InvalidInput("a page that undo needs"),
        };
        // Nothing happens if it has stopped or is closed.
        self.all.0.wal.stop("undo", "pages/main.db", cause);
        if let Err(e) = self.all.0.wal.check() {
            self.all.0.manager.stop(&e);
        }
        true
    }

    /// The goal of an undo is reached.
    fn arrive(&self, goal: Goal) {
        // Some may stay, if it goes back to a savepoint.
        let room = &self.all.0.room;
        room.undoing.move_to(&room.active, self.charged.get());
        room.wake();
        self.items.borrow_mut().shrink_to_fit();
        if goal.ends {
            if self.based.take() {
                self.charged.set(self.charged.get() - BASE);
                room.active.sub(BASE);
                room.bases.0.sub(BASE);
            }
            assert_eq!(self.charged.get(), 0, "versions of nobody");
            self.txn.end();
            self.space.end();
            self.forget();
            self.state.set(State::Ended);
        } else {
            self.txn.released();
            self.state.set(State::Failed);
        }
        self.all.wake();
    }

    /// Reverses the last run of the undo list, or takes the last lock away.
    /// After an error the list has what is left.
    ///
    /// # Returns
    /// The number of items that are gone.
    async fn undo_some(&self) -> Result<usize, StoreError> {
        let (page, number, size) = {
            let items = self.items.borrow();
            let Some(last) = items.last().and_then(|item| item.logged) else {
                drop(items);
                // A savepoint may lie between it and the run before.
                self.undone(None)?;
                return Ok(1);
            };
            let (mut number, mut size) = (0, 0);
            for item in items.iter().rev() {
                number += 1;
                if let Some(logged) = item.logged {
                    size += item_len(logged.at.reserved);
                    if logged.begins {
                        break;
                    }
                }
            }
            (last.at.page, number, size)
        };
        let pool = &self.all.0.pool;
        let permit = pool.permit(1).await?;
        let pin = permit.page(page).await?;
        let mut credit = pool.credit_undo(&self.space, size).await?;
        // From here on in one step, so that the page needs one image at most.
        let mut image = IMAGE;
        for _ in 0..number {
            let logged = self.items.borrow().last().and_then(|item| item.logged);
            let gone = match logged {
                Some(logged) => {
                    let credit = credit.part(item_len(logged.at.reserved) + image);
                    image = 0;
                    self.reverse(&pin, credit, logged)?
                }
                None => None,
            };
            self.undone(gone)?;
        }
        Ok(number)
    }

    /// Reverses the last change on its page and in the log.
    ///
    /// # Returns
    /// The row as it was after the change, if it could be read, and the
    /// indexes in which it may have an entry that nobody needs now.
    fn reverse(
        &self,
        pin: &Pin<E>,
        credit: WalCredit<E>,
        Logged { at, prev, .. }: Logged,
    ) -> Result<Gone, StoreError> {
        let writer = self.writer()?;
        let position = self.txn.undo_position();
        let reverse = {
            let items = self.items.borrow();
            let last = items.split_last();
            last.and_then(|(item, before)| {
                let versions = item.versions.borrow();
                let change = versions.last(item.row, &writer, before.len())?;
                let reverse = compensation(change, at.slot)?;
                Some((reverse, versions.new_keys(change)))
            })
        };
        let Some(((rm, kind, body), indexes)) = reverse else {
            return Err(PoolError::Redo(position, Some(at.page)).into());
        };
        let gone = (!indexes.is_empty()).then(|| {
            let read = |page: Page<'_>| HotPage::open(page)?.row(at.slot);
            (pin.read(read).ok().flatten(), indexes)
        });
        let step = Step {
            page: at.page,
            reverse: Change {
                rm,
                kind,
                body: &body,
            },
            at: position,
            prev,
        };
        let all = &self.all.0;
        reverse_one(
            &all.pool, pin, credit, &self.txn, step, all.apply, &all.copy,
        )?;
        Ok(gone)
    }

    /// Takes the last item away with its version. If it is a change, its page
    /// has been changed back in this step.
    fn undone(&self, gone: Gone) -> Result<(), StoreError> {
        let writer = self.writer()?;
        let Some(item) = self.items.borrow_mut().pop() else {
            return Ok(());
        };
        let number = self.items.borrow().len();
        let mut versions = item.versions.borrow_mut();
        let (bytes, tree) = versions.undone(item.row, &writer, number);
        self.all.0.room.undoing.sub(bytes);
        self.charged.set(self.charged.get() - bytes);
        match gone {
            Some((Some(values), indexes)) => versions.gone(item.row, &values, &indexes),
            // The page could not be read at first.
            Some((None, indexes)) => versions.stale().miss(indexes.len()),
            None => {}
        }
        if let Some(Logged { at, .. }) = item.logged {
            versions.unhold(at.page, &writer, at.hold);
        }
        drop(versions);
        if let Some(tree) = tree {
            self.all.bury(tree);
        }
        let mut items = self.items.borrow_mut();
        if let Some(capacity) = versions::smaller(items.len(), items.capacity()) {
            items.shrink_to(capacity);
        }
        Ok(())
    }

    fn writer(&self) -> Result<Writer, StoreError> {
        // Who has something to undo has an ID.
        let writer = self.txn.writer();
        writer.map_err(|_| PoolError::Redo(self.txn.undo_position(), None).into())
    }

    /// What its next charge takes beside the versions.
    fn base(&self) -> usize {
        if self.based.get() { 0 } else { BASE }
    }

    /// The undo list, with room for one item if it had none: it would make
    /// room for four.
    fn items_to_grow(&self) -> RefMut<'_, Vec<Item>> {
        let mut items = self.items.borrow_mut();
        if items.capacity() == 0 {
            items.reserve_exact(1);
        }
        items
    }

    /// The serial number of the last of so many items.
    fn serial_at(&self, length: usize) -> Option<u64> {
        let last = length.checked_sub(1)?;
        self.items.borrow().get(last).map(|item| item.serial)
    }

    /// Forgets all savepoints but the first ones.
    ///
    /// # Arguments
    /// * `at` - where the last one of them was, or the one after it.
    /// * `depth` - how many stay.
    fn keep_savepoints(&self, at: usize, depth: u64) {
        let mut points = self.savepoints.borrow_mut();
        points.truncate(at + 1);
        let before = at.checked_sub(1).map_or(0, |before| points[before].depth);
        if depth == before {
            points.pop();
        } else if let Some(point) = points.last_mut() {
            point.depth = depth;
        }
        if let Some(capacity) = versions::smaller(points.len(), points.capacity()) {
            points.shrink_to(capacity);
        }
    }

    fn next_serial(&self) -> u64 {
        self.serial.set(self.serial.get() + 1);
        self.serial.get()
    }

    fn check(&self) -> Result<(), TransactionError> {
        if self.state.get() == State::Open {
            Ok(())
        } else {
            Err(self.failure())
        }
    }

    /// Why it takes no changes.
    fn failure(&self) -> TransactionError {
        if self.evicted.get() {
            TransactionError::Evicted
        } else {
            TransactionError::Failed
        }
    }

    /// Waits until no undo is under way.
    async fn settled(&self) -> Result<(), TransactionError> {
        let undoing = || matches!(self.state.get(), State::Undoing(_));
        let all = &self.all;
        all.until(|| !undoing() || all.0.broken.borrow().is_some())
            .await;
        let broken = all.0.broken.borrow().clone();
        match broken.filter(|_| undoing()) {
            Some(error) => Err(error.into()),
            None => Ok(()),
        }
    }
}

/// What reverses a change of a row or of the table, from its version: the
/// resource manager, the kind and the body of a record.
fn compensation(change: &versions::Change, slot: usize) -> Option<(u8, u8, Vec<u8>)> {
    use versions::Change as C;
    let (rm, (kind, body)) = match change {
        C::Inserted => (RM_HOT, (REMOVE, remove_body(slot))),
        C::Updated { old, .. } => (RM_HOT, (RESTORE, restore_body(slot, old))),
        C::Deleted { row, .. } => (RM_HOT, (UNDELETE, undelete_body(slot, row))),
        C::Created(tree) => (RM_SYSTEM, (system::DROP, tree.encode())),
        C::Dropped(tree) => (RM_SYSTEM, (system::RESTORE, tree.encode())),
        C::Locked(_) => return None,
    };
    Some((rm, kind, body))
}

/// A point to which a transaction can go back.
///
/// One that was released may still fit if nothing was changed or locked
/// between it and a later one: they name the same state then.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Savepoint {
    /// How many there were with it, from 1.
    depth: u64,
    /// Serial number of the last item of the undo list, `None` for none.
    last: Option<u64>,
}

/// Bytes of a [`Point`].
pub(crate) const POINT: usize = size_of::<Point>();

/// All savepoints at one length of the undo list. So each but the first has
/// an item that pays for it (P2-A13). Row locks have no place in the log, so
/// that would not be enough.
#[derive(Clone, Copy, Debug)]
struct Point {
    length: usize,
    /// How many savepoints there are up to here.
    depth: u64,
}

/// A transaction of a client.
///
/// Dropped without [`Transaction::commit`] it is rolled back in the
/// background. It is not `Clone`, and what changes it takes `&mut`: a
/// transaction does one thing at a time.
#[must_use = "dropping it rolls it back"]
pub struct Transaction<E: Env + Clone + 'static> {
    core: Rc<Core<E>>,
    level: Level,
    /// That of all statements, from the first on, in REPEATABLE READ.
    snapshot: Option<Rc<Seen<E>>>,
}

impl<E: Env + Clone + 'static> Transaction<E> {
    /// The transaction below, for what it sees and whom it waits for.
    pub fn txn(&self) -> &Txn {
        &self.core.txn
    }

    /// Everything that is committed now. Versions that it needs are kept
    /// until it is dropped. Only [`Statement::view`] tells whether it can
    /// still be read with.
    #[must_use]
    pub(crate) fn snapshot(&self) -> Seen<E> {
        Seen {
            snapshot: self.core.txn.snapshot(),
            _after: Free(self.core.all.clone()),
        }
    }

    /// Begins a statement. It sees what was committed, as [`Level`] says, and
    /// what the transaction itself did before.
    ///
    /// It can be read while the transaction does other things, and dropped at
    /// any time.
    ///
    /// # Errors
    /// [`TransactionError::Failed`].
    pub fn statement(&mut self) -> Result<Statement<E>, TransactionError> {
        self.core.check()?;
        let seen = match (self.level, &self.snapshot) {
            (Level::RepeatableRead, Some(seen)) => Rc::clone(seen),
            (level, _) => {
                let seen = Rc::new(self.snapshot());
                if level == Level::RepeatableRead {
                    self.snapshot = Some(Rc::clone(&seen));
                }
                seen
            }
        };
        let items = self.core.items.borrow();
        Ok(Statement {
            core: Rc::clone(&self.core),
            level: self.level,
            seen,
            before: items.len(),
            last: items.last().map(|item| item.serial),
            serial: self.core.next_serial(),
        })
    }

    fn length(&self) -> usize {
        self.core.items.borrow().len()
    }

    /// Lets a test roll it back as [`Transactions::make_room`] does.
    #[cfg(test)]
    pub(crate) fn evictor(&self) -> impl FnOnce() + use<E> {
        let core = Rc::clone(&self.core);
        move || core.evict()
    }

    /// Whether only a rollback is possible.
    #[must_use]
    pub fn has_failed(&self) -> bool {
        self.core.check().is_err()
    }

    /// Begins to change or to lock something.
    ///
    /// # Returns
    /// What has to be told about it. Dropped without [`Call::done`], for an
    /// error or because the caller is gone, the transaction has failed.
    ///
    /// # Errors
    /// [`TransactionError::Failed`]; [`TransactionError::Txn`] if there are no
    /// more IDs, which fails the transaction too.
    pub fn call(&mut self) -> Result<Call<'_, E>, TransactionError> {
        self.core.check()?;
        match self.core.txn.writer() {
            Ok(writer) => Ok(Call {
                transaction: self,
                writer,
                done: false,
            }),
            Err(e) => {
                self.fail();
                Err(e.into())
            }
        }
    }

    /// Begins something that takes several calls and must not stay half done:
    /// a DDL, or a statement that changes many rows.
    ///
    /// # Returns
    /// The transaction, for these calls. Dropped without [`Several::done`],
    /// for an error or because the caller is gone, the transaction has failed
    /// if anything was changed or locked since. It goes back to the last
    /// savepoint then, so none may be left that was set in between.
    pub fn several(&mut self) -> Several<'_, E> {
        Several {
            before: self.core.serial.get(),
            transaction: self,
            done: false,
        }
    }

    /// A statement has failed: goes back to the last savepoint, or to the
    /// start, in the background. What was locked since is free then, whether
    /// the client does anything or not.
    pub fn fail(&mut self) {
        self.core.fail();
    }

    /// Sets a savepoint. Without a change since the one before it takes no
    /// memory.
    ///
    /// # Errors
    /// [`TransactionError::Failed`].
    pub fn savepoint(&mut self) -> Result<Savepoint, TransactionError> {
        self.core.check()?;
        let (length, last) = (self.length(), self.core.serial_at(self.length()));
        let mut points = self.core.savepoints.borrow_mut();
        let depth = points.last().map_or(0, |point| point.depth) + 1;
        match points.last_mut() {
            Some(point) if point.length == length => point.depth = depth,
            _ => points.push(Point { length, depth }),
        }
        // Undo may have to stop here.
        self.core.run.set(None);
        Ok(Savepoint { depth, last })
    }

    /// Forgets a savepoint and those after it. What was done since stays.
    ///
    /// # Errors
    /// [`TransactionError::Failed`]; [`TransactionError::NoSavepoint`], which
    /// fails the transaction.
    pub fn release(&mut self, savepoint: Savepoint) -> Result<(), TransactionError> {
        self.core.check()?;
        let Some(at) = self.find(savepoint) else {
            self.fail();
            return Err(TransactionError::NoSavepoint);
        };
        self.core.keep_savepoints(at, savepoint.depth - 1);
        Ok(())
    }

    /// Undoes everything since a savepoint, which stays, and forgets those
    /// after it. A transaction that has failed can go on then.
    ///
    /// Statements that began after the savepoint must not be used any more.
    /// Dropped before its end, the transaction has failed.
    ///
    /// # Errors
    /// [`TransactionError::NoSavepoint`], which fails the transaction;
    /// [`TransactionError::Evicted`]; [`TransactionError::Store`] if the database has stopped.
    pub async fn rollback_to(&mut self, savepoint: Savepoint) -> Result<(), TransactionError> {
        // An evicted one has no savepoints any more.
        if !self.core.evicted.get() {
            let Some(at) = self.find(savepoint) else {
                self.fail();
                return Err(TransactionError::NoSavepoint);
            };
            let length = self.core.savepoints.borrow()[at].length;
            self.core.keep_savepoints(at, savepoint.depth);
            self.core.undo_to(Goal {
                length,
                ends: false,
            });
        }
        self.core.settled().await?;
        // It may have been evicted, before or in the meantime.
        if self.core.state.get() == State::Ended {
            return Err(self.core.failure());
        }
        self.core.state.set(State::Open);
        Ok(())
    }

    /// Where a savepoint is in the stack. An old one is not found, unless it
    /// names the same state as one that is there.
    ///
    /// # Complexity
    /// O(log n) for n savepoints.
    fn find(&self, savepoint: Savepoint) -> Option<usize> {
        let points = self.core.savepoints.borrow();
        let at = points.partition_point(|point| point.depth < savepoint.depth);
        let length = points.get(at)?.length;
        (self.core.serial_at(length) == savepoint.last).then_some(at)
    }

    /// Undoes everything and ends the transaction. That goes on if the call
    /// is dropped.
    ///
    /// # Returns
    /// The log has to be durable up to here before the client is told
    /// anything of what the transaction has seen.
    ///
    /// # Errors
    /// [`TransactionError::Store`] if the database has stopped. The next
    /// opening undoes the rest.
    pub async fn rollback(self) -> Result<Lsn, TransactionError> {
        self.core.undo_to(WHOLE);
        self.core.settled().await?;
        Ok(self.core.txn.depends_on())
    }

    /// Commits. Others see the changes from then on.
    ///
    /// # Returns
    /// When it was, and up to where the log has to be durable before the
    /// client is told.
    ///
    /// # Errors
    /// [`TransactionError::Failed`], or why the log takes no record. The
    /// transaction is rolled back then, as if it were dropped.
    pub async fn commit(self) -> Result<Committed, TransactionError> {
        let core = &self.core;
        core.check()?;
        let credit = if core.txn.undo_position() == Lsn::ZERO {
            None
        } else {
            core.committing.set(true);
            let credit = core.space.commit(COMMIT_LEN).await;
            Some(credit.map_err(StoreError::Log)?)
        };
        // It may have been made to fail in the meantime.
        core.check()?;
        let done = core.txn.commit(&core.all.0.wal, credit)?;
        core.space.end();
        core.forget();
        core.state.set(State::Ended);
        core.txn.give_up_snapshots();
        let room = &core.all.0.room;
        let bytes = core.charged.take();
        room.active.move_to(&room.ended, bytes);
        if core.based.get() {
            room.bases.0.move_to(&room.bases.1, BASE);
        }
        let mut items = core.items.take();
        if done.ts.is_none() && items.len() <= PORTION {
            // Only locks, each the newest entry of its row.
            while let Some(item) = items.pop() {
                let mut versions = item.versions.borrow_mut();
                let bytes = versions.unlocked(item.row, &core.writer()?, items.len());
                room.ended.sub(bytes);
            }
            if core.based.get() {
                core.all.end_base();
            }
        }
        room.wake();
        if !items.is_empty() {
            let writer = core.writer()?;
            // Without a timestamp it has only locked rows.
            let (queue, ts) = match done.ts {
                Some(ts) => (&core.all.0.ended, ts),
                None => (&core.all.0.locks, Ts::ZERO),
            };
            queue.borrow_mut().push_back(Ended {
                ts,
                writer,
                items: items.into_iter(),
                bytes,
                number: 0,
            });
        }
        core.all.free();
        Ok(done)
    }
}

impl<E: Env + Clone + 'static> Drop for Transaction<E> {
    fn drop(&mut self) {
        self.core.undo_to(WHOLE);
    }
}

/// Whether a row of a table was changed by one of the items.
fn has_changed<'a>(
    mut items: impl Iterator<Item = &'a Item>,
    versions: &Rc<RefCell<Versions>>,
) -> bool {
    items.any(|item| {
        Rc::ptr_eq(&item.versions, versions) && item.logged.is_some() && item.row != versions::TABLE
    })
}

/// A statement of a transaction: what it sees, and which changes are its own.
pub struct Statement<E: Env + Clone + 'static> {
    core: Rc<Core<E>>,
    level: Level,
    seen: Rc<Seen<E>>,
    /// Length of the undo list when it began.
    before: usize,
    /// Serial number of the last item then.
    last: Option<u64>,
    /// Its own.
    serial: u64,
}

impl<E: Env + Clone + 'static> Statement<E> {
    /// What it sees. Has to be asked in the step in which something is read.
    ///
    /// # Arguments
    /// * `versions` - those of the table that is read.
    ///
    /// # Errors
    /// [`TransactionError::Failed`]; [`TransactionError::Closed`] if a
    /// rollback has undone what it saw; [`TransactionError::TooOld`], which
    /// fails the transaction.
    ///
    /// # Panics
    /// If versions were freed that a protected snapshot needs.
    pub fn view(&self, versions: &Versions) -> Result<View<'_>, TransactionError> {
        self.check()?;
        if versions.freed() > self.seen.ts() {
            assert!(
                !self.seen.is_protected(),
                "versions that {:?} needs are gone",
                self.seen.snapshot
            );
            return Err(self.too_old());
        }
        if !self.seen.is_protected() {
            self.core.all.0.room.count(|c| c.read_on += 1);
        }
        Ok(View {
            snapshot: &self.seen,
            txn: &self.core.txn,
            before: self.before,
            statement: self.serial,
        })
    }

    /// Why it does not find a table or an index that it has to find: another
    /// table says that it is there. Has to be asked in one step after the
    /// last wait.
    ///
    /// # Returns
    /// [`TableError::Transaction`] with what [`Statement::view`] would say:
    /// [`TransactionError::TooOld`] for every snapshot that has lost its
    /// protection, which fails the transaction. [`TableError::Damaged`] if
    /// nothing excuses it.
    pub fn gone(&self) -> TableError {
        match self.check() {
            Err(e) => e.into(),
            Ok(()) if !self.seen.is_protected() => self.too_old().into(),
            Ok(()) => TableError::Damaged(SYSTEM_ROOT),
        }
    }

    /// Whether what it saw is still so.
    fn check(&self) -> Result<(), TransactionError> {
        self.core.check()?;
        let last = self.before.checked_sub(1);
        let last = last.map(|last| self.core.items.borrow().get(last).map(|item| item.serial));
        if last != self.last.map(Some) {
            return Err(TransactionError::Closed);
        }
        Ok(())
    }

    fn too_old(&self) -> TransactionError {
        // The error tells of a commit.
        self.core.txn.met_commits();
        self.core.fail();
        self.core.all.0.room.count(|c| c.too_old += 1);
        TransactionError::TooOld
    }

    /// The level of its transaction.
    #[must_use]
    pub const fn level(&self) -> Level {
        self.level
    }

    /// Whether it sees a change of a row by its own transaction.
    ///
    /// # Arguments
    /// * `versions` - those of the table.
    ///
    /// # Complexity
    /// O(changes of the transaction before the statement).
    pub(crate) fn has_changed(&self, versions: &Rc<RefCell<Versions>>) -> bool {
        let items = self.core.items.borrow();
        has_changed(items.iter().take(self.before), versions)
    }
}

/// Several calls of a transaction that belong together, see
/// [`Transaction::several`].
#[must_use = "dropping it fails the transaction if anything was changed"]
pub struct Several<'a, E: Env + Clone + 'static> {
    transaction: &'a mut Transaction<E>,
    /// The last serial number before it. A length would not do: the list can
    /// get shorter meanwhile and grow again.
    before: u64,
    done: bool,
}

impl<E: Env + Clone + 'static> Several<'_, E> {
    /// All of it has succeeded, or there was nothing to do.
    pub fn done(mut self) {
        self.done = true;
    }
}

impl<E: Env + Clone + 'static> Deref for Several<'_, E> {
    type Target = Transaction<E>;

    fn deref(&self) -> &Transaction<E> {
        self.transaction
    }
}

impl<E: Env + Clone + 'static> DerefMut for Several<'_, E> {
    fn deref_mut(&mut self) -> &mut Transaction<E> {
        self.transaction
    }
}

impl<E: Env + Clone + 'static> Drop for Several<'_, E> {
    fn drop(&mut self) {
        let last = |items: &Vec<Item>| items.last().map(|item| item.serial);
        let last = last(&self.transaction.core.items.borrow());
        if !self.done && last.is_some_and(|last| last > self.before) {
            self.transaction.fail();
        }
    }
}

/// A change or a lock that a transaction is working on.
#[must_use = "dropping it fails the transaction"]
pub struct Call<'a, E: Env + Clone + 'static> {
    transaction: &'a mut Transaction<E>,
    writer: Writer,
    done: bool,
}

impl<E: Env + Clone + 'static> Call<'_, E> {
    /// The transaction below.
    pub fn txn(&self) -> &Txn {
        &self.transaction.core.txn
    }

    /// Its log space.
    pub fn space(&self) -> &UndoSpace<E> {
        &self.transaction.core.space
    }

    /// Whether a statement is one of this transaction.
    #[must_use]
    pub fn has(&self, statement: &Statement<E>) -> bool {
        Rc::ptr_eq(&self.transaction.core, &statement.core)
    }

    /// Whether it may still change something. Has to be asked in the step of
    /// the change.
    ///
    /// # Errors
    /// [`TransactionError::Failed`].
    pub fn check(&self) -> Result<(), TransactionError> {
        self.transaction.core.check()
    }

    /// Sees that it has memory for new versions, if it can have it at once.
    ///
    /// # Returns
    /// If not, it has none at all any more, and has to give up what others
    /// may need before it waits for it.
    pub(crate) fn has_memory(&mut self, bytes: usize) -> bool {
        let core = &self.transaction.core;
        let bytes = bytes + core.base();
        let room = &core.all.0.room;
        let more = bytes.saturating_sub(core.grant.get());
        if more == 0 {
            return true;
        }
        // Not before those who wait.
        let open = core.state.get() == State::Open;
        if open && room.is_quiet() && room.grant(more) {
            core.grant.set(bytes);
            return true;
        }
        self.return_memory();
        false
    }

    /// Waits until it has memory for new versions. The caller has no turn,
    /// permit or log space.
    ///
    /// # Errors
    /// Those of [`Transactions::room_for`].
    pub(crate) async fn wait_for_memory(&mut self, bytes: usize) -> Result<(), TransactionError> {
        self.return_memory();
        let core = &self.transaction.core;
        core.check()?;
        let bytes = bytes + core.base();
        let room = &core.all.0.room;
        let ticket = room.queue();
        core.ticket.set(Some(ticket));
        let ask = |cx: &mut Context<'_>| {
            if !room.is_first(ticket, cx.waker()) {
                return Poll::Pending;
            }
            let done = core.all.room_for(core, bytes);
            if matches!(done, Poll::Ready(Ok(()))) {
                core.grant.set(bytes);
            }
            done
        };
        // If this is dropped, the call has to be dropped too.
        let done = core.txn.wait_for(ask).await;
        if let Some(ticket) = core.ticket.take() {
            room.leave(ticket);
        }
        match done {
            Ok(granted) => granted?,
            Err(e) => {
                core.check()?;
                return Err(e.into());
            }
        }
        Ok(())
    }

    /// Gives back what it has not used.
    pub(crate) fn return_memory(&self) {
        self.transaction.core.return_memory();
    }

    /// Notes what new versions take, out of its grant.
    fn charge(&self, bytes: usize) {
        let core = &self.transaction.core;
        let bytes = bytes + core.base();
        let rest = core.grant.get().checked_sub(bytes);
        assert!(rest.is_some(), "versions without memory");
        if !core.based.replace(true) {
            core.all.0.room.bases.0.add(BASE);
        }
        core.grant.set(rest.unwrap_or(0));
        core.charged.set(core.charged.get() + bytes);
        let room = &core.all.0.room;
        room.granted.move_to(&room.active, bytes);
        room.wake();
    }

    /// The log space that the undo of the next changes needs. It has to be
    /// reserved with their credit.
    ///
    /// # Arguments
    /// * `changes` - the page of each, and its `change_len` or
    ///   `later_change_len`, in the order of their records.
    #[must_use]
    pub fn undo_need(&self, changes: &[(PageId, usize)]) -> u64 {
        let mut run = self.transaction.core.run.get();
        let need = |&(page, len): &(PageId, usize)| {
            if Run::add(&mut run, page, len) {
                run_need(item_len(len))
            } else {
                item_len(len) as u64
            }
        };
        changes.iter().map(need).sum()
    }

    /// Notes changes, in the step in which their group was placed.
    ///
    /// # Arguments
    /// * `placed` - the group.
    /// * `changes` - all changes of the transaction in it, in the order of
    ///   their records.
    ///
    /// # Panics
    /// If the transaction has failed, a row is locked by another one, or
    /// there is no memory for the versions.
    pub fn changed(&mut self, placed: &Placed, changes: Vec<Changed>) {
        let core = &self.transaction.core;
        assert_eq!(core.state.get(), State::Open, "a change after the end");
        let mut prev = core.txn.undo_position();
        let mut run = core.run.get();
        let mut items = core.items_to_grow();
        let mut bytes = 0;
        for changed in changes {
            let Changed {
                versions,
                row,
                change,
                at,
            } = changed;
            {
                let mut versions = versions.borrow_mut();
                bytes += versions.push(row, self.writer.clone(), items.len(), change);
                versions.hold(at.page, &self.writer, at.hold);
            }
            let begins = Run::add(&mut run, at.page, at.reserved);
            let logged = Some(Logged { at, prev, begins });
            prev = placed.start_of(at.record);
            items.push(Item {
                serial: core.next_serial(),
                versions,
                row,
                logged,
            });
        }
        if prev > core.txn.undo_position() {
            core.txn.logged(placed.start(), prev);
            if core.first.get().is_none() {
                let mut keepers = core.all.0.keepers.borrow_mut();
                keepers.insert(placed.start(), Rc::downgrade(core));
                core.first.set(Some(placed.start()));
            }
        }
        core.run.set(run);
        drop(items);
        self.charge(bytes);
    }

    /// Locks a row until the end of the transaction, or until it goes back
    /// to a savepoint before this.
    ///
    /// # Arguments
    /// * `statement` - the one that has seen the row as it is now, or is told
    ///   of it in this step.
    ///
    /// # Panics
    /// If the transaction has failed, another one has locked the row, or
    /// there is no memory for the lock.
    pub fn locked(
        &mut self,
        statement: &Statement<E>,
        versions: Rc<RefCell<Versions>>,
        row: RowId,
    ) {
        self.lock(statement.serial, versions, row);
    }

    /// Locks a table: only transactions that have changed something in it go
    /// on. It ends like the lock of a row.
    ///
    /// # Panics
    /// As [`Call::locked`].
    pub(crate) fn locked_table(&mut self, versions: Rc<RefCell<Versions>>) {
        // No statement has this number.
        self.lock(0, versions, versions::TABLE);
    }

    /// Whether the transaction has changed or locked something in a table.
    ///
    /// # Complexity
    /// O(changes of the transaction since the last one in this table).
    pub(crate) fn uses(&self, versions: &Rc<RefCell<Versions>>) -> bool {
        let items = self.transaction.core.items.borrow();
        let mut items = items.iter().rev();
        items.any(|item| Rc::ptr_eq(&item.versions, versions))
    }

    /// Whether the snapshot that the transaction keeps has a table, so that
    /// its next statement would find it again. If the versions are gone that
    /// could tell, it may.
    pub(crate) fn keeps_table(&self, versions: &Versions) -> bool {
        self.keeps(versions, |view| versions.has_table(view))
    }

    /// [`Call::keeps_table`] for an index that a statement could use.
    pub(crate) fn keeps_index(&self, versions: &Rc<RefCell<Versions>>, id: IndexId) -> bool {
        let there = versions.borrow();
        self.keeps(&there, |view| {
            let items = self.transaction.core.items.borrow();
            let changes = || has_changed(items.iter(), versions);
            there.has_table(view) && there.index_for(view, id, changes).is_some()
        })
    }

    fn keeps(&self, versions: &Versions, has: impl FnOnce(View<'_>) -> bool) -> bool {
        let transaction = &self.transaction;
        // There is one only in REPEATABLE READ, from the first statement on.
        let Some(seen) = &transaction.snapshot else {
            return false;
        };
        let view = View {
            snapshot: seen,
            txn: &transaction.core.txn,
            before: transaction.core.items.borrow().len(),
            // No statement has this number.
            statement: 0,
        };
        versions.freed() > seen.ts() || has(view)
    }

    fn lock(&mut self, statement: u64, versions: Rc<RefCell<Versions>>, row: RowId) {
        let core = &self.transaction.core;
        assert_eq!(core.state.get(), State::Open, "a lock after the end");
        let mut items = core.items_to_grow();
        let (writer, number) = (self.writer.clone(), items.len());
        let lock = versions::Change::Locked(statement);
        let bytes = versions.borrow_mut().push(row, writer, number, lock);
        items.push(Item {
            serial: core.next_serial(),
            versions,
            row,
            logged: None,
        });
        let mut run = core.run.get();
        Run::lock(&mut run);
        core.run.set(run);
        drop(items);
        self.charge(bytes);
    }

    /// The call has succeeded.
    pub fn done(mut self) {
        self.done = true;
    }
}

impl<E: Env + Clone + 'static> Drop for Call<'_, E> {
    fn drop(&mut self) {
        self.return_memory();
        if !self.done {
            self.transaction.fail();
        }
    }
}

/// A snapshot. When it ends, the versions are freed that only it needed.
pub struct Seen<E: Env + Clone + 'static> {
    // Dropped in this order.
    snapshot: Snapshot,
    _after: Free<E>,
}

impl<E: Env + Clone + 'static> Deref for Seen<E> {
    type Target = Snapshot;

    fn deref(&self) -> &Snapshot {
        &self.snapshot
    }
}

struct Free<E: Env + Clone + 'static>(Transactions<E>);

impl<E: Env + Clone + 'static> Drop for Free<E> {
    fn drop(&mut self) {
        self.0.free();
    }
}

#[cfg(test)]
mod tests;
