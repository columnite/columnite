// SPDX-License-Identifier: AGPL-3.0-only

//! The ring and its in-flight operations (decision D6).
//!
//! Every submitted operation lives in a slot keyed by `user_data`
//! (`generation << 32 | index`). The slot owns everything the kernel may
//! touch — buffers, paths, `statx` and `sockaddr` storage — and a reference
//! to every file descriptor the entry names, so neither memory nor an fd
//! number can be reused while the kernel may still use it.
//!
//! Dropping an operation's future never frees its slot: the slot is marked
//! abandoned and freed by its completion. Socket operations also get an
//! `ASYNC_CANCEL`. Dropping the ring cancels and drains every in-flight
//! operation first. A waker or destructor that panics during the drain
//! does not stop it; the panic is re-raised once the drain is done. If the
//! ring itself fails, the slots are leaked instead: memory the kernel may
//! still write is never freed.
//!
//! Wakers are called while the ring is borrowed, so a waker must not
//! touch the runtime (submit, poll or drop an operation). The runtime's
//! own task wakers only queue the task.
//!
//! Every slot expects exactly one completion. Multishot operations and
//! zero-copy sends (which post a second, notification completion) need a
//! different slot kind and are not used.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::task::{Poll, Waker};
use std::time::Duration;

use io_uring::{IoUring, opcode, squeue, types};

use super::fd::Fd;
use super::io_error;
use crate::buf::AlignedBuf;
use crate::error::SysError;
use crate::task::{pack, unpack};

/// `user_data` of cancel requests; their completions are ignored.
const CANCEL: u64 = u64::MAX;

/// Opcodes Columnite needs. The ring is restricted to exactly these plus the
/// optional ones that the kernel supports (`IORING_REGISTER_RESTRICTIONS`).
/// Everything here exists since Linux 5.15, below the 6.1 floor of K2.
pub(crate) const OPCODES: [(u8, &str); 13] = [
    (opcode::Read::CODE, "read"),
    (opcode::Write::CODE, "write"),
    (opcode::Fsync::CODE, "fsync"),
    (opcode::Fallocate::CODE, "fallocate"),
    (opcode::OpenAt2::CODE, "openat2"),
    (opcode::Statx::CODE, "statx"),
    (opcode::UnlinkAt::CODE, "unlinkat"),
    (opcode::RenameAt::CODE, "renameat"),
    (opcode::MkDirAt::CODE, "mkdirat"),
    (opcode::Accept::CODE, "accept"),
    (opcode::Connect::CODE, "connect"),
    (opcode::Send::CODE, "send"),
    (opcode::Recv::CODE, "recv"),
];

/// Used only internally, to cancel abandoned socket operations.
pub(crate) const CANCEL_OPCODE: (u8, &str) = (opcode::AsyncCancel::CODE, "async_cancel");

/// `ftruncate` through the ring needs Linux 6.9; older kernels use the
/// system call.
pub(crate) const FTRUNCATE_OPCODE: u8 = opcode::Ftruncate::CODE;

/// Memory the kernel may read or write while an operation is in flight.
///
/// Every variant keeps its data on the heap, so moving the value into the
/// slot does not move the bytes the kernel points to. The data sits only
/// in [`AlignedBuf`] or `Vec`, which hold raw pointers: unlike a `Box` (or
/// a `CString`, which wraps one), moving them does not retag the memory
/// under Stacked Borrows, so the pointer given to the kernel stays valid.
#[allow(dead_code)] // most payloads are only held, never read: they keep memory alive
pub(crate) enum Owned {
    /// Nothing besides the fds.
    None,
    /// A direct I/O buffer.
    Buf(AlignedBuf),
    /// A socket buffer.
    Bytes(Vec<u8>),
    /// How to open (one element), with the path.
    Open(Vec<types::OpenHow>, Vec<u8>),
    /// One NUL-terminated path.
    Path(Vec<u8>),
    /// Two NUL-terminated paths (rename).
    Paths(Vec<u8>, Vec<u8>),
    /// `statx` output (one element), with the path it describes.
    Statx(Vec<libc::statx>, Vec<u8>),
    /// Socket address for `connect` (one element).
    Addr(Vec<super::net::SockAddr>),
}

