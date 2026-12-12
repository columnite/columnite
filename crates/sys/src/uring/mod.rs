// SPDX-License-Identifier: AGPL-3.0-only

//! Production backend: `io_uring` with `O_DIRECT` files (Linux only).
//!
//! Phase 0 runs one ring on the calling thread (decision D6, amendment A2).
//! [`UringRuntime`] owns the ring, the task executor and the timers;
//! [`UringEnv`] handles, given to tasks, implement [`Env`].
//!
//! The event loop polls ready tasks in FIFO order, then hands queued
//! submissions to the kernel and processes completions without blocking.
//! Only when no task is ready does it block in the kernel, until a
//! completion arrives or the earliest timer is due. Timers live in user
//! space, like the simulator's: a sleep that is dropped costs no system
//! call.
//!
//! # Security
//!
//! The ring is created disabled, restricted to the opcodes Columnite uses
//! (`IORING_REGISTER_RESTRICTIONS`; no SQE flags, no later `register`
//! calls) and only then enabled. A startup probe makes one real round trip,
//! so a kernel or seccomp policy that blocks `io_uring` fails at startup
//! with a clear message.
//!
//! # Examples
//!
//! ```no_run
//! use columnite_sys::uring::UringRuntime;
//! use columnite_sys::{Disk, Env};
//!
//! let rt = UringRuntime::new("/var/lib/columnite".as_ref()).expect("io_uring");
//! let env = rt.env();
//! rt.block_on(async move { env.disk().create_dir("wal").await }).expect("mkdir");
//! ```

mod disk;
mod fd;
mod net;
mod ring;

use std::cell::{Cell, RefCell};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, VecDeque};
use std::fmt;
use std::future::Future;
use std::os::unix::fs::OpenOptionsExt as _;
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use columnite_base::hash::FxHashMap;
use io_uring::{IoUring, register, squeue};

pub use disk::UringDisk;
pub use net::{UringListener, UringNet, UringStream};

use self::fd::Fd;
use self::ring::{Abandon, Owned, Ring, Submission};
use crate::env::Env;
use crate::error::{Result, SysError};
use crate::rng::{Rng, Xoshiro256};
use crate::task::{JoinHandle, LocalTask, TaskSlab, joinable};
use crate::time::Instant;

/// Submission queue entries per ring. The completion queue is 8 times
/// larger; beyond that the kernel holds completions back (`NODROP`) and
/// pushes back with `EBUSY`, which the ring treats as backpressure.
const ENTRIES: u32 = 256;

/// Largest single transfer: 1 GiB, keeping lengths in `u32` and aligned.
const MAX_IO: usize = 1 << 30;

/// Pause between two attempts to lock the data directory. Short in tests,
/// which must notice a lock that comes a little too early.
const LOCK_RETRY: Duration = Duration::from_millis(if cfg!(test) { 1 } else { 50 });

/// How long a locked data directory is waited for. The kernel releases the
/// lock of a killed process only after its last write (P1-A18), and whoever
/// supervises the server restarts it at once.
const LOCK_WAIT: Duration = Duration::from_secs(10);

/// Why the runtime could not start.
#[derive(Debug)]
pub struct SetupError {
    /// The step that failed.
    pub step: &'static str,
    /// Whether the step concerns `io_uring` itself (rather than, say, the
    /// data directory).
    pub io_uring: bool,
    /// The underlying error.
    pub source: std::io::Error,
}

impl fmt::Display for SetupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.io_uring {
            write!(
                f,
                "io_uring is unavailable ({}: {}). Columnite needs Linux 6.1 or newer with io_uring \
                 enabled: check the kernel.io_uring_disabled sysctl and, in containers, use a \
                 seccomp profile that allows io_uring_setup, io_uring_enter and \
                 io_uring_register (docker/seccomp-columnite.json)",
                self.step, self.source
            )
        } else {
            write!(f, "cannot start: {}: {}", self.step, self.source)
        }
    }
}

