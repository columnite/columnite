// SPDX-License-Identifier: AGPL-3.0-only

//! Appending to a log (P1-A17, Flusher, Segments, Stopping and closing).
//!
//! Two tasks do all I/O: the flusher writes batches one at a time, the
//! segment task creates and removes segments. Everything else changes the
//! shared state in synchronous steps. `State::update` follows every change
//! and wakes whoever can go on, so no other place has to know who waits.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::future::poll_fn;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use columnite_base::id::Lsn;
use columnite_base::memory::MemoryReservation;
use columnite_sys::buf::AlignedBuf;
use columnite_sys::{Disk, Env, FileId, JoinHandle, SysError};

pub use crate::buffer::CheckpointEnd;
use crate::buffer::{Batch, Group, LogBuffer, PIECE, Placement};
pub use crate::credit::Blocked;
use crate::credit::{CHECKPOINT_BYTES, Credit, Space, Ticket, charge, headroom};
use crate::error::WalError;
use crate::files::{create_segment, failed, path, remove_segments};
use crate::open::{Config, Segments, close_all, io_memory, write_batch};
use crate::record::RecordHeader;
use crate::scan::LogError;
use crate::segment::{Geometry, LogId};

/// How far the log is closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Phase {
    Open,
    /// Nothing can be appended any more.
    Closing,
    /// The flusher has ended, after [`Wal::close`] or an error: nothing
    /// becomes durable any more.
    Flushed,
    /// The files are closed.
    Closed,
}

struct State {
    geometry: Geometry,
    buffer: LogBuffer,
    credit: Credit,
    segments: Segments,
    /// The first group of every [`UndoSpace`] that has one, with its number.
    firsts: BTreeSet<(Lsn, u64)>,
    next_space: u64,
    /// For the transfers, and for the records up to the highest need so far.
    memory: MemoryReservation,
    /// Why the log stopped.
    error: Option<WalError>,
    phase: Phase,
    /// Segments below this number are to be removed.
    remove_to: u64,
    /// Waiters for a durable position, by that position.
    durable: BTreeMap<(Lsn, u64), Waker>,
    next_waiter: u64,
    /// The last checkpoint record that became durable.
    checkpoint: Option<CheckpointEnd>,
    /// A call of [`Wal::checkpoint`] is under way.
    checkpointing: bool,
    flusher: Option<Waker>,
    segment_task: Option<Waker>,
    /// Waiters for a removal.
    removal: Vec<Waker>,
    /// Waiters for [`State::space_short`].
    space: Vec<Waker>,
    /// Wait for the end of the log.
    ended: Vec<Waker>,
    /// The waiters of [`Wal::watch`], each with the position it waits for
    /// and whether the disk was full when it began; one per task.
    watch: Vec<(Lsn, bool, Waker)>,
    /// Waiters for a [`Wal::close`] under way.
    closers: Vec<Waker>,
    /// To be woken when the borrow ends.
    wake: Vec<Waker>,
}

impl State {
    /// The last segment that exists.
    fn ready(&self) -> u64 {
        self.segments.last_key_value().map_or(0, |(&n, _)| n)
    }

    fn oldest(&self) -> u64 {
        self.segments.first_key_value().map_or(0, |(&n, _)| n)
    }

    /// Why nothing can be appended, if so.
    fn refusal(&self) -> Option<WalError> {
        let closing = (self.phase > Phase::Open).then_some(WalError::Closed);
        self.error.clone().or(closing)
    }

    fn check(&self) -> Result<(), WalError> {
        self.refusal().map_or(Ok(()), Err)
    }

    fn wants_segment(&self) -> bool {
        let cut_end = self.buffer.cut_end();
        self.credit.wants_segment(cut_end, self.ready())
    }

    fn wants_removal(&self) -> bool {
        self.oldest() < self.remove_to
    }

    /// Where the first change of an open transaction is, else `cut_end`.
    fn undo_from(&self, cut_end: Lsn) -> Lsn {
        self.firsts.first().map_or(cut_end, |&(first, _)| first)
    }

    fn space_short(&self) -> bool {
        let cut_end = self.buffer.cut_end();
        let first = self.undo_from(cut_end);
        self.credit
            .space_short(cut_end, first, self.oldest(), self.ready())
    }

    /// Decides requests and finds out who can go on. To be called after
    /// every change.
    fn update(&mut self) {
        let ending = self.refusal();
        if let Some(error) = &ending {
            self.wake.extend(self.credit.refuse_all(error));
        } else {
            let cut_end = self.buffer.cut_end();
            let first = self.undo_from(cut_end);
            let space = Space {
                headroom: headroom(self.geometry, cut_end, self.ready()),
                undurable: self.buffer.undurable(),
                pinned: !self.firsts.is_empty()
                    && !self
                        .credit
                        .can_free(cut_end, first, self.oldest(), self.ready()),
            };
            let memory = &mut self.memory;
            // The I/O buffer and the two record buffers, reserved at open.
            let fixed = io_memory(self.geometry) + 2 * self.buffer.fixed();
            let mut reserve = |bytes: u64| {
                let bytes = usize::try_from(bytes).unwrap_or(usize::MAX);
                let needed = bytes.saturating_add(fixed);
                memory.try_grow(needed.saturating_sub(memory.size()))
            };
            self.wake.extend(self.credit.settle(space, &mut reserve));
        }
        let ending = ending.is_some();
        if ending || self.buffer.can_cut() {
            self.wake.extend(self.flusher.take());
        }
        if ending || self.wants_segment() || self.wants_removal() {
            self.wake.extend(self.segment_task.take());
        }
        let durable = self.buffer.durable();
        if self.error.is_some() || self.phase >= Phase::Flushed {
            self.wake
                .extend(std::mem::take(&mut self.durable).into_values());
        } else {
            let later = self.durable.split_off(&(durable, u64::MAX));
            let reached = std::mem::replace(&mut self.durable, later);
            self.wake.extend(reached.into_values());
        }
        if ending || !self.wants_removal() {
            self.wake.append(&mut self.removal);
        }
        if ending {
            self.wake.append(&mut self.ended);
        }
        if ending || self.space_short() {
            self.wake.append(&mut self.space);
            self.wake.extend(self.watch.drain(..).map(|(_, _, w)| w));
        }
        let (position, wake) = (self.buffer.position(), &mut self.wake);
        let full = self.credit.is_full();
        self.watch.retain(|(at, was_full, waker)| {
            let reached = position >= *at || *was_full && !full;
            if reached {
                wake.push(waker.clone());
            }
            !reached
        });
    }

    /// Keeps the first error; the log does nothing more.
    fn stop(&mut self, error: WalError) {
        self.error.get_or_insert(error);
    }
}

struct Inner<E: Env> {
    env: E,
    config: Config,
    state: RefCell<State>,
    tasks: RefCell<Vec<JoinHandle<()>>>,
}

/// An open log. Clones are handles of the same log.
///
/// It must be closed with [`Wal::close`] before it is opened again: until
/// then its tasks run, also when the last handle is gone.
pub struct Wal<E: Env>(Rc<Inner<E>>);

impl<E: Env> Clone for Wal<E> {
    fn clone(&self) -> Self {
        Self(Rc::clone(&self.0))
    }
}