impl Owned {
    /// The direct I/O buffer. Every transfer gets its buffer back, except
    /// after the runtime shut down mid-operation.
    pub(crate) fn into_buf(self) -> AlignedBuf {
        match self {
            Self::Buf(b) => b,
            _ => AlignedBuf::zeroed(0),
        }
    }

    /// The socket buffer; see [`Owned::into_buf`].
    pub(crate) fn into_bytes(self) -> Vec<u8> {
        match self {
            Self::Bytes(b) => b,
            _ => Vec::new(),
        }
    }
}

/// Per-stream state shared with the stream's in-flight operations.
#[derive(Default)]
pub(crate) struct StreamState {
    /// A send was abandoned: how much of it reached the peer is unknown,
    /// so the byte stream can no longer be trusted.
    pub(crate) poisoned: Cell<bool>,
    /// A receive was abandoned and has not completed yet. The next read
    /// waits for it, so bytes are never reordered.
    pub(crate) abandoned_read: Cell<bool>,
    /// What an abandoned receive got: bytes the next read returns first,
    /// or an error it reports. Keeps dropped reads cancel-safe, like the
    /// simulator's.
    pub(crate) salvage: RefCell<Option<Result<Vec<u8>, i32>>>,
    /// The read waiting for `abandoned_read` to clear.
    pub(crate) waiter: Cell<Option<Waker>>,
    /// A read is in progress (one reader at a time).
    pub(crate) reading: Cell<bool>,
    /// A write is in progress (one writer at a time).
    pub(crate) writing: Cell<bool>,
}

/// What to do when an operation's future is dropped before completion.
pub(crate) enum Abandon {
    /// Nothing; resources are freed at completion.
    Free,
    /// The result is a new fd (open, accept): close it.
    CloseResult,
    /// A receive: keep what it returns for the next read.
    Read(Rc<StreamState>),
    /// A send: poison the stream at once.
    Write(Rc<StreamState>),
}

impl Abandon {
    /// Applied when the future is dropped.
    fn on_drop(&self) {
        match self {
            Self::Read(s) => s.abandoned_read.set(true),
            Self::Write(s) => s.poisoned.set(true),
            Self::Free | Self::CloseResult => {}
        }
    }

    /// Applied when the abandoned operation completes with `res`.
    fn on_complete(self, res: i32, owned: Owned) {
        match self {
            Self::CloseResult if res >= 0 => drop(Fd::new(res)),
            Self::Read(s) => {
                s.abandoned_read.set(false);
                let salvage = match res {
                    n if n > 0 => {
                        let mut bytes = owned.into_bytes();
                        bytes.truncate(n.unsigned_abs() as usize);
                        Some(Ok(bytes))
                    }
                    // Cancelled before receiving anything, or end of stream
                    // (which the next receive reports again).
                    0 => None,
                    e if e == -libc::ECANCELED => None,
                    e => Some(Err(-e)),
                };
                *s.salvage.borrow_mut() = salvage;
                if let Some(w) = s.waiter.take() {
                    w.wake();
                }
            }
            Self::Free | Self::CloseResult | Self::Write(_) => {}
        }
    }
}

enum State {
    Free,
    Pending(Option<Waker>),
    Done(i32),
    Abandoned,
}

struct Slot {
    generation: u32,
    state: State,
    owned: Owned,
    fds: [Option<Rc<Fd>>; 2],
    on_abandon: Abandon,
}

/// An operation to submit: the entry plus what it borrows.
pub(crate) struct Submission {
    /// The SQE; its pointers must point into `owned` or `'static` memory.
    pub(crate) entry: squeue::Entry,
    /// Memory referenced by `entry`.
    pub(crate) owned: Owned,
    /// Every fd referenced by `entry` (at most two), kept open until the
    /// completion arrives.
    pub(crate) fds: [Option<Rc<Fd>>; 2],
    /// Behaviour when the future is dropped early.
    pub(crate) on_abandon: Abandon,
}

/// The ring plus its operation slots.
pub(crate) struct Ring {
    uring: IoUring,
    slots: Vec<Slot>,
    free: Vec<u32>,
    in_flight: usize,
    /// Keys whose `ASYNC_CANCEL` did not fit the submission queue. Cancels
    /// come from dropped futures, which must not enter the kernel (that
    /// reaps completions and runs wakers inside a destructor); these are
    /// queued by the next poll, blocking wait or drain.
    cancels: Vec<u64>,
    /// The lock of the data directory, a descriptor that nothing else uses.
    /// It is unlocked once the ring has drained. If the ring cannot drain,
    /// it is only closed: it is registered in the ring too, so the kernel
    /// keeps the lock until the last request is done.
    lock: Option<Fd>,
}

