// SPDX-License-Identifier: AGPL-3.0-only

//! Deterministic single-threaded executor, virtual clock and event trace
//! (decision D4).

use std::cell::{Cell, RefCell};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use columnite_base::hash::mix;

use super::SimConfig;
use crate::rng::{Rng, Xoshiro256};
use crate::task::{JoinHandle, LocalTask, TaskSlab, joinable, unpack};

/// Why a simulation run stopped without the main future completing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SimError {
    /// The main future is pending, nothing is runnable and no timer is set.
    Deadlock,
    /// More than [`SimConfig::max_steps`] polls (likely a livelock).
    StepLimit(u64),
}

impl std::fmt::Display for SimError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Deadlock => f.write_str("simulation deadlocked: no runnable task and no timer"),
            Self::StepLimit(n) => write!(f, "simulation exceeded its step limit of {n}"),
        }
    }
}

impl std::error::Error for SimError {}

/// Trace event tags. Part of the canonical trace encoding: never renumber.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Tag {
    /// Task spawned: (slot, generation).
    Spawn = 1,
    /// Task polled: (slot, clock).
    Poll = 2,
    /// Timer fired: (sequence, deadline).
    Timer = 3,
    /// Disk operation submitted: (op code, file or inode).
    DiskSubmit = 4,
    /// Disk operation completed: (op code, result).
    DiskDone = 5,
    /// Injected fault: (fault code, detail).
    Fault = 6,
    /// Simulated crash: (io count, 0).
    Crash = 7,
    /// Network operation: (op code, bytes).
    Net = 8,
    /// Simulated process kill: (io count, 0).
    Kill = 9,
}

/// One recorded event: tag and two operands.
pub type Event = (Tag, u64, u64);

/// Running trace: a pinned 64-bit hash of every event plus a bounded log of
/// the most recent ones for diagnosing mismatches.
pub(crate) struct Trace {
    hash: Cell<u64>,
    count: Cell<u64>,
    log: RefCell<VecDeque<Event>>,
    cap: usize,
}

impl Trace {
    fn new(cap: usize) -> Self {
        Self {
            hash: Cell::new(0),
            count: Cell::new(0),
            log: RefCell::new(VecDeque::new()),
            cap,
        }
    }