impl std::error::Error for SetupError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

#[cfg(test)]
thread_local! {
    /// Test hook: the setup step that should fail (decision D8).
    static FAIL_STEP: Cell<Option<&'static str>> = const { Cell::new(None) };
    /// Test hook: how long to wait for the lock instead of [`LOCK_WAIT`].
    static TEST_LOCK_WAIT: Cell<Option<Duration>> = const { Cell::new(None) };
}

/// Refuses a file system whose directory locks other machines may not see.
///
/// Linux locks a directory of NFS, SMB or 9p within this machine only, and
/// reports success. So this is a list of what is known to be local; anything
/// else is refused, also the network file system that nobody has thought of.
/// The list is about the lock, not about durability: tmpfs and a container's
/// overlay are in it for tests and trials. ext2 and ext3 are not: they have
/// no `fallocate`, which the log needs (P1-A18).
///
/// # Arguments
/// * `name` - the name in the kernel's mount table. Not the number that
///   `statfs(2)` gives: 9p passes on that of the server's own file system.
///
/// # Errors
/// [`std::io::ErrorKind::Unsupported`] if `name` is not in the list.
fn local_file_system(name: &str) -> std::io::Result<()> {
    const LOCAL: [&str; 5] = ["ext4", "xfs", "btrfs", "tmpfs", "overlay"];
    if LOCAL.contains(&name) {
        return Ok(());
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        format!(
            "its file system ({name}) is not supported: it lacks what the database needs, or \
             another machine could use the directory at the same time. Use a directory on ext4, \
             xfs or btrfs; with Docker, a named volume instead of a bind mount"
        ),
    ))
}

/// The name of the file system that `file` is on, from the mount table.
///
/// # Errors
/// [`std::io::ErrorKind::Unsupported`] if the mount is not in the table;
/// otherwise the error of reading `/proc`, which must be mounted.
fn file_system(file: &Fd) -> std::io::Result<String> {
    let read = |path: &str| {
        std::fs::read(path).map_err(|e| {
            let text = format!("cannot find out its file system: {path}: {e}");
            std::io::Error::new(e.kind(), text)
        })
    };
    let info = read(&format!("/proc/self/fdinfo/{}", file.raw()))?;
    let mounts = read("/proc/self/mountinfo")?;
    let info = String::from_utf8_lossy(&info);
    let name = mount_id(&info).and_then(|id| mounted_type(&mounts, id));
    name.ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "its mount is not in /proc/self/mountinfo, so its file system is unknown. In a \
             chroot, the directory or the new root must be a mount of its own (mount --bind)",
        )
    })
}

/// The mount of an open file, from its `/proc/self/fdinfo` entry.
fn mount_id(fdinfo: &str) -> Option<&str> {
    let mut lines = fdinfo.lines();
    lines.find_map(|l| l.strip_prefix("mnt_id:")).map(str::trim)
}

/// The type of the mount `id`, from `/proc/self/mountinfo`: the first field
/// behind the one that is a single `-`. Spaces in paths are escaped there.
///
/// The table has the other mounts of the machine too, and a path can be any
/// bytes, so it need not be UTF-8.
fn mounted_type(mountinfo: &[u8], id: &str) -> Option<String> {
    let table = String::from_utf8_lossy(mountinfo);
    let line = table.lines().find(|l| l.split(' ').next() == Some(id))?;
    let mut rest = line.split(' ').skip_while(|&field| field != "-");
    rest.nth(1).map(str::to_owned)
}

/// Adds the path of the data directory to an error.
fn name(data_dir: &Path, e: &std::io::Error) -> std::io::Error {
    std::io::Error::new(e.kind(), format!("{}: {e}", data_dir.display()))
}