impl<E: Env> Wal<E> {
    /// Looks at the state or changes it in one step. Wakes others only after
    /// the borrow has ended, because a waker may run anything.
    fn with<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        let (result, wake) = {
            let mut state = self.0.state.borrow_mut();
            let result = f(&mut state);
            (result, std::mem::take(&mut state.wake))
        };
        wake.into_iter().for_each(Waker::wake);
        result
    }

    /// Changes the state and lets everyone go on who now can.
    fn change<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        self.with(|state| {
            let result = f(state);
            state.update();
            result
        })
    }

    /// Asks for space for an operation's records, before it changes
    /// anything. Requests are served in order.
    ///
    /// Nobody may wait for anything that another operation must do while
    /// holding credit, above all not for more credit.
    ///
    /// # Arguments
    /// * `max_bytes` - the most that the records take: the sum of
    ///   [`RecordHeader::record_len`].
    ///
    /// # Errors
    /// [`WalError::TooLarge`], [`WalError::DiskFull`],
    /// [`WalError::OutOfMemory`]; [`WalError::Stopped`] or
    /// [`WalError::Closed`] if nothing can be appended any more.
    pub async fn credit(&self, max_bytes: usize) -> Result<WalCredit<E>, WalError> {
        let ticket = self.change(|state| {
            state.check()?;
            state.credit.request(max_bytes, 0)
        })?;
        let charge = Request::new(self, ticket).await?;
        Ok(WalCredit {
            wal: self.clone(),
            charge,
            max_bytes,
            undo: None,
            taken: None,
        })
    }

    /// Which log it is.
    pub(crate) fn log(&self) -> LogId {
        self.0.config.log
    }

    pub(crate) fn env(&self) -> &E {
        &self.0.env
    }

    /// The open file of a segment.
    pub(crate) fn segment_file(&self, number: u64) -> Result<FileId, WalError> {
        let file = self.with(|state| state.segments.get(&number).copied().flatten());
        file.ok_or(WalError::Corrupt(LogError::MissingSegment(number)))
    }

    /// The log space of a transaction, for its undo and its commit.
    ///
    /// # Arguments
    /// * `first` - the start of its first group, if recovery has found it.
    pub fn undo_space(&self, first: Option<Lsn>) -> UndoSpace<E> {
        let number = self.with(|state| {
            state.next_space += 1;
            state
                .firsts
                .extend(first.map(|first| (first, state.next_space)));
            state.next_space
        });
        UndoSpace(Rc::new(Reservation {
            wal: self.clone(),
            number,
            held: Cell::new(0),
            taken: Cell::new(0),
            first: Cell::new(first),
            recovered: first.is_some(),
            open: Cell::new(true),
        }))
    }

    /// Where undo may have to read from: the first group of all that have an
    /// [`UndoSpace`], or `redo` if that is less.
    pub fn undo_from(&self, redo: Lsn) -> Lsn {
        let first = self.with(|state| state.firsts.first().map(|&(first, _)| first));
        first.map_or(redo, |first| first.min(redo))
    }

    /// What of open transactions is in the way on a full disk, if no
    /// checkpoint can help and the end of one of them can. To be asked when a
    /// request was refused with [`WalError::DiskFull`].
    #[must_use]
    pub fn blocked(&self) -> Option<Blocked> {
        self.with(|state| {
            let &(first, _) = state.firsts.first()?;
            let cut_end = state.buffer.cut_end();
            let (oldest, ready) = (state.oldest(), state.ready());
            state.credit.blocked(cut_end, first, oldest, ready)
        })
    }

    /// Starts an atomic group of records. There must be no `.await` between
    /// this and [`WalGroup::finish`].
    ///
    /// # Errors
    /// [`WalError::Stopped`] or [`WalError::Closed`]; nothing has changed.
    ///
    /// # Panics
    /// If the credit is of another log (rule C4, review 5B).
    pub fn begin(&self, credit: WalCredit<E>) -> Result<WalGroup<E>, WalError> {
        assert!(
            Rc::ptr_eq(&self.0, &credit.wal.0),
            "a credit of another log"
        );
        self.with(|state| state.check())?;
        Ok(WalGroup {
            group: Group::sized(credit.max_bytes),
            credit,
        })
    }

    /// Tells whether groups can still be appended.
    ///
    /// # Errors
    /// [`WalError::Stopped`] or [`WalError::Closed`] if not.
    pub fn check(&self) -> Result<(), WalError> {
        self.with(|state| state.check())
    }

    /// Waits until everything below `lsn` is durable.
    ///
    /// # Errors
    /// [`WalError::Stopped`] or [`WalError::Closed`] if it never will be, as
    /// far as this process knows: after a restart the records may be found.
    ///
    /// # Panics
    /// If nothing was placed there yet.
    pub async fn wait_durable(&self, lsn: Lsn) -> Result<(), WalError> {
        let waiter = DurableWaiter {
            wal: self,
            key: self.with(|state| {
                assert!(
                    lsn <= state.buffer.cut_end(),
                    "{lsn:?} is not in the WAL yet"
                );
                state.next_waiter += 1;
                (lsn, state.next_waiter)
            }),
        };
        poll_fn(|cx| waiter.poll(cx)).await
    }

    /// Everything below this position is durable.
    pub fn durable(&self) -> Lsn {
        self.with(|state| state.buffer.durable())
    }

    /// Position of the next group. A checkpoint that starts now takes it as
    /// its redo LSN.
    ///
    /// Whether a group needs full page images depends on the redo LSN. Who
    /// decides that must finish the group before anybody can call this.
    pub fn insert_position(&self) -> Lsn {
        self.with(|state| state.buffer.position())
    }

    /// Normal end of the last group appended, or of the log when it was
    /// opened. Unlike [`Wal::insert_position`], the padding of a batch does
    /// not move it, so it tells whether anything was appended after a
    /// checkpoint record (review 6A).
    pub fn last_group_end(&self) -> Lsn {
        self.with(|state| state.buffer.placed())
    }

    /// Appends a checkpoint record and waits until it is durable.
    ///
    /// # Arguments
    /// * `body` - makes the record's contents, at most
    ///   [`crate::record::MAX_CHECKPOINT`] bytes, at the moment at which the
    ///   record gets its position.
    ///
    /// # Returns
    /// Where the record ended, for the manifest.
    ///
    /// # Errors
    /// [`WalError::DiskFull`] if even the reserve is used up, and those of
    /// [`Wal::credit`].
    ///
    /// # Panics
    /// If another call is under way.
    pub async fn checkpoint(
        &self,
        body: impl FnOnce() -> Vec<u8>,
    ) -> Result<CheckpointEnd, WalError> {
        let ticket = self.change(|state| {
            state.check()?;
            assert!(!state.checkpointing, "two checkpoints at a time");
            state.checkpointing = true;
            Ok(state.credit.request_checkpoint())
        })?;
        let _running = Checkpointing(self);
        let charge = Request::new(self, ticket).await?;
        let credit = WalCredit {
            wal: self.clone(),
            charge,
            max_bytes: CHECKPOINT_BYTES,
            undo: None,
            taken: None,
        };
        // The log may have stopped since the grant.
        self.with(|state| state.check())?;
        let group = Group::checkpoint(&body())?;
        let end = credit.place(group).end();
        self.wait_durable(end).await?;
        let found = self.with(|state| state.checkpoint);
        match found.filter(|c| c.end == end) {
            Some(checkpoint) => Ok(checkpoint),
            None => panic!("the checkpoint record at {end:?} was not reported"),
        }
    }

    /// Removes the segments wholly below `lsn`, after no manifest needs them
    /// any more. The last existing segment always stays. Dropping the future
    /// does not stop the removal.
    ///
    /// # Errors
    /// [`WalError::Stopped`] or [`WalError::Closed`].
    pub async fn remove_below(&self, lsn: Lsn) -> Result<(), WalError> {
        self.change(|state| {
            state.check()?;
            // Never the segments that are being written, nor the last one:
            // the log may go on in a segment that does not exist yet.
            let lsn = lsn.min(state.buffer.durable());
            let number = state.geometry.locate(lsn).0.min(state.ready());
            state.remove_to = state.remove_to.max(number);
            Ok(())
        })?;
        self.wait_until(|state| !state.wants_removal(), |state| &mut state.removal)
            .await
    }

    /// Waits until a checkpoint should be taken to free space: the disk is
    /// full, and there are segments that a checkpoint makes unnecessary.
    ///
    /// # Errors
    /// [`WalError::Stopped`] or [`WalError::Closed`].
    pub async fn space_short(&self) -> Result<(), WalError> {
        self.wait_until(State::space_short, |state| &mut state.space)
            .await
    }

    /// Waits until the log is short of space, as [`Wal::space_short`], its
    /// insert position has reached `at`, or the disk is no longer full if it
    /// was when this began ([`Wal::is_full`], review 6B). Several tasks may
    /// wait at once (review 3B).
    ///
    /// # Errors
    /// [`WalError::Stopped`] or [`WalError::Closed`].
    pub async fn watch(&self, at: Lsn) -> Result<(), WalError> {
        let was_full = self.is_full();
        poll_fn(|cx| {
            self.with(|state| {
                let cleared = was_full && !state.credit.is_full();
                if cleared || state.space_short() || state.buffer.position() >= at {
                    return Poll::Ready(Ok(()));
                }
                if let Some(error) = state.refusal() {
                    return Poll::Ready(Err(error));
                }
                let waker = cx.waker();
                match state.watch.iter_mut().find(|(_, _, w)| w.will_wake(waker)) {
                    Some(entry) => *entry = (at, was_full, waker.clone()),
                    None => state.watch.push((at, was_full, waker.clone())),
                }
                Poll::Pending
            })
        })
        .await
    }

    /// `true` if the log is short of space now, see [`Wal::space_short`].
    pub fn is_space_short(&self) -> bool {
        self.with(|state| state.space_short())
    }

    /// `true` while the last attempt to create a segment found the disk full.
    /// Checkpoints that free no space should wait then: they would use the
    /// reserve that pays for those that do (P1-A17).
    pub fn is_full(&self) -> bool {
        self.with(|state| state.credit.is_full())
    }

    /// Waits until nothing can be appended any more. It is for a task that
    /// lives as long as the log: what a dropped wait leaves stays until then.
    ///
    /// # Returns
    /// [`WalError::Stopped`] or [`WalError::Closed`].
    pub async fn ended(&self) -> WalError {
        poll_fn(|cx| {
            self.with(|state| {
                if let Some(error) = state.refusal() {
                    return Poll::Ready(error);
                }
                enlist(&mut state.ended, cx);
                Poll::Pending
            })
        })
        .await
    }

    /// Waits in `list`, which [`State::update`] wakes when `done` is true.
    async fn wait_until(
        &self,
        done: impl Fn(&State) -> bool,
        list: impl Fn(&mut State) -> &mut Vec<Waker>,
    ) -> Result<(), WalError> {
        poll_fn(|cx| {
            self.with(|state| {
                if done(state) {
                    return Poll::Ready(Ok(()));
                }
                if let Some(error) = state.refusal() {
                    return Poll::Ready(Err(error));
                }
                enlist(list(state), cx);
                Poll::Pending
            })
        })
        .await
    }

    /// Stops the log because the database cannot go on, for example after an
    /// error of the page file. Nothing more is written or acknowledged; only a
    /// creation or removal of segments that has begun is finished. Only the
    /// first error counts.
    pub fn stop(&self, operation: &'static str, file: &str, cause: SysError) {
        self.change(|state| state.stop(failed(operation, file)(cause)));
    }

    /// Writes what was appended, unless the log has stopped, ends the tasks
    /// and closes the files. Must be awaited to the end. Only afterwards may
    /// the log be opened again, also after an error.
    ///
    /// # Errors
    /// Why the log stopped. The files are closed nevertheless.
    pub async fn close(&self) -> Result<(), WalError> {
        self.change(|state| state.phase = state.phase.max(Phase::Closing));
        let tasks = std::mem::take(&mut *self.0.tasks.borrow_mut());
        if tasks.is_empty() {
            // Another call is at it.
            poll_fn(|cx| {
                self.with(|state| {
                    if state.phase == Phase::Closed {
                        return Poll::Ready(());
                    }
                    enlist(&mut state.closers, cx);
                    Poll::Pending
                })
            })
            .await;
        } else {
            for task in tasks {
                task.await;
            }
            let mut segments = self.with(|state| std::mem::take(&mut state.segments));
            close_all(self.0.env.disk(), &mut segments).await;
            self.with(|state| {
                state.phase = Phase::Closed;
                state.buffer.release();
                state.memory.shrink(state.memory.size());
                state.wake.append(&mut state.closers);
            });
        }
        self.with(|state| state.error.clone().map_or(Ok(()), Err))
    }

    /// The open file of a segment, if I/O may still be started.
    fn file(&self, number: u64) -> Result<FileId, WalError> {
        self.with(|state| {
            if let Some(error) = &state.error {
                return Err(error.clone());
            }
            match state.segments.get(&number) {
                Some(Some(file)) => Ok(*file),
                // Credit is granted only for segments that exist.
                _ => panic!("WAL segment {number} is not open"),
            }
        })
    }

    /// The next batch, or `None` when the flusher is to end.
    fn poll_batch(&self, cx: &Context<'_>) -> Poll<Option<Batch>> {
        self.with(|state| {
            if state.error.is_some() {
                return Poll::Ready(None);
            }
            if let Some(batch) = state.buffer.cut() {
                return Poll::Ready(Some(batch));
            }
            if state.phase > Phase::Open {
                return Poll::Ready(None);
            }
            state.flusher = Some(cx.waker().clone());
            Poll::Pending
        })
    }

    async fn flush(self) {
        let disk = self.0.env.disk();
        let mut io = AlignedBuf::zeroed(PIECE);
        while let Some(mut batch) = poll_fn(|cx| self.poll_batch(cx)).await {
            let file = |number| self.file(number);
            let written = write_batch(disk, &mut batch, &file, &mut io).await;
            self.change(|state| match written {
                // After a stop nothing more is acknowledged, even if it is
                // durable.
                Ok(()) if state.error.is_none() => {
                    let checkpoints = state.buffer.complete(batch);
                    state.checkpoint = checkpoints.last().copied().or(state.checkpoint);
                }
                Ok(()) => {}
                Err(error) => state.stop(error),
            });
        }
        self.change(|state| state.phase = Phase::Flushed);
    }

    fn poll_segment_work(&self, cx: &Context<'_>) -> Poll<Option<Work>> {
        self.with(|state| {
            if state.refusal().is_some() {
                Poll::Ready(None)
            } else if state.wants_removal() {
                let below = state.segments.range_mut(..state.remove_to);
                Poll::Ready(Some(Work::Remove(
                    below.map(|(&n, file)| (n, file.take())).collect(),
                )))
            } else if state.wants_segment() {
                Poll::Ready(Some(Work::Create(state.ready() + 1)))
            } else {
                state.segment_task = Some(cx.waker().clone());
                Poll::Pending
            }
        })
    }

    async fn manage_segments(self) {
        let disk = self.0.env.disk();
        while let Some(work) = poll_fn(|cx| self.poll_segment_work(cx)).await {
            match work {
                Work::Create(number) => {
                    let created = create_segment(disk, &self.0.config.log, number).await;
                    self.change(|state| match created {
                        Ok(file) => {
                            state.segments.insert(number, Some(file));
                            state.credit.segment_created();
                        }
                        Err(WalError::DiskFull) => state.credit.creation_failed(),
                        Err(error) => state.stop(error),
                    });
                }
                Work::Remove(old) => {
                    let removed = remove(disk, &old).await;
                    self.change(|state| match removed {
                        Ok(()) => {
                            for (number, _) in old {
                                state.segments.remove(&number);
                            }
                            state.credit.space_freed();
                        }
                        Err(error) => state.stop(error),
                    });
                }
            }
        }
    }
}

impl<E: Env + Clone + 'static> Wal<E> {
    /// Starts the two tasks on a log that was opened.
    pub(crate) fn spawn(
        env: &E,
        config: &Config,
        segments: Segments,
        buffer: LogBuffer,
        memory: MemoryReservation,
    ) -> Self {
        let geometry = config.log.geometry;
        let wal = Self(Rc::new(Inner {
            env: env.clone(),
            config: config.clone(),
            state: RefCell::new(State {
                geometry,
                buffer,
                credit: Credit::new(geometry, config.buffer_limit),
                segments,
                firsts: BTreeSet::new(),
                next_space: 0,
                memory,
                error: None,
                phase: Phase::Open,
                remove_to: 0,
                durable: BTreeMap::new(),
                next_waiter: 0,
                checkpoint: None,
                checkpointing: false,
                flusher: None,
                segment_task: None,
                removal: Vec::new(),
                space: Vec::new(),
                ended: Vec::new(),
                watch: Vec::new(),
                closers: Vec::new(),
                wake: Vec::new(),
            }),
            tasks: RefCell::default(),
        }));
        let tasks = vec![
            env.spawn(wal.clone().flush()),
            env.spawn(wal.clone().manage_segments()),
        ];
        *wal.0.tasks.borrow_mut() = tasks;
        wal
    }
}

/// Adds the task to a list of waiters, once.
fn enlist(list: &mut Vec<Waker>, cx: &Context<'_>) {
    if !list.iter().any(|w| w.will_wake(cx.waker())) {
        list.push(cx.waker().clone());
    }
}

/// What the segment task does next.
enum Work {
    Create(u64),
    /// Numbers, ascending, with the files that are open.
    Remove(Vec<(u64, Option<FileId>)>),
}

