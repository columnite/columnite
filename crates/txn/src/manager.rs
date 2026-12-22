// SPDX-License-Identifier: AGPL-3.0-only

//! Transactions: who runs, who has committed when, and who waits for whom
//! (P2-D1, P2-D4, P2-D5, P2-A1).
//!
//! A version of a row names its [`Writer`]. Whether that one is active,
//! committed or gone is one look at the writer, so a commit touches no
//! versions. A row whose newest version has an active writer is locked by it.
//!
//! Everything here happens in one step, without a yield, except waiting.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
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
        /// Nobody may be told of it before the log is durable up to here.
        end: Lsn,
    },
    /// It was rolled back or has changed nothing.
    Gone,
}

struct Shared {
    /// Rises from one that began to the next.
    order: u64,
    id: Cell<Option<TxnId>>,
    status: Cell<Status>,
    /// Start of the first group with a record to undo.
    first: Cell<Option<Lsn>>,
    /// Where undo would go on; 0 for nowhere.
    undo: Cell<Lsn>,
    /// Those it waits for. Empty if it does not wait.
    waits_for: RefCell<Vec<Rc<Self>>>,
    waker: RefCell<Option<Waker>>,
    /// Chosen to give way in a deadlock, and not told yet.
    doomed: Cell<bool>,
}

impl Shared {
    fn is_active(&self) -> bool {
        self.status.get() == Status::Active
    }

    fn wake(&self) {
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
    /// End of the last commit record.
    committed: Lsn,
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
            next: next.max(1),
            order: 0,
            active: BTreeMap::new(),
            committed: end,
        })))
    }

    /// The next value of the counter, the body of a checkpoint record.
    #[must_use]
    pub fn next(&self) -> u64 {
        self.0.borrow().next
    }

    /// Begins a transaction. It gets an ID with its first write or lock.
    #[must_use]
    pub fn begin(&self) -> Txn {
        let mut state = self.0.borrow_mut();
        let order = state.order;
        state.order += 1;
        let shared = Rc::new(Shared {
            order,
            id: Cell::new(None),
            status: Cell::new(Status::Active),
            first: Cell::new(None),
            undo: Cell::new(Lsn::ZERO),
            waits_for: RefCell::default(),
            waker: RefCell::default(),
            doomed: Cell::new(false),
        });
        state.active.insert(order, Rc::clone(&shared));
        Txn {
            shared,
            manager: self.clone(),
        }
    }

    /// Everything that is committed now.
    #[must_use]
    pub fn snapshot(&self) -> Snapshot {
        let state = self.0.borrow();
        Snapshot {
            ts: Ts::new(state.next - 1),
            depends_on: state.committed,
        }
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

    /// Ends a transaction and wakes those that wait for it.
    fn end(&self, txn: &Rc<Shared>, status: Status) {
        txn.status.set(status);
        let mut state = self.0.borrow_mut();
        state.active.remove(&txn.order);
        let waiting: Vec<_> = state
            .active
            .values()
            .filter(|other| {
                other
                    .waits_for
                    .borrow()
                    .iter()
                    .any(|on| Rc::ptr_eq(on, txn))
            })
            .cloned()
            .collect();
        drop(state);
        for other in waiting {
            other.wake();
        }
    }
}

/// What a statement or a transaction sees.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Snapshot {
    ts: Ts,
    depends_on: Lsn,
}

impl Snapshot {
    /// The last timestamp in it.
    #[must_use]
    pub const fn ts(&self) -> Ts {
        self.ts
    }

    /// The log has to be durable up to here before anybody is told what this
    /// snapshot shows, or that something is not in it (P2-D5).
    #[must_use]
    pub const fn depends_on(&self) -> Lsn {
        self.depends_on
    }

    /// Whether it shows what a transaction wrote. A transaction sees its own
    /// changes besides, see [`Txn::is`].
    #[must_use]
    pub fn sees(&self, writer: &Writer) -> bool {
        matches!(writer.status(), Status::Committed { ts, .. } if ts <= self.ts)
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
}

impl fmt::Debug for Writer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Writer({:?}, {:?})", self.0.id.get(), self.status())
    }
}

/// How a commit ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Committed {
    /// Its timestamp.
    pub ts: Ts,
    /// It may be acknowledged when the log is durable up to here.
    pub end: Lsn,
}