/// Opens the directory of `root` a second time, for the lock alone.
///
/// # Errors
/// The error of `openat(2)`.
fn open_again(root: &Fd) -> std::io::Result<Fd> {
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
    // SAFETY: the descriptor is open and the path is a C string.
    let raw = unsafe { libc::openat(root.raw(), c".".as_ptr(), flags) };
    if raw < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(Fd::new(raw))
}

/// Locks the data directory for this process and its requests (P1-A18).
///
/// # Arguments
/// * `wait` - how long to go on trying while somebody else holds the lock.
///
/// # Errors
/// [`std::io::ErrorKind::WouldBlock`] if it is still held after `wait`;
/// otherwise the error of `flock(2)`.
fn lock(dir: &Fd, wait: Duration) -> std::io::Result<()> {
    let start = std::time::Instant::now();
    loop {
        let error = match dir.try_lock() {
            Ok(()) => return Ok(()),
            Err(e) => e,
        };
        match error.raw_os_error() {
            Some(libc::EWOULDBLOCK) if start.elapsed() < wait => std::thread::sleep(LOCK_RETRY),
            Some(libc::EWOULDBLOCK) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    format!(
                        "it is already in use, or a process that was killed still has writes in \
                         flight (waited {} s)",
                        wait.as_secs()
                    ),
                ));
            }
            Some(libc::EINTR) => {}
            _ => return Err(error),
        }
    }
}

fn step<T>(
    name: &'static str,
    io_uring: bool,
    r: std::io::Result<T>,
) -> std::result::Result<T, SetupError> {
    #[cfg(test)]
    if FAIL_STEP.with(Cell::get) == Some(name) {
        return Err(SetupError {
            step: name,
            io_uring,
            source: std::io::Error::from_raw_os_error(libc::EPERM),
        });
    }
    r.map_err(|source| SetupError {
        step: name,
        io_uring,
        source,
    })
}

fn require(ok: bool) -> std::io::Result<()> {
    if ok {
        Ok(())
    } else {
        Err(std::io::Error::from_raw_os_error(libc::EOPNOTSUPP))
    }
}

/// Creates the ring disabled, registers the lock of the data directory,
/// probes and restricts the ring, enables it, and makes one round trip
/// through the kernel.
///
/// The lock is registered because the kernel keeps the registered files of a
/// ring until the last request has completed, also if the process was killed.
/// A request itself holds only the file it uses.
///
/// # Returns
/// The ring and whether `ftruncate` can go through it.
fn create_ring(lock: &Fd) -> std::result::Result<(Ring, bool), SetupError> {
    let uring = step(
        "io_uring_setup",
        true,
        IoUring::builder()
            .setup_r_disabled()
            .setup_cqsize(ENTRIES * 8)
            .build(ENTRIES),
    )?;
    let params = uring.params();
    step(
        "ring features (EXT_ARG, NODROP)",
        true,
        require(params.is_feature_ext_arg() && params.is_feature_nodrop()),
    )?;
    let submitter = uring.submitter();
    // Before the restrictions, which forbid every later `register`.
    step(
        "register data directory",
        true,
        submitter.register_files(&[lock.raw()]),
    )?;
    let mut probe = register::Probe::new();
    step("probe", true, submitter.register_probe(&mut probe))?;
    let mut restrictions = Vec::new();
    for (code, name) in ring::OPCODES.iter().chain([&ring::CANCEL_OPCODE]) {
        step(name, true, require(probe.is_supported(*code)))?;
        restrictions.push(register::Restriction::sqe_op(*code));
    }
    let ftruncate = probe.is_supported(ring::FTRUNCATE_OPCODE);
    if ftruncate {
        restrictions.push(register::Restriction::sqe_op(ring::FTRUNCATE_OPCODE));
    }
    step(
        "register restrictions",
        true,
        submitter.register_restrictions(&mut restrictions),
    )?;
    step("enable ring", true, submitter.register_enable_rings())?;
    let mut ring = Ring::new(uring);
    step("io_uring_enter", true, ring.round_trip())?;
    Ok((ring, ftruncate))
}