fn is_busy(e: &std::io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::EBUSY | libc::EAGAIN))
}

impl Ring {
    /// Wraps an enabled ring.
    pub(crate) fn new(uring: IoUring) -> Self {
        Self {
            uring,
            slots: Vec::new(),
            free: Vec::new(),
            in_flight: 0,
            cancels: Vec::new(),
            lock: None,
        }
    }

    /// Hands the ring the lock it was registered with, to be released when
    /// the ring has drained.
    pub(crate) fn keep_lock(&mut self, lock: Fd) {
        self.lock = Some(lock);
    }

    /// Keeps [`Drop`] from unlocking the directory, as if operations were
    /// left.
    #[cfg(test)]
    pub(crate) fn forget_lock(&mut self) -> Option<Fd> {
        self.lock.take()
    }

    /// The ring's descriptor, for tests that break it.
    #[cfg(test)]
    pub(crate) fn uring_fd(&self) -> i32 {
        std::os::fd::AsRawFd::as_raw_fd(&self.uring)
    }

    /// Number of operations submitted and not yet completed.
    pub(crate) fn in_flight(&self) -> usize {
        self.in_flight
    }

    /// Queues an SQE. If the submission queue is full, hands it to the
    /// kernel first, reaping completions while the kernel pushes back.
    ///
    /// # Safety
    /// Every pointer in `entry` must stay valid until its completion is
    /// processed.
    unsafe fn push(&mut self, entry: &squeue::Entry) -> Result<(), SysError> {
        loop {
            // SAFETY: forwarded from the caller's contract.
            if unsafe { self.uring.submission().push(entry) }.is_ok() {
                return Ok(());
            }
            self.enter(0, None)?;
        }
    }

    /// Submits queued SQEs, optionally waits for `want` completions (at
    /// most `timeout` long), then processes every available completion.
    ///
    /// `EBUSY`/`EAGAIN` (completion queue overflow, temporary kernel
    /// shortage) are backpressure, not errors: the completions are
    /// processed and the caller's loop retries.
    ///
    /// # Errors
    /// Any other `io_uring_enter` failure.
    pub(crate) fn enter(&mut self, want: usize, timeout: Option<Duration>) -> Result<(), SysError> {
        let submitted = match timeout {
            Some(d) => {
                let ts = types::Timespec::new()
                    .sec(d.as_secs())
                    .nsec(d.subsec_nanos());
                let args = types::SubmitArgs::new().timespec(&ts);
                self.uring.submitter().submit_with_args(want, &args)
            }
            None => self.uring.submit_and_wait(want),
        };
        match submitted {
            Ok(_) => {}
            Err(e)
                if matches!(e.raw_os_error(), Some(libc::ETIME | libc::EINTR)) || is_busy(&e) => {}
            Err(e) => return Err(io_error(&e)),
        }
        self.process_completions();
        Ok(())
    }

    /// Hands queued SQEs to the kernel and processes completions that are
    /// already there, without waiting.
    ///
    /// Skips the system call only when nothing is queued and the kernel
    /// holds no completions back: under `IORING_FEAT_NODROP`, completions
    /// that did not fit the completion queue wait on a kernel list
    /// (`IORING_SQ_CQ_OVERFLOW`) until an `io_uring_enter` with
    /// `IORING_ENTER_GETEVENTS`, which `submit_and_wait` adds when that flag
    /// is set. (`IORING_SQ_TASKRUN` needs `IORING_SETUP_TASKRUN_FLAG`, which
    /// the ring does not use; adding it, or `DEFER_TASKRUN`, must also pass
    /// `GETEVENTS` here.)
    ///
    /// Completions are reaped before entering: the kernel can move its
    /// overflow list only into free completion queue entries. Deferred
    /// cancels are queued after the reap, for the same reason.
    ///
    /// # Errors
    /// See [`Ring::enter`].
    pub(crate) fn poll(&mut self) -> Result<(), SysError> {
        self.process_completions();
        self.flush_cancels();
        let idle = {
            let sq = self.uring.submission();
            sq.is_empty() && !sq.cq_overflow()
        };
        if idle { Ok(()) } else { self.enter(0, None) }
    }

