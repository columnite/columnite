// SPDX-License-Identifier: AGPL-3.0-only

//! The pages in memory (P1-A19).
//!
//! The pool reads pages, changes them together with the log, and writes them
//! back. It belongs to one thread. Its contents are reachable only inside
//! synchronous closures, so nobody sees a page in the middle of a change.
//!
//! An operation takes a [`Permit`] for all the pages that it will hold, pins
//! them, takes credit in the log, and then changes them in one step with
//! [`Pool::with_write`]. While it holds credit it must not wait for anything.
//!
//! The two rules of a log that is written first: a page goes to the file
//! only when all its records are durable, and the first record of a page
//! after the start of a checkpoint carries the whole page.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::future::poll_fn;
use std::hash::{BuildHasherDefault, Hasher};
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use columnite_base::id::{Lsn, PageId, Slot};
use columnite_base::memory::{MemoryBudget, MemoryReservation, OutOfBudget};
use columnite_sys::buf::AlignedBuf;
use columnite_sys::io::{read_all, write_all};
use columnite_sys::{Disk, Env, FileId, SysError};
use columnite_wal::record::{Record, TxnFields};
use columnite_wal::segment::Geometry;
use columnite_wal::writer::{Placed, UndoSpace, Wal, WalCredit, WalGroup};

use crate::access::{Page, PageMut};
use crate::change::{Apply, Base, Change, Check, IMAGE, decode, encode, header, run_len, run_need};
use crate::mapping::{
    END, FANOUT, FreeList, LIST_IDS, RM_MAPPING, ROOT_LEVEL, SET, SPACE, counters, node, parse_node,
};
use crate::page::{Owner, PAGE_SIZE, PageCodec, PageError, PageHeader, PageType, slot_offset};

mod error;
mod mapping;
pub use error::PoolError;
use mapping::Mapped;
pub use mapping::{ALLOCATION_PINS, Allocation, MAX_NEW, RELEASE_PINS, Release};

/// Frames that the pool grows by.
pub const CHUNK: usize = 128;
/// Tasks that write pages.
const WRITERS: usize = 8;
/// Pages that a writer looks at to find one whose log is durable already.
const LOOK_AHEAD: usize = 64;
/// The most frames that are kept free or spare by writing early (P2-A12).
const MAX_RESERVE: usize = 1024;

/// How a pool is set up.
#[derive(Clone)]
pub struct Config {
    /// The open page file. The caller closes it, after [`Pool::close`].
    pub file: FileId,
    /// Seals and verifies the pages of this database.
    pub codec: PageCodec,
    /// Where the memory is reserved.
    pub budget: MemoryBudget,
    /// The most frames, at least 1.
    pub max_frames: usize,
    /// Bytes that the file grows by, a multiple of [`PAGE_SIZE`].
    pub grow_by: u64,
    /// Applies the records of all resource managers but the log and the
    /// mapping.
    pub apply: Apply,
    /// Checks a page that comes into memory from the file or from an image.
    pub check: Check,
}

/// What is in a frame.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Contents {
    Free,
    /// A task is reading it.
    Loading,
    /// Created and not initialised: known to its creator only.
    Fresh,
    Ready,
    /// Reading failed. Only those who waited for it still hold it.
    Failed(PoolError),
}

struct Frame {
    /// Taken while it is read.
    buf: Option<AlignedBuf>,
    contents: Contents,
    id: PageId,
    slot: Slot,
    pins: usize,
    /// Used since the clock hand last passed.
    used: bool,
    /// Start of the first change that is not in the file.
    dirty: Option<Lsn>,
    /// A writer has a copy of it.
    writing: bool,
    /// Start of the first change after that copy.
    later: Option<Lsn>,
    waiting: Vec<Waker>,
}

impl Frame {
    fn evictable(&self) -> bool {
        self.contents == Contents::Ready && self.pins == 0 && self.dirty.is_none()
    }

    /// Evictable, and nobody has used it since the clock hand last passed.
    fn spare(&self) -> bool {
        self.evictable() && !self.used
    }
}

/// The slots that the allocation of a group gives out, in redo: from the old
/// first free slot to the new one (broad review B1).
struct Window {
    slots: std::ops::Range<u64>,
    /// The pages that a record of the mapping has given a slot already.
    given: Vec<(PageId, u64)>,
}

/// Those who wait for something that is given out in order.
#[derive(Default)]
struct Queue {
    next: u64,
    waiting: VecDeque<(u64, Waker)>,
}

impl Queue {
    /// `true` if it is the turn of the one with this ticket.
    fn is_next(&self, ticket: Option<u64>) -> bool {
        self.waiting.front().map(|w| w.0) == ticket
    }

    fn wait(&mut self, ticket: &mut Option<u64>, cx: &Context<'_>) {
        if let Some(t) = *ticket
            && let Some(w) = self.waiting.iter_mut().find(|w| w.0 == t)
        {
            w.1.clone_from(cx.waker());
            return;
        }
        self.next += 1;
        *ticket = Some(self.next);
        self.waiting.push_back((self.next, cx.waker().clone()));
    }

    fn leave(&mut self, ticket: Option<u64>) {
        self.waiting.retain(|w| Some(w.0) != ticket);
    }

    fn first(&self) -> Option<Waker> {
        self.waiting.front().map(|w| w.1.clone())
    }
}

/// A request to write everything before a position and fsync the file.
struct Flush {
    id: u64,
    below: Lsn,
    /// Its fsync has begun.
    syncing: bool,
    done: bool,
    waiting: Option<Waker>,
}

/// The length of the page file.
#[derive(Default)]
struct Growth {
    /// What an fsync of this pool has made durable. What the file system says
    /// may be lost in a crash.
    durable: u64,
    wanted: Option<u64>,
    /// The disk was full for a growth to this length. A smaller one may
    /// still fit (review 7A).
    failed: Option<u64>,
    /// The file system refused a file of that length (review 7B).
    too_large: bool,
    waiting: Option<Waker>,
}

/// Page IDs are numbers given out in order; one multiplication spreads them.
#[derive(Default)]
struct PageHasher(u64);

impl Hasher for PageHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_u64(u64::from(b));
        }
    }
    fn write_u64(&mut self, v: u64) {
        let x = (self.0 ^ v).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        self.0 = x ^ x >> 32;
    }
}

enum Log<E: Env> {
    /// Recovery: everything that is applied is durable. The log ends here,
    /// and its segments have this geometry.
    Recovering(Lsn, Geometry),
    Open(Wal<E>),
}

struct State<E: Env> {
    frames: Vec<Frame>,
    free: Vec<usize>,
    table: HashMap<PageId, usize, BuildHasherDefault<PageHasher>>,
    /// Frames with [`Frame::dirty`], by that position.
    dirty: BTreeSet<(Lsn, usize)>,
    /// Number of frames that are [`Frame::evictable`].
    evictable: usize,
    /// Number of frames that are [`Frame::spare`].
    spare: usize,
    /// How many pages may be written before somebody has to wait for a clean
    /// one (P2-A12). Only evictions give more.
    early: usize,
    /// Pages chosen to be written so far, and how many of them early.
    writes: (u64, u64),
    /// The clock hand.
    hand: usize,
    memory: Vec<MemoryReservation>,
    log: Log<E>,
    /// A page that was not changed since this position needs an image.
    image_from: Lsn,
    /// Pins that permits allow, at most the number of frames.
    permitted: usize,
    permits: Queue,
    /// Number of the newest permit (P2-A10).
    newest_permit: u64,
    /// The numbers of the permits that are held.
    held_permits: BTreeSet<u64>,
    /// Tasks waiting in [`Pool::passed`].
    passing: Vec<Waker>,
    frames_wanted: Queue,
    writers: Vec<Waker>,
    flush: Option<Flush>,
    flushes: u64,
    /// An fsync is under way. There is only one at a time, because the system
    /// may report an error to one of them only.
    syncing: bool,
    /// Somebody allocates pages.
    allocating: bool,
    turns: Queue,
    /// Raw owners whose pages are in use (P2-A14).
    owners: BTreeSet<u32>,
    /// Allocations that did not trust the list of free pages.
    distrusted: u64,
    /// Those that could not read a page that the list names.
    unread: u64,
    /// The most IDs on a list page: [`LIST_IDS`] but for tests.
    list_ids: usize,
    growth: Growth,
    /// Reads under way.
    reads: usize,
    /// Pages read from the file so far: misses of the pool.
    misses: u64,
    /// The pages redo has written, and their slots: in debug builds only,
    /// to check the image rule of the log exactly (P1-A19, review 6A).
    #[cfg(debug_assertions)]
    redone: HashMap<PageId, Slot, BuildHasherDefault<PageHasher>>,
    /// In redo, the slots that the current group's allocation gives out.
    window: Option<Window>,
    /// In redo, the pages that the current group may start from empty again
    /// (P2-A10).
    released: Vec<PageId>,
    /// In redo, the page that each slot belongs to, as far as redo has seen:
    /// no slot is given to two pages (broad review B1). Bounded by the pages
    /// changed since the redo LSN; dropped when the log is attached. With
    /// the record that first gave or used it.
    claims: Claims,
    error: Option<PoolError>,
    closing: bool,
    /// Writer tasks that have not ended.
    writing: usize,
    /// Tasks waiting in [`Pool::close`]; there may be several, or one that
    /// was dropped (review 5A).
    closers: Vec<Waker>,
    /// To be woken when the borrow of the state has ended.
    wake: Vec<Waker>,
}