/// A timer: wake `waker` at `at` unless `alive` was cleared.
struct Timer {
    at: u64,
    seq: u64,
    waker: Waker,
    alive: Rc<Cell<bool>>,
}

impl PartialEq for Timer {
    fn eq(&self, o: &Self) -> bool {
        (self.at, self.seq) == (o.at, o.seq)
    }
}
impl Eq for Timer {}
impl PartialOrd for Timer {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Timer {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        (self.at, self.seq).cmp(&(o.at, o.seq))
    }
}

/// State shared by the runtime and every [`UringEnv`].
pub(crate) struct Runtime {
    ring: RefCell<Option<Ring>>,
    tasks: RefCell<TaskSlab>,
    ready: RefCell<VecDeque<u64>>,
    timers: RefCell<BinaryHeap<Reverse<Timer>>>,
    timer_seq: Cell<u64>,
    running: Cell<bool>,
    /// Set when shutdown starts; later spawns are dropped.
    closed: Cell<bool>,
    rng: Xoshiro256,
    start: std::time::Instant,
    root: Rc<Fd>,
    files: RefCell<FxHashMap<u32, Rc<Fd>>>,
    next_file: Cell<u32>,
    /// `ftruncate` goes through the ring (Linux 6.9+).
    ring_ftruncate: Cell<bool>,
}

impl Runtime {
    fn spawn<F>(&self, fut: F) -> JoinHandle<F::Output>
    where
        F: Future + 'static,
        F::Output: 'static,
    {
        let (task, handle) = joinable(fut);
        if self.closed.get() {
            // Nothing will ever poll it; dropping it now avoids an Rc cycle.
            drop(task);
        } else {
            let id = self.tasks.borrow_mut().insert(task);
            self.ready.borrow_mut().push_back(id);
        }
        handle
    }

    fn drain_wakes(&self) {
        let mut ready = self.ready.borrow_mut();
        self.tasks
            .borrow_mut()
            .drain_wakes(|id| ready.push_back(id));
    }

    /// Polls every task that is ready now, in FIFO order.
    fn run_ready(&self) {
        let n = self.ready.borrow().len();
        for _ in 0..n {
            let Some(id) = self.ready.borrow_mut().pop_front() else {
                break;
            };
            let Some((mut task, waker)) = self.tasks.borrow_mut().take(id) else {
                continue;
            };
            if task
                .as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_ready()
            {
                self.tasks.borrow_mut().finish(id);
                drop(task);
            } else {
                self.tasks.borrow_mut().put_back(id, task);
            }
        }
    }

    fn now_nanos(&self) -> u64 {
        crate::time::duration_nanos(self.start.elapsed())
    }

    fn add_timer(&self, at: u64, waker: Waker, alive: Rc<Cell<bool>>) {
        let seq = self.timer_seq.get();
        self.timer_seq.set(seq + 1);
        self.timers.borrow_mut().push(Reverse(Timer {
            at,
            seq,
            waker,
            alive,
        }));
    }

    /// Wakes due timers and drops cancelled ones from the top of the heap.
    ///
    /// # Returns
    /// The deadline of the earliest live timer left.
    ///
    /// # Complexity
    /// O(k log n) for k fired or cancelled timers.
    fn fire_timers(&self) -> Option<u64> {
        let now = self.now_nanos();
        let mut timers = self.timers.borrow_mut();
        while let Some(Reverse(t)) = timers.peek() {
            if !t.alive.get() {
                timers.pop();
            } else if t.at <= now {
                if let Some(Reverse(t)) = timers.pop() {
                    t.waker.wake();
                }
            } else {
                return Some(t.at);
            }
        }
        None
    }

