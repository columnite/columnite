// SPDX-License-Identifier: AGPL-3.0-only

//! Transactions: who runs, who has committed when, and who waits for whom
//! (P2-A3, P2-A1).
//!
//! A version of a row names its [`Writer`]. Whether that one is active,
//! committed or gone is one look at the writer, so a commit touches no
//! versions. A row whose newest version has an active writer is locked by it.
//!
//! Everything here happens in one step, without a yield, except waiting.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fmt;
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use columnite_base::error::{SqlError, SqlState};
use columnite_base::id::{Lsn, Ts, TxnId};
use columnite_sys::Env;
use columnite_wal::error::WalError;
use columnite_wal::record::{KIND_COMMIT, MAX_TS, RM_TXN, RecordHeader, TxnFields};
use columnite_wal::writer::{Wal, WalCredit};

/// Bytes of log that [`Txn::commit`] needs credit for.
pub const COMMIT_LEN: usize = 48;

/// Why a transaction cannot go on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TxnError {
    /// It waited in a circle with others and was chosen to give way.
    Deadlock,
    /// The counter of timestamps has reached its last value.
    Exhausted,
    /// The log has stopped.
    Log(WalError),
}

impl fmt::Display for TxnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Deadlock => f.write_str("deadlock detected"),
            Self::Exhausted => f.write_str("the database has used all transaction timestamps"),
            Self::Log(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for TxnError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Log(e) => Some(e),
            Self::Deadlock | Self::Exhausted => None,
        }
    }
}

impl SqlError for TxnError {
    fn sqlstate(&self) -> SqlState {
        match self {
            Self::Deadlock => SqlState::DEADLOCK_DETECTED,
            Self::Exhausted => SqlState::PROGRAM_LIMIT_EXCEEDED,
            Self::Log(e) => e.sqlstate(),
        }
    }

    fn hint(&self) -> Option<&str> {
        match self {
            Self::Deadlock => Some("roll back and run the transaction again"),
            Self::Exhausted => Some("dump the database and load it into a new one"),
            Self::Log(e) => e.hint(),
        }
    }
}

/// What has become of a transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// It runs or is being rolled back. Rows it has changed are locked.
    Active,
    /// Its commit record is in the log, though maybe not durable yet.
    Committed {
        /// Snapshots from here on see what it wrote.
        ts: Ts,
    },
    /// It was rolled back or has changed nothing.
    Gone,
}

/// Whether a transaction waits. It has at most one edge in the graph.
#[derive(Clone)]
enum Waiting {
    No,
    For(Rc<Shared>),
    /// For something that is no transaction, see [`Txn::wait_for`].
    Other,
    /// The reason for the wait is gone. Set when that happens, not when the
    /// one that waits runs: an old edge could close a circle that is none.
    LookAgain,
    /// Chosen to give way.
    Deadlock,
    /// Nobody ends transactions any more.
    Stopped(WalError),
}

/// Bytes that a transaction takes while anybody holds it or its [`Writer`].
pub const TXN_SIZE: usize = size_of::<Shared>() + 2 * size_of::<usize>();

struct Shared {
    /// Rises from one that began to the next.
    order: u64,
    id: Cell<Option<TxnId>>,
    status: Cell<Status>,
    /// Start of the first group with a record to undo.
    first: Cell<Option<Lsn>>,
    /// Where undo would go on; 0 for nowhere.
    undo: Cell<Lsn>,
    waiting: RefCell<Waiting>,
    /// How many wait for it, or have not seen yet that they need not.
    waited_for: Cell<usize>,
    waker: RefCell<Option<Waker>>,
    /// The log has to be durable up to here before anybody is told what it
    /// has seen.
    depends_on: Cell<Lsn>,
    /// How many snapshots of each timestamp are held for it.
    snapshots: RefCell<BTreeMap<Ts, usize>>,
}

impl Shared {
    fn is_active(&self) -> bool {
        self.status.get() == Status::Active
    }

    /// The one that it waits for.
    fn waits_for(&self) -> Option<Rc<Self>> {
        match &*self.waiting.borrow() {
            Waiting::For(other) => Some(Rc::clone(other)),
            _ => None,
        }
    }

    fn is_waiting(&self) -> bool {
        matches!(&*self.waiting.borrow(), Waiting::For(_) | Waiting::Other)
    }

    /// Ends its wait, and wakes it to see why.
    fn stop_waiting(&self, why: Waiting) {
        *self.waiting.borrow_mut() = why;
        if let Some(waker) = self.waker.take() {
            waker.wake();
        }
    }
}