impl<E: Env> State<E> {
    fn check(&mut self) -> Result<(), PoolError> {
        if let Some(error) = &self.error {
            return Err(error.clone());
        }
        if self.closing {
            return Err(PoolError::Closed);
        }
        self.failed().map_or(Ok(()), Err)
    }

    /// Why no I/O may be started any more: the pool's error, or the log's,
    /// which stops the pool too. A failure on either side stops both
    /// (review 5A).
    fn failed(&mut self) -> Option<PoolError> {
        if self.error.is_none()
            && let Log::Open(wal) = &self.log
            && let Err(e) = wal.check()
        {
            self.error = Some(PoolError::Log(e));
            self.wake_all();
        }
        self.error.clone()
    }

    /// Changes a frame and everything that is derived from it.
    fn edit<R>(&mut self, at: usize, f: impl FnOnce(&mut Frame) -> R) -> R {
        let frame = &mut self.frames[at];
        let (evictable, spare, dirty) = (frame.evictable(), frame.spare(), frame.dirty);
        let result = f(frame);
        let now = (frame.evictable(), frame.dirty);
        self.spare = self.spare + usize::from(frame.spare()) - usize::from(spare);
        if now.1 != dirty {
            if let Some(lsn) = dirty {
                self.dirty.remove(&(lsn, at));
            }
            if let Some(lsn) = now.1 {
                self.dirty.insert((lsn, at));
            }
        }
        if now.0 && !evictable {
            self.evictable += 1;
            self.wake.extend(self.frames_wanted.first());
        } else if !now.0 && evictable {
            self.evictable -= 1;
        }
        result
    }

    fn release(&mut self, at: usize) {
        self.frames[at].contents = Contents::Free;
        self.free.push(at);
        self.wake.extend(self.frames_wanted.first());
    }

    fn unpin(&mut self, at: usize) {
        self.edit(at, |frame| frame.pins -= 1);
        let frame = &self.frames[at];
        if frame.pins > 0 {
            return;
        }
        match frame.contents {
            Contents::Fresh => {
                self.table.remove(&frame.id);
                self.release(at);
            }
            Contents::Failed(_) => self.release(at),
            // A dirty one can now be written for those who wait.
            _ if !self.frames_wanted.waiting.is_empty() => self.wake.append(&mut self.writers),
            _ => {}
        }
    }

    /// Adds frames.
    fn grow(&mut self, budget: &MemoryBudget, max: usize) -> Result<bool, OutOfBudget> {
        let more = CHUNK.min(max - self.frames.len());
        if more == 0 {
            return Ok(false);
        }
        self.memory.push(budget.try_reserve(more * PAGE_SIZE)?);
        for _ in 0..more {
            self.free.push(self.frames.len());
            self.frames.push(Frame {
                buf: Some(AlignedBuf::zeroed(PAGE_SIZE)),
                contents: Contents::Free,
                id: PageId::new(0),
                slot: Slot::MIN,
                pins: 0,
                used: false,
                dirty: None,
                writing: false,
                later: None,
                waiting: Vec::new(),
            });
        }
        Ok(true)
    }

    /// After [`Pool::close`], once no permit and so no pin is left, gives
    /// the pages' memory back to the budget (broad review B2). The frames
    /// stay, empty, so that nothing indexes past them.
    fn release_all(&mut self) {
        if !self.closing || self.permitted > 0 || self.reads > 0 || self.writing > 0 {
            return;
        }
        for frame in &mut self.frames {
            frame.buf = None;
            frame.contents = Contents::Free;
            frame.dirty = None;
        }
        self.table.clear();
        self.dirty.clear();
        (self.evictable, self.spare) = (0, 0);
        self.memory.clear();
    }

    /// Finds a frame for another page.
    fn grab(&mut self, config: &Config) -> Option<usize> {
        if self.free.is_empty() {
            // Without memory for more, a page has to go.
            let _ = self.grow(&config.budget, config.max_frames);
        }
        if let Some(at) = self.free.pop() {
            return Some(at);
        }
        if self.evictable == 0 {
            return None;
        }
        // Ends in the second round at the latest.
        loop {
            let at = self.hand;
            self.hand = (at + 1) % self.frames.len();
            let frame = &mut self.frames[at];
            if !frame.evictable() {
                continue;
            }
            if std::mem::take(&mut frame.used) {
                self.spare += 1;
                continue;
            }
            self.evictable -= 1;
            self.spare -= 1;
            frame.contents = Contents::Free;
            let id = frame.id;
            self.table.remove(&id);
            // One write replaces the page, a second one makes up for pages
            // that change again.
            self.early = (self.early + 2).min(self.reserve());
            if self.is_short() {
                self.wake.append(&mut self.writers);
            }
            return Some(at);
        }
    }

    /// How many frames should be free or spare.
    fn reserve(&self) -> usize {
        (self.frames.len() / 8).min(MAX_RESERVE)
    }

    /// Too few pages can be evicted that have not been used lately, and
    /// evictions have allowed to write some early (P2-A12).
    fn is_short(&self) -> bool {
        self.early > 0 && self.free.len() + self.spare < self.reserve()
    }

    /// Puts a page into a frame that [`State::grab`] returned, pinned once.
    fn occupy(&mut self, at: usize, id: PageId, slot: Slot, contents: Contents) {
        let frame = &mut self.frames[at];
        debug_assert!(frame.contents == Contents::Free && frame.pins == 0);
        frame.contents = contents;
        (frame.id, frame.slot) = (id, slot);
        (frame.pins, frame.used) = (1, true);
        self.table.insert(id, at);
    }

    fn pin(&mut self, at: usize) {
        self.edit(at, |frame| {
            frame.pins += 1;
            frame.used = true;
        });
    }

    /// Records that the page in this frame was changed from `start` on.
    fn changed(&mut self, at: usize, start: Lsn) {
        self.edit(at, |frame| {
            frame.contents = Contents::Ready;
            frame.dirty.get_or_insert(start);
            if frame.writing {
                frame.later.get_or_insert(start);
            }
        });
    }

    fn page(&self, at: usize) -> Page<'_> {
        match &self.frames[at].buf {
            Some(buf) => Page::new(buf),
            None => panic!("a page is used twice in one operation"),
        }
    }

    fn wake_all(&mut self) {
        for queue in [&mut self.permits, &mut self.frames_wanted, &mut self.turns] {
            self.wake.extend(queue.waiting.iter().map(|w| w.1.clone()));
        }
        for frame in &mut self.frames {
            self.wake.append(&mut frame.waiting);
        }
        self.wake.append(&mut self.writers);
        self.wake
            .extend(self.flush.as_mut().and_then(|f| f.waiting.take()));
        self.wake.extend(self.growth.waiting.take());
        self.wake.append(&mut self.closers);
        self.wake.append(&mut self.passing);
    }

    fn begin_fsync(&mut self) {
        assert!(!self.syncing, "two fsyncs at a time");
        self.syncing = true;
    }

    /// What a writer does next; `None` if there is nothing.
    fn work(&mut self) -> Option<Work> {
        let mut below = Lsn::ZERO;
        if let Some(flush) = &mut self.flush
            && !flush.syncing
        {
            below = flush.below;
            if !self.syncing && self.dirty.first().is_none_or(|d| d.0 >= below) {
                flush.syncing = true;
                let id = flush.id;
                self.begin_fsync();
                return Some(Work::Fsync(id));
            }
        }
        if !self.syncing
            && let Some(len) = self.growth.wanted.take()
            && len > self.growth.durable
        {
            self.begin_fsync();
            return Some(Work::Grow(self.growth.durable, len));
        }
        let wanted =
            !self.frames_wanted.waiting.is_empty() && self.evictable == 0 && self.free.is_empty();
        let durable = match &self.log {
            Log::Recovering(end, _) => *end,
            Log::Open(wal) => wal.durable(),
        };
        let short = self.is_short();
        let mut found = None;
        let mut looked = 0;
        for &(start, at) in &self.dirty {
            let frame = &self.frames[at];
            let flushed = start < below;
            // Nobody waits for it. What a flush waits for comes first, or the
            // flush might never end.
            let early = !flushed && !wanted;
            if early && (!short || found.is_some()) || looked > LOOK_AHEAD {
                break;
            }
            if frame.writing || !flushed && frame.pins > 0 {
                looked += usize::from(early);
                continue;
            }
            if self.page(at).page_lsn() <= durable {
                found = Some((at, early));
                break;
            }
            if !early {
                found = found.or(Some((at, false)));
            }
            looked += 1;
        }
        let (at, early) = found?;
        self.writes.0 += 1;
        if early {
            self.writes.1 += 1;
            self.early -= 1;
            // So it is evicted before those that are used all the time.
            self.frames[at].used = false;
        }
        self.frames[at].writing = true;
        Some(Work::Write(at))
    }
}

enum Work {
    /// The page in this frame.
    Write(usize),
    /// For the flush with this number.
    Fsync(u64),
    /// The file, from a length to a length.
    Grow(u64, u64),
}

struct Inner<E: Env> {
    env: E,
    config: Config,
    state: RefCell<State<E>>,
}

