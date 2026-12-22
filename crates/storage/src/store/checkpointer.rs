// SPDX-License-Identifier: AGPL-3.0-only

//! The task that takes every checkpoint of a store, asked for or not
//! (P1-A26).

use std::cell::RefCell;
use std::future::{Future, poll_fn};
use std::pin::pin;
use std::rc::Rc;
use std::task::{Poll, Waker};
use std::time::Duration;

use columnite_base::id::Lsn;
use columnite_buffer::pool::{Pool, PoolError};
use columnite_sys::time::Instant;
use columnite_sys::{Env, SysError};
use columnite_txn::manager::Manager;
use columnite_wal::error::WalError;
use columnite_wal::scan::Anchor;
use columnite_wal::writer::Wal;

use super::StoreError;
use crate::manifests::{ManifestError, Manifests};

/// When checkpoints are taken without being asked for (P1-D6, P1-A15).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Checkpoints {
    /// Bytes of log since the last redo LSN; 0 turns it off.
    pub wal_bytes: u64,
    /// Time since the last checkpoint while the log has grown; zero turns it
    /// off.
    pub interval: Duration,
    /// Time without growth after growth; zero turns it off.
    pub idle: Duration,
    /// `false` turns off all of them, also the checkpoint at closing and the
    /// one that frees space on a full disk. Asked-for ones are still taken.
    pub enabled: bool,
}

impl Checkpoints {
    /// 1 GiB of log, 5 minutes, 5 s idle.
    pub const DEFAULT: Self = Self {
        wal_bytes: 1 << 30,
        interval: Duration::from_secs(300),
        idle: Duration::from_secs(5),
        enabled: true,
    };

    /// Only those that are asked for, as for `columnitectl check`.
    pub const OFF: Self = Self {
        wal_bytes: 0,
        interval: Duration::ZERO,
        idle: Duration::ZERO,
        enabled: false,
    };
}

/// How long an automatic checkpoint waits after `DiskFull` or
/// `OutOfMemory`, and how often the triggers are looked at while the disk is
/// full.
const RETRY: Duration = Duration::from_secs(1);

/// What the store and its task share.
pub(crate) struct Shared<E: Env> {
    env: E,
    pub(super) wal: Wal<E>,
    pub(super) pool: Pool<E>,
    /// Taken while a checkpoint runs, which only the task does, and `close`
    /// once the task has ended.
    manifests: RefCell<Option<Manifests<E>>>,
    config: Checkpoints,
    turn: RefCell<Turn>,
    pub(super) transactions: Manager,
}

struct Turn {
    /// Checkpoints asked for so far.
    requested: u64,
    /// Requests up to this one have been answered, with `result`.
    done: u64,
    result: Result<(), StoreError>,
    /// Why the task has ended, if not because of `close`.
    ended: Option<StoreError>,
    /// `close` has begun.
    stopping: bool,
    /// The task has ended.
    finished: bool,
    task: Option<Waker>,
    waiters: Vec<Waker>,
    /// End of the last checkpoint record, or of the log after the opening:
    /// the log has grown if a group ends past it. The padding of a batch
    /// does not count, and a group in the same block does (review 6A).
    last_end: Lsn,
    /// Redo LSN of the last checkpoint.
    last_redo: Lsn,
    /// When the last checkpoint ended, or the opening.
    last_at: Instant,
    /// Checkpoints that nobody asked for.
    automatic: u64,
}

impl Turn {
    fn wake_all(&mut self) {
        self.waiters.drain(..).for_each(Waker::wake);
    }
}

/// Why a checkpoint is to be taken now.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Cause {
    Asked,
    Space,
    Other,
}