struct State {
    /// The next value of the counter, at most [`MAX_TS`], which is never
    /// drawn: a checkpoint could not say that it is used up.
    next: u64,
    order: u64,
    /// By [`Shared::order`].
    active: BTreeMap<u64, Rc<Shared>>,
    /// How many hold a snapshot of this timestamp, if it is protected.
    snapshots: BTreeMap<Ts, usize>,
    /// Snapshots below this are not protected any more.
    unprotected: Ts,
    /// End of the last commit record.
    committed: Lsn,
    /// Why nobody can wait any more.
    stopped: Option<WalError>,
}

impl State {
    fn draw(&mut self) -> Result<u64, TxnError> {
        if self.next >= MAX_TS {
            return Err(TxnError::Exhausted);
        }
        self.next += 1;
        Ok(self.next - 1)
    }
}

/// All transactions of a database. Clones are the same ones.
#[derive(Clone)]
pub struct Manager(Rc<RefCell<State>>);

impl Manager {
    /// No transactions.
    ///
    /// # Arguments
    /// * `next` - the first value of the counter: 1 in a new database, else
    ///   above every one that recovery has found.
    /// * `end` - the end of the log.
    #[must_use]
    pub fn new(next: u64, end: Lsn) -> Self {
        Self(Rc::new(RefCell::new(State {
            next: next.clamp(1, MAX_TS),
            order: 0,
            active: BTreeMap::new(),
            snapshots: BTreeMap::new(),
            unprotected: Ts::ZERO,
            committed: end,
            stopped: None,
        })))
    }

    /// The next value of the counter, the body of a checkpoint record.
    #[must_use]
    pub fn next(&self) -> u64 {
        self.0.borrow().next
    }

    /// Begins a transaction. It gets an ID with its first write or lock.
    pub fn begin(&self) -> Txn {
        self.add(None, None, Lsn::ZERO)
    }

    /// Registers a transaction that recovery has to undo.
    ///
    /// # Arguments
    /// * `id` - its ID.
    /// * `first` - the start of its first group.
    /// * `undo` - the start of the record that undo reverses first, never
    ///   that of a compensation.
    pub fn recovered(&self, id: TxnId, first: Lsn, undo: Lsn) -> Txn {
        debug_assert!(first <= undo && id.get() < self.next());
        self.add(Some(id), Some(first), undo)
    }

    fn add(&self, id: Option<TxnId>, first: Option<Lsn>, undo: Lsn) -> Txn {
        let mut state = self.0.borrow_mut();
        let order = state.order;
        state.order += 1;
        let shared = Rc::new(Shared {
            order,
            id: Cell::new(id),
            status: Cell::new(Status::Active),
            first: Cell::new(first),
            undo: Cell::new(undo),
            waiting: RefCell::new(Waiting::No),
            waited_for: Cell::new(0),
            waker: RefCell::default(),
            depends_on: Cell::new(Lsn::ZERO),
            snapshots: RefCell::default(),
        });
        state.active.insert(order, Rc::clone(&shared));
        Txn {
            shared,
            manager: self.clone(),
        }
    }

    /// The last value of the counter that was drawn, 0 for none. Everything
    /// that is committed has at most this timestamp.
    #[must_use]
    pub fn last(&self) -> Ts {
        Ts::new(self.0.borrow().next - 1)
    }

    /// Up to where versions are needed by nobody.
    ///
    /// # Returns
    /// The timestamp of the oldest snapshot that is held and protected, else
    /// [`Manager::last`]. A version that was replaced by a commit up to here
    /// can be freed.
    ///
    /// # Complexity
    /// O(log n) for n different snapshots.
    #[must_use]
    pub fn horizon(&self) -> Ts {
        let state = self.0.borrow();
        let oldest = state.snapshots.keys().next();
        oldest.copied().unwrap_or(Ts::new(state.next - 1))
    }

    /// Ends the protection of old snapshots: the versions that only they need
    /// may be freed from now on. Whoever reads with one has to find out
    /// whether that has happened.
    ///
    /// # Arguments
    /// * `below` - the timestamp of a commit. Older snapshots lose their
    ///   protection. No new one can be older.
    ///
    /// # Complexity
    /// O(n) for n different snapshots below.
    pub fn unprotect(&self, below: Ts) {
        let mut state = self.0.borrow_mut();
        debug_assert!(below.get() < state.next);
        state.unprotected = state.unprotected.max(below);
        state.snapshots = state.snapshots.split_off(&below);
    }