/// Closes and removes segments. Every file is closed, also after an error:
/// nobody else knows them any more.
async fn remove<D: Disk>(disk: &D, old: &[(u64, Option<FileId>)]) -> Result<(), WalError> {
    let mut outcome = Ok(());
    for &(number, file) in old {
        if let Some(file) = file {
            let closed = disk.close(file).await;
            outcome = outcome.and(closed.map_err(failed("close", &path(number))));
        }
    }
    outcome?;
    let numbers: Vec<u64> = old.iter().map(|&(number, _)| number).collect();
    remove_segments(disk, &numbers).await
}

/// Waits for the outcome of a request; withdraws it when dropped before.
struct Request<'a, E: Env> {
    wal: &'a Wal<E>,
    ticket: Option<Ticket>,
    /// What a grant reserves, and what it takes out of a reservation.
    undo: u64,
    own: u64,
}

impl<'a, E: Env> Request<'a, E> {
    const fn new(wal: &'a Wal<E>, ticket: Ticket) -> Self {
        Self {
            wal,
            ticket: Some(ticket),
            undo: 0,
            own: 0,
        }
    }
}

impl<E: Env> Future for Request<'_, E> {
    type Output = Result<u64, WalError>;

    fn poll(mut self: std::pin::Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let Some(ticket) = self.ticket else {
            panic!("the request was decided before");
        };
        let poll = self.wal.with(|state| state.credit.poll(ticket, cx.waker()));
        if poll.is_ready() {
            self.ticket = None;
        }
        poll
    }
}

impl<E: Env> Drop for Request<'_, E> {
    fn drop(&mut self) {
        if let Some(ticket) = self.ticket {
            self.wal.change(|state| {
                if state.credit.cancel(ticket) {
                    state.credit.unhold(self.undo);
                    state.credit.hold(self.own);
                }
            });
        }
    }
}

struct DurableWaiter<'a, E: Env> {
    wal: &'a Wal<E>,
    key: (Lsn, u64),
}

impl<E: Env> DurableWaiter<'_, E> {
    fn poll(&self, cx: &Context<'_>) -> Poll<Result<(), WalError>> {
        self.wal.with(|state| {
            if self.key.0 <= state.buffer.durable() {
                return Poll::Ready(Ok(()));
            }
            if let Some(error) = &state.error {
                return Poll::Ready(Err(error.clone()));
            }
            if state.phase >= Phase::Flushed {
                return Poll::Ready(Err(WalError::Closed));
            }
            state.durable.insert(self.key, cx.waker().clone());
            Poll::Pending
        })
    }
}

impl<E: Env> Drop for DurableWaiter<'_, E> {
    fn drop(&mut self) {
        self.wal.with(|state| state.durable.remove(&self.key));
    }
}

/// Ends a call of [`Wal::checkpoint`], also one that is dropped.
struct Checkpointing<'a, E: Env>(&'a Wal<E>);

impl<E: Env> Drop for Checkpointing<'_, E> {
    fn drop(&mut self) {
        self.0.with(|state| state.checkpointing = false);
    }
}

/// What a step that reverses a change may need in the log: the most that
/// [`UndoSpace::credit`] can be asked to reserve for it.
///
/// # Arguments
/// * `bytes` - the most that its records take.
#[must_use]
pub const fn undo_need(bytes: usize) -> u64 {
    charge(bytes)
}

/// The log space that a transaction has reserved, and the start of its first
/// group, from which on the log is kept for it.
///
/// Dropping it gives up both. That has to happen in the step in which the
/// commit is placed or the last change is reversed, not before.
#[must_use = "dropping it gives up the space"]
pub struct UndoSpace<E: Env>(Rc<Reservation<E>>);

struct Reservation<E: Env> {
    wal: Wal<E>,
    number: u64,
    /// Without what a [`Taken`] has.
    held: Cell<u64>,
    /// What those have taken that still exist. A commit can wait while the
    /// transaction fails and undo begins.
    taken: Cell<u64>,
    first: Cell<Option<Lsn>>,
    /// It is of a transaction that recovery has found: what that had reserved
    /// is not known.
    recovered: bool,
    /// The handle exists.
    open: Cell<bool>,
}

impl<E: Env> UndoSpace<E> {
    /// Asks for space for a change, as [`Wal::credit`] does, and reserves
    /// what its undo needs. The reservation counts once the group is placed.
    ///
    /// # Arguments
    /// * `undo` - what undo will ask for these records, see
    ///   [`UndoSpace::step`].
    ///
    /// # Errors
    /// Those of [`Wal::credit`]; [`WalError::DiskFull`] also if there is no
    /// space for the undo.
    pub async fn credit(&self, max_bytes: usize, undo: u64) -> Result<WalCredit<E>, WalError> {
        let wal = &self.0.wal;
        let ticket = wal.change(|state| {
            state.check()?;
            state.credit.request(max_bytes, undo)
        })?;
        let request = Request {
            wal,
            ticket: Some(ticket),
            undo,
            own: 0,
        };
        let charge = request.await?;
        Ok(WalCredit {
            wal: wal.clone(),
            charge,
            max_bytes,
            undo: Some((Rc::clone(&self.0), undo)),
            taken: None,
        })
    }

    /// Asks for space for a step of undo or for the commit, which goes
    /// before other requests. If the reservation covers it, a full disk does
    /// not stop it.
    ///
    /// # Arguments
    /// * `reserved` - what to take out of the reservation: all that the
    ///   changes have reserved. It is used up when the group is placed, and
    ///   else returned. If recovery has found the transaction, there may be
    ///   less, and that is taken.
    ///
    /// # Errors
    /// Those of [`Wal::credit`].
    ///
    /// # Panics
    /// If that is more than the changes have reserved, or less than a group
    /// of `max_bytes` takes.
    pub async fn step(&self, max_bytes: usize, reserved: u64) -> Result<WalCredit<E>, WalError> {
        assert!(
            self.0.recovered || reserved <= self.0.held.get() + self.0.taken.get(),
            "undo asks for more than was reserved"
        );
        // Or it could be refused on a full disk.
        assert!(
            self.0.recovered || charge(max_bytes) <= reserved,
            "undo needs more than its changes have reserved"
        );
        self.ask(max_bytes, reserved).await
    }

    async fn ask(&self, max_bytes: usize, reserved: u64) -> Result<WalCredit<E>, WalError> {
        let wal = &self.0.wal;
        let own = reserved.min(self.0.held.get());
        let ticket = wal.change(|state| {
            state.check()?;
            state.credit.request_lane(max_bytes, own)
        })?;
        self.0.held.set(self.0.held.get() - own);
        self.0.taken.set(self.0.taken.get() + own);
        let taken = Taken(Rc::clone(&self.0), own);
        let request = Request {
            wal,
            ticket: Some(ticket),
            undo: 0,
            own: own.min(charge(max_bytes)),
        };
        let charge = request.await?;
        Ok(WalCredit {
            wal: wal.clone(),
            charge,
            max_bytes,
            undo: None,
            taken: Some(taken),
        })
    }

    /// [`UndoSpace::step`] for a commit record of `bytes`. Any change that is
    /// left has reserved more than that.
    ///
    /// # Errors
    /// Those of [`Wal::credit`].
    pub async fn commit(&self, bytes: usize) -> Result<WalCredit<E>, WalError> {
        self.ask(bytes, charge(bytes)).await
    }

    /// What is reserved now.
    #[must_use]
    pub fn reserved(&self) -> u64 {
        self.0.held.get()
    }

    /// Gives up both, as dropping it does. Nothing may be asked of it
    /// afterwards.
    pub fn end(&self) {
        let r = &self.0;
        r.open.set(false);
        r.wal.change(|state| {
            state.credit.unhold(r.held.take());
            if let Some(first) = r.first.take() {
                state.firsts.remove(&(first, r.number));
            }
        });
    }
}

impl<E: Env> Drop for UndoSpace<E> {
    fn drop(&mut self) {
        self.end();
    }
}

/// A part of a reservation that a request has taken. While it exists the
/// credit counts it as held, except for what a grant has turned into its
/// charge. Dropping it puts it back.
struct Taken<E: Env>(Rc<Reservation<E>>, u64);

impl<E: Env> Taken<E> {
    /// Nothing of it is put back any more.
    fn use_up(&mut self) -> u64 {
        let own = std::mem::take(&mut self.1);
        self.0.taken.set(self.0.taken.get() - own);
        own
    }
}

impl<E: Env> Drop for Taken<E> {
    fn drop(&mut self) {
        let own = self.use_up();
        let r = &self.0;
        if r.open.get() {
            r.held.set(r.held.get() + own);
        } else if own > 0 {
            r.wal.change(|state| state.credit.unhold(own));
        }
    }
}

/// Space for the records of one group. Dropping it returns the space.
#[must_use = "dropping credit returns the space"]
pub struct WalCredit<E: Env> {
    wal: Wal<E>,
    charge: u64,
    max_bytes: usize,
    /// What is reserved for the undo of these records.
    undo: Option<(Rc<Reservation<E>>, u64)>,
    /// What these records use of a reservation.
    taken: Option<Taken<E>>,
}

impl<E: Env> WalCredit<E> {
    /// Takes the credit for one group out of that for several, which are all
    /// placed in one step. What the whole has taken of a reservation is used
    /// up from now on, and its log space stays granted until it is dropped.
    ///
    /// # Arguments
    /// * `bytes` - the most that the records of the group take.
    ///
    /// # Panics
    /// If that is more than is left, or this is the credit of a change that
    /// reserves space for its undo.
    pub fn part(&mut self, bytes: usize) -> Self {
        assert!(self.undo.is_none(), "a change in parts");
        let rest = self.max_bytes.checked_sub(bytes);
        assert!(rest.is_some(), "more than the credit has");
        self.max_bytes = rest.unwrap_or(0);
        self.spend();
        Self {
            wal: self.wal.clone(),
            charge: 0,
            max_bytes: bytes,
            undo: None,
            taken: None,
        }
    }

    /// Uses up what was taken of a reservation.
    fn spend(&mut self) {
        if let Some(taken) = &mut self.taken {
            // The grant took no more than the charge.
            let rest = taken.use_up().saturating_sub(self.charge);
            self.wal.with(|state| state.credit.unhold(rest));
        }
    }

    /// Gives a group its place in the log; the space is returned after that.
    ///
    /// # Panics
    /// If the [`UndoSpace`] is gone for which this reserves.
    fn place(mut self, group: Group) -> Placed {
        if let Some((r, _)) = &self.undo {
            assert!(r.open.get(), "a change of a transaction that has ended");
        }
        let placed = Placed(self.wal.with(|state| {
            let ends = state.buffer.place(group);
            state.buffer.check_fixed();
            ends
        }));
        if let Some((r, undo)) = self.undo.take() {
            r.held.set(r.held.get() + undo);
            if r.first.get().is_none() {
                let first = placed.start();
                r.first.set(Some(first));
                self.wal
                    .with(|state| state.firsts.insert((first, r.number)));
            }
        }
        self.spend();
        placed
    }
}

impl<E: Env> Drop for WalCredit<E> {
    fn drop(&mut self) {
        let undo = self.undo.take().map_or(0, |(_, undo)| undo);
        let own = self.taken.as_ref().map_or(0, |taken| taken.1);
        self.wal.change(|state| {
            state.credit.release(self.charge);
            state.credit.unhold(undo);
            state.credit.hold(own.min(self.charge));
        });
    }
}

/// An atomic group of records that is being built. Dropping it leaves no
/// trace in the log.
pub struct WalGroup<E: Env> {
    group: Group,
    credit: WalCredit<E>,
}

impl<E: Env> WalGroup<E> {
    /// Adds a record.
    ///
    /// # Arguments
    /// * `header` - its fields; `group_end` is ignored.
    ///
    /// # Returns
    /// The record's index in the group, for [`Placed::end_of`].
    ///
    /// # Errors
    /// [`WalError::RecordTooLong`], [`WalError::InvalidRecord`] or
    /// [`WalError::ReservedManager`]; the group is unchanged.
    ///
    /// # Panics
    /// If the records exceed the credit: the caller has changed pages for
    /// which there may be no log space.
    pub fn append(&mut self, header: &RecordHeader, body: &[u8]) -> Result<usize, WalError> {
        self.group.append(header, body)
    }