/// A running transaction.
///
/// One that is dropped has ended if it has nothing in the log to undo.
/// Otherwise it stays active, with its locks: its changes are still on the
/// pages, and only undo may take them away.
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

    /// The start of the record that undo would reverse next, 0 for none. A
    /// savepoint is this position.
    #[must_use]
    pub fn undo_position(&self) -> Lsn {
        self.shared.undo.get()
    }

    /// Whether it has anything in the log, so that it needs a commit record.
    #[must_use]
    pub fn has_logged(&self) -> bool {
        self.shared.first.get().is_some()
    }

    /// Draws the commit timestamp and puts the commit record into the log,
    /// in one step: commits are in the log in the order of their timestamps.
    /// From then on others see the changes, and the locks are gone.
    ///
    /// # Arguments
    /// * `credit` - for [`COMMIT_LEN`] bytes.
    ///
    /// # Returns
    /// When it was, and up to where the log has to be durable before it is
    /// acknowledged.
    ///
    /// # Errors
    /// [`TxnError::Log`] or [`TxnError::Exhausted`], with the transaction,
    /// which is still active and can only be rolled back.
    pub fn commit<E: Env>(
        self,
        wal: &Wal<E>,
        credit: WalCredit<E>,
    ) -> Result<Committed, (Self, TxnError)> {
        let txn = match self.forward() {
            Ok(txn) => txn,
            Err(e) => return Err((self, e)),
        };
        let mut group = match wal.begin(credit) {
            Ok(group) => group,
            Err(e) => return Err((self, TxnError::Log(e))),
        };
        let ts = self.manager.0.borrow_mut().draw();
        let ts = match ts {
            Ok(ts) => ts,
            Err(e) => return Err((self, e)),
        };
        let header = RecordHeader {
            rm: RM_TXN,
            kind: KIND_COMMIT,
            group_end: true,
            page_images: false,
            space: 0,
            txn: Some(txn),
        };
        if let Err(e) = group.append(&header, &ts.to_le_bytes()) {
            return Err((self, TxnError::Log(e)));
        }
        let (ts, end) = (Ts::new(ts), group.finish().end());
        self.manager.0.borrow_mut().committed = end;
        self.manager
            .end(&self.shared, Status::Committed { ts, end });
        Ok(Committed { ts, end })
    }

    /// Ends it without a record: it has changed nothing, or everything has
    /// been undone.
    ///
    /// # Panics
    /// If there is something left to undo.
    pub fn end(self) {
        assert_eq!(
            self.shared.undo.get(),
            Lsn::ZERO,
            "a transaction ends with changes that are neither committed nor undone"
        );
        self.manager.end(&self.shared, Status::Gone);
    }

    /// Waits until one of some transactions has ended. The caller looks at
    /// the row again then. Dropping the future ends the wait, for a timeout.
    ///
    /// # Arguments
    /// * `on` - at least one, and never this transaction itself.
    ///
    /// # Errors
    /// [`TxnError::Deadlock`] if it would wait for ever and is the youngest
    /// in the circle.
    ///
    /// # Complexity
    /// Beginning to wait looks at all that wait, directly or not, for this
    /// one's owners.
    pub fn wait<'a>(&'a self, on: &[Writer]) -> Wait<'a> {
        debug_assert!(!on.is_empty() && !on.iter().any(|writer| self.is(writer)));
        Wait {
            txn: self,
            on: on.iter().map(|writer| Rc::clone(&writer.0)).collect(),
            begun: false,
        }
    }
}

impl Drop for Txn {
    fn drop(&mut self) {
        if self.shared.is_active() && self.shared.undo.get() == Lsn::ZERO {
            self.manager.end(&self.shared, Status::Gone);
        }
    }
}

/// The future of [`Txn::wait`].
#[must_use = "it waits only when it is polled"]
pub struct Wait<'a> {
    txn: &'a Txn,
    on: Vec<Rc<Shared>>,
    begun: bool,
}

impl Future for Wait<'_> {
    type Output = Result<(), TxnError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let txn = self.txn;
        let me = &txn.shared;
        if !me.doomed.get() {
            if self.on.iter().any(|other| !other.is_active()) {
                return Poll::Ready(Ok(()));
            }
            if !self.begun {
                me.waits_for.borrow_mut().clone_from(&self.on);
                break_circles(me);
            }
        }
        if me.doomed.take() {
            // The circle is broken: this one waits no more.
            me.waits_for.borrow_mut().clear();
            return Poll::Ready(Err(TxnError::Deadlock));
        }
        *me.waker.borrow_mut() = Some(cx.waker().clone());
        self.begun = true;
        Poll::Pending
    }
}

impl Drop for Wait<'_> {
    fn drop(&mut self) {
        let me = &self.txn.shared;
        me.waits_for.borrow_mut().clear();
        me.waker.take();
        me.doomed.set(false);
    }
}

/// Finds the circles that `start` closes by waiting, and chooses the
/// youngest in each to give way. Every one in a circle waits, so none of them
/// is committing.
fn break_circles(start: &Rc<Shared>) {
    while let Some(circle) = circle(start) {
        let Some(youngest) = circle.iter().max_by_key(|txn| txn.order) else {
            return;
        };
        youngest.doomed.set(true);
        youngest.wake();
        if Rc::ptr_eq(youngest, start) {
            return;
        }
    }
}

/// A circle through `start` of transactions that are not doomed yet.
fn circle(start: &Rc<Shared>) -> Option<Vec<Rc<Shared>>> {
    // Paths from `start`, depth first, without recursion.
    let mut seen = vec![start.order];
    let mut path = vec![(Rc::clone(start), 0)];
    while let Some((txn, at)) = path.last_mut() {
        let next = txn.waits_for.borrow().get(*at).cloned();
        *at += 1;
        let Some(next) = next else {
            path.pop();
            continue;
        };
        if Rc::ptr_eq(&next, start) {
            return Some(path.into_iter().map(|(txn, _)| txn).collect());
        }
        if !next.doomed.get() && !seen.contains(&next.order) {
            seen.push(next.order);
            path.push((next, 0));
        }
    }
    None
}

#[cfg(test)]
mod tests;