    /// Where recovery has to begin to read, if a checkpoint begins now. Has
    /// to be asked in the same step in which `redo` is taken.
    ///
    /// # Returns
    /// The least of `redo` and the first group of every transaction that
    /// has something in the log and has not ended.
    ///
    /// # Complexity
    /// O(active transactions).
    #[must_use]
    pub fn undo_from(&self, redo: Lsn) -> Lsn {
        let state = self.0.borrow();
        let firsts = state.active.values().filter_map(|txn| txn.first.get());
        firsts.fold(redo, Lsn::min)
    }

    /// Ends all waits, now and from now on: the log or the pool has stopped,
    /// or the database closes, and those they wait for may never end. The
    /// first error counts.
    ///
    /// # Complexity
    /// O(active transactions).
    pub fn stop(&self, error: &WalError) {
        let mut state = self.0.borrow_mut();
        let error = state.stopped.get_or_insert_with(|| error.clone()).clone();
        let active: Vec<_> = state.active.values().cloned().collect();
        drop(state);
        for txn in active {
            if txn.is_waiting() {
                txn.stop_waiting(Waiting::Stopped(error.clone()));
            }
        }
    }

    /// Ends a transaction, and the wait of those that wait for it.
    fn end(&self, txn: &Rc<Shared>, status: Status) {
        txn.status.set(status);
        self.0.borrow_mut().active.remove(&txn.order);
        self.release(txn);
    }

    /// Lets everybody who waits for a transaction look again.
    ///
    /// # Complexity
    /// O(active transactions) if anybody waits for it.
    fn release(&self, txn: &Rc<Shared>) {
        if txn.waited_for.get() == 0 {
            return;
        }
        let state = self.0.borrow();
        #[cfg(test)]
        tests::LOOKED.with(|looked| looked.set(looked.get() + state.active.len()));
        let waiting = state.active.values().filter(|other| {
            let on = other.waits_for();
            on.is_some_and(|on| Rc::ptr_eq(&on, txn))
        });
        let waiting: Vec<_> = waiting.cloned().collect();
        drop(state);
        for other in waiting {
            other.stop_waiting(Waiting::LookAgain);
        }
    }
}

impl State {
    /// Forgets some that hold a snapshot, unless it is not protected.
    fn let_go(&mut self, ts: Ts, count: usize) {
        if let Some(held) = self.snapshots.get_mut(&ts) {
            *held -= count;
            if *held == 0 {
                self.snapshots.remove(&ts);
            }
        }
    }
}

/// What a statement or a transaction sees. Versions that it needs are kept
/// until it is dropped, its transaction gives it up, or it loses its
/// protection.
pub struct Snapshot {
    ts: Ts,
    txn: Rc<Shared>,
    manager: Manager,
}

impl fmt::Debug for Snapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Snapshot({})", self.ts)
    }
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        let mut own = self.txn.snapshots.borrow_mut();
        // Not there if the transaction has given it up.
        if let Some(held) = own.get_mut(&self.ts) {
            *held -= 1;
            if *held == 0 {
                own.remove(&self.ts);
            }
            self.manager.0.borrow_mut().let_go(self.ts, 1);
        }
    }
}

impl Snapshot {
    /// The last timestamp in it.
    #[must_use]
    pub const fn ts(&self) -> Ts {
        self.ts
    }

    /// Whether all versions that it needs are kept, see
    /// [`Manager::unprotect`].
    #[must_use]
    pub fn is_protected(&self) -> bool {
        self.ts >= self.manager.0.borrow().unprotected
    }

    /// Whether it shows what a transaction wrote. A transaction sees its own
    /// changes besides, see [`Txn::is`].
    #[must_use]
    pub fn sees(&self, writer: &Writer) -> bool {
        matches!(writer.status(), Status::Committed { ts } if ts <= self.ts)
    }
}

/// The transaction that wrote a version or locked a row.
#[derive(Clone)]
pub struct Writer(Rc<Shared>);

impl Writer {
    /// What has become of it.
    #[must_use]
    pub fn status(&self) -> Status {
        self.0.status.get()
    }

    /// Whether both are the same transaction.
    #[must_use]
    pub fn is(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

impl fmt::Debug for Writer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Writer({:?}, {:?})", self.0.id.get(), self.status())
    }
}

/// How a commit ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Committed {
    /// Its timestamp. `None` if it had nothing in the log that was not
    /// undone: nobody could see anything of it, and it has no record.
    pub ts: Option<Ts>,
    /// It may be acknowledged when the log is durable up to here. Without a
    /// record that is what it has seen.
    pub end: Lsn,
}