/// Counts the end of a writer task, however it ends.
struct WriterEnded<'a, E: Env>(&'a Pool<E>);

impl<E: Env> Drop for WriterEnded<'_, E> {
    fn drop(&mut self) {
        self.0.with(|state| {
            state.writing -= 1;
            state.wake.append(&mut state.closers);
        });
    }
}

/// The pool. Clones are handles of the same one.
///
/// It must be closed with [`Pool::close`], before the log and the file are.
pub struct Pool<E: Env>(Rc<Inner<E>>);

impl<E: Env> Clone for Pool<E> {
    fn clone(&self) -> Self {
        Self(Rc::clone(&self.0))
    }
}

impl<E: Env> Pool<E> {
    /// Looks at the state or changes it. Wakes others after the borrow has
    /// ended.
    fn with<R>(&self, f: impl FnOnce(&mut State<E>) -> R) -> R {
        let (result, wake) = {
            let mut state = self.0.state.borrow_mut();
            let result = f(&mut state);
            (result, std::mem::take(&mut state.wake))
        };
        wake.into_iter().for_each(Waker::wake);
        result
    }

    /// Nothing is read or written any more, and the log stops too. The first
    /// error counts.
    fn stop(&self, error: PoolError) {
        let wal = self.with(|state| {
            state.error.get_or_insert_with(|| error.clone());
            state.wake_all();
            match &state.log {
                Log::Recovering(..) => None,
                Log::Open(wal) => Some(wal.clone()),
            }
        });
        if let (Some(wal), PoolError::Io { operation, cause }) = (wal, error) {
            wal.stop(operation, "pages/main.db", cause);
        }
    }

    /// Waits for the right to hold `pins` pins at a time. Requests are
    /// served in order.
    ///
    /// An operation takes one permit for everything it will pin, before
    /// anything else, and never waits for a second one.
    ///
    /// # Errors
    /// [`PoolError::OutOfMemory`] or [`PoolError::TooManyPins`] if the pool
    /// can never hold so many; [`PoolError`] of a pool that has stopped.
    pub async fn permit(&self, pins: usize) -> Result<Permit<E>, PoolError> {
        let mut waiter = Waiter::new(self, |state| &mut state.permits);
        let number = poll_fn(|cx| {
            waiter.poll(cx, |state, config| {
                while state.permitted + pins > state.frames.len() {
                    match state.grow(&config.budget, config.max_frames) {
                        Ok(true) => {}
                        Ok(false) if pins > config.max_frames => {
                            return Some(Err(PoolError::TooManyPins(pins)));
                        }
                        Err(e) if pins > state.frames.len() => {
                            return Some(Err(PoolError::OutOfMemory(e)));
                        }
                        _ => return None,
                    }
                }
                state.permitted += pins;
                state.newest_permit += 1;
                state.held_permits.insert(state.newest_permit);
                Some(Ok(state.newest_permit))
            })
        })
        .await?;
        Ok(Permit(Rc::new(Permitted {
            pool: self.clone(),
            pins,
            number,
            used: Cell::new(0),
            allocating: Cell::new(false),
        })))
    }

    /// Notes that pages with these owners are in use from now on, so that no
    /// allocation takes one from the list of free pages (P2-A14).
    pub fn begin_owners(&self, owners: impl IntoIterator<Item = Owner>) {
        self.with(|state| state.owners.extend(owners.into_iter().map(Owner::raw)));
    }

    /// Notes that pages with these owners can be given back. An owner that is
    /// not in use is left out.
    pub fn end_owners(&self, owners: impl IntoIterator<Item = Owner>) {
        self.with(|state| {
            for owner in owners {
                state.owners.remove(&owner.raw());
            }
        });
    }

    /// The raw values of the owners in use, for checks.
    #[must_use]
    pub fn owners(&self) -> BTreeSet<u32> {
        self.with(|state| state.owners.clone())
    }

    /// Allocations since the opening that found a page on the list of free pages
    /// that is in use or not intact in its slot, and took theirs from the end of
    /// the file. The list or the mapping is damaged then, or that page.
    #[must_use]
    pub fn distrusted(&self) -> u64 {
        self.with(|state| state.distrusted)
    }

    /// Allocations since the opening that could not read a page on the list of
    /// free pages for an I/O error, and took theirs from the end of the file.
    #[must_use]
    pub fn unread(&self) -> u64 {
        self.with(|state| state.unread)
    }

    /// Number of the newest permit that was granted. Requests that still wait
    /// get higher ones.
    #[must_use]
    pub fn newest_permit(&self) -> u64 {
        self.with(|state| state.newest_permit)
    }

    /// Waits until no permit up to a number is held any more, nor a pin of
    /// one. Whoever looks something up only with a permit has forgotten by
    /// then what was there when that number was the newest.
    ///
    /// The caller must not hold such a permit itself.
    ///
    /// # Errors
    /// [`PoolError`] of a pool that has stopped.
    pub async fn passed(&self, number: u64) -> Result<(), PoolError> {
        poll_fn(|cx| {
            self.with(|state| {
                if let Err(e) = state.check() {
                    return Poll::Ready(Err(e));
                }
                if state.held_permits.first().is_none_or(|&n| n > number) {
                    return Poll::Ready(Ok(()));
                }
                if !state.passing.iter().any(|w| w.will_wake(cx.waker())) {
                    state.passing.push(cx.waker().clone());
                }
                Poll::Pending
            })
        })
        .await
    }

    /// Takes space in the log for an operation's records.
    ///
    /// # Arguments
    /// * `bytes` - the sum of [`crate::change::change_len`] over the records,
    ///   and [`crate::change::TXN_LEN`] for each of a transaction.
    /// * `pages` - how many pages that exist it may change. Each may need an
    ///   image.
    ///
    /// # Errors
    /// Those of [`Wal::credit`].
    ///
    /// # Panics
    /// Before [`Pool::attach`].
    pub async fn credit(&self, bytes: usize, pages: usize) -> Result<WalCredit<E>, PoolError> {
        self.with(State::check)?;
        let credit = self.wal().credit(bytes + pages * IMAGE).await;
        credit.map_err(PoolError::Log)
    }

    /// [`Pool::credit`] for changes of a transaction, which reserve the space
    /// for their undo.
    ///
    /// # Arguments
    /// * `space` - of the transaction.
    /// * `undo` - for the undo of its records: [`crate::change::run_need`] for
    ///   each that begins a run, else [`crate::change::item_len`].
    ///
    /// # Errors
    /// Those of [`UndoSpace::credit`].
    pub async fn credit_in(
        &self,
        space: &UndoSpace<E>,
        bytes: usize,
        pages: usize,
        undo: u64,
    ) -> Result<WalCredit<E>, PoolError> {
        self.with(State::check)?;
        let credit = space.credit(bytes + pages * IMAGE, undo).await;
        credit.map_err(PoolError::Log)
    }

    /// Takes space in the log for the step that reverses a run of changes,
    /// each with a [`WalCredit::part`] of it.
    ///
    /// # Arguments
    /// * `space` - of the transaction.
    /// * `size` - the sum of [`crate::change::item_len`] over the run.
    ///
    /// # Errors
    /// Those of [`UndoSpace::step`]. A full disk is none of them if the
    /// changes have reserved space.
    pub async fn credit_undo(
        &self,
        space: &UndoSpace<E>,
        size: usize,
    ) -> Result<WalCredit<E>, PoolError> {
        self.with(State::check)?;
        let credit = space.step(run_len(size), run_need(size)).await;
        credit.map_err(PoolError::Log)
    }

    fn wal(&self) -> Wal<E> {
        match &self.0.state.borrow().log {
            Log::Open(wal) => wal.clone(),
            Log::Recovering(..) => panic!("the pool has no log yet"),
        }
    }

    /// Changes pages in one step: either all records of `f` get into the
    /// log and the pages, or nothing has happened.
    ///
    /// # Arguments
    /// * `pins` - the pages, each once.
    /// * `f` - looks at the pages, and then changes them or returns an error.
    ///   It must not call the pool.
    ///
    /// # Returns
    /// What `f` returned, with the end of the records. The operation is
    /// acknowledged when [`Wal::wait_durable`] has returned for that.
    ///
    /// # Errors
    /// [`PoolError`] if the pool or the log has stopped; `f` did not run.
    ///
    /// # Panics
    /// If `f` returns an error after a change, if a change cannot be applied
    /// or needs more than the credit, or if a page is used twice.
    pub fn with_write<T, X>(
        &self,
        pins: &[&Pin<E>],
        credit: WalCredit<E>,
        f: impl FnOnce(&mut Writer<E>) -> Result<T, X>,
    ) -> Result<Result<(T, Option<Lsn>), X>, PoolError> {
        let done = self.write_group(pins, None, credit, f)?;
        Ok(done.map(|(result, placed)| (result, placed.map(|placed| placed.end()))))
    }

    /// Like [`Pool::with_write`], for changes of a transaction: tells where
    /// each record is.
    ///
    /// The transaction has to note its records in the same step, without a
    /// wait after this call: a checkpoint in between would not keep the log
    /// that undo needs (P2-A1).
    ///
    /// # Returns
    /// What `f` returned, and the records' places if there are any, by the
    /// numbers that [`Writer::change_in`] gave.
    ///
    /// # Errors
    /// Those of [`Pool::with_write`].
    ///
    /// # Panics
    /// As [`Pool::with_write`].
    pub fn with_transaction<T, X>(
        &self,
        pins: &[&Pin<E>],
        credit: WalCredit<E>,
        f: impl FnOnce(&mut Writer<E>) -> Result<T, X>,
    ) -> Result<Result<(T, Option<Placed>), X>, PoolError> {
        self.write_group(pins, None, credit, f)
    }