impl<E: Env + Clone + 'static> Shared<E> {
    /// # Arguments
    /// * `redo`, `end` - the last checkpoint's redo LSN, and the end of the
    ///   last group that was there when the log was opened. What undo wrote
    ///   since is growth that a checkpoint has to cover.
    pub(super) fn new(
        env: E,
        wal: Wal<E>,
        pool: Pool<E>,
        manifests: Manifests<E>,
        config: Checkpoints,
        (redo, end): (Lsn, Lsn),
        transactions: Manager,
    ) -> Self {
        let turn = Turn {
            requested: 0,
            done: 0,
            result: Ok(()),
            ended: None,
            stopping: false,
            finished: false,
            task: None,
            waiters: Vec::new(),
            last_end: end,
            last_redo: redo,
            last_at: env.now(),
            automatic: 0,
        };
        Self {
            env,
            wal,
            pool,
            manifests: RefCell::new(Some(manifests)),
            config,
            turn: RefCell::new(turn),
            transactions,
        }
    }

    pub(super) fn automatic(&self) -> u64 {
        self.turn.borrow().automatic
    }

    /// Asks the task for a checkpoint and waits for its result.
    pub(super) async fn request(&self) -> Result<(), StoreError> {
        let ticket = {
            let mut t = self.turn.borrow_mut();
            if let Some(e) = &t.ended {
                return Err(e.clone());
            }
            if t.stopping || t.finished {
                return Err(StoreError::Log(WalError::Closed));
            }
            t.requested += 1;
            if let Some(task) = t.task.take() {
                task.wake();
            }
            t.requested
        };
        poll_fn(|cx| {
            let mut t = self.turn.borrow_mut();
            if t.done >= ticket {
                return Poll::Ready(t.result.clone());
            }
            if let Some(e) = &t.ended {
                return Poll::Ready(Err(e.clone()));
            }
            if t.finished {
                return Poll::Ready(Err(StoreError::Log(WalError::Closed)));
            }
            if !t.waiters.iter().any(|w| w.will_wake(cx.waker())) {
                t.waiters.push(cx.waker().clone());
            }
            Poll::Pending
        })
        .await
    }

    /// Tells the task to end after a checkpoint under way.
    pub(super) fn stop(&self) {
        let mut t = self.turn.borrow_mut();
        t.stopping = true;
        if let Some(task) = t.task.take() {
            task.wake();
        }
    }

    /// The checkpoint at closing, after the task has ended.
    ///
    /// # Errors
    /// Why the task ended, or that of the checkpoint.
    pub(super) async fn last(&self) -> Result<(), StoreError> {
        let (ended, last_end) = {
            let t = self.turn.borrow();
            (t.ended.clone(), t.last_end)
        };
        if let Some(e) = ended {
            return Err(e);
        }
        let grown = self.wal.last_group_end() > last_end;
        if !self.config.enabled || !grown || self.wal.check().is_err() {
            return Ok(());
        }
        self.take().await
    }

    /// Takes a checkpoint. Only one runs at a time: the task's, or that of
    /// [`Shared::last`] after it.
    async fn take(&self) -> Result<(), StoreError> {
        let taken = self.manifests.borrow_mut().take();
        let Some(mut manifests) = taken else {
            panic!("two checkpoints at a time");
        };
        let result = self.advance(&mut manifests).await;
        *self.manifests.borrow_mut() = Some(manifests);
        let anchor = result?;
        let mut t = self.turn.borrow_mut();
        t.last_end = anchor.end;
        t.last_redo = anchor.redo;
        t.last_at = self.env.now();
        Ok(())
    }

    async fn advance(&self, manifests: &mut Manifests<E>) -> Result<Anchor, StoreError> {
        let redo = self.pool.begin_checkpoint();
        // In the same step: who logs its first change later is above it.
        let undo_from = self.transactions.undo_from(redo);
        // The log judges by its own numbers whether space can be freed.
        debug_assert_eq!(undo_from, self.wal.undo_from(redo));
        self.pool.flush_before(redo).await?;
        let end = self
            .wal
            // Asked when the record is placed: it covers all that was drawn
            // before it, also since the checkpoint began.
            .checkpoint(|| self.transactions.next().to_le_bytes().to_vec())
            .await?;
        let anchor = Anchor {
            undo_from,
            redo,
            end: end.end,
            crc: end.crc,
        };
        if let Err(e) = manifests.update(anchor).await {
            // Nobody knows which copy the next opening finds. The log says
            // what failed, with its hint (review 6A).
            let (operation, file, cause) = match &e {
                ManifestError::Io {
                    operation,
                    file,
                    cause,
                } => (*operation, *file, cause.clone()),
                _ => ("update", "MANIFEST", SysError::Io),
            };
            self.wal.stop(operation, file, cause);
            return Err(e.into());
        }
        self.wal.remove_below(manifests.keep()).await?;
        Ok(anchor)
    }

    /// Whether a checkpoint is to be taken now, and why.
    fn cause(&self, t: &Turn, still_since: Instant) -> Option<Cause> {
        if t.requested > t.done {
            return Some(Cause::Asked);
        }
        let c = self.config;
        if !c.enabled {
            return None;
        }
        if self.wal.is_space_short() {
            return Some(Cause::Space);
        }
        // On a full disk the reserve pays only for checkpoints that free
        // space (P1-A17).
        let position = self.wal.last_group_end();
        if self.wal.is_full() || position <= t.last_end {
            return None;
        }
        let now = self.env.now();
        let bytes = position.get().saturating_sub(t.last_redo.get());
        let due = (c.wal_bytes > 0 && bytes >= c.wal_bytes)
            || (!c.interval.is_zero() && now.saturating_since(t.last_at) >= c.interval)
            || (!c.idle.is_zero() && now.saturating_since(still_since) >= c.idle);
        due.then_some(Cause::Other)
    }

    /// When the timer of the task is to go off, if at all.
    fn deadline(&self, t: &Turn, still_since: Instant) -> Option<Instant> {
        let c = self.config;
        if !c.enabled || self.wal.last_group_end() <= t.last_end {
            return None;
        }
        // The log wakes the task when the disk is no longer full (review 6B).
        if self.wal.is_full() {
            return None;
        }
        let interval = (!c.interval.is_zero()).then(|| t.last_at + c.interval);
        let idle = (!c.idle.is_zero()).then(|| still_since + c.idle);
        interval.into_iter().chain(idle).min()
    }

    /// The position at which the log is to wake the task.
    ///
    /// It must lie beyond the insert position whenever [`Shared::cause`]
    /// finds nothing, or the task would never wait. Whether the log has
    /// grown comes first. While the disk is full only a lack of space
    /// counts, and the log wakes the task also when the disk is no longer
    /// full ([`Wal::watch`], review 6B).
    fn watch_at(&self, t: &Turn) -> Lsn {
        if self.wal.last_group_end() <= t.last_end {
            // The next group moves the insert position; a batch's padding
            // may too, and then the task looks once more and waits again.
            Lsn::new(self.wal.insert_position().get().saturating_add(1))
        } else if self.wal.is_full() {
            // A lack of space or the end of it wakes it.
            Lsn::new(u64::MAX)
        } else if self.config.wal_bytes > 0 {
            Lsn::new(t.last_redo.get().saturating_add(self.config.wal_bytes))
        } else {
            Lsn::new(u64::MAX)
        }
    }

    /// Waits until the task has something to do: a request, `close`, the log
    /// short of space or at `at`, or `deadline`.
    ///
    /// # Returns
    /// The error of the log if it has stopped or closed.
    async fn wait(&self, at: Option<Lsn>, deadline: Option<Instant>) -> Option<WalError> {
        let mut watch = pin!(async {
            match at {
                Some(at) => self.wal.watch(at).await,
                None => Err(self.wal.ended().await),
            }
        });
        let now = self.env.now();
        let mut timer = deadline.map(|d| Box::pin(self.env.sleep(d.saturating_since(now))));
        poll_fn(|cx| {
            {
                let mut t = self.turn.borrow_mut();
                if t.stopping || t.requested > t.done {
                    return Poll::Ready(None);
                }
                t.task = Some(cx.waker().clone());
            }
            if let Poll::Ready(result) = watch.as_mut().poll(cx) {
                return Poll::Ready(result.err());
            }
            let rang = timer
                .as_mut()
                .is_some_and(|t| t.as_mut().poll(cx).is_ready());
            if rang {
                Poll::Ready(None)
            } else {
                Poll::Pending
            }
        })
        .await
    }

    /// Waits for [`RETRY`], or less if a request or `close` comes.
    async fn pause(&self) {
        let deadline = self.env.now() + RETRY;
        self.wait(None, Some(deadline)).await;
    }
}