    /// Processes every completion in the queue. Reads shared memory only;
    /// allocates nothing.
    fn process_completions(&mut self) {
        let Self {
            uring,
            slots,
            free,
            in_flight,
            cancels: _,
            lock: _,
        } = self;
        let cq = uring.completion();
        if cq.overflow() != 0 {
            // `NODROP` failed to allocate an overflow entry and the kernel
            // dropped a completion: its slot would wait forever, and so
            // would the shutdown drain.
            completions_dropped(cq.overflow())
        }
        for cqe in cq {
            let key = cqe.user_data();
            if key == CANCEL {
                continue;
            }
            let (index, generation) = unpack(key);
            let Some(slot) = slots
                .get_mut(index as usize)
                .filter(|s| s.generation == generation)
            else {
                // The slot bookkeeping no longer matches the kernel: memory
                // the kernel uses may already be freed or reused. Nothing
                // safe can follow (and a drain would wait forever).
                completion_mismatch(key)
            };
            match &mut slot.state {
                State::Pending(waker) => {
                    let waker = waker.take();
                    slot.state = State::Done(cqe.result());
                    *in_flight -= 1;
                    if let Some(w) = waker {
                        w.wake();
                    }
                }
                State::Abandoned => {
                    *in_flight -= 1;
                    release(slot, free, index, cqe.result());
                }
                State::Free | State::Done(_) => completion_mismatch(key),
            }
        }
    }

    /// Submits an operation.
    ///
    /// # Returns
    /// The key identifying the operation for [`Ring::poll_op`].
    ///
    /// # Errors
    /// The submission could not be handed to the kernel; the owned memory
    /// is returned with the error.
    ///
    /// # Safety
    /// Every pointer in `sub.entry` must point into heap memory owned by
    /// `sub.owned` or into `'static` memory, and `sub.fds` must hold every
    /// descriptor the entry names.
    ///
    /// # Complexity
    /// O(1) amortised, plus O(r) for the r completions reaped when the
    /// submission queue is full; no allocation once the slab has grown.
    pub(crate) unsafe fn submit(&mut self, sub: Submission) -> Result<u64, (SysError, Owned)> {
        // The index stays on the free list until the entry is queued: a
        // waker that panics while `push` reaps completions then loses
        // nothing.
        if self.free.is_empty() {
            // Index `u32::MAX` stays unused: a larger slab would truncate
            // indices into a live slot, and `pack(u32::MAX, u32::MAX)` is
            // `CANCEL`.
            if self.slots.len() >= u32::MAX as usize {
                return Err((SysError::Os(libc::ENOMEM), sub.owned));
            }
            self.slots.push(Slot {
                generation: 0,
                state: State::Free,
                owned: Owned::None,
                fds: [None, None],
                on_abandon: Abandon::Free,
            });
            self.free.push(slot_index(self.slots.len() - 1));
        }
        let index = self.free.last().copied().unwrap_or_default();
        let generation = self.slots[index as usize].generation.wrapping_add(1);
        let key = pack(index, generation);
        let entry = sub.entry.user_data(key);
        // SAFETY: the caller guarantees the entry only points into
        // `sub.owned` (heap data, which stays put when the value moves into
        // the slot below) or into 'static memory. The slot releases that
        // memory only after the completion has been processed, so it
        // outlives the kernel's use of it.
        if let Err(e) = unsafe { self.push(&entry) } {
            return Err((e, sub.owned));
        }
        // `push` may have reaped completions that freed other slots after
        // `index`; take `index` itself. The scan from the end covers only
        // the slots freed by those completions.
        if let Some(pos) = self.free.iter().rposition(|&i| i == index) {
            self.free.swap_remove(pos);
        }
        let slot = &mut self.slots[index as usize];
        slot.generation = generation;
        slot.state = State::Pending(None);
        slot.owned = sub.owned;
        slot.fds = sub.fds;
        slot.on_abandon = sub.on_abandon;
        self.in_flight += 1;
        Ok(key)
    }