    /// Like [`Pool::with_write`], with new pages. They follow `pins` in the
    /// numbering of [`Writer`]. If anything is changed, `f` has to
    /// initialise all of them; what the mapping needs is added.
    ///
    /// # Arguments
    /// * `credit` - of [`Pool::credit_new`].
    ///
    /// # Errors
    /// Those of [`Pool::with_write`].
    ///
    /// # Panics
    /// As [`Pool::with_write`], and if a new page was not initialised.
    pub fn with_new<T, X>(
        &self,
        pins: &[&Pin<E>],
        new: Allocation<E>,
        credit: WalCredit<E>,
        f: impl FnOnce(&mut Writer<E>) -> Result<T, X>,
    ) -> Result<Result<(T, Option<Lsn>), X>, PoolError> {
        let done = self.with_new_in(pins, new, credit, f)?;
        Ok(done.map(|(result, placed)| (result, placed.map(|placed| placed.end()))))
    }

    /// Like [`Pool::with_new`], for changes of a transaction, which has to
    /// note them as after [`Pool::with_transaction`]. The new pages are not
    /// taken back if the changes are undone.
    ///
    /// # Arguments
    /// * `credit` - of [`Pool::credit_new_in`].
    ///
    /// # Returns
    /// As [`Pool::with_transaction`].
    ///
    /// # Errors
    /// Those of [`Pool::with_write`]; [`PoolError::Mapping`] if a new page is
    /// one of `pins`, or there twice.
    ///
    /// # Panics
    /// As [`Pool::with_new`].
    pub fn with_new_in<T, X>(
        &self,
        pins: &[&Pin<E>],
        new: Allocation<E>,
        credit: WalCredit<E>,
        f: impl FnOnce(&mut Writer<E>) -> Result<T, X>,
    ) -> Result<Result<(T, Option<Placed>), X>, PoolError> {
        let done = self.write_group(pins, Some((&new.mapped, &new.pages)), credit, f);
        // Now others may allocate.
        drop(new);
        done
    }

    /// Like [`Pool::with_write`], for an operation that also gives pages back.
    /// They are free if the closure returns no error, also if it changes
    /// nothing.
    ///
    /// # Arguments
    /// * `credit` - of [`Pool::credit_release`].
    ///
    /// # Errors
    /// Those of [`Pool::with_write`].
    ///
    /// # Panics
    /// As [`Pool::with_write`].
    pub fn with_release<T, X>(
        &self,
        pins: &[&Pin<E>],
        release: Release<E>,
        credit: WalCredit<E>,
        f: impl FnOnce(&mut Writer<E>) -> Result<T, X>,
    ) -> Result<Result<(T, Option<Lsn>), X>, PoolError> {
        let done = self.write_group(pins, Some((&release.mapped, &[])), credit, f);
        drop(release);
        Ok(done?.map(|(result, placed)| (result, placed.map(|placed| placed.end()))))
    }

    fn write_group<T, X>(
        &self,
        pins: &[&Pin<E>],
        new: Option<(&Mapped<E>, &[Pin<E>])>,
        credit: WalCredit<E>,
        f: impl FnOnce(&mut Writer<E>) -> Result<T, X>,
    ) -> Result<Result<(T, Option<Placed>), X>, PoolError> {
        let wal = self.wal();
        let mut pins = pins.to_vec();
        let old = pins.len();
        pins.extend(new.iter().flat_map(|(_, pages)| *pages));
        // The closure does not see those of the mapping.
        let visible = pins.len();
        pins.extend(new.iter().flat_map(|(mapped, _)| &mapped.pins));
        for pin in &pins {
            assert!(
                Rc::ptr_eq(&pin.share.0.pool.0, &self.0),
                "a pin of another pool"
            );
        }
        self.with(|state| {
            state.check()?;
            // A damaged list of free pages can name a page that this very
            // operation uses (broad review B1 of milestone 2A).
            for (index, pin) in pins.iter().enumerate().skip(old) {
                if pins[..index].iter().any(|other| other.frame == pin.frame) {
                    return Err(PoolError::Mapping(state.frames[pin.frame].id));
                }
            }
            let group = wal.begin(credit).map_err(PoolError::Log)?;
            let mut pages = Vec::with_capacity(pins.len());
            for (index, pin) in pins.iter().enumerate() {
                let lsn = state.page(pin.frame).page_lsn();
                let frame = &mut state.frames[pin.frame];
                // A free page can be in memory with its old contents.
                let fresh = frame.contents == Contents::Fresh
                    || (old..visible).contains(&index)
                    || index >= visible
                        && new.is_some_and(|(mapped, _)| mapped.is_new(index - visible));
                pages.push(Changing {
                    id: frame.id,
                    slot: frame.slot,
                    buf: frame.buf.take().unwrap_or_else(|| AlignedBuf::zeroed(0)),
                    fresh,
                    image: !fresh && lsn <= state.image_from,
                    last: None,
                });
            }
            // The mapping's records come first, so that redo finds every
            // page it creates mapped already (broad review B1). If nothing
            // else changes, the group is dropped and the mapping's pages get
            // their bytes back.
            let saved: Vec<AlignedBuf> = match new {
                Some(_) => pages[visible..]
                    .iter()
                    .map(|page| AlignedBuf::from_slice(&page.buf))
                    .collect(),
                None => Vec::new(),
            };
            let mut writer = Writer {
                pages,
                visible,
                group,
                apply: self.0.config.apply,
            };
            if let Some((mapped, _)) = new {
                writer.map(mapped, visible);
            }
            let result = f(&mut writer);
            let changed = writer.pages[..visible].iter().any(|p| p.last.is_some());
            assert!(result.is_ok() || !changed, "an error after a change");
            let releases = new.is_some_and(|(_, pages)| pages.is_empty());
            let changed = changed || releases && result.is_ok();
            if new.is_some() && changed {
                let fresh = writer.pages[..visible].iter().any(|page| page.fresh);
                assert!(!fresh, "a new page was not initialised");
            }
            let Writer {
                mut pages, group, ..
            } = writer;
            if !changed {
                for (page, saved) in pages[visible..].iter_mut().zip(saved) {
                    page.buf = saved;
                }
            }
            let mut records = None;
            if changed {
                // Before `finish`: at or above the redo LSN of every
                // checkpoint that has begun.
                let start = wal.insert_position();
                let placed = group.finish();
                for (page, pin) in pages.iter_mut().zip(&pins) {
                    if let Some(last) = page.last {
                        PageMut::new(&mut page.buf).set_lsn(placed.end_of(last));
                        state.changed(pin.frame, start);
                    }
                }
                records = Some(placed);
            }
            for (page, pin) in pages.into_iter().zip(&pins) {
                state.frames[pin.frame].buf = Some(page.buf);
            }
            Ok(result.map(|r| (r, records)))
        })
    }

    /// Begins a checkpoint. From now on the first change of every page logs
    /// all of it.
    ///
    /// # Returns
    /// The redo LSN, for [`Pool::flush_before`] and the checkpoint's record.
    ///
    /// # Panics
    /// Before [`Pool::attach`].
    pub fn begin_checkpoint(&self) -> Lsn {
        let redo = self.wal().insert_position();
        self.with(|state| state.image_from = redo);
        redo
    }

    /// Writes every change that was logged before `redo`, and fsyncs the
    /// file. Others can go on changing pages.
    ///
    /// # Errors
    /// [`PoolError`] if the pool has stopped.
    ///
    /// # Panics
    /// If another call is under way.
    pub async fn flush_before(&self, redo: Lsn) -> Result<(), PoolError> {
        let id = self.with(|state| {
            state.check()?;
            assert!(state.flush.is_none(), "two checkpoints at a time");
            state.flushes += 1;
            state.flush = Some(Flush {
                id: state.flushes,
                below: redo,
                syncing: false,
                done: false,
                waiting: None,
            });
            state.wake.append(&mut state.writers);
            Ok::<_, PoolError>(state.flushes)
        })?;
        let _flushing = Flushing(self);
        poll_fn(|cx| {
            self.with(|state| {
                let done = match &mut state.flush {
                    Some(flush) if flush.id == id => {
                        flush.waiting = Some(cx.waker().clone());
                        flush.done
                    }
                    _ => false,
                };
                if let Err(e) = state.check() {
                    Poll::Ready(Err(e))
                } else if done {
                    Poll::Ready(Ok(()))
                } else {
                    Poll::Pending
                }
            })
        })
        .await
    }

    /// Ends the tasks of the pool, after the I/O that has begun. Changes that
    /// were not written stay in the log only. Must be awaited to the end.
    ///
    /// # Errors
    /// Why the pool had stopped.
    pub async fn close(&self) -> Result<(), PoolError> {
        self.with(|state| {
            state.closing = true;
            state.wake_all();
        });
        // The state counts the tasks, so that a second call, or one after a
        // dropped call, also waits for them.
        poll_fn(|cx| {
            self.with(|state| {
                if state.reads == 0 && state.writing == 0 {
                    return Poll::Ready(());
                }
                if !state.closers.iter().any(|w| w.will_wake(cx.waker())) {
                    state.closers.push(cx.waker().clone());
                }
                Poll::Pending
            })
        })
        .await;
        self.with(|state| {
            state.release_all();
            state.error.clone().map_or(Ok(()), Err)
        })
    }