/// Lets the other tasks run once.
pub(crate) async fn yield_now() {
    let mut yielded = false;
    poll_fn(|cx| {
        if yielded {
            Poll::Ready(())
        } else {
            yielded = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    })
    .await;
}

/// `true` for errors after which an automatic checkpoint is tried again.
pub(crate) fn passing(e: &StoreError) -> bool {
    matches!(
        e,
        StoreError::Log(WalError::DiskFull | WalError::OutOfMemory(_))
            | StoreError::Pages(
                PoolError::Log(WalError::DiskFull | WalError::OutOfMemory(_))
                    | PoolError::OutOfMemory(_)
            )
    )
}

/// `true` if the store is being closed.
fn closing(e: &StoreError) -> bool {
    matches!(
        e,
        StoreError::Log(WalError::Closed) | StoreError::Pages(PoolError::Closed)
    )
}

/// The task: takes checkpoints when they are asked for or due, until
/// `close` or an error that stops the database.
pub(super) async fn run<E: Env + Clone + 'static>(shared: Rc<Shared<E>>) {
    // When the last group was appended, for `idle`.
    let mut seen = (shared.wal.last_group_end(), shared.env.now());
    // Space-freeing checkpoints in a row: the second may be needed, since
    // log is kept down to the older manifest copy's redo LSN.
    let mut for_space = 0;
    loop {
        let position = shared.wal.last_group_end();
        if position != seen.0 {
            seen = (position, shared.env.now());
        }
        let (cause, ticket, at, deadline) = {
            let t = shared.turn.borrow();
            if t.stopping {
                break;
            }
            (
                shared.cause(&t, seen.1),
                t.requested,
                shared.config.enabled.then(|| shared.watch_at(&t)),
                shared.deadline(&t, seen.1),
            )
        };
        let Some(cause) = cause else {
            // A wait that returns at once without a cause would spin inside
            // one poll, where no step limit of the simulator sees it.
            yield_now().await;
            match shared.wait(at, deadline).await {
                Some(WalError::Closed) => break,
                Some(e) => {
                    shared.turn.borrow_mut().ended = Some(StoreError::Log(e));
                    break;
                }
                None => continue,
            }
        };
        if cause == Cause::Space && for_space >= 2 {
            for_space = 0;
            shared.pause().await;
            continue;
        }
        let result = shared.take().await;
        for_space = if cause == Cause::Space {
            for_space + 1
        } else {
            0
        };
        let retry = {
            let mut t = shared.turn.borrow_mut();
            if cause == Cause::Asked {
                t.done = ticket;
                t.result.clone_from(&result);
                t.wake_all();
            } else if result.is_ok() {
                t.automatic += 1;
            }
            match result {
                Ok(()) => false,
                Err(e) if passing(&e) => cause != Cause::Asked,
                Err(e) if closing(&e) => break,
                Err(e) => {
                    t.ended = Some(e);
                    break;
                }
            }
        };
        if retry {
            shared.pause().await;
        }
    }
    // Those whom others wait for may never end now (P2-A3).
    if let Err(e) = shared.wal.check() {
        shared.transactions.stop(&e);
    }
    let mut t = shared.turn.borrow_mut();
    t.finished = true;
    t.wake_all();
}