    /// Checks an operation for completion, registering `waker` otherwise.
    ///
    /// # Returns
    /// The raw result (negative errno on failure) and the owned memory.
    pub(crate) fn poll_op(&mut self, key: u64, waker: &Waker) -> Poll<(i32, Owned)> {
        let (index, generation) = unpack(key);
        let Some(slot) = self
            .slots
            .get_mut(index as usize)
            .filter(|s| s.generation == generation)
        else {
            return Poll::Ready((-libc::ECANCELED, Owned::None));
        };
        match &mut slot.state {
            State::Done(res) => {
                let res = *res;
                let owned = std::mem::replace(&mut slot.owned, Owned::None);
                slot.fds = [None, None];
                slot.on_abandon = Abandon::Free;
                slot.state = State::Free;
                self.free.push(index);
                Poll::Ready((res, owned))
            }
            State::Pending(w) => {
                if !w.as_ref().is_some_and(|w| w.will_wake(waker)) {
                    *w = Some(waker.clone());
                }
                Poll::Pending
            }
            State::Free | State::Abandoned => Poll::Ready((-libc::ECANCELED, Owned::None)),
        }
    }

    /// Marks an operation whose future was dropped. The slot is freed when
    /// the completion arrives; `cancel` also asks the kernel to stop it.
    pub(crate) fn abandon(&mut self, key: u64, cancel: bool) {
        let (index, generation) = unpack(key);
        let Some(slot) = self
            .slots
            .get_mut(index as usize)
            .filter(|s| s.generation == generation)
        else {
            return;
        };
        match slot.state {
            State::Pending(_) => {
                slot.on_abandon.on_drop();
                slot.state = State::Abandoned;
                if cancel {
                    self.cancel(key);
                }
            }
            State::Done(res) => {
                // Completed but never observed: apply the abandon rule now.
                slot.on_abandon.on_drop();
                release(slot, &mut self.free, index, res);
            }
            State::Free | State::Abandoned => {}
        }
    }

    /// Queues an `ASYNC_CANCEL` for `key` without entering the kernel; if
    /// the submission queue is full, defers it (see `Ring::cancels`).
    fn cancel(&mut self, key: u64) {
        let entry = opcode::AsyncCancel::new(key).build().user_data(CANCEL);
        // SAFETY: a cancel entry holds no pointers.
        if unsafe { self.uring.submission().push(&entry) }.is_err() {
            self.cancels.push(key);
        }
    }

    /// Queues the deferred `ASYNC_CANCEL`s (see `Ring::cancels`). Unlike
    /// [`Ring::cancel`], this may enter the kernel to make room, so it
    /// runs only where wakers may run.
    ///
    /// A key leaves the list only once its entry is queued, so a waker
    /// that panics while `push` reaps completions loses no cancel. A
    /// cancel whose operation completed meanwhile is harmless: the key's
    /// generation no longer matches, and the kernel answers `ENOENT`.
    pub(crate) fn flush_cancels(&mut self) {
        while let Some(&key) = self.cancels.last() {
            let entry = opcode::AsyncCancel::new(key).build().user_data(CANCEL);
            // SAFETY: a cancel entry holds no pointers. `push` only fails
            // when the ring itself is broken; then the operation completes
            // or the runtime fails, and its slot keeps the memory alive
            // either way.
            if unsafe { self.push(&entry) }.is_err() {
                return;
            }
            self.cancels.pop();
        }
    }

    /// Startup check: cancels a nonexistent operation and waits for the
    /// answer, proving `io_uring_enter` works under the current policy.
    ///
    /// # Errors
    /// The `io_uring_enter` failure (for example `EPERM` from seccomp).
    pub(crate) fn round_trip(&mut self) -> std::io::Result<()> {
        // No operation is in flight at startup, so no live key equals
        // `CANCEL - 1` (it could later: index `u32::MAX - 1`, generation
        // `u32::MAX`). Use this only here.
        let entry = opcode::AsyncCancel::new(CANCEL - 1)
            .build()
            .user_data(CANCEL);
        // SAFETY: a cancel entry holds no pointers.
        unsafe { self.uring.submission().push(&entry) }
            .map_err(|_| std::io::Error::from_raw_os_error(libc::EBUSY))?;
        self.uring.submit_and_wait(1)?;
        self.process_completions();
        Ok(())
    }