/// A running transaction.
///
/// Whoever holds it has to commit or to end it. If it is only dropped it stays
/// active, with its locks: its changes are still on the pages, and only undo
/// may take them away.
#[must_use = "it stays active until it is committed or ended"]
pub struct Txn {
    shared: Rc<Shared>,
    manager: Manager,
}

impl fmt::Debug for Txn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let id = self.shared.id.get();
        write!(f, "Txn({id:?}, undo at {:?})", self.shared.undo.get())
    }
}

impl Txn {
    /// Its ID, drawn now if it has none yet.
    ///
    /// # Errors
    /// [`TxnError::Exhausted`].
    pub fn id(&self) -> Result<TxnId, TxnError> {
        if let Some(id) = self.shared.id.get() {
            return Ok(id);
        }
        let id = self.manager.0.borrow_mut().draw()?;
        let id = TxnId::new(id).ok_or(TxnError::Exhausted)?;
        self.shared.id.set(Some(id));
        Ok(id)
    }

    /// The name under which it writes versions and locks rows.
    ///
    /// # Errors
    /// [`TxnError::Exhausted`].
    pub fn writer(&self) -> Result<Writer, TxnError> {
        self.id()?;
        Ok(Writer(Rc::clone(&self.shared)))
    }

    /// Whether it is this writer.
    #[must_use]
    pub fn is(&self, writer: &Writer) -> bool {
        Rc::ptr_eq(&self.shared, &writer.0)
    }

    /// The fields of its next record that undo has to reverse.
    ///
    /// # Errors
    /// [`TxnError::Exhausted`].
    pub fn forward(&self) -> Result<TxnFields, TxnError> {
        Ok(TxnFields {
            txn: self.id()?.get(),
            prev: self.shared.undo.get(),
            compensation: false,
        })
    }

    /// The fields of a record that reverses another one.
    ///
    /// # Arguments
    /// * `prev` - that of the record that is reversed.
    ///
    /// # Errors
    /// [`TxnError::Exhausted`].
    pub fn compensation(&self, prev: Lsn) -> Result<TxnFields, TxnError> {
        Ok(TxnFields {
            txn: self.id()?.get(),
            prev,
            compensation: true,
        })
    }

    /// Notes a group with records that undo has to reverse. Has to happen in
    /// the step in which the group was placed: a checkpoint that began in
    /// between would not keep the log that undo needs.
    ///
    /// # Arguments
    /// * `group` - the start of the group.
    /// * `last` - the start of the last such record in it.
    pub fn logged(&self, group: Lsn, last: Lsn) {
        debug_assert!(self.shared.undo.get() < group && group <= last);
        if self.shared.first.get().is_none() {
            self.shared.first.set(Some(group));
        }
        self.shared.undo.set(last);
    }

    /// Notes that the record at [`Txn::undo_position`] was reversed, in the
    /// step in which the compensation was placed.
    ///
    /// # Arguments
    /// * `prev` - that of the record that was reversed.
    pub fn compensated(&self, prev: Lsn) {
        debug_assert!(prev < self.shared.undo.get());
        self.shared.undo.set(prev);
    }

    /// The start of the record that undo would reverse next, 0 for none. Row
    /// locks have no position, so this is not enough for a savepoint.
    #[must_use]
    pub fn undo_position(&self) -> Lsn {
        self.shared.undo.get()
    }

    /// Everything that is committed now, for a statement or for all of the
    /// transaction. What it depends on is noted.
    #[must_use]
    pub fn snapshot(&self) -> Snapshot {
        self.met_commits();
        let mut state = self.manager.0.borrow_mut();
        let ts = Ts::new(state.next - 1);
        *state.snapshots.entry(ts).or_default() += 1;
        drop(state);
        *self.shared.snapshots.borrow_mut().entry(ts).or_default() += 1;
        Snapshot {
            ts,
            txn: Rc::clone(&self.shared),
            manager: self.manager.clone(),
        }
    }

    /// The timestamp of its oldest snapshot that is protected.
    ///
    /// # Complexity
    /// O(log n) for n different ones that it holds.
    #[must_use]
    pub fn oldest_protected(&self) -> Option<Ts> {
        let from = self.manager.0.borrow().unprotected;
        let own = self.shared.snapshots.borrow();
        own.range(from..).next().map(|(&ts, _)| ts)
    }