    /// Puts the group into the log. It becomes durable without further
    /// calls; [`Wal::wait_durable`] waits for that.
    ///
    /// # Panics
    /// If the group has no records.
    pub fn finish(self) -> Placed {
        self.credit.place(self.group)
    }
}

/// Where the records of a group are in the log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placed(Placement);

impl Placed {
    /// The end of the record with this index, the `page_lsn` of the page it
    /// describes.
    ///
    /// # Panics
    /// If the group has no such record.
    #[must_use]
    pub fn end_of(&self, index: usize) -> Lsn {
        self.0.ends[index]
    }

    /// The start of the record with this index, by which undo finds it.
    ///
    /// # Panics
    /// If the group has no such record.
    #[must_use]
    pub fn start_of(&self, index: usize) -> Lsn {
        self.0.starts[index]
    }

    /// The start of the group, where a reader can begin.
    #[must_use]
    pub fn start(&self) -> Lsn {
        self.0.starts[0]
    }

    /// The end of the group.
    #[must_use]
    pub fn end(&self) -> Lsn {
        self.0.ends[self.0.ends.len() - 1]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::open::{Opening, create};
    use crate::record::{MAX_CHECKPOINT, Record};
    use crate::scan::Anchor;
    use crate::segment::DIRECTORY as DIR;
    use crate::testlog::{LOG, SMALL};
    use columnite_base::memory::{Limit, MemoryBudget};
    use columnite_sys::rng::Rng;
    use columnite_sys::sim::{DiskFaults, SimConfig, SimEnv};
    use std::time::Duration;

    const HEADER: RecordHeader = RecordHeader {
        rm: 9,
        kind: 1,
        ..RecordHeader::OPEN
    };
    const LIMIT: u64 = 64 << 10;

    fn config(budget: usize) -> Config {
        Config {
            log: LOG,
            buffer_limit: LIMIT,
            budget: MemoryBudget::root("wal", Limit::Bytes(budget)),
        }
    }

    fn new_env(seed: u64) -> SimEnv {
        let env = SimEnv::new(seed, SimConfig::default());
        run(&env, |e| async move {
            e.disk().create_dir(DIR).await.unwrap();
            e.disk().sync_dir("").await.unwrap();
            create(&e, &LOG, &MemoryBudget::root("wal", Limit::Unlimited))
                .await
                .unwrap();
        });
        env
    }

    fn run<F: Future<Output = T> + 'static, T: 'static>(
        env: &SimEnv,
        f: impl FnOnce(SimEnv) -> F,
    ) -> T {
        env.block_on(f(env.clone())).unwrap()
    }

    fn new_log() -> Anchor {
        Anchor::new_log(SMALL.segment_start(1).unwrap())
    }

    /// Opens the log; also returns the groups found, by their first word.
    async fn open(
        e: &SimEnv,
        anchor: Anchor,
        keep: Lsn,
    ) -> Result<(Wal<SimEnv>, Vec<u64>), WalError> {
        let mut found = Vec::new();
        let mut visit = |r: &Record<'_>| {
            if r.header().rm == 9 && r.header().group_end {
                found.push(u64::from_le_bytes(r.body()[..8].try_into().unwrap()));
            }
        };
        let opening = Opening::start(e.clone(), config(1 << 30), anchor, keep, &mut visit).await?;
        Ok((opening.into_wal(), found))
    }

    async fn open_new(e: &SimEnv) -> Wal<SimEnv> {
        open(e, new_log(), new_log().redo).await.unwrap().0
    }

    /// Appends a group of one record with `len` bytes of contents.
    async fn append(wal: &Wal<SimEnv>, id: u64, len: usize) -> Result<Lsn, WalError> {
        let credit = wal.credit(HEADER.record_len(len).unwrap()).await?;
        let mut group = wal.begin(credit)?;
        let mut body = vec![0; len];
        body[..8].copy_from_slice(&id.to_le_bytes());
        assert_eq!(group.append(&HEADER, &body)?, 0);
        let placed = group.finish();
        assert_eq!(placed.end_of(0), placed.end());
        assert_eq!(placed.start_of(0), placed.start());
        Ok(placed.end())
    }

    fn poll_once<F: Future + Unpin>(f: &mut F) -> Poll<F::Output> {
        std::pin::Pin::new(f).poll(&mut Context::from_waker(Waker::noop()))
    }

    #[test]
    fn what_is_acknowledged_survives_a_crash() {
        for seed in 0..60 {
            let env = new_env(seed);
            env.sim_disk().set_faults(DiskFaults {
                short_io_ppm: 100_000,
                torn_ppm: 300_000,
                ..DiskFaults::default()
            });
            let acknowledged = run(&env, |e| async move {
                let wal = open_new(&e).await;
                let acknowledged = Rc::new(RefCell::new(Vec::new()));
                for task in 0..4u64 {
                    let (wal, e2, acks) = (wal.clone(), e.clone(), Rc::clone(&acknowledged));
                    e.spawn(async move {
                        for n in 0..20 {
                            let id = task << 32 | n;
                            let len = 8 + usize::try_from(e2.below(4000)).unwrap() * 8;
                            let end = append(&wal, id, len).await.unwrap();
                            wal.wait_durable(end).await.unwrap();
                            assert!(wal.durable() >= end);
                            acks.borrow_mut().push(id);
                        }
                    });
                }
                e.sleep(Duration::from_micros(e.below(30_000))).await;
                acknowledged
            });
            env.crash();
            let acknowledged = acknowledged.take();
            run(&env, |e| async move {
                let (_, found) = open(&e, new_log(), new_log().redo).await.unwrap();
                for id in &acknowledged {
                    assert!(found.contains(id), "seed {seed}: {id:x}");
                }
                // Each task's groups are there in order, without a gap.
                for task in 0..4 {
                    let of_task = found.iter().filter(|&&id| id >> 32 == task);
                    let numbers: Vec<u64> = of_task.map(|id| id & 0xFFFF_FFFF).collect();
                    assert!(numbers.iter().copied().eq(0..numbers.len() as u64));
                }
            });
        }
    }

    #[test]
    fn close_writes_what_was_appended() {
        run(&new_env(1), |e| async move {
            let wal = open_new(&e).await;
            let waiting = {
                let end = append(&wal, 1, 5000).await.unwrap();
                let wal = wal.clone();
                e.spawn(async move { wal.wait_durable(end).await })
            };
            let other = wal.clone();
            let second = e.spawn(async move { other.close().await });
            assert_eq!(wal.close().await, Ok(()));
            assert_eq!(second.await, Ok(()));
            assert_eq!(waiting.await, Ok(()));
            assert_eq!(wal.close().await, Ok(()));
            assert_eq!(append(&wal, 2, 8).await, Err(WalError::Closed));
            assert_eq!(wal.checkpoint(Vec::new).await, Err(WalError::Closed));
            assert_eq!(wal.space_short().await, Err(WalError::Closed));
            assert_eq!(wal.remove_below(Lsn::ZERO).await, Err(WalError::Closed));
            assert_eq!(wal.wait_durable(wal.durable()).await, Ok(()));
            let (wal, found) = open(&e, new_log(), new_log().redo).await.unwrap();
            assert_eq!(found, [1]);
            assert_eq!(wal.close().await, Ok(()));
        });
    }

    #[test]
    fn close_refuses_credit_granted_before() {
        run(&new_env(2), |e| async move {
            let wal = open_new(&e).await;
            let credit = wal.credit(100).await.unwrap();
            assert_eq!(wal.close().await, Ok(()));
            assert_eq!(wal.begin(credit).err(), Some(WalError::Closed));
            assert_eq!(wal.with(|s| s.credit.outstanding()), 0);
        });
    }

    /// Every kind of waiter gets the first error.
    #[test]
    fn a_stop_reaches_everyone() {
        run(&new_env(3), |e| async move {
            let wal = open_new(&e).await;
            let first = append(&wal, 1, 8).await.unwrap();
            wal.wait_durable(first).await.unwrap();
            let held = wal.credit(60_000).await.unwrap();
            let end = append_now(&wal, held);
            let held = wal.credit(1).await;
            let mut waiters = Vec::new();
            let w = wal.clone();
            waiters.push(e.spawn(async move { w.wait_durable(end).await }));
            for bytes in [50_000, 60_000] {
                let w = wal.clone();
                waiters.push(e.spawn(async move { w.credit(bytes).await.map(drop) }));
            }
            let w = wal.clone();
            waiters.push(e.spawn(async move { w.space_short().await }));
            e.sleep(Duration::from_nanos(1)).await;
            wal.stop("write", "data", SysError::Io);
            wal.stop("write", "other", SysError::NoSpace);
            let error = failed("write", "data")(SysError::Io);
            for waiter in waiters {
                assert_eq!(waiter.await, Err(error.clone()));
            }
            if let Ok(credit) = held {
                assert_eq!(wal.begin(credit).err(), Some(error.clone()));
            }
            assert_eq!(wal.wait_durable(first).await, Ok(()));
            assert_eq!(wal.close().await, Err(error.clone()));
            assert_eq!(wal.close().await, Err(error));
            // The group may be there or not; the log is intact.
            let (_, found) = open(&e, new_log(), new_log().redo).await.unwrap();
            assert_eq!(found[0], 1);
        });
    }

    fn append_now(wal: &Wal<SimEnv>, credit: WalCredit<SimEnv>) -> Lsn {
        let mut group = wal.begin(credit).unwrap();
        group.append(&HEADER, &vec![2; 30_000]).unwrap();
        group.finish().end()
    }

    #[test]
    fn a_failed_fsync_stops_the_log() {
        run(&new_env(4), |e| async move {
            let wal = open_new(&e).await;
            let faults = DiskFaults {
                fsync_error_ppm: 1_000_000,
                ..DiskFaults::default()
            };
            // The spare segments are there by now.
            e.sleep(Duration::from_millis(50)).await;
            e.sim_disk().set_faults(faults);
            let before = wal.durable();
            let end = append(&wal, 1, 100).await.unwrap();
            let error = failed("fsync", &path(1))(SysError::Io);
            assert_eq!(wal.wait_durable(end).await, Err(error.clone()));
            assert_eq!(wal.durable(), before);
            assert_eq!(append(&wal, 2, 100).await, Err(error.clone()));
            assert_eq!(wal.close().await, Err(error));
        });
    }

    #[test]
    fn dropped_futures_return_everything() {
        run(&new_env(5), |e| async move {
            let wal = open_new(&e).await;
            e.sleep(Duration::from_millis(50)).await;
            let held = wal.credit(60_000).await.unwrap();
            // Waiting, and then granted but never polled again.
            for grant in [false, true] {
                let mut second = Box::pin(wal.credit(50_000));
                assert!(poll_once(&mut second).is_pending());
                let mut third = Box::pin(wal.credit(40_000));
                assert!(poll_once(&mut third).is_pending());
                if grant {
                    drop(held);
                    drop(second);
                    let third = third.await.unwrap();
                    drop(third);
                    break;
                }
            }
            assert_eq!(wal.with(|s| s.credit.outstanding()), 0);
            // A group that is given up leaves nothing.
            let before = wal.insert_position();
            let mut group = wal.begin(wal.credit(100).await.unwrap()).unwrap();
            group.append(&HEADER, &[1; 8]).unwrap();
            drop(group);
            assert_eq!(wal.insert_position(), before);
            assert_eq!(wal.with(|s| s.credit.outstanding()), 0);
            // Waiters for a position, and a checkpoint.
            let end = append(&wal, 1, 8).await.unwrap();
            let mut waiter = Box::pin(wal.wait_durable(end));
            assert!(poll_once(&mut waiter).is_pending());
            drop(waiter);
            assert!(wal.with(|s| s.durable.is_empty()));
            let mut checkpoint = Box::pin(wal.checkpoint(|| vec![1; 8]));
            assert!(poll_once(&mut checkpoint).is_pending());
            drop(checkpoint);
            assert!(wal.checkpoint(|| vec![2; 8]).await.is_ok());
            assert_eq!(wal.close().await, Ok(()));
        });
    }

