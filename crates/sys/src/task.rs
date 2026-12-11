// SPDX-License-Identifier: AGPL-3.0-only

//! Task plumbing shared by the runtime backends.
//!
//! Connection tasks are pinned to one worker thread (decision D3), so a
//! task's result can be handed to its [`JoinHandle`] through an `Rc` without
//! atomics.

use std::cell::RefCell;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::ThreadId;

/// A spawned task, type-erased. Spawning allocates once; polling does not.
pub(crate) type LocalTask = Pin<Box<dyn Future<Output = ()>>>;

struct JoinState<T> {
    result: Option<T>,
    waiter: Option<Waker>,
}

/// Awaits the result of a spawned task.
///
/// Dropping the handle detaches the task; it keeps running. If the task is
/// destroyed without finishing (for example by a simulated crash), the
/// handle stays pending forever.
pub struct JoinHandle<T> {
    state: Rc<RefCell<JoinState<T>>>,
}

impl<T> JoinHandle<T> {
    /// `true` once the task has produced its result.
    pub fn is_finished(&self) -> bool {
        self.state.borrow().result.is_some()
    }
}

impl<T> Future for JoinHandle<T> {
    type Output = T;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        let mut st = self.state.borrow_mut();
        if let Some(v) = st.result.take() {
            Poll::Ready(v)
        } else {
            st.waiter = Some(cx.waker().clone());
            Poll::Pending
        }
    }
}

/// Queue of woken task ids, shared with wakers (which must be `Send + Sync`).
///
/// Executors are single-threaded (decision D6 defers cross-thread wake-ups),
/// so a wake from another OS thread is a bug and panics: under simulation it
/// would make the schedule depend on real timing.
pub(crate) struct WakeQueue {
    owner: ThreadId,
    ids: Mutex<Vec<u64>>,
}

impl WakeQueue {
    /// A queue owned by the calling thread.
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            owner: std::thread::current().id(),
            ids: Mutex::new(Vec::new()),
        })
    }

    /// Appends a task id.
    pub(crate) fn push(&self, id: u64) {
        self.ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(id);
    }

    /// Moves every queued id, in wake order, into `out` (which must be
    /// empty). The two vectors swap storage, so steady-state draining does
    /// not allocate.
    pub(crate) fn swap_into(&self, out: &mut Vec<u64>) {
        debug_assert!(out.is_empty());
        std::mem::swap(
            &mut *self.ids.lock().unwrap_or_else(PoisonError::into_inner),
            out,
        );
    }
}

/// Waker of one task. Queues the task id at most once until it is polled.
pub(crate) struct TaskWaker {
    id: u64,
    queued: AtomicBool,
    queue: Arc<WakeQueue>,
}

impl TaskWaker {
    /// A waker for task `id`, initially marked as queued (a new task is
    /// placed on the run queue by its spawner).
    pub(crate) fn new(id: u64, queue: &Arc<WakeQueue>) -> Arc<Self> {
        Arc::new(Self {
            id,
            queued: AtomicBool::new(true),
            queue: Arc::clone(queue),
        })
    }

    /// Called right before polling: later wakes queue the task again.
    pub(crate) fn clear_queued(&self) {
        self.queued.store(false, Ordering::Relaxed);
    }
}

impl Wake for TaskWaker {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        assert_eq!(
            std::thread::current().id(),
            self.queue.owner,
            "task woken from a foreign thread"
        );
        if !self.queued.swap(true, Ordering::Relaxed) {
            self.queue.push(self.id);
        }
    }
}

/// Packs a slab index and its generation into one id.
pub(crate) const fn pack(index: u32, generation: u32) -> u64 {
    ((generation as u64) << 32) | index as u64
}

/// Splits an id made by [`pack`] into `(index, generation)`.
#[allow(clippy::cast_possible_truncation)] // splitting a packed u64
pub(crate) const fn unpack(id: u64) -> (u32, u32) {
    (id as u32, (id >> 32) as u32)
}

struct TaskSlot {
    generation: u32,
    task: Option<LocalTask>,
    waker: Option<(Arc<TaskWaker>, Waker)>,
}

/// Spawned tasks of one single-threaded executor, addressed by
/// generation-tagged ids, so a stale wake never polls a task that reused
/// the slot. Both runtime backends use it; they differ only in the order
/// in which they poll ready ids.
pub(crate) struct TaskSlab {
    slots: Vec<TaskSlot>,
    free: Vec<u32>,
    wakes: Arc<WakeQueue>,
    scratch: Vec<u64>,
}

impl TaskSlab {
    /// An empty slab owned by the calling thread.
    pub(crate) fn new() -> Self {
        Self {
            slots: Vec::new(),
            free: Vec::new(),
            wakes: WakeQueue::new(),
            scratch: Vec::new(),
        }
    }