    /// Cancels every in-flight operation and waits until none remain.
    /// Used when the runtime shuts down, before its tasks are dropped: an
    /// operation whose future is still alive is treated as abandoned.
    pub(crate) fn drain(&mut self) {
        let keys: Vec<u64> = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, s)| matches!(s.state, State::Pending(_) | State::Abandoned))
            .map(|(i, s)| pack(slot_index(i), s.generation))
            .collect();
        // `keys` covers every key still deferred.
        self.cancels.clear();
        for key in keys {
            self.cancel(key);
        }
        while self.in_flight > 0 {
            self.flush_cancels();
            if self.enter(1, None).is_err() {
                // The ring is unusable; keep the memory alive forever rather
                // than free buffers the kernel might still write.
                std::mem::forget(std::mem::take(&mut self.slots));
                return;
            }
        }
        // Completed but never observed: run their abandon rules (closing
        // late accepts and opens).
        for i in 0..self.slots.len() {
            if let State::Done(res) = self.slots[i].state {
                let slot = &mut self.slots[i];
                slot.on_abandon.on_drop();
                release(slot, &mut self.free, slot_index(i), res);
            }
        }
    }
}

/// Stops the process on a completion that matches no in-flight operation.
///
/// This is an abort, not a panic: unwinding would run destructors over
/// slots whose memory the kernel may still own.
#[cold]
#[expect(
    clippy::print_stderr,
    reason = "the process aborts; there is no other channel"
)]
fn completion_mismatch(key: u64) -> ! {
    eprintln!("columnite: io_uring completion {key:#x} matches no in-flight operation; aborting");
    std::process::abort()
}

/// The `u32` index of slot `i`. `submit` keeps the slab below `u32::MAX`
/// slots, so the cast never truncates.
#[allow(clippy::cast_possible_truncation)]
fn slot_index(i: usize) -> u32 {
    debug_assert!(i < u32::MAX as usize);
    i as u32
}

/// Aborts: the kernel dropped `count` completions, so slot bookkeeping no
/// longer matches it (same reasoning as [`completion_mismatch`]).
#[cold]
#[expect(
    clippy::print_stderr,
    reason = "the process aborts; there is no other channel"
)]
fn completions_dropped(count: u32) -> ! {
    eprintln!("columnite: the kernel dropped {count} io_uring completions; aborting");
    std::process::abort()
}

/// Frees an abandoned slot after its completion, applying its abandon rule.
///
/// The slot is returned to the free list before the rule runs, so a waker
/// or destructor that panics inside it leaves no half-released slot.
fn release(slot: &mut Slot, free: &mut Vec<u32>, index: u32, res: i32) {
    let owned = std::mem::replace(&mut slot.owned, Owned::None);
    let rule = std::mem::replace(&mut slot.on_abandon, Abandon::Free);
    let fds = std::mem::take(&mut slot.fds);
    slot.state = State::Free;
    free.push(index);
    rule.on_complete(res, owned);
    drop(fds);
}

impl Drop for Ring {
    /// Cancels and drains every in-flight operation, unlocks the data
    /// directory if none is left, then lets the fields drop.
    ///
    /// The drain runs user code: stored wakers and the destructors of
    /// abandoned values. If one panics, the drain is resumed until it
    /// finishes, and the first panic is re-raised afterwards. Letting it
    /// unwind at once would drop `uring` (closing the ring without waiting
    /// for the kernel) and then `slots`, freeing buffers the kernel may
    /// still write. Retrying ends: every panic happens after its slot or
    /// completion was already consumed, so no step runs twice.
    fn drop(&mut self) {
        let mut first_panic = None;
        while let Err(panic) =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.drain()))
        {
            if first_panic.is_none() {
                first_panic = Some(panic);
            } else {
                // Dropping a payload runs user code that may panic again,
                // outside any `catch_unwind`: leak it instead.
                std::mem::forget(panic);
            }
        }
        // Closing the ring would release the lock as well, but only some time
        // later; a runtime that starts right away would find it taken.
        if self.in_flight == 0
            && let Some(lock) = &self.lock
        {
            let _ = lock.unlock();
        }
        if let Some(panic) = first_panic {
            resume_unless_panicking(panic);
        }
    }
}

/// Re-raises a panic caught in a destructor, unless the thread is already
/// unwinding: a second panic escaping a destructor then would abort. The
/// payload is leaked in that case (dropping it runs user code).
pub(crate) fn resume_unless_panicking(panic: Box<dyn std::any::Any + Send>) {
    if std::thread::panicking() {
        std::mem::forget(panic);
    } else {
        std::panic::resume_unwind(panic);
    }
}