    /// How many pages the pool has read from the file since it started:
    /// its misses, for measurements (broad review B2).
    ///
    /// # Complexity
    /// O(1).
    #[must_use]
    pub fn misses(&self) -> u64 {
        self.with(|state| state.misses)
    }

    /// How many pages the pool has begun to write since it started, and how
    /// many of them before anybody waited for it, for measurements (P2-A12).
    ///
    /// # Complexity
    /// O(1).
    #[must_use]
    pub fn writes(&self) -> (u64, u64) {
        self.with(|state| state.writes)
    }

    /// The page file, if I/O may still be started.
    fn file(&self) -> Result<FileId, PoolError> {
        self.with(|state| state.failed().map_or(Ok(self.0.config.file), Err))
    }

    async fn write(&self, at: usize, mut buf: AlignedBuf) -> (Result<(), PoolError>, AlignedBuf) {
        let (slot, lsn, wal) = self.with(|state| {
            let frame = &state.frames[at];
            buf.set_len(PAGE_SIZE);
            if let Some(page) = &frame.buf {
                buf.copy_from_slice(page);
            }
            let wal = match &state.log {
                Log::Recovering(..) => None,
                Log::Open(wal) => Some(wal.clone()),
            };
            (frame.slot, Page::new(&buf).page_lsn(), wal)
        });
        self.0.config.codec.seal(slot, &mut buf);
        if let Some(wal) = wal
            && let Err(e) = wal.wait_durable(lsn).await
        {
            return (Err(PoolError::Log(e)), buf);
        }
        let failed = |cause| PoolError::Io {
            operation: "write",
            cause,
        };
        let disk = self.0.env.disk();
        write_all(disk, &|| self.file(), &failed, slot_offset(slot), buf).await
    }

    /// The fsync of [`State::syncing`].
    ///
    /// # Returns
    /// `false` if it failed; the pool has stopped then.
    async fn fsync(&self) -> bool {
        let synced = self.0.env.disk().fsync(self.0.config.file).await;
        if let Err(cause) = synced {
            let operation = "fsync";
            self.stop(PoolError::Io { operation, cause });
            return false;
        }
        self.with(|state| {
            state.syncing = false;
            state.wake.append(&mut state.writers);
        });
        true
    }

    async fn run_writer(self) {
        let _ended = WriterEnded(&self);
        let mut buf = AlignedBuf::zeroed(PAGE_SIZE);
        loop {
            let work = poll_fn(|cx| {
                self.with(|state| {
                    if state.closing || state.failed().is_some() {
                        return Poll::Ready(None);
                    }
                    let work = state.work();
                    if work.is_none() {
                        state.writers.push(cx.waker().clone());
                        return Poll::Pending;
                    }
                    Poll::Ready(work)
                })
            });
            match work.await {
                None => return,
                Some(Work::Write(at)) => {
                    let (written, back) = self.write(at, buf).await;
                    buf = back;
                    self.with(|state| {
                        state.edit(at, |frame| {
                            frame.writing = false;
                            let later = frame.later.take();
                            if written.is_ok() {
                                frame.dirty = later;
                            }
                        });
                        state.wake.append(&mut state.writers);
                    });
                    if let Err(e) = written {
                        self.stop(e);
                    }
                }
                Some(Work::Fsync(id)) => {
                    if !self.fsync().await {
                        return;
                    }
                    self.with(|state| {
                        if let Some(flush) = &mut state.flush
                            && flush.id == id
                        {
                            flush.done = true;
                            state.wake.extend(flush.waiting.take());
                        }
                    });
                }
                Some(Work::Grow(from, to)) => {
                    let disk = self.0.env.disk();
                    let grown = disk.allocate(self.0.config.file, from, to - from).await;
                    match grown {
                        Ok(()) if !self.fsync().await => return,
                        Ok(()) => self.with(|state| state.growth.durable = to),
                        Err(cause @ (SysError::NoSpace | SysError::TooLarge)) => {
                            self.with(|state| {
                                state.syncing = false;
                                state.growth.failed = Some(to);
                                state.growth.too_large = cause == SysError::TooLarge;
                                state.wake.append(&mut state.writers);
                            });
                        }
                        Err(cause) => {
                            let operation = "allocate";
                            return self.stop(PoolError::Io { operation, cause });
                        }
                    }
                    self.with(|state| state.wake.extend(state.growth.waiting.take()));
                }
            }
        }
    }

    /// Reads a page into its frame, whoever still waits for it.
    async fn read(self, at: usize) {
        let (slot, id, buf) = self.with(|state| {
            let frame = &mut state.frames[at];
            (frame.slot, frame.id, frame.buf.take())
        });
        let buf = buf.unwrap_or_else(|| AlignedBuf::zeroed(PAGE_SIZE));
        let (disk, config) = (self.0.env.disk(), &self.0.config);
        let (mut result, mut buf) = disk.read_at(config.file, slot_offset(slot), buf).await;
        if result.as_ref().is_ok_and(|&n| n < PAGE_SIZE) {
            let (mut io, mut page) = (AlignedBuf::zeroed(PAGE_SIZE), Vec::new());
            let offset = slot_offset(slot);
            let read = read_all(disk, config.file, offset, PAGE_SIZE, &mut io, &mut page).await;
            result = read.map(|()| {
                buf.copy_from_slice(&page);
                PAGE_SIZE
            });
        }
        // A slot past the end of the file is damage, not an I/O error: the
        // file was made at least as long as every slot in use (review 7A).
        let size = match &result {
            Err(_) => disk.len(config.file).await.ok(),
            Ok(_) => None,
        };
        let end = slot_offset(slot) + PAGE_SIZE as u64;
        let result = match result {
            Err(_) if size.is_some_and(|size| size < end) => Err(PoolError::Page {
                id,
                slot,
                error: PageError::WrongSize(
                    usize::try_from(size.unwrap_or(0).saturating_sub(slot_offset(slot)))
                        .unwrap_or(0),
                ),
            }),
            Err(cause) => Err(PoolError::Io {
                operation: "read",
                cause,
            }),
            Ok(_) => {
                let verified = config.codec.verify(slot, &buf, id);
                // Once per read, and records keep a page whole (broad
                // review B1).
                let checked = Page::from_bytes(&buf).and_then(|page| config.checked(page));
                let whole = |header| match checked {
                    Some(problem) => Err(PageError::Malformed(problem)),
                    None => Ok(header),
                };
                verified
                    .and_then(whole)
                    .map_err(|error| PoolError::Page { id, slot, error })
            }
        };
        self.with(|state| {
            let end = match &state.log {
                Log::Recovering(end, _) => *end,
                Log::Open(wal) => wal.insert_position(),
            };
            let result = result.and_then(|header| {
                if let Some(error) = state.failed() {
                    return Err(error);
                }
                if header.page_lsn > end {
                    return Err(PoolError::AheadOfLog {
                        id,
                        slot,
                        lsn: header.page_lsn,
                    });
                }
                Ok(())
            });
            let failed = result.is_err();
            let pins = state.edit(at, |frame| {
                frame.buf = Some(buf);
                frame.contents = match result {
                    Ok(()) => Contents::Ready,
                    Err(e) => Contents::Failed(e),
                };
                frame.pins
            });
            if failed {
                state.table.remove(&id);
                if pins == 0 {
                    state.release(at);
                }
            }
            let mut waiting = std::mem::take(&mut state.frames[at].waiting);
            state.wake.append(&mut waiting);
            state.reads -= 1;
            state.wake.append(&mut state.closers);
        });
    }
}