    /// Submits an operation and returns its future.
    ///
    /// # Errors
    /// The runtime was shut down or the kernel rejected the submission; the
    /// owned memory is returned with the error.
    ///
    /// # Safety
    /// As [`Ring::submit`]: every pointer in `sub.entry` points into
    /// `sub.owned` or `'static` memory, and `sub.fds` holds every fd the
    /// entry names.
    unsafe fn submit(
        self: &Rc<Self>,
        sub: Submission,
        cancel_on_drop: bool,
    ) -> std::result::Result<Op, (SysError, Owned)> {
        let mut ring = self.ring.borrow_mut();
        let Some(ring) = ring.as_mut() else {
            return Err((SysError::Unsupported("runtime shut down"), sub.owned));
        };
        // SAFETY: forwarded from the caller's contract.
        let key = unsafe { ring.submit(sub) }?;
        Ok(Op {
            rt: Rc::downgrade(self),
            key,
            cancel_on_drop,
            done: false,
        })
    }

    /// Submits an operation and waits for its result.
    ///
    /// # Safety
    /// As [`Runtime::submit`].
    async unsafe fn run(
        self: &Rc<Self>,
        entry: squeue::Entry,
        owned: Owned,
        fds: [Option<Rc<Fd>>; 2],
        on_abandon: Abandon,
        cancel_on_drop: bool,
    ) -> (Result<u32>, Owned) {
        let sub = Submission {
            entry,
            owned,
            fds,
            on_abandon,
        };
        // SAFETY: forwarded from the caller's contract.
        match unsafe { self.submit(sub, cancel_on_drop) } {
            Ok(op) => {
                let (res, owned) = op.await;
                (check(res), owned)
            }
            Err((e, owned)) => (Err(e), owned),
        }
    }
}

/// Future of one ring operation. Resolves to the raw result (negative errno
/// on failure) and the memory the operation owned.
///
/// It holds the runtime weakly: a future that is leaked (`mem::forget`)
/// must not keep the runtime's data-directory descriptor and open files
/// alive after every handle is gone. The slot, not the future, owns what
/// the kernel uses.
pub(crate) struct Op {
    rt: std::rc::Weak<Runtime>,
    key: u64,
    cancel_on_drop: bool,
    done: bool,
}

impl Future for Op {
    type Output = (i32, Owned);

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<(i32, Owned)> {
        if self.done {
            // Polled again after completing: the slot may already be reused.
            return Poll::Ready((-libc::ECANCELED, Owned::None));
        }
        let polled = match self.rt.upgrade() {
            Some(rt) => match rt.ring.borrow_mut().as_mut() {
                Some(ring) => ring.poll_op(self.key, cx.waker()),
                None => Poll::Ready((-libc::ECANCELED, Owned::None)),
            },
            None => Poll::Ready((-libc::ECANCELED, Owned::None)),
        };
        if polled.is_ready() {
            self.done = true;
        }
        polled
    }
}

impl Drop for Op {
    fn drop(&mut self) {
        if !self.done
            && let Some(rt) = self.rt.upgrade()
            && let Some(ring) = rt.ring.borrow_mut().as_mut()
        {
            ring.abandon(self.key, self.cancel_on_drop);
        }
    }
}

/// Maps an errno value to the portable error.
pub(crate) fn errno(code: i32) -> SysError {
    match code {
        libc::ENOENT => SysError::NotFound,
        libc::EEXIST => SysError::AlreadyExists,
        libc::EINVAL => SysError::InvalidInput("rejected by the kernel"),
        libc::EISDIR | libc::ENOTDIR => {
            SysError::InvalidInput("not a regular file or not a directory")
        }
        libc::ELOOP | libc::EXDEV => {
            SysError::Unsupported("a symbolic link or another mount below the data directory")
        }
        libc::EBADF => SysError::BadHandle,
        // How the block layer reports a sector that cannot be read (medium
        // error, failed integrity check, error of the target).
        libc::EIO | libc::ENODATA | libc::EILSEQ | libc::EREMOTEIO => SysError::Io,
        libc::ENOSPC | libc::EDQUOT => SysError::NoSpace,
        libc::ECONNRESET | libc::EPIPE => SysError::ConnectionReset,
        libc::ECONNREFUSED => SysError::ConnectionRefused,
        libc::EADDRINUSE => SysError::AddressInUse,
        libc::ECANCELED => SysError::Unsupported("runtime shut down"),
        other => SysError::Os(other),
    }
}