    /// Lets go of all its snapshots, whoever still holds one: the
    /// transaction has ended or is being undone as a whole, so nothing is
    /// read with them any more, and it takes no new ones.
    ///
    /// # Complexity
    /// O(n log m) for n different ones of m that are held.
    pub fn give_up_snapshots(&self) {
        let own = self.shared.snapshots.take();
        let mut state = self.manager.0.borrow_mut();
        for (ts, count) in own {
            state.let_go(ts, count);
        }
    }

    /// Notes that it has met a commit that need not be in its snapshot: of
    /// one it has waited for, of a unique key, or one that makes it fail.
    pub fn met_commits(&self) {
        // Commits are in the log in their order, so the last covers all.
        let committed = self.manager.0.borrow().committed;
        let before = self.shared.depends_on.get();
        self.shared.depends_on.set(before.max(committed));
    }

    /// The log has to be durable up to here before anybody is told a result
    /// or an error of this transaction.
    #[must_use]
    pub fn depends_on(&self) -> Lsn {
        self.shared.depends_on.get()
    }

    /// Lets those who wait for it look again, after an undo that has given
    /// up some of its locks. Has to happen in the step in which the last of
    /// them goes.
    pub fn released(&self) {
        self.manager.release(&self.shared);
    }

    /// Ends its wait, if it waits, with an error: it is being rolled back
    /// though its client has not asked for that.
    ///
    /// # Arguments
    /// * `error` - why.
    pub fn stop_waiting(&self, error: &WalError) {
        if self.shared.is_waiting() {
            self.shared.stop_waiting(Waiting::Stopped(error.clone()));
        }
    }

    /// Draws the commit timestamp and puts the commit record into the log,
    /// in one step: commits are in the log in the order of their timestamps.
    /// From then on others see the changes, and the locks are gone.
    ///
    /// # Arguments
    /// * `credit` - for [`COMMIT_LEN`] bytes. Not needed if
    ///   [`Txn::undo_position`] is 0.
    ///
    /// # Returns
    /// When it was, and what to wait for.
    ///
    /// # Errors
    /// [`TxnError::Log`] or [`TxnError::Exhausted`]. The transaction is still
    /// active then, and can only be rolled back.
    ///
    /// # Panics
    /// If it has ended, or needs a credit and has none.
    pub fn commit<E: Env>(
        &self,
        wal: &Wal<E>,
        credit: Option<WalCredit<E>>,
    ) -> Result<Committed, TxnError> {
        assert!(self.shared.is_active(), "a transaction ends twice");
        if self.shared.undo.get() == Lsn::ZERO {
            return Ok(Committed {
                ts: None,
                end: self.end(),
            });
        }
        let Some(credit) = credit else {
            panic!("a transaction with changes commits without credit");
        };
        let txn = self.forward()?;
        let mut group = wal.begin(credit).map_err(TxnError::Log)?;
        let ts = self.manager.0.borrow_mut().draw()?;
        let header = RecordHeader {
            rm: RM_TXN,
            kind: KIND_COMMIT,
            group_end: true,
            page_images: false,
            space: 0,
            txn: Some(txn),
        };
        let body = ts.to_le_bytes();
        group.append(&header, &body).map_err(TxnError::Log)?;
        let (ts, end) = (Ts::new(ts), group.finish().end());
        self.manager.0.borrow_mut().committed = end;
        self.manager.end(&self.shared, Status::Committed { ts });
        Ok(Committed { ts: Some(ts), end })
    }

    /// Ends it without a record: it has changed nothing, or everything has
    /// been undone.
    ///
    /// # Returns
    /// [`Txn::depends_on`], for the answer to the client.
    ///
    /// # Panics
    /// If it has ended, or there is something left to undo.
    pub fn end(&self) -> Lsn {
        assert!(self.shared.is_active(), "a transaction ends twice");
        assert_eq!(
            self.shared.undo.get(),
            Lsn::ZERO,
            "a transaction ends with changes that are neither committed nor undone"
        );
        self.manager.end(&self.shared, Status::Gone);
        self.depends_on()
    }