impl<E: Env + Clone + 'static> Pool<E> {
    /// Starts a pool for recovery: [`Pool::redo`] applies the log, until
    /// [`Pool::attach`] ends that.
    ///
    /// # Arguments
    /// * `redo` - where recovery starts to read the log. Pages that were not
    ///   changed since then need an image at their first change, because the
    ///   log has none.
    /// * `log_end` - where the log ended. All of it is durable.
    /// * `geometry` - that of the log's segments, to normalize positions.
    ///
    /// # Panics
    /// If the configuration allows no frame or no growth.
    pub fn start(env: &E, config: Config, redo: Lsn, log_end: Lsn, geometry: Geometry) -> Self {
        assert!(config.max_frames > 0, "a pool without frames");
        assert!(config.grow_by > 0, "a file that cannot grow");
        let pool = Self(Rc::new(Inner {
            env: env.clone(),
            config,
            state: RefCell::new(State {
                frames: Vec::new(),
                free: Vec::new(),
                table: HashMap::default(),
                dirty: BTreeSet::new(),
                evictable: 0,
                spare: 0,
                early: 0,
                writes: (0, 0),
                hand: 0,
                memory: Vec::new(),
                log: Log::Recovering(log_end, geometry),
                image_from: redo,
                permitted: 0,
                permits: Queue::default(),
                newest_permit: 0,
                held_permits: BTreeSet::new(),
                passing: Vec::new(),
                frames_wanted: Queue::default(),
                writers: Vec::new(),
                flush: None,
                flushes: 0,
                syncing: false,
                allocating: false,
                turns: Queue::default(),
                owners: BTreeSet::new(),
                distrusted: 0,
                unread: 0,
                list_ids: LIST_IDS,
                growth: Growth::default(),
                reads: 0,
                misses: 0,
                #[cfg(debug_assertions)]
                redone: HashMap::default(),
                window: None,
                released: Vec::new(),
                claims: HashMap::default(),
                error: None,
                closing: false,
                writing: WRITERS,
                closers: Vec::new(),
                wake: Vec::new(),
            }),
        }));
        for _ in 0..WRITERS {
            // Detached: `State::writing` tells when they have ended.
            drop(env.spawn(pool.clone().run_writer()));
        }
        pool
    }

    /// Ends recovery: pages can be changed from now on, and not be redone.
    ///
    /// If a write of the file failed during recovery, `wal` is stopped too
    /// (review 5A).
    ///
    /// # Panics
    /// If it was attached before (review 5B).
    pub fn attach(&self, wal: Wal<E>) {
        assert!(
            self.with(|state| matches!(state.log, Log::Recovering(..))),
            "attached twice"
        );
        if let Some(PoolError::Io { operation, cause }) = self.with(|state| state.error.clone()) {
            wal.stop(operation, "pages/main.db", cause);
        }
        self.with(|state| {
            state.log = Log::Open(wal);
            state.claims = HashMap::default();
        });
    }

    /// Applies a page record of the log, in the log's order.
    ///
    /// # Errors
    /// [`PoolError::Redo`] if the record contradicts the format, the page or
    /// the resource manager; those of `Permit::load`. Recovery has failed
    /// then.
    ///
    /// # Panics
    /// After [`Pool::attach`].
    pub async fn redo(&self, permit: &Permit<E>, record: &Record<'_>) -> Result<(), PoolError> {
        // Before anything is read or pinned (review 5B).
        assert!(
            self.with(|state| matches!(state.log, Log::Recovering(..))),
            "redo after recovery"
        );
        let h = record.header();
        let decoded = decode(h.page_images, record.body());
        let (id, slot, base, _) = decoded.ok_or(PoolError::Redo(record.start(), None))?;
        let corrupt = || PoolError::Redo(record.start(), Some(id));
        if !in_domain(id, slot, h.rm) {
            return Err(corrupt());
        }
        assert!(
            Rc::ptr_eq(&permit.0.pool.0, &self.0),
            "a permit of another pool"
        );
        let (pin, loaded) = match permit.pin_cached(id) {
            // A page starts from empty once only, when it is created
            // (review 7A).
            Some(_) if base == Base::Empty && !self.is_released(id) => return Err(corrupt()),
            Some(pin) => (pin, false),
            // What is in the file may be torn. It is not needed. But the
            // slot must be the page's: the mapping's records of a group come
            // first, and a new page has a slot that its allocation gave out
            // (broad review B1).
            None if base != Base::Page => {
                let (given, claimed) = self.with(|state| {
                    let window = state.window.as_ref();
                    let given = window.is_some_and(|w| w.given.contains(&(id, slot.get())));
                    (given, state.claims.get(&slot.get()).map(|c| c.0))
                });
                // A slot of another page is refused by the claim below.
                let fits = match (base, claimed) {
                    (Base::Empty, _) if given => true,
                    (Base::Empty, _) if !self.is_released(id) => false,
                    // Seen in this redo: maybe not in the file yet.
                    (_, Some(_)) => true,
                    (_, None) => self.free_for(id, slot).await?,
                };
                if !fits || !self.claim(id, slot, record.start()) {
                    return Err(corrupt());
                }
                (permit.create(id, slot).await?, false)
            }
            // A page sealed for another slot or ID is refused as it is read.
            None => {
                if !self.claim(id, slot, record.start()) {
                    return Err(corrupt());
                }
                (permit.load(id, slot).await?, true)
            }
        };
        self.with(|state| {
            let redone = Self::redo_in(state, &self.0.config, &pin, record, loaded);
            if let Err(e) = &redone {
                // The frame may hold half a change; no writer may write it
                // (review 7A).
                state.error.get_or_insert_with(|| e.clone());
                state.wake_all();
            }
            redone
        })
    }

    /// Whether the group in redo has taken a page from the list of free
    /// pages, or made it the first of that list (P2-A10).
    fn is_released(&self, id: PageId) -> bool {
        self.with(|state| state.released.contains(&id))
    }

    /// Records in redo that a slot belongs to a page; `false` if it belongs
    /// to another.
    fn claim(&self, id: PageId, slot: Slot, lsn: Lsn) -> bool {
        self.with(|state| state.claims.entry(slot.get()).or_insert((id, lsn)).0 == id)
    }

    /// Ends redo: every page that redo put in a slot or read from one is
    /// where the mapping says. Redo itself does not ask the mapping, whose
    /// pages may be torn until their records are replayed; now each is
    /// restored or intact (broad review A2).
    ///
    /// # Errors
    /// [`PoolError::Redo`] for the first record that put a page elsewhere;
    /// those of `Permit::mapped`.
    ///
    /// # Complexity
    /// One lookup per page changed since the redo LSN, which reads each
    /// page of the mapping on the way at most once into the pool.
    pub async fn check_slots(&self, permit: &Permit<E>) -> Result<(), PoolError> {
        let mut claims: Vec<_> =
            self.with(|state| state.claims.iter().map(|(&s, &c)| (s, c)).collect());
        claims.sort_unstable_by_key(|&(slot, _)| slot);
        for (slot, (id, lsn)) in claims {
            if permit.mapped(id).await? != Slot::new(slot) {
                return Err(PoolError::Redo(lsn, Some(id)));
            }
        }
        Ok(())
    }

    /// Whether a record of the mapping in redo gives out slots of its group's
    /// allocation only, and each once (broad review B1).
    fn allocated(
        window: Option<&mut Window>,
        claims: &mut Claims,
        page: PageId,
        change: Change<'_>,
        lsn: Lsn,
    ) -> bool {
        if change.kind != SET {
            return true;
        }
        let Some(window) = window else {
            return false;
        };
        let Some(body) = change.body.get(..8) else {
            return false;
        };
        let body = body.iter().rev().fold(0, |n, &b| n << 8 | u64::from(b));
        let (index, count, slot) = (body & 0xFFFF, body >> 16 & 0xFFFF, body >> 32);
        let slots = slot..slot.saturating_add(count);
        let inside = window.slots.contains(&slots.start) && slots.end <= window.slots.end;
        let used = |s: u64| window.given.iter().any(|&(_, given)| given == s);
        let Some((level, number)) = parse_node(page) else {
            return false;
        };
        if !inside || slots.clone().any(used) {
            return false;
        }
        for (i, s) in (index..index + count).zip(slots) {
            let child = number * FANOUT + i;
            let id = match level {
                1 => PageId::new(child),
                _ => node(level - 1, child),
            };
            if claims.entry(s).or_insert((id, lsn)).0 != id {
                return false;
            }
            window.given.push((id, s));
        }
        true
    }

    /// Whether a page may be created from an image at a slot in redo: the
    /// slot is in the file, and holds no page of another ID (broad review
    /// B1). Slots are never given out twice, so a page that the slot holds
    /// intact is this one; one that is torn or was never written guards
    /// nothing. The mapping is not asked: its pages in the file may be torn
    /// until redo has restored them.
    ///
    /// # Errors
    /// [`PoolError::Io`] if the file cannot be read.
    ///
    /// # Complexity
    /// One read of a page.
    async fn free_for(&self, id: PageId, slot: Slot) -> Result<bool, PoolError> {
        let (disk, config) = (self.0.env.disk(), &self.0.config);
        let io = |cause| PoolError::Io {
            operation: "read",
            cause,
        };
        let size = disk.len(config.file).await.map_err(io)?;
        if slot_offset(slot) + PAGE_SIZE as u64 > size {
            return Ok(false);
        }
        let (mut buf, mut page) = (AlignedBuf::zeroed(PAGE_SIZE), Vec::new());
        let at = slot_offset(slot);
        read_all(disk, config.file, at, PAGE_SIZE, &mut buf, &mut page)
            .await
            .map_err(io)?;
        Ok(!matches!(
            config.codec.verify(slot, &page, id),
            Err(PageError::WrongPage { .. })
        ))
    }

    /// The synchronous part of [`Pool::redo`].
    fn redo_in(
        state: &mut State<E>,
        config: &Config,
        pin: &Pin<E>,
        record: &Record<'_>,
        loaded: bool,
    ) -> Result<(), PoolError> {
        let h = record.header();
        let decoded = decode(h.page_images, record.body());
        let (id, slot, base, body) = decoded.ok_or(PoolError::Redo(record.start(), None))?;
        let corrupt = || PoolError::Redo(record.start(), Some(id));
        {
            let Log::Recovering(_, geometry) = state.log else {
                panic!("redo after recovery");
            };
            state.check()?;
            #[cfg(debug_assertions)]
            {
                // The first record of a page after the redo LSN has an
                // image or an `init`, and a page keeps its slot.
                let first = base == Base::Page && !state.redone.contains_key(&id);
                if first || *state.redone.entry(id).or_insert(slot) != slot {
                    return Err(corrupt());
                }
            }
            let frame = &mut state.frames[pin.frame];
            let (Some(buf), true) = (&mut frame.buf, frame.slot == slot) else {
                return Err(corrupt());
            };
            let mut page = PageMut::new(buf);
            match base {
                Base::Page => {}
                Base::Empty => {
                    page.clear(id);
                    // Once only.
                    state.released.retain(|&released| released != id);
                }
                Base::Image(image) => page.restore(image),
            }
            let found = page.as_page();
            // The first record of a page after the redo LSN has an image or
            // starts from an empty page (wal.md), so a page read from the
            // file was written by this redo, or by an earlier one from the
            // same log. This catches a page from before the redo LSN; a log
            // that breaks the rule is not caught when the file holds a later
            // page (P1-A19, review 6A).
            let old = loaded && found.page_lsn() <= state.image_from;
            // An image must have a header that the format allows; it is
            // sealed into the file as it is (review 6A).
            let bad_image = matches!(base, Base::Image(_))
                && (PageHeader::read_from(found.bytes()).is_err()
                    || config.checked(found).is_some());
            if found.page_id() != id || found.page_lsn() > record.start() || old || bad_image {
                return Err(corrupt());
            }
            let change = Change {
                rm: h.rm,
                kind: h.kind,
                body,
            };
            let before = counters(page.as_page());
            if h.rm == RM_MAPPING
                && !Self::allocated(
                    state.window.as_mut(),
                    &mut state.claims,
                    id,
                    change,
                    record.start(),
                )
            {
                return Err(corrupt());
            }
            let released = match h.rm {
                RM_MAPPING => crate::mapping::released(change, page.as_page()),
                _ => Vec::new(),
            };
            let typed = page.as_page().page_type();
            if !apply(config.apply, change, &mut page) {
                return Err(corrupt());
            }
            if let (Some((_, from)), Some((_, to))) = (before, counters(page.as_page()))
                && from < to
            {
                let given = Vec::new();
                state.window = Some(Window {
                    slots: from..to,
                    given,
                });
            }
            if released.iter().any(|id| state.released.contains(id)) {
                return Err(corrupt());
            }
            state.released.extend(released);
            // A record that gives a page its type, from empty or from an
            // image without one, is checked as a read is: once per page
            // (broad review A2).
            let retyped = page.as_page().page_type() != typed;
            if retyped && config.checked(page.as_page()).is_some() {
                return Err(corrupt());
            }
            // Normal, as the live change gave it (review 5A).
            page.set_lsn(geometry.normalize(record.end()));
            state.changed(pin.frame, record.start());
            if h.group_end {
                state.window = None;
                state.released.clear();
            }
            Ok(())
        }
    }
}