/// Maps an I/O error from the standard library.
pub(crate) fn io_error(e: &std::io::Error) -> SysError {
    e.raw_os_error().map_or(SysError::Io, errno)
}

/// Converts a raw completion result to `Result<u32>`.
pub(crate) fn check(res: i32) -> Result<u32> {
    u32::try_from(res).map_err(|_| errno(-res))
}

/// The runtime owner: drives the ring, the tasks and the timers.
///
/// Dropping it cancels and drains in-flight operations, closes the ring,
/// then destroys every task and timer. A waker or destructor that panics
/// during the drain does not stop it, and each task and timer destructor
/// runs on its own; the first panic propagates at the end (unless the
/// thread is already unwinding), later ones are leaked. If the ring fails,
/// the memory and descriptors of the remaining operations are leaked
/// rather than freed under the kernel.
///
/// A future of an operation passed to `mem::forget` keeps its buffer and
/// descriptor until the runtime drops. For a stream, it also keeps the
/// stream's read or write claim: later reads (or writes) fail with
/// `InvalidInput`.
pub struct UringRuntime {
    rt: Rc<Runtime>,
}

impl UringRuntime {
    /// Opens and locks `data_dir` (which must exist) and starts a ring.
    ///
    /// Only one runtime can use a directory at a time, in this process or
    /// any other on this machine. The lock is released when the runtime is
    /// dropped. If the process is killed, the kernel releases it after the
    /// last write that was in flight. A lock that is held is waited for, for
    /// up to ten seconds, which blocks the thread.
    ///
    /// Three mistakes keep the lock until the process ends: dropping the
    /// runtime from a [`Waker`], which must not touch the runtime, passing it
    /// to `mem::forget`, and forking a child without `exec`.
    ///
    /// The directory must be on a local file system that is known to this
    /// function. On others two machines could use it at the same time. The
    /// check needs `/proc`.
    ///
    /// Every user who may open the directory can lock it and so keep the
    /// server from starting. Its mode should be 0700.
    ///
    /// # Errors
    /// A [`SetupError`] explaining why `io_uring` or the directory is
    /// unavailable.
    pub fn new(data_dir: &Path) -> std::result::Result<Self, SetupError> {
        let dir = step(
            "open data directory",
            false,
            // `O_DIRECTORY`: opening a pipe would wait for its writer.
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY)
                .open(data_dir),
        )?;
        let root = Rc::new(Fd::new(std::os::fd::IntoRawFd::into_raw_fd(dir)));
        #[cfg(test)]
        let wait = TEST_LOCK_WAIT.with(Cell::get).unwrap_or(LOCK_WAIT);
        #[cfg(not(test))]
        let wait = LOCK_WAIT;
        // Before the lock, which may take its time to fail.
        step(
            "data directory's file system",
            false,
            file_system(&root)
                .and_then(|fs| local_file_system(&fs))
                .map_err(|e| name(data_dir, &e)),
        )?;
        // Not `root`, which requests for names hold: if the ring failed, a
        // leaked one would keep the lock until the process ends.
        let dir_lock = step("open data directory again", false, open_again(&root))?;
        step(
            "lock data directory",
            false,
            lock(&dir_lock, wait).map_err(|e| name(data_dir, &e)),
        )?;
        // The whole state, not one word of it: the cluster ID is drawn from
        // this generator.
        let mut seed = [0u8; 32];
        // SAFETY: the buffer is valid for `seed.len()` writable bytes.
        let got = unsafe { libc::getrandom(seed.as_mut_ptr().cast(), seed.len(), 0) };
        step(
            "getrandom",
            false,
            if got == 32 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            },
        )?;
        let (mut ring, ring_ftruncate) = create_ring(&dir_lock).inspect_err(|_| {
            // No request has used the directory yet, and the kernel would
            // release the lock of the closed ring only some time later.
            let _ = dir_lock.unlock();
        })?;
        ring.keep_lock(dir_lock);
        Ok(Self {
            rt: Rc::new(Runtime {
                ring: RefCell::new(Some(ring)),
                tasks: RefCell::new(TaskSlab::new()),
                ready: RefCell::new(VecDeque::new()),
                timers: RefCell::new(BinaryHeap::new()),
                timer_seq: Cell::new(0),
                running: Cell::new(false),
                closed: Cell::new(false),
                rng: Xoshiro256::from_bytes(&seed),
                start: std::time::Instant::now(),
                root,
                files: RefCell::new(FxHashMap::default()),
                next_file: Cell::new(0),
                ring_ftruncate: Cell::new(ring_ftruncate),
            }),
        })
    }

    /// A handle for tasks.
    pub fn env(&self) -> UringEnv {
        UringEnv {
            disk: UringDisk::new(Rc::clone(&self.rt)),
            net: UringNet::new(Rc::clone(&self.rt)),
            rt: Rc::clone(&self.rt),
        }
    }

    /// Runs `fut` as a task until it completes; other tasks keep running
    /// meanwhile and stay alive afterwards.
    ///
    /// # Errors
    /// [`SysError::Deadlock`] if no task is ready, nothing is in flight and
    /// no timer is set; or the kernel's error if waiting on the ring fails.
    ///
    /// # Panics
    /// Panics if called from inside a task.
    pub fn block_on<F>(&self, fut: F) -> Result<F::Output>
    where
        F: Future + 'static,
        F::Output: 'static,
    {
        assert!(
            !self.rt.running.replace(true),
            "block_on called from inside a task"
        );
        let running = Running(&self.rt.running);
        let mut handle = self.rt.spawn(fut);
        let result = self.run_until(&handle);
        drop(running);
        result?;
        match Pin::new(&mut handle).poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(v) => Ok(v),
            Poll::Pending => Err(SysError::Deadlock),
        }
    }

    fn run_until<T>(&self, handle: &JoinHandle<T>) -> Result<()> {
        loop {
            let next_timer = self.rt.fire_timers();
            self.rt.drain_wakes();
            if handle.is_finished() {
                return Ok(());
            }
            if !self.rt.ready.borrow().is_empty() {
                // Busy: run the batch, then make I/O progress without
                // blocking, so runnable tasks never starve the kernel.
                self.rt.run_ready();
                if let Some(ring) = self.rt.ring.borrow_mut().as_mut() {
                    ring.poll()?;
                }
                continue;
            }
            let timeout =
                next_timer.map(|at| Duration::from_nanos(at.saturating_sub(self.rt.now_nanos())));
            let mut ring = self.rt.ring.borrow_mut();
            let ring = ring
                .as_mut()
                .ok_or(SysError::Unsupported("runtime shut down"))?;
            if ring.in_flight() == 0 && timeout.is_none() {
                return Err(SysError::Deadlock);
            }
            ring.flush_cancels();
            ring.enter(1, timeout)?;
        }
    }
}