    #[test]
    fn refused_requests_change_nothing() {
        run(&new_env(6), |e| async move {
            let wal = open_new(&e).await;
            let too_large = wal.credit(1 << 20).await.err();
            assert!(matches!(too_large, Some(WalError::TooLarge { .. })));
            let long = wal.checkpoint(|| vec![0; MAX_CHECKPOINT + 1]).await;
            assert!(matches!(long, Err(WalError::InvalidRecord(_))), "{long:?}");
            assert_eq!(wal.with(|s| s.credit.outstanding()), 0);
            // What the credit can grant is reserved when the log opens: a
            // budget that is full by then refuses nothing (broad review B2).
            wal.0.config.budget.set_limit(Limit::Bytes(1));
            let credit = wal.credit(60_000).await;
            assert!(
                credit.as_ref().err().is_none(),
                "{:?}",
                credit.as_ref().err()
            );
            drop(credit);
            wal.0.config.budget.set_limit(Limit::Bytes(1 << 30));
            assert!(append(&wal, 1, 60_000 / 2).await.is_ok());
        });
    }

    /// Redo from the last checkpoint, without the segments before it.
    #[test]
    fn checkpoints_make_segments_unnecessary() {
        run(&new_env(7), |e| async move {
            let wal = open_new(&e).await;
            for id in 0..20 {
                append(&wal, id, 30_000).await.unwrap();
            }
            let redo = wal.insert_position();
            let at = wal.clone();
            let body = move || at.insert_position().get().to_le_bytes().to_vec();
            append(&wal, 20, 8).await.unwrap();
            let c = wal.checkpoint(body).await.unwrap();
            assert!(wal.durable() >= c.end);
            wal.remove_below(redo).await.unwrap();
            let first = SMALL.locate(redo).0;
            assert!(first > 3);
            let names = e.disk().list(DIR).await.unwrap();
            assert_eq!(names[0], crate::segment::file_name(first));
            // Nothing is left to do, and never the segment in use.
            wal.remove_below(new_log().redo).await.unwrap();
            wal.remove_below(Lsn::new(u64::MAX)).await.unwrap();
            append(&wal, 21, 8).await.unwrap();
            wal.close().await.unwrap();
            let anchor = Anchor {
                undo_from: redo,
                redo,
                end: c.end,
                crc: c.crc,
            };
            let (wal, found) = open(&e, anchor, redo).await.unwrap();
            assert_eq!(found, [20, 21]);
            wal.close().await.unwrap();
        });
    }

    /// The disk fills; the database frees space with checkpoints and goes on.
    #[test]
    fn a_full_disk_recovers_through_checkpoints() {
        for seed in 0..30 {
            let env = new_env(seed);
            env.sim_disk().set_faults(DiskFaults {
                capacity: Some(6 * SMALL.segment_size() as u64),
                ..DiskFaults::default()
            });
            run(&env, |e| async move {
                let wal = open_new(&e).await;
                let checkpointer = {
                    let wal = wal.clone();
                    e.spawn(async move {
                        let mut older = new_log().redo;
                        let mut rounds = 0;
                        while wal.space_short().await.is_ok() {
                            let redo = wal.insert_position();
                            wal.checkpoint(|| vec![0; MAX_CHECKPOINT]).await.unwrap();
                            wal.remove_below(older).await.unwrap();
                            older = redo;
                            rounds += 1;
                        }
                        rounds
                    })
                };
                let mut refused = 0;
                for id in 0..150 {
                    while let Err(error) = append(&wal, id, 20_000).await {
                        assert_eq!(error, WalError::DiskFull, "seed {seed}");
                        refused += 1;
                        assert!(refused < 10_000, "seed {seed}: no progress");
                        e.sleep(Duration::from_micros(100)).await;
                    }
                }
                wal.close().await.unwrap();
                assert!(refused > 0 && checkpointer.await > 3, "seed {seed}");
            });
        }
    }

    /// A stop while a batch is on its way: the operation under way ends, no
    /// other one starts, and nothing is acknowledged.
    #[test]
    fn a_stop_during_a_write() {
        let mut reached = [false; 3];
        for seed in 0..60 {
            let env = new_env(seed);
            let started = run(&env, |e| async move {
                let wal = open_new(&e).await;
                e.sleep(Duration::from_millis(50)).await;
                let before = wal.durable();
                let first = e.sim_disk().io_count();
                let end = append(&wal, 1, 100).await.unwrap();
                e.sleep(Duration::from_nanos(e.below(400_000))).await;
                if wal.durable() > before {
                    return None;
                }
                wal.stop("write", "data", SysError::Io);
                let started = e.sim_disk().io_count() - first;
                e.sleep(Duration::from_millis(50)).await;
                let error = failed("write", "data")(SysError::Io);
                assert_eq!(wal.wait_durable(end).await, Err(error.clone()));
                assert_eq!(wal.durable(), before);
                assert_eq!(wal.close().await, Err(error));
                assert_eq!(e.sim_disk().io_count() - first, started, "seed {seed}");
                Some(usize::try_from(started).unwrap())
            });
            if let Some(started) = started {
                reached[started] = true;
            }
        }
        // Stopped during the write and during the fsync.
        assert!(reached[1] && reached[2], "{reached:?}");
    }

    /// After a removal the spare segments are created without a request.
    #[test]
    fn a_removal_leads_to_a_new_attempt() {
        run(&new_env(8), |e| async move {
            let wal = open_new(&e).await;
            for id in 0..12 {
                append(&wal, id, 30_000).await.unwrap();
            }
            e.sleep(Duration::from_millis(100)).await;
            let ready = wal.with(|s| s.ready());
            e.sim_disk().set_faults(DiskFaults {
                capacity: Some(ready * SMALL.segment_size() as u64),
                ..DiskFaults::default()
            });
            let mut id = 12;
            while !wal.with(|s| s.space_short()) {
                append(&wal, id, 30_000).await.unwrap();
                e.sleep(Duration::from_millis(5)).await;
                id += 1;
            }
            assert_eq!(wal.with(|s| s.ready()), ready);
            wal.remove_below(SMALL.segment_start(2).unwrap())
                .await
                .unwrap();
            assert_eq!(wal.with(|s| s.oldest()), 2);
            e.sleep(Duration::from_millis(50)).await;
            assert_eq!(wal.with(|s| s.ready()), ready + 1);
        });
    }

    #[test]
    fn close_closes_the_files() {
        run(&new_env(9), |e| async move {
            let wal = open_new(&e).await;
            let file = wal.file(1).unwrap();
            assert!(e.disk().len(file).await.is_ok());
            wal.close().await.unwrap();
            assert_eq!(e.disk().len(file).await, Err(SysError::BadHandle));
        });
    }

    /// One fixed run with checkpoints and removals, cut off after
    /// every single I/O. Both manifest copies must still open the log, and
    /// what was acknowledged is there.
    #[test]
    fn s4_the_log_cut_off_at_every_io() {
        #[derive(Clone)]
        struct Manifest {
            /// The newest and the older copy.
            copies: [Anchor; 2],
            placed: Vec<(u64, Lsn)>,
            acknowledged: Vec<u64>,
            done: bool,
        }
        for mode in 0..4u64 {
            let mut cut = 1;
            loop {
                let env = new_env(40);
                let shared = Rc::new(RefCell::new(Manifest {
                    copies: [new_log(); 2],
                    placed: Vec::new(),
                    acknowledged: Vec::new(),
                    done: false,
                }));
                env.sim_disk().set_faults(DiskFaults {
                    crash_after_io: Some(env.sim_disk().io_count() + cut),
                    torn_ppm: 300_000,
                    strict_dir_sync: mode & 1 == 1,
                    ..DiskFaults::default()
                });
                let m = Rc::clone(&shared);
                run(&env, |e| async move {
                    let work = async {
                        let (wal, _) = open(&e, new_log(), new_log().redo).await?;
                        for id in 0..28u64 {
                            let end = append(&wal, id, 8 + usize::try_from(id % 5).unwrap() * 7000)
                                .await?;
                            m.borrow_mut().placed.push((id, end));
                            if id % 3 == 0 {
                                wal.wait_durable(end).await?;
                                m.borrow_mut().acknowledged.push(id);
                            }
                            if id % 9 == 8 {
                                let redo = wal.insert_position();
                                let c = wal.checkpoint(|| vec![1; 5000]).await?;
                                let new = Anchor {
                                    undo_from: redo,
                                    redo,
                                    end: c.end,
                                    crc: c.crc,
                                };
                                let keep = {
                                    let m = &mut *m.borrow_mut();
                                    m.copies = [new, m.copies[0]];
                                    m.copies[1].redo
                                };
                                wal.remove_below(keep).await?;
                            }
                        }
                        wal.close().await
                    };
                    match work.await {
                        Ok(()) => m.borrow_mut().done = true,
                        Err(WalError::Stopped { .. }) => {}
                        Err(e) => panic!("{e}"),
                    }
                });
                let before = env.sim_disk().has_crashed();
                if mode & 2 == 0 {
                    env.crash();
                } else {
                    env.kill();
                }
                env.sim_disk().set_faults(DiskFaults::default());
                let m = shared.borrow().clone();
                // An opening from the newer copy must leave what the older one
                // needs, and the other way round.
                for which in if cut % 2 == 0 { [0, 1] } else { [1, 0] } {
                    let anchor = m.copies[which];
                    let keep = m.copies[1].redo;
                    let m = m.clone();
                    run(&env, move |e| async move {
                        let (wal, found) = open(&e, anchor, keep)
                            .await
                            .unwrap_or_else(|e| panic!("mode {mode} cut {cut} copy {which}: {e}"));
                        let end_of = |id: &u64| m.placed.iter().find(|p| p.0 == *id).map(|p| p.1);
                        for id in &m.acknowledged {
                            let needed = end_of(id).unwrap() > anchor.redo;
                            assert!(!needed || found.contains(id), "cut {cut}: {id}");
                        }
                        let names = e.disk().list(DIR).await.unwrap();
                        assert!(
                            names
                                .iter()
                                .all(|n| crate::segment::parse_file_name(n).is_some()),
                            "{names:?}"
                        );
                        wal.close().await.unwrap();
                    });
                }
                if m.done && !before {
                    break;
                }
                cut += 1;
            }
        }
    }

    /// `remove_below` promises never to touch the segment in use.
    /// Here the log continues at the start of a segment that does not exist
    /// yet, as after an opening whose open record filled the last block.
    #[test]
    fn s4_removal_when_the_next_segment_does_not_exist() {
        let env = new_env(50);
        run(&env, |e| async move {
            // Openings move the end by one block each.
            loop {
                let mut ignore = |_: &Record<'_>| {};
                let o = Opening::start(
                    e.clone(),
                    config(1 << 30),
                    new_log(),
                    new_log().redo,
                    &mut ignore,
                );
                let o = o.await.unwrap();
                if o.durable() == SMALL.segment_start(2).unwrap() {
                    let wal = o.into_wal();
                    wal.remove_below(Lsn::new(u64::MAX)).await.unwrap();
                    append(&wal, 1, 8).await.unwrap();
                    wal.close().await.unwrap();
                    let names = e.disk().list(DIR).await.unwrap();
                    assert!(names.contains(&crate::segment::file_name(2)), "{names:?}");
                    return;
                }
                o.close().await;
            }
        });
    }

    /// A closed log holds no memory, even if somebody still has a handle.
    #[test]
    fn closing_gives_the_memory_back() {
        let env = new_env(51);
        run(&env, |e| async move {
            let config = config(1 << 30);
            let budget = config.budget.clone();
            let keep = new_log().redo;
            let opening = Opening::start(e.clone(), config, new_log(), keep, &mut |_| {}).await;
            let wal = opening.unwrap().into_wal();
            let end = append(&wal, 1, 30_000).await.unwrap();
            wal.wait_durable(end).await.unwrap();
            assert!(budget.used() >= io_memory(SMALL) + 30_000);
            wal.close().await.unwrap();
            assert_eq!(budget.used(), 0);
            assert!(wal.insert_position() > end);
        });
    }

    #[derive(Clone)]
    struct FaultEnv {
        sim: SimEnv,
        disk: FaultDisk,
    }

    type Probe = Rc<dyn Fn() -> bool>;

    #[derive(Clone)]
    struct FaultDisk {
        sim: SimEnv,
        fail_next_close: Rc<std::cell::Cell<bool>>,
        fail_sync_if_empty: Rc<std::cell::Cell<bool>>,
        fail_sync: Rc<std::cell::Cell<bool>>,
        tmp_creates: Rc<std::cell::Cell<u32>>,
        stopped: Rc<RefCell<Option<Probe>>>,
        late: Rc<RefCell<Vec<&'static str>>>,
    }