/// The slots that redo has seen, and the page and record of each.
type Claims = HashMap<u64, (PageId, Lsn), BuildHasherDefault<PageHasher>>;

/// Whether a page record may name `id` at `slot`: the space page and the
/// mapping's pages belong to the mapping's records, each at its own slots
/// (broad review A2). Another page may be one of the list of free pages; then
/// the mapping's records ask for its type (P2-A10).
fn in_domain(id: PageId, slot: Slot, rm: u8) -> bool {
    let reserved = id == SPACE || parse_node(id).is_some();
    let place = match slot.get() {
        1 => id == SPACE,
        2 => id == node(ROOT_LEVEL, 0),
        _ => id != SPACE && id != node(ROOT_LEVEL, 0),
    };
    place && (!reserved || rm == RM_MAPPING) && (reserved || (1..END).contains(&id.get()))
}

/// Whether a page's type belongs to its ID: the space page's and the
/// mapping's types to their IDs, the others to the rest. A page of the list
/// of free pages is checked whole.
fn typed_for_id(page: Page<'_>) -> Option<&'static str> {
    let id = page.page_id();
    let fits = match page.page_type() {
        None => true,
        Some(PageType::Space) => id == SPACE,
        Some(PageType::Mapping) => parse_node(id).is_some(),
        Some(PageType::FreeList) => {
            let is_whole = FreeList::open(page).is_some_and(|list| list.is_whole());
            return (!is_whole).then_some("not a page of the list of free pages");
        }
        Some(_) => id != SPACE && parse_node(id).is_none(),
    };
    (!fits).then_some("its type does not belong to its page ID")
}

impl Config {
    /// The checks of a page as it comes into memory: its type against its
    /// ID, then the database's format check.
    fn checked(&self, page: Page<'_>) -> Option<&'static str> {
        typed_for_id(page).or_else(|| (self.check)(page))
    }
}

fn apply(others: Apply, change: Change<'_>, page: &mut PageMut<'_>) -> bool {
    if change.rm == RM_MAPPING {
        crate::mapping::apply(change, page)
    } else {
        others(change, page)
    }
}

/// Ends a flush, also one that nobody waits for any more.
struct Flushing<'a, E: Env>(&'a Pool<E>);

impl<E: Env> Drop for Flushing<'_, E> {
    fn drop(&mut self) {
        self.0.with(|state| state.flush = None);
    }
}

/// Waits in one of the pool's queues and leaves it when dropped.
struct Waiter<'a, E: Env> {
    pool: &'a Pool<E>,
    queue: fn(&mut State<E>) -> &mut Queue,
    ticket: Option<u64>,
}

impl<'a, E: Env> Waiter<'a, E> {
    const fn new(pool: &'a Pool<E>, queue: fn(&mut State<E>) -> &mut Queue) -> Self {
        Self {
            pool,
            queue,
            ticket: None,
        }
    }

    /// Takes what `take` finds, when it is this one's turn.
    fn poll<T>(
        &mut self,
        cx: &Context<'_>,
        take: impl FnOnce(&mut State<E>, &Config) -> Option<Result<T, PoolError>>,
    ) -> Poll<Result<T, PoolError>> {
        let pool = self.pool;
        pool.with(|state| {
            if let Err(e) = state.check() {
                return Poll::Ready(Err(e));
            }
            if (self.queue)(state).is_next(self.ticket)
                && let Some(taken) = take(state, &pool.0.config)
            {
                (self.queue)(state).leave(self.ticket);
                self.ticket = None;
                let next = (self.queue)(state).first();
                state.wake.extend(next);
                return Poll::Ready(taken);
            }
            (self.queue)(state).wait(&mut self.ticket, cx);
            // Dirty pages may have to be written first.
            state.wake.append(&mut state.writers);
            Poll::Pending
        })
    }
}

impl<E: Env> Drop for Waiter<'_, E> {
    fn drop(&mut self) {
        if self.ticket.is_some() {
            self.pool.with(|state| {
                (self.queue)(state).leave(self.ticket);
                let next = (self.queue)(state).first();
                state.wake.extend(next);
            });
        }
    }
}

struct Permitted<E: Env> {
    pool: Pool<E>,
    pins: usize,
    /// See [`Pool::newest_permit`].
    number: u64,
    used: Cell<usize>,
    /// Whether an allocation of this permit holds the turn (review 7B).
    allocating: Cell<bool>,
}

impl<E: Env> Drop for Permitted<E> {
    fn drop(&mut self) {
        self.pool.with(|state| {
            state.permitted -= self.pins;
            if state.held_permits.first() == Some(&self.number) {
                state.wake.append(&mut state.passing);
            }
            state.held_permits.remove(&self.number);
            state.wake.extend(state.permits.first());
            state.release_all();
        });
    }
}

/// The right to hold a number of pins. It lasts as long as they do.
pub struct Permit<E: Env>(Rc<Permitted<E>>);

/// One pin of a permit.
struct Share<E: Env>(Rc<Permitted<E>>);

impl<E: Env> Drop for Share<E> {
    fn drop(&mut self) {
        self.0.used.set(self.0.used.get() - 1);
    }
}

impl<E: Env> Permit<E> {
    fn share(&self) -> Share<E> {
        let used = self.0.used.get();
        assert!(used < self.0.pins, "more pins than the permit allows");
        self.0.used.set(used + 1);
        Share(Rc::clone(&self.0))
    }

    /// Pins a page if it is in memory. Pages of the mapping are never
    /// returned: only an allocation changes them (review 7A).
    ///
    /// # Panics
    /// If the permit has no pin left.
    #[must_use]
    pub fn try_pin(&self, id: PageId) -> Option<Pin<E>> {
        if !(1..crate::mapping::END).contains(&id.get()) {
            return None;
        }
        self.pin_cached(id)
    }

    /// [`Permit::try_pin`] for any page, also those of the mapping.
    pub(crate) fn pin_cached(&self, id: PageId) -> Option<Pin<E>> {
        let frame = self.0.pool.with(|state| {
            // None after close, whose frames may go (broad review B2).
            if state.closing {
                return None;
            }
            let at = *state.table.get(&id)?;
            (state.frames[at].contents == Contents::Ready).then(|| {
                state.pin(at);
                at
            })
        })?;
        Some(Pin {
            frame,
            share: self.share(),
        })
    }