/// Clears `Runtime::running` when `block_on` returns, also when a task or
/// waker panics out of the loop.
struct Running<'a>(&'a Cell<bool>);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

impl Drop for UringRuntime {
    /// Drains and closes the ring first, then destroys the tasks. With the
    /// ring gone, dropping a task pushes no cancel and runs no waker, so no
    /// panic there can skip the drain; the drain itself treats operations
    /// of live tasks as abandoned. Each task and timer is dropped under
    /// `catch_unwind`; the first panic (the drain's included) is re-raised
    /// at the end, later ones are leaked.
    fn drop(&mut self) {
        self.rt.closed.set(true);
        let ring = self.rt.ring.borrow_mut().take();
        // `Ring::drop` cancels and drains in-flight operations.
        let mut first_panic = std::panic::catch_unwind(AssertUnwindSafe(|| drop(ring))).err();
        // Each destructor runs on its own: a second panic escaping the
        // `Vec` drop (or dropping a payload while unwinding) would abort.
        let mut keep = |r: std::thread::Result<()>| {
            if let Err(panic) = r {
                if first_panic.is_none() {
                    first_panic = Some(panic);
                } else {
                    std::mem::forget(panic);
                }
            }
        };
        let tasks: Vec<LocalTask> = self.rt.tasks.borrow_mut().take_all();
        for task in tasks {
            keep(std::panic::catch_unwind(AssertUnwindSafe(move || {
                drop(task);
            })));
        }
        let timers = std::mem::take(&mut *self.rt.timers.borrow_mut());
        for timer in timers.into_vec() {
            keep(std::panic::catch_unwind(AssertUnwindSafe(move || {
                drop(timer);
            })));
        }
        if let Some(panic) = first_panic {
            ring::resume_unless_panicking(panic);
        }
    }
}