    pub(crate) fn record(&self, tag: Tag, a: u64, b: u64) {
        self.hash
            .set(mix(mix(mix(self.hash.get(), tag as u64), a), b));
        self.count.set(self.count.get() + 1);
        if self.cap > 0 {
            let mut log = self.log.borrow_mut();
            if log.len() == self.cap {
                log.pop_front();
            }
            log.push_back((tag, a, b));
        }
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct TimerKey {
    at: u64,
    seq: u64,
}

struct TimerEntry {
    key: TimerKey,
    waker: Waker,
}

impl PartialEq for TimerEntry {
    fn eq(&self, o: &Self) -> bool {
        self.key == o.key
    }
}
impl Eq for TimerEntry {}
impl PartialOrd for TimerEntry {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for TimerEntry {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        self.key.cmp(&o.key)
    }
}

/// Shared simulator state: executor, clock, random streams and trace.
pub(crate) struct Core {
    pub(crate) cfg: SimConfig,
    now: Cell<u64>,
    sched: Xoshiro256,
    pub(crate) faults: Xoshiro256,
    pub(crate) workload: Xoshiro256,
    tasks: RefCell<TaskSlab>,
    ready: RefCell<Vec<u64>>,
    timers: RefCell<BinaryHeap<Reverse<TimerEntry>>>,
    timer_seq: Cell<u64>,
    pub(crate) trace: Trace,
    steps: Cell<u64>,
    running: Cell<bool>,
    tearing_down: Cell<bool>,
}

impl Core {
    pub(crate) fn new(seed: u64, cfg: SimConfig) -> Self {
        Self {
            now: Cell::new(0),
            sched: Xoshiro256::stream(seed, 1),
            faults: Xoshiro256::stream(seed, 2),
            workload: Xoshiro256::stream(seed, 3),
            tasks: RefCell::new(TaskSlab::new()),
            ready: RefCell::new(Vec::new()),
            timers: RefCell::new(BinaryHeap::new()),
            timer_seq: Cell::new(0),
            trace: Trace::new(cfg.trace_capacity),
            steps: Cell::new(0),
            running: Cell::new(false),
            tearing_down: Cell::new(false),
            cfg,
        }
    }

    pub(crate) fn now(&self) -> u64 {
        self.now.get()
    }

    pub(crate) fn tearing_down(&self) -> bool {
        self.tearing_down.get()
    }

    pub(crate) fn trace_hash(&self) -> u64 {
        self.trace.hash.get()
    }

    pub(crate) fn trace_len(&self) -> u64 {
        self.trace.count.get()
    }

    pub(crate) fn trace_log(&self) -> Vec<Event> {
        self.trace.log.borrow().iter().copied().collect()
    }

    pub(crate) fn steps(&self) -> u64 {
        self.steps.get()
    }

    /// Spawns a task. O(1) amortised; one boxed future and one waker `Arc`.
    pub(crate) fn spawn<F>(&self, fut: F) -> JoinHandle<F::Output>
    where
        F: Future + 'static,
        F::Output: 'static,
    {
        let (task, handle) = joinable(fut);
        let id = self.tasks.borrow_mut().insert(task);
        self.ready.borrow_mut().push(id);
        let (idx, generation) = unpack(id);
        self.trace
            .record(Tag::Spawn, u64::from(idx), u64::from(generation));
        handle
    }

    /// Registers a timer that wakes `waker` at `at`.
    pub(crate) fn add_timer(&self, at: u64, waker: Waker) {
        let seq = self.timer_seq.get();
        self.timer_seq.set(seq + 1);
        self.timers.borrow_mut().push(Reverse(TimerEntry {
            key: TimerKey { at, seq },
            waker,
        }));
    }

    fn fire_due_timers(&self) {
        loop {
            let entry = {
                let mut timers = self.timers.borrow_mut();
                match timers.peek() {
                    Some(Reverse(t)) if t.key.at <= self.now.get() => timers.pop(),
                    _ => None,
                }
            };
            let Some(Reverse(t)) = entry else { break };
            self.trace.record(Tag::Timer, t.key.seq, t.key.at);
            t.waker.wake();
        }
    }

    fn drain_wakes(&self) {
        let mut ready = self.ready.borrow_mut();
        self.tasks.borrow_mut().drain_wakes(|id| ready.push(id));
    }

    /// Polls one runnable task chosen by the scheduling stream.
    fn step(&self) {
        let id = {
            let mut ready = self.ready.borrow_mut();
            #[allow(clippy::cast_possible_truncation)] // below(len) < len
            let pick = self.sched.below(ready.len() as u64) as usize;
            ready.swap_remove(pick)
        };
        let jitter = 1 + self.sched.below(self.cfg.max_step_ns.max(1));
        self.now.set(self.now.get() + jitter);
        let (idx, _) = unpack(id);
        let Some((mut task, waker)) = self.tasks.borrow_mut().take(id) else {
            return;
        };
        self.trace.record(Tag::Poll, u64::from(idx), self.now.get());
        self.steps.set(self.steps.get() + 1);
        let mut cx = Context::from_waker(&waker);
        if task.as_mut().poll(&mut cx).is_ready() {
            self.tasks.borrow_mut().finish(id);
            // Dropped outside the borrow: destructors may spawn.
            drop(task);
        } else {
            self.tasks.borrow_mut().put_back(id, task);
        }
    }

    /// Runs until `done()` returns true.
    ///
    /// # Errors
    /// [`SimError::Deadlock`] or [`SimError::StepLimit`].
    pub(crate) fn run_until(&self, done: &dyn Fn() -> bool) -> Result<(), SimError> {
        assert!(
            !self.running.replace(true),
            "simulation re-entered from inside a task"
        );
        let result = loop {
            self.fire_due_timers();
            self.drain_wakes();
            if done() {
                break Ok(());
            }
            if self.steps.get() >= self.cfg.max_steps {
                break Err(SimError::StepLimit(self.cfg.max_steps));
            }
            if !self.ready.borrow().is_empty() {
                self.step();
                continue;
            }
            let next = self.timers.borrow().peek().map(|Reverse(t)| t.key.at);
            match next {
                Some(at) => self.now.set(self.now.get().max(at)),
                None => break Err(SimError::Deadlock),
            }
        };
        self.running.set(false);
        result
    }

    /// Destroys every task and timer, as a process crash would.
    pub(crate) fn kill_all_tasks(&self) {
        assert!(
            !self.running.get(),
            "crash() and kill() must be called outside the simulation loop"
        );
        self.tearing_down.set(true);
        let tasks: Vec<LocalTask> = self.tasks.borrow_mut().take_all();
        // Dropped outside the borrow: destructors may touch the simulator.
        drop(tasks);
        self.timers.borrow_mut().clear();
        self.ready.borrow_mut().clear();
        self.tearing_down.set(false);
    }
}

/// Future returned by [`crate::Env::sleep`] on the simulator.
pub struct Sleep {
    core: Rc<Core>,
    deadline: u64,
    registered: bool,
}

impl Sleep {
    pub(crate) fn new(core: Rc<Core>, nanos: u64) -> Self {
        let deadline = core.now().saturating_add(nanos);
        Self {
            core,
            deadline,
            registered: false,
        }
    }
}

impl Future for Sleep {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.core.now() >= self.deadline {
            return Poll::Ready(());
        }
        if !self.registered {
            self.registered = true;
            self.core.add_timer(self.deadline, cx.waker().clone());
        }
        Poll::Pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::SimConfig;
    use crate::task::pack;

    #[test]
    fn ids_roundtrip() {
        assert_eq!(unpack(pack(7, 9)), (7, 9));
        assert_eq!(unpack(pack(u32::MAX, u32::MAX)), (u32::MAX, u32::MAX));
    }

    #[test]
    fn trace_log_is_bounded() {
        let t = Trace::new(2);
        t.record(Tag::Spawn, 1, 1);
        t.record(Tag::Poll, 2, 2);
        t.record(Tag::Net, 3, 3);
        assert_eq!(t.count.get(), 3);
        assert_eq!(t.log.borrow().len(), 2);
        assert_eq!(t.log.borrow()[0], (Tag::Poll, 2, 2));
        let silent = Trace::new(0);
        silent.record(Tag::Crash, 0, 0);
        assert!(silent.log.borrow().is_empty());
        assert_ne!(silent.hash.get(), 0);
    }

    #[test]
    fn stale_wakes_are_ignored() {
        let core = Core::new(1, SimConfig::default());
        let h = core.spawn(async { 1 });
        core.run_until(&|| h.is_finished()).unwrap();
        // The finished task's slot is free; a wake for its id is dropped.
        core.tasks.borrow().wake_queue().push(pack(0, 1));
        core.drain_wakes();
        assert!(core.ready.borrow().is_empty());
        // Unknown slot.
        core.tasks.borrow().wake_queue().push(pack(99, 1));
        core.drain_wakes();
        assert!(core.ready.borrow().is_empty());
    }

    #[test]
    #[should_panic(expected = "foreign thread")]
    fn foreign_thread_wake_panics() {
        let core = Core::new(1, SimConfig::default());
        let slot = Rc::new(RefCell::new(None));
        let s2 = Rc::clone(&slot);
        let _h = core.spawn(std::future::poll_fn(move |cx| {
            *s2.borrow_mut() = Some(cx.waker().clone());
            Poll::<()>::Pending
        }));
        let _ = core.run_until(&|| slot.borrow().is_some());
        let waker: Waker = slot.borrow_mut().take().unwrap();
        let r = std::thread::spawn(move || waker.wake_by_ref()).join();
        if let Err(e) = r {
            std::panic::resume_unwind(e);
        }
    }

    #[test]
    fn timer_entries_order_by_deadline_then_sequence() {
        let a = TimerEntry {
            key: TimerKey { at: 5, seq: 2 },
            waker: Waker::noop().clone(),
        };
        let b = TimerEntry {
            key: TimerKey { at: 5, seq: 3 },
            waker: Waker::noop().clone(),
        };
        assert!(a < b);
        assert_eq!(a.partial_cmp(&b), Some(std::cmp::Ordering::Less));
        assert!(
            a == TimerEntry {
                key: TimerKey { at: 5, seq: 2 },
                waker: Waker::noop().clone()
            }
        );
    }

    #[test]
    fn errors_display() {
        assert!(SimError::Deadlock.to_string().contains("deadlocked"));
        assert!(SimError::StepLimit(3).to_string().contains('3'));
    }
}