    /// Takes a frame and puts the page into it, unless the page is in memory
    /// by then.
    ///
    /// # Returns
    /// The frame, pinned, and whether the page was put there now.
    async fn occupy(
        &self,
        id: PageId,
        slot: Slot,
        contents: Contents,
    ) -> Result<(usize, bool), PoolError> {
        let pool = &self.0.pool;
        let found = |state: &mut State<E>| {
            let at = *state.table.get(&id)?;
            if contents == Contents::Fresh || state.frames[at].contents == Contents::Fresh {
                return Some(Err(PoolError::InUse(id)));
            }
            // A damaged mapping names another slot than before.
            if state.frames[at].slot != slot {
                return Some(Err(PoolError::Mapping(id)));
            }
            state.pin(at);
            Some(Ok((at, false)))
        };
        pool.with(State::check)?;
        if let Some(found) = pool.with(found) {
            return found;
        }
        let mut waiter = Waiter::new(pool, |state| &mut state.frames_wanted);
        poll_fn(|cx| {
            waiter.poll(cx, |state, config| {
                // Somebody else may have brought it in the meantime.
                if let Some(found) = found(state) {
                    return Some(found);
                }
                let at = state.grab(config)?;
                state.occupy(at, id, slot, contents.clone());
                Some(Ok((at, true)))
            })
        })
        .await
    }

    /// Creates a page. Nothing is read. Until [`Writer::init`] nobody else
    /// can pin it, and it vanishes with its pin.
    ///
    /// # Errors
    /// [`PoolError::InUse`] if somebody else has created it; [`PoolError`] of
    /// a pool that has stopped.
    ///
    /// # Panics
    /// If the permit has no pin left.
    pub(crate) async fn create(&self, id: PageId, slot: Slot) -> Result<Pin<E>, PoolError> {
        let share = self.share();
        let (frame, _) = self.occupy(id, slot, Contents::Fresh).await?;
        self.0.pool.with(|state| {
            if let Some(buf) = &mut state.frames[frame].buf {
                PageMut::new(buf).clear(id);
            }
        });
        Ok(Pin { frame, share })
    }
}

impl<E: Env + Clone + 'static> Permit<E> {
    /// Pins a page and reads it if it is not in memory.
    ///
    /// # Arguments
    /// * `slot` - where the mapping says it is.
    ///
    /// # Errors
    /// [`PoolError::Page`], [`PoolError::AheadOfLog`] and [`PoolError::Io`] if
    /// it cannot be read; it can be tried again. [`PoolError::InUse`] if it
    /// is being created. [`PoolError::Mapping`] if it is in memory from
    /// another slot. [`PoolError`] of a pool that has stopped.
    ///
    /// # Panics
    /// If the permit has no pin left.
    pub(crate) async fn load(&self, id: PageId, slot: Slot) -> Result<Pin<E>, PoolError> {
        let share = self.share();
        let pool = &self.0.pool;
        let (frame, new) = self.occupy(id, slot, Contents::Loading).await?;
        let pin = Pin { frame, share };
        if new {
            pool.with(|state| {
                state.reads += 1;
                state.misses += 1;
            });
            drop(pool.0.env.spawn(pool.clone().read(frame)));
        }
        poll_fn(|cx| {
            pool.with(|state| {
                let frame = &mut state.frames[pin.frame];
                match &frame.contents {
                    Contents::Loading => {
                        // Once per task, however often it is polled (review 5B).
                        if !frame.waiting.iter().any(|w| w.will_wake(cx.waker())) {
                            frame.waiting.push(cx.waker().clone());
                        }
                        Poll::Pending
                    }
                    Contents::Failed(e) => Poll::Ready(Err(e.clone())),
                    _ => Poll::Ready(Ok(())),
                }
            })
        })
        .await?;
        Ok(pin)
    }
}

/// Keeps a page in memory.
pub struct Pin<E: Env> {
    frame: usize,
    share: Share<E>,
}

impl<E: Env> Pin<E> {
    /// Looks at the page.
    ///
    /// # Arguments
    /// * `f` - must not change the pool or drop a pin.
    ///
    /// # Errors
    /// [`PoolError`] if the pool or the log has stopped.
    pub fn read<R>(&self, f: impl FnOnce(Page<'_>) -> R) -> Result<R, PoolError> {
        self.share.0.pool.with(State::check)?;
        let state = self.share.0.pool.0.state.borrow();
        Ok(f(state.page(self.frame)))
    }
}

impl<E: Env> Drop for Pin<E> {
    fn drop(&mut self) {
        self.share.0.pool.with(|state| state.unpin(self.frame));
    }
}

/// A page in [`Pool::with_write`].
struct Changing {
    id: PageId,
    slot: Slot,
    buf: AlignedBuf,
    /// Not initialised yet.
    fresh: bool,
    /// Its next record needs an image.
    image: bool,
    /// Index of its last record.
    last: Option<usize>,
}

/// Changes pages inside [`Pool::with_write`]. Pages are named by their place
/// in its list of pins.
pub struct Writer<E: Env> {
    pages: Vec<Changing>,
    /// The pages that the caller sees; the mapping's follow.
    visible: usize,
    group: WalGroup<E>,
    apply: Apply,
}

impl<E: Env> Writer<E> {
    /// Looks at a page, with the changes made so far. A new page can hold
    /// anything until [`Writer::init`]. Their records have no
    /// position yet, so its `page_lsn` is still the old one.
    #[must_use]
    pub fn page(&self, index: usize) -> Page<'_> {
        Page::new(&self.pages[..self.visible][index].buf)
    }

    /// Makes a new page a real one.
    ///
    /// # Panics
    /// If it is one already, or as [`Writer::change`] does.
    pub fn init(&mut self, index: usize, rm: u8, kind: u8, body: &[u8]) {
        assert_ne!(rm, RM_MAPPING, "only an allocation changes the mapping");
        assert!(index < self.visible, "page {index} of {}", self.visible);
        self.init_any(index, rm, kind, body);
    }

    /// [`Writer::init`], also of the mapping.
    fn init_any(&mut self, index: usize, rm: u8, kind: u8, body: &[u8]) {
        let page = &mut self.pages[index];
        assert!(page.fresh, "a page is initialised twice");
        // What a free page had before goes only now, with the first record.
        PageMut::new(&mut page.buf).clear(page.id);
        self.record(index, Change { rm, kind, body }, None);
        self.pages[index].fresh = false;
        let page_type = Page::new(&self.pages[index].buf).page_type();
        assert!(page_type.is_some(), "a page was initialised without a type");
    }

    /// Logs a change and applies it.
    ///
    /// # Arguments
    /// * `rm` - the resource manager.
    /// * `kind` - its operation.
    /// * `body` - all that the operation needs. Zeros of padding follow it
    ///   in redo.
    ///
    /// # Panics
    /// If the page is not initialised, or the change cannot be applied, does
    /// not fit into a record or exceeds the credit.
    pub fn change(&mut self, index: usize, rm: u8, kind: u8, body: &[u8]) {
        assert_ne!(rm, RM_MAPPING, "only an allocation changes the mapping");
        assert!(index < self.visible, "page {index} of {}", self.visible);
        self.change_any(index, rm, kind, body);
    }

    /// [`Writer::change`] by a transaction, which undo has to reverse, or
    /// which reverses another one.
    ///
    /// # Arguments
    /// * `txn` - the fields that the transaction gives. If the group has a
    ///   change of it already, the log sets `prev` itself.
    ///
    /// # Returns
    /// The record's number, for [`Placed::start_of`].
    ///
    /// # Panics
    /// As [`Writer::change`], and if the group may not have such a record
    /// (P2-A1).
    pub fn change_in(&mut self, index: usize, change: Change<'_>, txn: TxnFields) -> usize {
        assert_ne!(
            change.rm, RM_MAPPING,
            "only an allocation changes the mapping"
        );
        assert!(index < self.visible, "page {index} of {}", self.visible);
        assert!(!self.pages[index].fresh, "a page is not initialised");
        self.record(index, change, Some(txn))
    }

    /// [`Writer::change`], also of the mapping.
    fn change_any(&mut self, index: usize, rm: u8, kind: u8, body: &[u8]) {
        assert!(!self.pages[index].fresh, "a page is not initialised");
        self.record(index, Change { rm, kind, body }, None);
    }

    /// Logs what an allocation or a release changes in the mapping, whose pages are those
    /// from `at` on.
    fn map(&mut self, mapped: &Mapped<E>, at: usize) {
        for step in &mapped.steps {
            let index = at + step.page;
            if step.init {
                self.init_any(index, RM_MAPPING, step.kind, &step.body);
            } else {
                self.change_any(index, RM_MAPPING, step.kind, &step.body);
            }
        }
    }

    fn record(&mut self, index: usize, change: Change<'_>, txn: Option<TxnFields>) -> usize {
        let page = &mut self.pages[index];
        let base = if page.fresh {
            Base::Empty
        } else if page.image {
            Base::Image(&page.buf[..IMAGE])
        } else {
            Base::Page
        };
        let body = encode(page.id, page.slot, base, change.body);
        let mut header = header(change.rm, change.kind, page.image);
        header.txn = txn;
        let record = match self.group.append(&header, &body) {
            Ok(record) => record,
            Err(e) => panic!("a change of {:?} cannot be logged: {e}", page.id),
        };
        page.last = Some(record);
        page.image = false;
        assert!(
            apply(self.apply, change, &mut PageMut::new(&mut page.buf)),
            "change {}/{} does not fit to {:?}",
            change.rm,
            change.kind,
            page.id
        );
        record
    }
}

#[cfg(test)]
mod tests;