impl fmt::Debug for UringRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UringRuntime").finish_non_exhaustive()
    }
}

/// Handle to a [`UringRuntime`], implementing [`Env`].
#[derive(Clone)]
pub struct UringEnv {
    rt: Rc<Runtime>,
    disk: UringDisk,
    net: UringNet,
}

impl fmt::Debug for UringEnv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UringEnv").finish_non_exhaustive()
    }
}

impl Rng for UringEnv {
    /// Seeded from `getrandom` at startup.
    fn next_u64(&self) -> u64 {
        self.rt.rng.next_u64()
    }
}

/// Future returned by [`UringEnv::sleep`]. The deadline is fixed when the
/// sleep is created, as in the simulator.
struct Sleep {
    rt: Rc<Runtime>,
    at: u64,
    alive: Rc<Cell<bool>>,
    registered: Option<Waker>,
}

impl Future for Sleep {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.rt.closed.get() || self.rt.now_nanos() >= self.at {
            return Poll::Ready(());
        }
        if !self
            .registered
            .as_ref()
            .is_some_and(|w| w.will_wake(cx.waker()))
        {
            // A new waker: retire the old entry, register a new one.
            self.alive.set(false);
            self.alive = Rc::new(Cell::new(true));
            self.registered = Some(cx.waker().clone());
            self.rt
                .add_timer(self.at, cx.waker().clone(), Rc::clone(&self.alive));
        }
        Poll::Pending
    }
}

impl Drop for Sleep {
    fn drop(&mut self) {
        self.alive.set(false);
    }
}

impl Env for UringEnv {
    type Disk = UringDisk;
    type Net = UringNet;

    fn disk(&self) -> &UringDisk {
        &self.disk
    }

    fn net(&self) -> &UringNet {
        &self.net
    }

    /// Monotonic time since the runtime started.
    fn now(&self) -> Instant {
        Instant::from_nanos(self.rt.now_nanos())
    }

    /// Returns after at least `d`, measured from this call. After the
    /// runtime shut down it returns at once.
    fn sleep(&self, d: Duration) -> impl Future<Output = ()> + 'static {
        Sleep {
            at: self
                .rt
                .now_nanos()
                .saturating_add(crate::time::duration_nanos(d)),
            rt: Rc::clone(&self.rt),
            alive: Rc::new(Cell::new(false)),
            registered: None,
        }
    }

    fn spawn<F>(&self, fut: F) -> JoinHandle<F::Output>
    where
        F: Future + 'static,
        F::Output: 'static,
    {
        self.rt.spawn(fut)
    }
}

#[cfg(test)]
mod tests;