    /// Stores `task` and returns its id; the caller queues it as ready.
    ///
    /// # Panics
    /// Panics when `u32::MAX` tasks are alive at once.
    ///
    /// # Complexity
    /// O(1) amortised; one waker `Arc` per task.
    pub(crate) fn insert(&mut self, task: LocalTask) -> u64 {
        let index = if let Some(i) = self.free.pop() {
            i
        } else {
            // An index that does not fit saturates to `u32::MAX`, which is
            // therefore never handed out: a full slab is refused instead of
            // aliasing a live slot, before the slot exists.
            let i = u32::try_from(self.slots.len()).unwrap_or(u32::MAX);
            assert!(i < u32::MAX, "task slab full");
            self.slots.push(TaskSlot {
                generation: 0,
                task: None,
                waker: None,
            });
            i
        };
        let slot = &mut self.slots[index as usize];
        slot.generation = slot.generation.wrapping_add(1);
        let id = pack(index, slot.generation);
        let tw = TaskWaker::new(id, &self.wakes);
        let waker = Waker::from(Arc::clone(&tw));
        slot.task = Some(task);
        slot.waker = Some((tw, waker));
        id
    }

    fn live(&self, id: u64) -> Option<usize> {
        let (index, generation) = unpack(id);
        let index = index as usize;
        self.slots
            .get(index)
            .filter(|s| s.generation == generation && s.task.is_some())
            .map(|_| index)
    }

    /// Passes the id of every task woken since the last call, ignoring
    /// stale ids (finished tasks, reused slots), to `ready`.
    pub(crate) fn drain_wakes(&mut self, mut ready: impl FnMut(u64)) {
        let mut ids = std::mem::take(&mut self.scratch);
        self.wakes.swap_into(&mut ids);
        for &id in &ids {
            if self.live(id).is_some() {
                ready(id);
            }
        }
        ids.clear();
        self.scratch = ids;
    }

    /// Takes a live task out for polling, with its waker. Later wakes
    /// queue it again.
    pub(crate) fn take(&mut self, id: u64) -> Option<(LocalTask, Waker)> {
        let index = self.live(id)?;
        let slot = &mut self.slots[index];
        let (tw, waker) = slot.waker.as_ref()?;
        tw.clear_queued();
        let waker = waker.clone();
        Some((slot.task.take()?, waker))
    }

    /// Returns a task that is still pending after a poll.
    pub(crate) fn put_back(&mut self, id: u64, task: LocalTask) {
        let (index, _) = unpack(id);
        self.slots[index as usize].task = Some(task);
    }

    /// Frees the slot of a task that completed.
    pub(crate) fn finish(&mut self, id: u64) {
        let (index, _) = unpack(id);
        self.slots[index as usize].waker = None;
        self.free.push(index);
    }

    /// Removes every task (for a crash or shutdown) and forgets queued
    /// wakes. The caller drops the tasks outside any borrow, because their
    /// destructors may use the runtime.
    pub(crate) fn take_all(&mut self) -> Vec<LocalTask> {
        self.free.clear();
        let mut tasks = Vec::new();
        for (i, s) in self.slots.iter_mut().enumerate() {
            s.waker = None;
            tasks.extend(s.task.take());
            self.free.push(u32::try_from(i).unwrap_or(u32::MAX));
        }
        let mut ids = std::mem::take(&mut self.scratch);
        self.wakes.swap_into(&mut ids);
        ids.clear();
        self.scratch = ids;
        tasks
    }

    #[cfg(test)]
    pub(crate) fn wake_queue(&self) -> &WakeQueue {
        &self.wakes
    }
}

/// Wraps `fut` so that its output is delivered to the returned handle.
pub(crate) fn joinable<F>(fut: F) -> (LocalTask, JoinHandle<F::Output>)
where
    F: Future + 'static,
    F::Output: 'static,
{
    let state = Rc::new(RefCell::new(JoinState {
        result: None,
        waiter: None,
    }));
    let st = Rc::clone(&state);
    let task = Box::pin(async move {
        let v = fut.await;
        let waiter = {
            let mut s = st.borrow_mut();
            s.result = Some(v);
            s.waiter.take()
        };
        if let Some(w) = waiter {
            w.wake();
        }
    });
    (task, JoinHandle { state })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::Wake;

    struct CountWake(AtomicUsize);
    impl Wake for CountWake {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn delivers_result_and_wakes_waiter() {
        let counter = Arc::new(CountWake(AtomicUsize::new(0)));
        let waker = Waker::from(Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);
        let (mut task, mut handle) = joinable(async { 41 + 1 });
        assert!(!handle.is_finished());
        assert!(Pin::new(&mut handle).poll(&mut cx).is_pending());
        assert!(task.as_mut().poll(&mut cx).is_ready());
        assert_eq!(counter.0.load(Ordering::Relaxed), 1);
        assert!(handle.is_finished());
        assert_eq!(Pin::new(&mut handle).poll(&mut cx), Poll::Ready(42));
    }

    #[test]
    fn finishing_without_waiter() {
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        let (mut task, mut handle) = joinable(async { "x" });
        assert!(task.as_mut().poll(&mut cx).is_ready());
        assert_eq!(Pin::new(&mut handle).poll(&mut cx), Poll::Ready("x"));
    }
}
