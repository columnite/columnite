// SPDX-License-Identifier: AGPL-3.0-only

//! Deterministic simulation backend.
//!
//! One seed determines everything: task interleaving, virtual time, I/O
//! latencies, short reads and writes, injected faults and crash outcomes.
//! Three independent random streams are derived from the seed (scheduling,
//! faults, workload) so that a change in one area does not shift the others.
//!
//! # Examples
//! ```
//! use columnite_sys::sim::{SimConfig, SimEnv};
//! use columnite_sys::{Disk, Env};
//! use columnite_sys::buf::AlignedBuf;
//!
//! let env = SimEnv::new(42, SimConfig::default());
//! let e = env.clone();
//! let n = env.block_on(async move {
//!     let f = e.disk().create("data.bin").await.unwrap();
//!     let (r, _) = e.disk().write_at(f, 0, AlignedBuf::from_slice(&[7; 4096])).await;
//!     e.disk().fsync(f).await.unwrap();
//!     r.unwrap()
//! }).unwrap();
//! assert_eq!(n, 4096);
//! ```

mod disk;
mod net;
mod runtime;

use std::future::Future;
use std::rc::Rc;
use std::time::Duration;

pub use disk::{DiskFaults, FaultKind, InjectedFault, SECTOR, SimDisk};
pub use net::{SimListener, SimNet, SimStream};
use runtime::Core;
pub use runtime::{Event, SimError, Sleep, Tag};

use crate::env::Env;
use crate::rng::Rng;
use crate::task::JoinHandle;
use crate::time::{Instant, duration_nanos};

/// Simulation parameters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SimConfig {
    /// Maximum task polls in one [`SimEnv::block_on`] before giving up.
    pub max_steps: u64,
    /// Virtual time advances by `1..=max_step_ns` nanoseconds per poll.
    pub max_step_ns: u64,
    /// Disk operations take `0..max_io_latency_ns` of virtual time.
    pub max_io_latency_ns: u64,
    /// Number of recent trace events kept for diagnosis.
    pub trace_capacity: usize,
    /// Disk fault injection.
    pub disk_faults: DiskFaults,
}

impl Default for SimConfig {
    fn default() -> Self {
        Self {
            max_steps: 10_000_000,
            max_step_ns: 10_000,
            max_io_latency_ns: 200_000,
            trace_capacity: 1024,
            disk_faults: DiskFaults::default(),
        }
    }
}

/// A complete simulated environment. Cheap to clone; clones share state.
#[derive(Clone)]
pub struct SimEnv {
    core: Rc<Core>,
    disk: SimDisk,
    net: SimNet,
}

impl SimEnv {
    /// Creates an environment whose every decision derives from `seed`.
    pub fn new(seed: u64, cfg: SimConfig) -> Self {
        let faults = cfg.disk_faults.clone();
        let core = Rc::new(Core::new(seed, cfg));
        Self {
            disk: SimDisk::new(Rc::clone(&core), faults),
            net: SimNet::new(Rc::clone(&core)),
            core,
        }
    }

    /// Runs `fut` as a task until it completes. Other tasks keep running
    /// while it is pending; they stay alive after it completes.
    ///
    /// # Errors
    /// [`SimError::Deadlock`] if everything is blocked with no timer set;
    /// [`SimError::StepLimit`] if the step budget is exhausted.
    ///
    /// # Panics
    /// Panics if called from inside a simulated task.
    pub fn block_on<F>(&self, fut: F) -> Result<F::Output, SimError>
    where
        F: Future + 'static,
        F::Output: 'static,
    {
        let mut handle = self.core.spawn(fut);
        self.core.run_until(&|| handle.is_finished())?;
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        match std::pin::Pin::new(&mut handle).poll(&mut cx) {
            std::task::Poll::Ready(v) => Ok(v),
            std::task::Poll::Pending => Err(SimError::Deadlock),
        }
    }

    /// Simulates a process crash and restart: every task, timer, socket and
    /// file handle is destroyed, then the disk keeps only what the crash
    /// model lets survive.
    ///
    /// # Panics
    /// Panics if called from inside a simulated task.
    pub fn crash(&self) {
        self.core.kill_all_tasks();
        self.net.crash();
        self.disk.crash();
    }

    /// Simulates the death of the process while the machine keeps running
    /// (`kill -9`), and a restart: every task, timer, socket and file handle
    /// is destroyed, but names and completed writes stay visible, synced or
    /// not. Each sector of a write in flight, and each name change in
    /// flight, is applied or not. What was not synced can still be lost by a
    /// later [`SimEnv::crash`].
    ///
    /// To cut I/O short, let [`SimEnv::block_on`] return while other tasks
    /// still have operations in flight, or arm
    /// [`DiskFaults::crash_after_io`]: both calls use up a crash point that
    /// was reached.
    ///
    /// # Panics
    /// Panics if called from inside a simulated task.
    pub fn kill(&self) {
        self.core.kill_all_tasks();
        self.net.crash();
        self.disk.kill();
    }

    /// The simulated disk, with test controls beyond the [`crate::Disk`] trait.
    pub fn sim_disk(&self) -> &SimDisk {
        &self.disk
    }

    /// Hash of every event so far; equal seeds must give equal hashes.
    pub fn trace_hash(&self) -> u64 {
        self.core.trace_hash()
    }

    /// Number of events recorded.
    pub fn trace_len(&self) -> u64 {
        self.core.trace_len()
    }

    /// The most recent events (up to [`SimConfig::trace_capacity`]).
    pub fn trace_log(&self) -> Vec<Event> {
        self.core.trace_log()
    }

    /// Task polls executed so far.
    pub fn steps(&self) -> u64 {
        self.core.steps()
    }
}

impl Rng for SimEnv {
    /// The workload stream.
    fn next_u64(&self) -> u64 {
        self.core.workload.next_u64()
    }
}

impl Env for SimEnv {
    type Disk = SimDisk;
    type Net = SimNet;

    fn disk(&self) -> &SimDisk {
        &self.disk
    }

    fn net(&self) -> &SimNet {
        &self.net
    }

    fn now(&self) -> Instant {
        Instant::from_nanos(self.core.now())
    }

    fn sleep(&self, d: Duration) -> impl Future<Output = ()> + 'static {
        Sleep::new(Rc::clone(&self.core), duration_nanos(d))
    }

    fn spawn<F>(&self, fut: F) -> JoinHandle<F::Output>
    where
        F: Future + 'static,
        F::Output: 'static,
    {
        self.core.spawn(fut)
    }
}

#[cfg(test)]
mod tests;