    impl FaultDisk {
        /// Notes an operation that starts although the log has stopped.
        fn note(&self, what: &'static str) {
            let probe = self.stopped.borrow().clone();
            if probe.is_some_and(|stopped| stopped()) {
                self.late.borrow_mut().push(what);
            }
        }
    }

    impl FaultEnv {
        fn new(seed: u64) -> Self {
            let sim = new_env(seed);
            Self {
                sim: sim.clone(),
                disk: FaultDisk {
                    sim,
                    fail_next_close: Rc::default(),
                    fail_sync_if_empty: Rc::default(),
                    fail_sync: Rc::default(),
                    tmp_creates: Rc::default(),
                    stopped: Rc::default(),
                    late: Rc::default(),
                },
            }
        }
    }

    impl Rng for FaultEnv {
        fn next_u64(&self) -> u64 {
            self.sim.next_u64()
        }
    }

    impl Env for FaultEnv {
        type Disk = FaultDisk;
        type Net = <SimEnv as Env>::Net;

        fn disk(&self) -> &FaultDisk {
            &self.disk
        }
        fn net(&self) -> &Self::Net {
            self.sim.net()
        }
        fn now(&self) -> columnite_sys::time::Instant {
            self.sim.now()
        }
        fn sleep(&self, d: Duration) -> impl Future<Output = ()> + 'static {
            self.sim.sleep(d)
        }
        fn spawn<F>(&self, fut: F) -> JoinHandle<F::Output>
        where
            F: Future + 'static,
            F::Output: 'static,
        {
            self.sim.spawn(fut)
        }
    }

    impl Disk for FaultDisk {
        async fn create_dir(&self, path: &str) -> columnite_sys::Result<()> {
            self.sim.disk().create_dir(path).await
        }
        async fn create(&self, path: &str) -> columnite_sys::Result<FileId> {
            if std::path::Path::new(path)
                .extension()
                .is_some_and(|e| e == "tmp")
            {
                self.tmp_creates.set(self.tmp_creates.get() + 1);
            }
            self.sim.disk().create(path).await
        }
        async fn open(&self, path: &str) -> columnite_sys::Result<FileId> {
            self.sim.disk().open(path).await
        }
        async fn close(&self, file: FileId) -> columnite_sys::Result<()> {
            let res = self.sim.disk().close(file).await;
            if self.fail_next_close.replace(false) {
                return Err(SysError::Io);
            }
            res
        }
        async fn read_at(
            &self,
            file: FileId,
            offset: u64,
            buf: AlignedBuf,
        ) -> (columnite_sys::Result<usize>, AlignedBuf) {
            self.sim.disk().read_at(file, offset, buf).await
        }
        async fn write_at(
            &self,
            file: FileId,
            offset: u64,
            buf: AlignedBuf,
        ) -> (columnite_sys::Result<usize>, AlignedBuf) {
            self.note("write");
            self.sim.disk().write_at(file, offset, buf).await
        }
        async fn fsync(&self, file: FileId) -> columnite_sys::Result<()> {
            self.note("fsync");
            self.sim.disk().fsync(file).await
        }
        async fn set_len(&self, file: FileId, len: u64) -> columnite_sys::Result<()> {
            self.sim.disk().set_len(file, len).await
        }
        async fn allocate(&self, file: FileId, offset: u64, len: u64) -> columnite_sys::Result<()> {
            self.sim.disk().allocate(file, offset, len).await
        }
        async fn len(&self, file: FileId) -> columnite_sys::Result<u64> {
            self.sim.disk().len(file).await
        }
        async fn remove(&self, path: &str) -> columnite_sys::Result<()> {
            self.sim.disk().remove(path).await
        }
        async fn rename(&self, from: &str, to: &str) -> columnite_sys::Result<()> {
            self.sim.disk().rename(from, to).await
        }
        async fn list(&self, dir: &str) -> columnite_sys::Result<Vec<String>> {
            self.sim.disk().list(dir).await
        }
        async fn sync_dir(&self, dir: &str) -> columnite_sys::Result<()> {
            if self.fail_sync.get() {
                return Err(SysError::Io);
            }
            if self.fail_sync_if_empty.get()
                && dir == DIR
                && self.sim.disk().list(DIR).await?.is_empty()
            {
                return Err(SysError::Io);
            }
            self.sim.disk().sync_dir(dir).await
        }
    }

    /// Adversarial test (Q8): when `Disk::close` fails on the first segment
    /// in a multi-segment removal, the remaining `FileId` handles taken out
    /// of `state.segments` must still be closed before or during `Wal::close`.
    #[test]
    fn s4_failed_close_on_removal_still_closes_remaining_handles() {
        let fenv = FaultEnv::new(10);
        let sim = fenv.sim.clone();
        sim.block_on(async move {
            let opening = Opening::start(
                fenv.clone(),
                config(1 << 30),
                new_log(),
                new_log().redo,
                &mut |_| {},
            )
            .await
            .unwrap();
            let wal = opening.into_wal();
            for id in 0..16u64 {
                let credit = wal
                    .credit(HEADER.record_len(30_000).unwrap())
                    .await
                    .unwrap();
                let mut group = wal.begin(credit).unwrap();
                let mut body = vec![0; 30_000];
                body[..8].copy_from_slice(&id.to_le_bytes());
                group.append(&HEADER, &body).unwrap();
                let end = group.finish().end();
                wal.wait_durable(end).await.unwrap();
            }
            let redo = wal.insert_position();
            assert!(SMALL.locate(redo).0 >= 4);
            let handles: Vec<FileId> = (1..=3).map(|n| wal.file(n).unwrap()).collect();

            fenv.disk.fail_next_close.set(true);
            let err = wal.remove_below(redo).await;
            assert!(matches!(err, Err(WalError::Stopped { .. })));
            let _ = wal.close().await;

            for (idx, handle) in handles.into_iter().enumerate() {
                assert_eq!(
                    fenv.disk().len(handle).await,
                    Err(SysError::BadHandle),
                    "segment {} handle {handle:?} leaked open after Wal::close",
                    idx + 1
                );
            }
        })
        .unwrap();
    }

    /// Adversarial test (Q7, Q9): when `durable()` reaches `segment_start(ready + 1)`
    /// before segment `ready + 1` exists (e.g. on a full disk after opening in the
    /// last block of segment `ready`), `remove_below` must not delete segment `ready`
    /// (leaving `wal/` empty and spinning in `manage_segments` with `oldest() == 0`).
    #[test]
    fn s4_remove_below_at_segment_end_keeps_last_existing_segment() {
        let fenv = FaultEnv::new(11);
        let sim = fenv.sim.clone();
        sim.block_on(async move {
            // Fill segment 1 up to its last 4 KiB block (offset 124 KiB).
            let wal = open_new(&fenv.sim).await;
            for id in 0..29u64 {
                let end = append(&wal, id, 4096 - 24).await.unwrap();
                wal.wait_durable(end).await.unwrap();
            }
            assert_eq!(
                wal.durable().get(),
                SMALL.segment_start(2).unwrap().get() - 4096
            );
            wal.close().await.unwrap();

            // Remove preallocated spare segments >= 2 and cap disk at 1 segment.
            let spares: Vec<u64> = fenv
                .disk()
                .list(DIR)
                .await
                .unwrap()
                .iter()
                .filter_map(|n| crate::segment::parse_file_name(n))
                .filter(|&n| n > 1)
                .collect();
            crate::files::remove_segments(fenv.disk(), &spares)
                .await
                .unwrap();
            fenv.sim.sim_disk().set_faults(DiskFaults {
                capacity: Some(SMALL.segment_size() as u64),
                ..DiskFaults::default()
            });

            // Reopen: the open record fills the last 4 KiB block of segment 1,
            // so `durable() == segment_start(2)` while only segment 1 exists.
            let opening = Opening::start(
                fenv.clone(),
                config(1 << 30),
                new_log(),
                new_log().redo,
                &mut |_| {},
            )
            .await
            .unwrap();
            assert_eq!(opening.durable(), SMALL.segment_start(2).unwrap());
            let wal = opening.into_wal();

            // Abort `sync_dir` if `wal/` becomes empty so the subsequent
            // synchronous `Work::Remove(vec![])` spin loop cannot hang the test.
            fenv.disk.fail_sync_if_empty.set(true);
            let _ = wal.remove_below(Lsn::new(u64::MAX)).await;
            let _ = wal.close().await;

            let remaining = fenv.disk().list(DIR).await.unwrap();
            assert_eq!(
                remaining,
                vec![crate::segment::file_name(1)],
                "remove_below deleted the only existing WAL segment"
            );
        })
        .unwrap();
    }

    /// A credit for several groups gives one after the other its part. From
    /// the first one on the reservation is used, and the space stays granted
    /// until the end.
    #[test]
    fn several_groups_share_a_credit() {
        let env = new_env(1);
        run(&env, |e| async move {
            let wal = open_new(&e).await;
            let held = |wal: &Wal<SimEnv>| wal.with(|s| (s.credit.held(), s.credit.outstanding()));
            let len = HEADER.record_len(100).unwrap();
            let need = undo_need(3 * len);
            let put = |credit: WalCredit<SimEnv>| {
                let mut group = wal.begin(credit).unwrap();
                group.append(&HEADER, &[1; 100]).unwrap();
                group.finish()
            };
            let space = wal.undo_space(None);
            put(space.credit(len, need).await.unwrap());
            assert_eq!(held(&wal), (need, 0));
            let mut credit = space.step(3 * len, need).await.unwrap();
            assert_eq!(held(&wal), (0, need));
            let mut last = Lsn::ZERO;
            for _ in 0..3 {
                last = put(credit.part(len)).end();
                assert_eq!(held(&wal), (0, need));
            }
            drop(credit);
            assert_eq!((held(&wal), space.reserved()), ((0, 0), 0));
            wal.wait_durable(last).await.unwrap();
            drop(space);
            assert_eq!(held(&wal), (0, 0));
            wal.close().await.unwrap();
        });
    }

    #[test]
    #[should_panic(expected = "more than the credit has")]
    fn parts_are_not_more_than_the_whole() {
        let env = new_env(1);
        run(&env, |e| async move {
            let wal = open_new(&e).await;
            let mut credit = wal.credit(100).await.unwrap();
            drop(credit.part(60));
            drop(credit.part(60));
        });
    }

    /// Whatever is dropped, and when: a reservation is neither lost nor
    /// returned twice, and the handle's own count agrees with the credit's.
    #[test]
    fn reservations_survive_dropped_requests() {
        let env = new_env(1);
        run(&env, |e| async move {
            let wal = open_new(&e).await;
            e.sleep(Duration::from_millis(50)).await;
            let held = |wal: &Wal<SimEnv>| wal.with(|s| (s.credit.held(), s.credit.outstanding()));
            let len = HEADER.record_len(100).unwrap();
            let need = undo_need(1000);
            let put = |credit: WalCredit<SimEnv>| {
                let mut group = wal.begin(credit).unwrap();
                group.append(&HEADER, &[1; 100]).unwrap();
                group.finish()
            };
            let space = wal.undo_space(None);
            // A change: granted and not fetched, fetched and not placed.
            let most = usize::try_from(LIMIT).unwrap() - 5000;
            let blocker = wal.credit(most).await.unwrap();
            let mut asked = Box::pin(space.credit(len + 1000, need));
            assert!(poll_once(&mut asked).is_pending());
            assert_eq!(held(&wal).0, 0);
            drop(blocker);
            assert_eq!(held(&wal).0, need, "granted");
            drop(asked);
            assert_eq!((held(&wal), space.reserved()), ((0, 0), 0));
            drop(space.credit(len, need).await.unwrap());
            assert_eq!((held(&wal), space.reserved()), ((0, 0), 0));
            assert_eq!(wal.undo_from(Lsn::new(u64::MAX)), Lsn::new(u64::MAX));
            // Placed: it counts, and the log is kept from its start on.
            let first = put(space.credit(len, need).await.unwrap()).start();
            put(space.credit(len, need).await.unwrap());
            assert_eq!((held(&wal), space.reserved()), ((2 * need, 0), 2 * need));
            assert_eq!(wal.undo_from(Lsn::new(u64::MAX)), first);
            // A step: waiting for the buffer, granted, and used.
            let blocker = wal.credit(most).await.unwrap();
            let mut step = Box::pin(space.step(1000, need));
            assert!(poll_once(&mut step).is_pending());
            assert_eq!((held(&wal).0, space.reserved()), (2 * need, need));
            drop(step);
            assert_eq!((held(&wal).0, space.reserved()), (2 * need, 2 * need));
            let mut step = Box::pin(space.step(1000, need));
            assert!(poll_once(&mut step).is_pending());
            drop(blocker);
            assert_eq!(held(&wal), (need, need), "granted");
            drop(step);
            assert_eq!((held(&wal), space.reserved()), ((2 * need, 0), 2 * need));
            let credit = space.step(1000, need).await.unwrap();
            drop(credit);
            assert_eq!((held(&wal), space.reserved()), ((2 * need, 0), 2 * need));
            put(space.step(1000, need).await.unwrap());
            assert_eq!((held(&wal), space.reserved()), ((need, 0), need));
            // A commit takes a part; the rest goes with the handle.
            let credit = space.commit(48).await.unwrap();
            assert_eq!(space.reserved(), need - undo_need(48));
            drop(credit);
            assert_eq!(space.reserved(), need);
            // A step that asks for less than it takes out: put back whole, and
            // used up whole.
            drop(space.step(48, need).await.unwrap());
            assert_eq!((held(&wal), space.reserved()), ((need, 0), need));
            put(space.credit(len, need).await.unwrap());
            put(space.step(len, need).await.unwrap());
            assert_eq!((held(&wal), space.reserved()), ((need, 0), need));
            // A credit that outlives the handle returns what it has taken.
            let credit = space.commit(48).await.unwrap();
            drop(space);
            assert_eq!(wal.undo_from(Lsn::new(u64::MAX)), Lsn::new(u64::MAX));
            drop(credit);
            assert_eq!(held(&wal), (0, 0));
            // One that recovery has found reserves nothing and holds the log.
            let old = wal.undo_space(Some(first));
            assert_eq!(wal.undo_from(Lsn::new(u64::MAX)), first);
            put(old.step(1000, need).await.unwrap());
            assert_eq!((held(&wal), old.reserved()), ((0, 0), 0));
            // Refused by a stop, it is back too.
            put(old.credit(len, need).await.unwrap());
            wal.stop("write", "f", SysError::Io);
            assert!(old.step(1000, need).await.is_err());
            assert_eq!((held(&wal), old.reserved()), ((need, 0), need));
            drop(old);
            assert_eq!(held(&wal), (0, 0));
            assert!(wal.close().await.is_err());
        });
    }

    /// Adversarial test (Q8, Q9, Q10, Q11): drops every cancellable future at
    /// each poll stage (including `Wal::checkpoint` at its second `.await`
    /// while its record is already buffered, followed by another checkpoint in
    /// the same batch) and recovers a full disk after 25 consecutive openings.
    #[test]
    fn s4_drop_at_every_poll_and_recover_full_disk_after_25_openings() {
        let env = new_env(12);
        let budget = MemoryBudget::root("wal", Limit::Bytes(1 << 30));
        let cfg = Config {
            log: LOG,
            buffer_limit: LIMIT,
            budget: budget.clone(),
        };
        run(&env, {
            let cfg = cfg.clone();
            move |e| async move {
                let opening =
                    Opening::start(e.clone(), cfg, new_log(), new_log().redo, &mut |_| {})
                        .await
                        .unwrap();
                let wal = opening.into_wal();
                e.sleep(Duration::from_millis(50)).await;

                // Put batch 1 in flight so a placed checkpoint waits at await #2.
                let first = append(&wal, 1, 100).await.unwrap();
                e.sleep(Duration::from_nanos(1)).await;
                let mut ck1 = Box::pin(wal.checkpoint(|| vec![1; 16]));
                assert!(poll_once(&mut ck1).is_pending());
                // `ck1` already placed its record and is now waiting in `durable`.
                assert!(!wal.with(|s| s.durable.is_empty()));
                drop(ck1);
                assert!(wal.with(|s| !s.checkpointing && s.durable.is_empty()));

                // A second checkpoint placed right away shares the next batch with `ck1`.
                let ck2 = wal.checkpoint(|| vec![2; 16]).await.unwrap();
                assert!(ck2.end > first && wal.durable() >= ck2.end);

                // Drop `space_short` and `remove_below` futures after polling.
                let mut sp = Box::pin(wal.space_short());
                assert!(poll_once(&mut sp).is_pending());
                drop(sp);
                let mut rm = Box::pin(wal.remove_below(Lsn::ZERO));
                let _ = poll_once(&mut rm);
                drop(rm);
                assert_eq!(wal.with(|s| s.credit.outstanding()), 0);
                wal.close().await.unwrap();
            }
        });
        assert_eq!(budget.used(), 0);

        // Fill a 5-segment disk, reopen 25 times in a row, then free via 2 checkpoints.
        env.sim_disk().set_faults(DiskFaults {
            capacity: Some(5 * SMALL.segment_size() as u64),
            ..DiskFaults::default()
        });
        let state = run(&env, {
            let cfg = cfg.clone();
            move |e| async move {
                let opening =
                    Opening::start(e.clone(), cfg, new_log(), new_log().redo, &mut |_| {})
                        .await
                        .unwrap();
                let wal = opening.into_wal();
                let mut id = 100u64;
                loop {
                    match append(&wal, id, 20_000).await {
                        Ok(end) => {
                            wal.wait_durable(end).await.unwrap();
                            id += 1;
                        }
                        Err(WalError::DiskFull) => break,
                        Err(other) => panic!("unexpected error: {other}"),
                    }
                }
                wal.close().await.unwrap();
                new_log()
            }
        });
        for round in 0..25 {
            run(&env, {
                let cfg = cfg.clone();
                move |e| async move {
                    let opening = Opening::start(e, cfg, state, state.redo, &mut |_| {})
                        .await
                        .unwrap_or_else(|err| panic!("opening {round} failed: {err}"));
                    opening.close().await;
                }
            });
            if round % 2 == 0 {
                env.crash();
            } else {
                env.kill();
            }
        }
        run(&env, {
            let cfg = cfg.clone();
            move |e| async move {
                let opening = Opening::start(e, cfg, state, state.redo, &mut |_| {})
                    .await
                    .unwrap();
                let wal = opening.into_wal();
                // `space_short` must resolve right after opening without new append calls.
                wal.space_short().await.unwrap();
                let mut older = state.redo;
                for _ in 0..2 {
                    let redo = wal.insert_position();
                    wal.checkpoint(|| vec![0; MAX_CHECKPOINT]).await.unwrap();
                    wal.remove_below(older).await.unwrap();
                    older = redo;
                }
                let end = append(&wal, 999, 8000).await.unwrap();
                wal.wait_durable(end).await.unwrap();
                wal.close().await.unwrap();
            }
        });
        assert_eq!(budget.used(), 0);
    }

    /// The log stops with a batch in flight while every kind of
    /// caller is there. `close` gives back memory and files, and handles and
    /// credit that outlive it neither panic nor take memory again.
    #[test]
    fn s4_what_outlives_a_stopped_log() {
        let env = new_env(61);
        run(&env, |e| async move {
            let cfg = config(1 << 30);
            let budget = cfg.budget.clone();
            let keep = new_log().redo;
            let opening = Opening::start(e.clone(), cfg, new_log(), keep, &mut |_| {}).await;
            let wal = opening.unwrap().into_wal();
            e.sleep(Duration::from_millis(50)).await;
            append(&wal, 1, 9000).await.unwrap();
            e.sleep(Duration::from_nanos(1)).await; // in flight
            let end = append(&wal, 2, 9000).await.unwrap();
            let held = wal.credit(1000).await.unwrap();
            let begun = wal.begin(wal.credit(1000).await.unwrap()).unwrap();
            let files: Vec<FileId> = wal.with(|s| s.segments.values().filter_map(|f| *f).collect());
            assert!(!files.is_empty());
            let mut waiting = Box::pin(wal.wait_durable(end));
            assert!(poll_once(&mut waiting).is_pending());
            let mut asking = Box::pin(wal.credit(60_000));
            assert!(poll_once(&mut asking).is_pending());
            wal.stop("write", "pages/0", SysError::Io);
            let stopped = failed("write", "pages/0")(SysError::Io);
            assert_eq!(wal.close().await, Err(stopped.clone()));
            assert_eq!(budget.used(), 0);
            for file in files {
                assert_eq!(e.disk().len(file).await, Err(SysError::BadHandle));
            }
            assert_eq!(waiting.await, Err(stopped.clone()));
            assert!(matches!(asking.await, Err(WalError::Stopped { .. })));
            assert_eq!(wal.wait_durable(end).await, Err(stopped.clone()));
            assert!(matches!(wal.begin(held), Err(WalError::Stopped { .. })));
            let mut begun = begun;
            begun.append(&HEADER, &[1; 500]).unwrap();
            let late = begun.finish().end();
            assert_eq!(wal.wait_durable(late).await, Err(stopped.clone()));
            assert_eq!(wal.remove_below(late).await, Err(stopped.clone()));
            assert_eq!(wal.close().await, Err(stopped));
            assert_eq!(
                (budget.used(), wal.with(|s| s.credit.outstanding())),
                (0, 0)
            );
        });
    }

    /// Once the log has stopped, because the segment
    /// task could not sync the directory, the flusher must start no I/O, not
    /// even the rest of a write that was short.
    #[test]
    fn s4_no_flusher_io_after_the_segment_task_failed() {
        let (mut stops, mut late) = (0, Vec::new());
        for seed in 0..200 {
            let fenv = FaultEnv::new(seed);
            let sim = fenv.sim.clone();
            let stopped = sim
                .block_on(async move {
                    let mut ignore = |_: &Record<'_>| {};
                    let opening = Opening::start(
                        fenv.clone(),
                        config(1 << 30),
                        new_log(),
                        new_log().redo,
                        &mut ignore,
                    );
                    let wal = opening.await.unwrap().into_wal();
                    fenv.sleep(Duration::from_millis(50)).await;
                    let probe = wal.clone();
                    *fenv.disk.stopped.borrow_mut() =
                        Some(Rc::new(move || probe.with(|s| s.error.is_some())));
                    fenv.disk.fail_sync.set(true);
                    fenv.sim.sim_disk().set_faults(DiskFaults {
                        short_io_ppm: 1_000_000,
                        ..DiskFaults::default()
                    });
                    for _ in 0..40 {
                        let len = HEADER.record_len(29_000).unwrap();
                        let Ok(credit) = wal.credit(len).await else {
                            break;
                        };
                        let Ok(mut group) = wal.begin(credit) else {
                            break;
                        };
                        group.append(&HEADER, &vec![7; 29_000]).unwrap();
                        group.finish();
                    }
                    let stopped = wal.close().await.is_err();
                    *fenv.disk.stopped.borrow_mut() = None;
                    (stopped, fenv.disk.late.take())
                })
                .unwrap();
            stops += usize::from(stopped.0);
            if !stopped.1.is_empty() {
                late.push((seed, stopped.1));
            }
        }
        assert!(stops > 100, "{stops}");
        assert!(
            late.is_empty(),
            "{} of {stops} runs wrote after the stop, first {:?}",
            late.len(),
            late[0]
        );
    }

    /// The log is stopped at any moment of
    /// batches over several segments, with short writes. The flusher starts
    /// nothing more, nothing more is published, and what was published is
    /// found after a crash.
    #[test]
    fn s4_a_stop_at_any_moment_ends_the_flusher() {
        let (mut in_flight, mut partial) = (0, 0);
        for seed in 0..600u64 {
            let fenv = FaultEnv::new(seed);
            let sim = fenv.sim.clone();
            let (acknowledged, late, busy) = sim
                .block_on(async move {
                    let mut ignore = |_: &Record<'_>| {};
                    let keep = new_log().redo;
                    let cfg = config(1 << 30);
                    let opening = Opening::start(fenv.clone(), cfg, new_log(), keep, &mut ignore);
                    let wal = opening.await.unwrap().into_wal();
                    fenv.sleep(Duration::from_millis(50)).await;
                    fenv.sim.sim_disk().set_faults(DiskFaults {
                        short_io_ppm: 700_000,
                        ..DiskFaults::default()
                    });
                    let mut ends = Vec::new();
                    for id in 0..8u64 {
                        let len = HEADER.record_len(28_000).unwrap();
                        let credit = wal.credit(len).await.unwrap();
                        let mut group = wal.begin(credit).unwrap();
                        let mut body = vec![0; 28_000];
                        body[..8].copy_from_slice(&id.to_le_bytes());
                        group.append(&HEADER, &body).unwrap();
                        ends.push(group.finish().end());
                    }
                    fenv.sleep(Duration::from_nanos(fenv.sim.below(1_500_000)))
                        .await;
                    let busy = wal.with(|s| s.buffer.in_flight());
                    let probe = wal.clone();
                    *fenv.disk.stopped.borrow_mut() =
                        Some(Rc::new(move || probe.with(|s| s.error.is_some())));
                    wal.stop("fsync", "pages/0", SysError::Io);
                    let durable = wal.durable();
                    let stopped = failed("fsync", "pages/0")(SysError::Io);
                    assert_eq!(wal.close().await, Err(stopped.clone()));
                    assert_eq!(wal.durable(), durable, "published after the stop");
                    let mut acknowledged = 0;
                    for end in ends {
                        let waited = wal.wait_durable(end).await;
                        if end <= durable {
                            assert_eq!(waited, Ok(()));
                            acknowledged += 1;
                        } else {
                            assert_eq!(waited, Err(stopped.clone()));
                        }
                    }
                    *fenv.disk.stopped.borrow_mut() = None;
                    (acknowledged, fenv.disk.late.take(), busy)
                })
                .unwrap();
            assert!(
                late.is_empty(),
                "seed {seed}: started after the stop: {late:?}"
            );
            in_flight += u32::from(busy);
            partial += u32::from(busy && acknowledged > 0);
            sim.sim_disk().set_faults(DiskFaults::default());
            sim.crash();
            run(&sim, move |e| async move {
                let (wal, found) = open(&e, new_log(), new_log().redo).await.unwrap();
                assert!(found.len() >= acknowledged, "seed {seed}");
                assert!((0..).zip(&found).all(|(i, id)| i == *id), "seed {seed}");
                wal.close().await.unwrap();
            });
        }
        assert!(in_flight > 100 && partial > 30, "{in_flight} {partial}");
    }

    /// `stop` or `close` at any moment of a batch whose writes are all
    /// short. After `stop` the flusher starts nothing; after `close` the rest
    /// of the write is still done. What was acknowledged is found again.
    #[test]
    fn s4_stop_or_close_during_short_writes() {
        let mut unfinished = 0;
        for seed in 0..300u64 {
            let fenv = FaultEnv::new(2000 + seed);
            let sim = fenv.sim.clone();
            let stop = seed % 2 == 0;
            let lost = sim
                .block_on(async move {
                    let cfg = config(1 << 30);
                    let budget = cfg.budget.clone();
                    let keep = new_log().redo;
                    let opening =
                        Opening::start(fenv.clone(), cfg, new_log(), keep, &mut |_| {}).await;
                    let wal = opening.unwrap().into_wal();
                    fenv.sleep(Duration::from_millis(50)).await;
                    let probe = wal.clone();
                    *fenv.disk.stopped.borrow_mut() =
                        Some(Rc::new(move || probe.with(|s| s.error.is_some())));
                    fenv.sim.sim_disk().set_faults(DiskFaults {
                        short_io_ppm: 900_000,
                        ..DiskFaults::default()
                    });
                    let mut ends = Vec::new();
                    for id in 0..2u64 {
                        let len = HEADER.record_len(29_000).unwrap();
                        let mut group = wal.begin(wal.credit(len).await.unwrap()).unwrap();
                        let mut body = vec![0; 29_000];
                        body[..8].copy_from_slice(&id.to_le_bytes());
                        group.append(&HEADER, &body).unwrap();
                        ends.push(group.finish().end());
                    }
                    fenv.sleep(Duration::from_micros(seed * 2)).await;
                    if stop {
                        wal.stop("write", "pages/0", SysError::Io);
                    }
                    assert_eq!(wal.close().await.is_err(), stop);
                    let durable = wal.durable();
                    let late = fenv.disk.late.take();
                    assert!(late.is_empty(), "seed {seed}: {late:?} after the stop");
                    *fenv.disk.stopped.borrow_mut() = None;
                    assert_eq!(budget.used(), 0);
                    assert!(stop || durable >= ends[1], "seed {seed}");

                    fenv.sim.sim_disk().set_faults(DiskFaults::default());
                    let mut found = 0;
                    let mut count = |r: &Record<'_>| found += usize::from(r.header().rm == 9);
                    let cfg = config(1 << 30);
                    let again = Opening::start(fenv.clone(), cfg, new_log(), keep, &mut count);
                    again.await.unwrap().close().await;
                    let least = ends.iter().filter(|&&end| end <= durable).count();
                    assert!(found >= least, "seed {seed}: {found} of {least}");
                    least < 2
                })
                .unwrap();
            unfinished += usize::from(lost);
        }
        assert!((20..150).contains(&unfinished), "{unfinished}");
    }

    /// Review Lens B adversarial test (Q7, Blocking Finding 1):
    /// When only one segment exists on disk (`oldest == ready == 1`) and an
    /// opening's open record fills its last 4 KiB block (`cut_end == segment_start(2)`),
    /// no segment can ever be removed ("The last existing segment always stays",
    /// and P1-A17: "If the log has nothing to free, because something else filled
    /// the disk, no checkpoint is taken for space and the reserve is kept").
    /// `wal.is_space_short()` must therefore be `false`, and an idle checkpointer
    /// loop must not trigger endless `create_segment` attempts on the full disk.
    #[test]
    fn a_full_disk_with_nothing_to_free_asks_for_no_checkpoint() {
        let fenv = FaultEnv::new(9301);
        let sim = fenv.sim.clone();
        sim.block_on(async move {
            let wal = open_new(&fenv.sim).await;
            for id in 0..29u64 {
                let end = append(&wal, id, 4096 - 24).await.unwrap();
                wal.wait_durable(end).await.unwrap();
            }
            wal.close().await.unwrap();

            let spares: Vec<u64> = fenv
                .disk()
                .list(DIR)
                .await
                .unwrap()
                .iter()
                .filter_map(|n| crate::segment::parse_file_name(n))
                .filter(|&n| n > 1)
                .collect();
            crate::files::remove_segments(fenv.disk(), &spares)
                .await
                .unwrap();
            fenv.sim.sim_disk().set_faults(DiskFaults {
                capacity: Some(SMALL.segment_size() as u64),
                ..DiskFaults::default()
            });
            fenv.disk.tmp_creates.set(0);

            // Reopen: the open record fills the last 4 KiB block of segment 1,
            // leaving `durable() == cut_end == segment_start(2)` with only segment 1 on disk.
            let opening = Opening::start(
                fenv.clone(),
                config(1 << 30),
                new_log(),
                new_log().redo,
                &mut |_| {},
            )
            .await
            .unwrap();
            let wal = opening.into_wal();
            // Let `manage_segments` finish its initial startup creation attempt.
            fenv.sleep(Duration::from_millis(20)).await;
            let after_startup = fenv.disk.tmp_creates.get();
            assert_eq!(after_startup, 1);
            assert_eq!(wal.with(|s| (s.oldest(), s.ready())), (1, 1));

            // Simulate 4 cycles of an idle checkpointer driven by `is_space_short()`.
            for _ in 0..4 {
                if wal.is_space_short() {
                    if wal.checkpoint(Vec::new).await.is_ok() {
                        let _ = wal.remove_below(Lsn::MAX).await;
                    }
                    fenv.sleep(Duration::from_secs(1)).await;
                }
            }
            let total_attempts = fenv.disk.tmp_creates.get();
            let short = wal.is_space_short();
            wal.close().await.unwrap();

            assert!(
                !short && total_attempts == after_startup,
                "single-segment full log falsely reported is_space_short()={short} and repeated create_segment {total_attempts} times (startup={after_startup})"
            );
        })
        .unwrap();
    }

    /// Review Lens B adversarial test (Q10, Non-blocking Finding 3):
    /// After a batch completes, `LogBuffer::complete` retains `batch.bytes` in
    /// `LogBuffer::spare` while `undurable` drops to 0. `Credit::grant` only
    /// reserves `undurable + 2 * outstanding`, forgetting `spare`, so live
    /// record-buffer allocations (`spare` + `buffer.bytes` + `WalGroup`) exceed
    /// the bytes reserved in `MemoryBudget` beyond `io_memory`.
    #[test]
    fn the_record_buffers_are_reserved() {
        let env = new_env(9302);
        run(&env, |e| async move {
            let cfg = config(1 << 30);
            let budget = cfg.budget.clone();
            let opening = Opening::start(e.clone(), cfg, new_log(), new_log().redo, &mut |_| {})
                .await
                .unwrap();
            let wal = opening.into_wal();
            e.sleep(Duration::from_millis(50)).await;

            // Batch 1 (48,000 B across two 24,000 B records): flushes and moves its
            // ~53 KiB buffer into `buffer.spare`.
            let rec_body = 24_000 - 24;
            let grp_bytes = 2 * HEADER.record_len(rec_body).unwrap();
            let c1 = wal.credit(grp_bytes).await.unwrap();
            let mut g1 = wal.begin(c1).unwrap();
            g1.append(&HEADER, &vec![0x11; rec_body]).unwrap();
            g1.append(&HEADER, &vec![0x11; rec_body]).unwrap();
            let end1 = g1.finish().end();
            wal.wait_durable(end1).await.unwrap();

            // Group 2A (48,000 B): obtain credit and place synchronously without yielding
            // to the flusher yet, so `buffer.bytes` holds 48,000 B alongside `buffer.spare`.
            let c2a = wal.credit(grp_bytes).await.unwrap();
            let mut g2a = wal.begin(c2a).unwrap();
            g2a.append(&HEADER, &vec![0xAA; rec_body]).unwrap();
            g2a.append(&HEADER, &vec![0xAA; rec_body]).unwrap();
            let _ = g2a.finish();

            // Group 2B (12,000 B): fits under `LIMIT` (49,152 + 16,112 <= 65,536), so
            // `credit` resolves on first poll without yielding to `flusher`.
            let b2 = 12_000 - 24;
            let mut fut_2b = Box::pin(wal.credit(HEADER.record_len(b2).unwrap()));
            let Poll::Ready(Ok(c2b)) = poll_once(&mut fut_2b) else {
                panic!("expected immediate grant within buffer limit");
            };
            let mut g2b = wal.begin(c2b).unwrap();
            g2b.append(&HEADER, &vec![0xBB; b2]).unwrap();

            let (spare_cap, buf_cap) = wal.with(|s| {
                (
                    s.buffer.spare_capacity_for_test(),
                    s.buffer.bytes_capacity_for_test(),
                )
            });
            let group_cap = g2b.group.bytes_capacity_for_test();
            let live_record_bytes = spare_cap + buf_cap + group_cap;
            let reserved_record_bytes = budget.used().saturating_sub(io_memory(SMALL));

            drop(g2b);
            wal.close().await.unwrap();

            assert!(
                live_record_bytes <= reserved_record_bytes,
                "live WAL record buffers ({live_record_bytes} B = spare {spare_cap} + buffer {buf_cap} + group {group_cap}) exceed MemoryBudget reservation ({reserved_record_bytes} B)"
            );
        });
    }

    /// A watcher that began while the disk was full wakes when it is no
    /// longer full, though the log has not moved (review 6B).
    #[test]
    fn a_full_disk_that_clears_wakes_the_watchers() {
        let e = new_env(1);
        run(&e, |e| async move {
            let wal = open_new(&e).await;
            wal.with(|state| state.credit.creation_failed());
            assert!(wal.is_full() && !wal.is_space_short());
            let woke = Rc::new(std::cell::Cell::new(false));
            let task = {
                let (wal, woke) = (wal.clone(), Rc::clone(&woke));
                e.spawn(async move {
                    wal.watch(Lsn::new(u64::MAX)).await.unwrap();
                    woke.set(true);
                })
            };
            e.sleep(Duration::from_millis(1)).await;
            assert!(!woke.get(), "it waits while the disk is full");
            wal.with(|state| {
                state.credit.space_freed();
                state.update();
            });
            task.await;
            assert!(woke.get());
            // One that began on a disk that was not full waits for its
            // position.
            let waits = wal.clone();
            let mut later = Box::pin(async move { waits.watch(Lsn::new(u64::MAX)).await });
            let pending =
                std::future::poll_fn(|cx| Poll::Ready(later.as_mut().poll(cx).is_pending()));
            assert!(pending.await);
            wal.close().await.unwrap();
        });
    }
}