    /// Waits until another transaction has ended or has given up locks. The
    /// caller looks at the row again then. Dropping the future ends the
    /// wait, for a timeout.
    ///
    /// Whoever waits must hold nothing that the other may need to end: no
    /// turn, pin, permit or credit.
    ///
    /// # Arguments
    /// * `on` - another transaction.
    ///
    /// # Errors
    /// [`TxnError::Deadlock`] if it waits in a circle and is the youngest in
    /// it. It has to be undone then: others may wait for it.
    /// [`TxnError::Log`] after [`Manager::stop`].
    ///
    /// # Panics
    /// The future, if the transaction waits already.
    ///
    /// # Complexity
    /// Beginning to wait follows the waits from `on`, at most one for each
    /// active transaction.
    pub fn wait(&self, on: &Writer) -> Wait<'_> {
        debug_assert!(!self.is(on), "a transaction waits for itself");
        Wait {
            txn: self,
            on: Rc::clone(&on.0),
            begun: false,
        }
    }

    /// Waits for something that is no transaction, and that never depends on
    /// a lock: it is no part of any circle. The wait ends like the others
    /// when the log stops, the database closes or the transaction has to go.
    ///
    /// # Arguments
    /// * `poll` - whether it is there. It has to keep the waker.
    ///
    /// # Errors
    /// [`TxnError::Log`] after [`Manager::stop`] or [`Txn::stop_waiting`].
    ///
    /// # Panics
    /// The future, if the transaction waits already.
    pub async fn wait_for<T>(
        &self,
        mut poll: impl FnMut(&mut Context<'_>) -> Poll<T>,
    ) -> Result<T, TxnError> {
        let stopped = self.manager.0.borrow().stopped.clone();
        if let Some(e) = stopped {
            return Err(TxnError::Log(e));
        }
        let me = &self.shared;
        let before = me.waiting.replace(Waiting::Other);
        assert!(matches!(before, Waiting::No), "it waits already");
        let _end = EndOfWait(me);
        poll_fn(|cx| {
            if let Waiting::Stopped(e) = &*me.waiting.borrow() {
                return Poll::Ready(Err(TxnError::Log(e.clone())));
            }
            *me.waker.borrow_mut() = Some(cx.waker().clone());
            poll(cx).map(Ok)
        })
        .await
    }
}

/// Forgets a wait when it is over or dropped.
struct EndOfWait<'a>(&'a Shared);

impl Drop for EndOfWait<'_> {
    fn drop(&mut self) {
        *self.0.waiting.borrow_mut() = Waiting::No;
        self.0.waker.take();
    }
}

/// The future of [`Txn::wait`].
#[must_use = "it waits only when it is polled"]
pub struct Wait<'a> {
    txn: &'a Txn,
    on: Rc<Shared>,
    begun: bool,
}

impl Future for Wait<'_> {
    type Output = Result<(), TxnError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let txn = self.txn;
        let me = &txn.shared;
        if !self.begun {
            if !self.on.is_active() {
                return Poll::Ready(Ok(()));
            }
            if let Some(e) = &txn.manager.0.borrow().stopped {
                return Poll::Ready(Err(TxnError::Log(e.clone())));
            }
            let before = me.waiting.replace(Waiting::For(Rc::clone(&self.on)));
            // Another wait would lose its edge and its waker.
            assert!(matches!(before, Waiting::No), "it waits already");
            self.begun = true;
            self.on.waited_for.set(self.on.waited_for.get() + 1);
            if let Some(youngest) = youngest_in_circle(me) {
                youngest.stop_waiting(Waiting::Deadlock);
            }
        }
        let waiting = me.waiting.borrow().clone();
        match waiting {
            Waiting::For(_) => {
                *me.waker.borrow_mut() = Some(cx.waker().clone());
                Poll::Pending
            }
            Waiting::Deadlock => Poll::Ready(Err(TxnError::Deadlock)),
            Waiting::Stopped(e) => Poll::Ready(Err(TxnError::Log(e))),
            Waiting::LookAgain | Waiting::Other | Waiting::No => Poll::Ready(Ok(())),
        }
    }
}

impl Drop for Wait<'_> {
    fn drop(&mut self) {
        if self.begun {
            self.on.waited_for.set(self.on.waited_for.get() - 1);
            drop(EndOfWait(&self.txn.shared));
        }
    }
}

/// Looks whether the new edge of `start` has closed a circle.
///
/// Every circle is broken in the step that closes it, so there is no other
/// one in which this could go round for ever. All in a circle wait, so none
/// of them is committing.
fn youngest_in_circle(start: &Rc<Shared>) -> Option<Rc<Shared>> {
    let mut youngest = Rc::clone(start);
    let mut at = start.waits_for()?;
    while !Rc::ptr_eq(&at, start) {
        if at.order > youngest.order {
            youngest = Rc::clone(&at);
        }
        at = at.waits_for()?;
    }
    Some(youngest)
}

#[cfg(test)]
mod tests;
