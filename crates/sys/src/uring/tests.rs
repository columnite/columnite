// SPDX-License-Identifier: AGPL-3.0-only

//! Tests run on Linux only. They fail, never skip, when `io_uring` is
//! unavailable (decision D6). `COLUMNITE_TEST_DIR` selects a directory on a file
//! system with `O_DIRECT` support (inside Docker: a named volume).

#![allow(clippy::many_single_char_names)]

use std::future::Future;
use std::io::Write as _;
use std::os::unix::fs::FileExt as _;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::atomic::{AtomicU32, Ordering};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use super::*;
use crate::buf::{ALIGN, AlignedBuf};
use crate::contract;
use crate::{Disk, Listener, Net, Stream};

/// A fresh directory for one test, removed on drop.
struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let base =
            std::env::var_os("COLUMNITE_TEST_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
        let dir = base.join(format!(
            "columnite-uring-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn runtime() -> (UringRuntime, TestDir) {
    let dir = TestDir::new();
    let rt = UringRuntime::new(&dir.0).unwrap_or_else(|e| panic!("{e}"));
    (rt, dir)
}

/// Yields once to the executor.
async fn yield_now() {
    let mut yielded = false;
    std::future::poll_fn(|cx| {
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

/// Polls `fut` once with a no-op waker.
fn poll_once<F: Future>(fut: std::pin::Pin<&mut F>) -> Poll<F::Output> {
    fut.poll(&mut Context::from_waker(Waker::noop()))
}

/// Open descriptors of this process.
fn open_fds() -> usize {
    std::fs::read_dir("/proc/self/fd").unwrap().count()
}

// ---- shared contract ---------------------------------------------------------

#[test]
fn contract_file_roundtrip() {
    let (rt, _d) = runtime();
    let env = rt.env();
    rt.block_on(contract::file_roundtrip(env, "a")).unwrap();
}

#[test]
fn contract_errors_and_namespace() {
    let (rt, _d) = runtime();
    let env = rt.env();
    rt.block_on(contract::file_errors_and_namespace(env, "b"))
        .unwrap();
}

#[test]
fn contract_tcp_echo() {
    let (rt, _d) = runtime();
    let env = rt.env();
    rt.block_on(contract::tcp_echo(env)).unwrap();
}

#[test]
fn contract_timers() {
    let (rt, _d) = runtime();
    let env = rt.env();
    rt.block_on(contract::timers(env)).unwrap();
}

#[test]
fn contract_stream_rules() {
    let (rt, _d) = runtime();
    let env = rt.env();
    rt.block_on(contract::stream_rules(env)).unwrap();
}

// ---- setup -------------------------------------------------------------------

#[test]
fn setup_errors_are_explained() {
    let missing = std::env::temp_dir().join("columnite-definitely-missing-dir");
    let e = UringRuntime::new(&missing).unwrap_err();
    assert_eq!(e.step, "open data directory");
    assert!(!e.io_uring);
    assert!(
        e.to_string()
            .starts_with("cannot start: open data directory"),
        "{e}"
    );
    assert!(std::error::Error::source(&e).is_some());

    let d = TestDir::new();
    let file = d.0.join("f");
    std::fs::write(&file, b"x").unwrap();
    assert_eq!(
        UringRuntime::new(&file).unwrap_err().step,
        "open data directory"
    );
    assert!(format!("{:?}", UringRuntime::new(&d.0).unwrap()).contains("UringRuntime"));
}

#[test]
fn every_setup_step_reports_its_failure() {
    let d = TestDir::new();
    let ring_steps = [
        "io_uring_setup",
        "ring features (EXT_ARG, NODROP)",
        "register data directory",
        "probe",
        "read",
        "recv",
        "async_cancel",
        "register restrictions",
        "enable ring",
        "io_uring_enter",
    ];
    for name in ring_steps {
        FAIL_STEP.with(|f| f.set(Some(name)));
        let e = UringRuntime::new(&d.0).unwrap_err();
        FAIL_STEP.with(|f| f.set(None));
        assert_eq!(e.step, name);
        assert!(e.io_uring);
        let text = e.to_string();
        assert!(
            text.contains("io_uring_disabled") && text.contains("seccomp"),
            "{text}"
        );
    }
    for name in ["open data directory again", "getrandom"] {
        FAIL_STEP.with(|f| f.set(Some(name)));
        let e = UringRuntime::new(&d.0).unwrap_err();
        FAIL_STEP.with(|f| f.set(None));
        assert_eq!(e.step, name);
        assert!(!e.io_uring);
    }
    assert!(require(false).is_err());
}

// ---- lock of the data directory ----------------------------------------------

/// Sets how long this test waits for a lock that is held.
fn lock_wait(wait: Duration) {
    TEST_LOCK_WAIT.with(|w| w.set(Some(wait)));
}

fn assert_in_use(dir: &std::path::Path) {
    let e = UringRuntime::new(dir).unwrap_err();
    assert_eq!(e.step, "lock data directory");
    assert_eq!(e.source.kind(), std::io::ErrorKind::WouldBlock);
    assert!(!e.io_uring);
    let text = e.to_string();
    assert!(
        text.contains("already in use") && text.contains(dir.to_str().unwrap()),
        "{text}"
    );
}

#[test]
fn a_directory_has_one_runtime_at_a_time() {
    lock_wait(Duration::ZERO);
    let (rt, d) = runtime();
    assert_in_use(&d.0);
    let other = TestDir::new();
    drop(UringRuntime::new(&other.0).unwrap());
    // A handle that outlives the runtime does not keep the lock.
    let env = rt.env();
    drop(rt);
    for _ in 0..50 {
        drop(UringRuntime::new(&d.0).unwrap());
    }
    drop(env);
}

/// With the lock gone, an old handle must not change a file any more, also
/// not on kernels where `ftruncate` goes past the ring.
#[test]
fn no_file_changes_after_the_runtime_is_dropped() {
    for through_ring in [true, false] {
        let (rt, d) = runtime();
        let env = rt.env();
        let inner = Rc::clone(&rt.rt);
        let f = rt
            .block_on(async move { env.disk().create("f").await.unwrap() })
            .unwrap();
        let env = rt.env();
        drop(rt);
        inner.ring_ftruncate.set(through_ring);
        let set_len = pin!(env.disk().set_len(f, 4096));
        assert!(matches!(poll_once(set_len), Poll::Ready(Err(_))));
        let write = pin!(env.disk().write_at(f, 0, AlignedBuf::zeroed(ALIGN)));
        assert!(matches!(poll_once(write), Poll::Ready((Err(_), _))));
        assert_eq!(std::fs::metadata(d.0.join("f")).unwrap().len(), 0);
    }
}

#[test]
fn a_bad_sector_is_an_io_error() {
    for code in [libc::EIO, libc::ENODATA, libc::EILSEQ, libc::EREMOTEIO] {
        assert_eq!(errno(code), SysError::Io);
    }
    // These say nothing about the device.
    for code in [libc::EACCES, libc::EMFILE] {
        assert_eq!(errno(code), SysError::Os(code));
    }
}

#[test]
fn a_failed_start_gives_the_lock_back() {
    lock_wait(Duration::ZERO);
    let d = TestDir::new();
    for name in ["register data directory", "enable ring", "io_uring_enter"] {
        FAIL_STEP.with(|f| f.set(Some(name)));
        assert_eq!(UringRuntime::new(&d.0).unwrap_err().step, name);
        FAIL_STEP.with(|f| f.set(None));
        drop(UringRuntime::new(&d.0).unwrap());
    }
}

#[test]
fn a_held_lock_is_waited_for() {
    let (rt, d) = runtime();
    let dir = d.0.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let waiting = std::thread::spawn(move || {
        tx.send(()).unwrap();
        UringRuntime::new(&dir).map(drop).map_err(|e| e.to_string())
    });
    rx.recv().unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert!(!waiting.is_finished());
    drop(rt);
    assert_eq!(waiting.join().unwrap(), Ok(()));
}

/// The ring alone keeps the lock: after the process is gone, only its
/// requests are left, and they hold the ring.
#[test]
fn the_ring_holds_the_lock_without_the_descriptor() {
    let d = TestDir::new();
    let file = std::fs::File::open(&d.0).unwrap();
    let root = Fd::new(std::os::fd::IntoRawFd::into_raw_fd(file));
    lock(&root, Duration::ZERO).unwrap();
    let (ring, _) = create_ring(&root).unwrap();
    // As after `kill -9`: the descriptor is closed and nobody unlocks.
    drop(root);
    lock_wait(Duration::ZERO);
    assert_in_use(&d.0);
    drop(ring);
    lock_wait(LOCK_WAIT);
    drop(UringRuntime::new(&d.0).unwrap());
}

/// Run by the tests below in a process of its own: writes until it is
/// killed. `COLUMNITE_LOCK_CHILD` names the directory.
#[test]
#[ignore = "helper process of the lock tests"]
fn lock_child() {
    let dir = std::env::var_os("COLUMNITE_LOCK_CHILD").unwrap();
    let rt = UringRuntime::new(std::path::Path::new(&dir)).unwrap();
    let env = rt.env();
    rt.block_on(async move {
        let disk = env.disk();
        let f = disk.open("data").await.unwrap();
        let mut buf = AlignedBuf::zeroed(LOCK_WRITE);
        buf.fill(0xAB);
        let mut write = pin!(disk.write_at(f, 0, buf));
        assert!(poll_once(write.as_mut()).is_pending());
        // One more turn of the runtime submits the write.
        env.sleep(Duration::from_millis(1)).await;
        std::fs::write(std::path::Path::new(&dir).join("ready"), b"").unwrap();
        let _ = write.await;
        wait_to_be_killed(&env).await;
    })
    .unwrap();
}

/// Keeps a helper process alive. A future that is never ready would not: once
/// nothing is in flight, the runtime reports a deadlock and the helper ends.
/// A process that is killed while it ends leaves a broken coverage file.
async fn wait_to_be_killed(env: &UringEnv) {
    env.sleep(Duration::from_secs(600)).await;
}

/// A helper process that does not outlive a test that fails.
struct Helper(std::process::Child);

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Size of the helper's write.
const LOCK_WRITE: usize = 4 << 20;

/// Starts the helper, waits until its write is submitted and kills it.
///
/// # Returns
/// When it was killed. It is reaped on another thread, because a process can
/// take until the end of its requests to go away.
fn kill_while_writing(dir: &std::path::Path) -> std::time::Instant {
    let _ = std::fs::remove_file(dir.join("ready"));
    let mut child = Helper(
        std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "uring::tests::lock_child", "--ignored"])
            .env("COLUMNITE_LOCK_CHILD", dir)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    while !dir.join("ready").exists() {
        assert!(child.0.try_wait().unwrap().is_none(), "the helper failed");
        std::thread::sleep(Duration::from_millis(1));
    }
    let killed = std::time::Instant::now();
    child.0.kill().unwrap();
    std::thread::spawn(move || child.0.wait().unwrap());
    killed
}

#[test]
fn a_killed_process_can_be_replaced_at_once() {
    let d = TestDir::new();
    std::fs::write(d.0.join("data"), vec![0; LOCK_WRITE]).unwrap();
    for _ in 0..10 {
        kill_while_writing(&d.0);
        drop(UringRuntime::new(&d.0).unwrap());
    }
}

/// P1-A18: the lock of a killed process is not released before its last
/// write is on the disk. Needs a device with slow writes
/// (`docker/lock-test.sh`), otherwise there is nothing to see.
#[test]
#[ignore = "needs a throttled device: docker/lock-test.sh"]
fn the_lock_outlives_a_delayed_write() {
    let d = TestDir::new();
    for run in 0..3 {
        let data = std::fs::File::create(d.0.join("data")).unwrap();
        (&data).write_all(&vec![0; LOCK_WRITE]).unwrap();
        data.sync_all().unwrap();
        // The device has a budget to make up for after that.
        std::thread::sleep(Duration::from_secs(6));
        // Everything is open before the kill, so that nothing but the read
        // itself lies between the lock and the look at the contents.
        let data = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECT)
            .open(d.0.join("data"))
            .unwrap();
        let dir = std::fs::File::open(&d.0).unwrap();
        let dir = Fd::new(std::os::fd::IntoRawFd::into_raw_fd(dir));
        let mut buf = AlignedBuf::zeroed(LOCK_WRITE);
        let killed = kill_while_writing(&d.0);
        while let Err(e) = dir.try_lock() {
            assert_eq!(e.raw_os_error(), Some(libc::EWOULDBLOCK));
            assert!(killed.elapsed() < Duration::from_secs(60));
            std::thread::sleep(Duration::from_micros(100));
        }
        let waited = killed.elapsed();
        data.read_exact_at(&mut buf, 0).unwrap();
        let missing = buf.iter().position(|&b| b != 0xAB);
        println!("run {run}: waited {waited:?} for the lock, first byte missing: {missing:?}");
        assert_eq!(missing, None, "the lock came before the last byte");
        assert!(waited > Duration::from_secs(1), "the device is not slow");
    }
}

#[test]
fn opcodes_outside_the_restriction_set_are_refused() {
    let (rt, _d) = runtime();
    let inner = Rc::clone(&rt.rt);
    let res = rt
        .block_on(async move {
            let sub = Submission {
                entry: io_uring::opcode::Nop::new().build(),
                owned: Owned::None,
                fds: [None, None],
                on_abandon: Abandon::Free,
            };
            // SAFETY: a NOP holds no pointers.
            let op = unsafe { inner.submit(sub, false) }
                .map_err(|(e, _)| e)
                .unwrap();
            op.await.0
        })
        .unwrap();
    assert_eq!(res, -libc::EACCES, "NOP is not in the restriction set");
}

// ---- executor and timers ---------------------------------------------------------

#[test]
fn deadlock_is_reported() {
    let (rt, _d) = runtime();
    assert_eq!(
        rt.block_on(std::future::pending::<()>()),
        Err(SysError::Deadlock)
    );
}

#[test]
fn a_dropped_timer_does_not_keep_the_runtime_waiting() {
    let (rt, _d) = runtime();
    let env = rt.env();
    let t0 = std::time::Instant::now();
    let r = rt.block_on(async move {
        {
            let mut s = pin!(env.sleep(Duration::from_secs(3600)));
            let waker = std::future::poll_fn(|cx| Poll::Ready(cx.waker().clone())).await;
            assert!(
                s.as_mut()
                    .poll(&mut Context::from_waker(&waker))
                    .is_pending()
            );
        }
        std::future::pending::<()>().await;
    });
    assert_eq!(r, Err(SysError::Deadlock));
    assert!(t0.elapsed() < Duration::from_secs(5));
}

#[test]
fn sleep_measures_from_creation() {
    let (rt, _d) = runtime();
    let env = rt.env();
    rt.block_on(async move {
        let s = env.sleep(Duration::from_millis(20));
        env.sleep(Duration::from_millis(30)).await;
        let t = env.now();
        s.await; // already due
        assert!(env.now() - t < Duration::from_millis(15));
    })
    .unwrap();
}

#[test]
fn busy_tasks_do_not_starve_io() {
    let (rt, _d) = runtime();
    let env = rt.env();
    rt.block_on(async move {
        let done = Rc::new(Cell::new(false));
        let d2 = Rc::clone(&done);
        let e2 = env.clone();
        env.spawn(async move {
            let f = e2.disk().create("f").await.unwrap();
            e2.disk().fsync(f).await.unwrap();
            e2.sleep(Duration::from_millis(2)).await;
            d2.set(true);
        });
        // Yields forever until the I/O and the timer of the other task
        // have completed.
        while !done.get() {
            yield_now().await;
        }
    })
    .unwrap();
}

#[test]
#[should_panic(expected = "inside a task")]
fn nested_block_on_panics() {
    let (rt, _d) = runtime();
    let rt = Rc::new(rt);
    let inner = Rc::clone(&rt);
    let _ = rt.block_on(async move {
        let _ = inner.block_on(async {});
    });
}

#[test]
fn spawned_tasks_and_rng() {
    let (rt, _d) = runtime();
    let env = rt.env();
    let sum = rt
        .block_on(async move {
            let hs: Vec<_> = (0..10u64)
                .map(|i| {
                    let e = env.clone();
                    env.spawn(async move {
                        e.sleep(Duration::from_micros(i * 10)).await;
                        i
                    })
                })
                .collect();
            let mut sum = 0;
            for h in hs {
                sum += h.await;
            }
            assert_ne!(env.next_u64(), env.next_u64());
            sum
        })
        .unwrap();
    assert_eq!(sum, 45);
    assert!(format!("{:?}", rt.env()).contains("UringEnv"));
}

#[test]
fn many_operations_in_flight_apply_backpressure() {
    let (rt, _d) = runtime();
    let env = rt.env();
    rt.block_on(async move {
        let f = env.disk().create("f").await.unwrap();
        let (r, _) = env.disk().write_at(f, 0, AlignedBuf::zeroed(ALIGN)).await;
        r.unwrap();
        // Far more operations than submission (256) or completion (2048)
        // queue entries.
        let hs: Vec<_> = (0..3000)
            .map(|_| {
                let e = env.clone();
                env.spawn(async move { e.disk().read_at(f, 0, AlignedBuf::zeroed(ALIGN)).await.0 })
            })
            .collect();
        for h in hs {
            assert_eq!(h.await, Ok(ALIGN));
        }
    })
    .unwrap();
}

// ---- shutdown -------------------------------------------------------------------

#[test]
fn dropping_the_runtime_cancels_pending_operations() {
    let before = open_fds();
    let (rt, d) = runtime();
    let env = rt.env();
    let e2 = env.clone();
    // The peer stays open until after the drop, so the read cannot finish.
    let peer = rt
        .block_on(async move {
            let idle = e2.net().listen("127.0.0.1:0").await.unwrap();
            // Nobody connects to `idle`: its accept stays pending.
            e2.spawn(async move {
                let _ = idle.accept().await;
            });
            let (s, peer) = pair(&e2).await;
            e2.spawn(async move {
                let _ = s.read(vec![0; 16]).await;
            });
            let e3 = e2.clone();
            e2.spawn(async move { e3.sleep(Duration::from_secs(3600)).await });
            e2.sleep(Duration::from_millis(5)).await;
            peer
        })
        .unwrap();
    assert!(rt.rt.ring.borrow().as_ref().unwrap().in_flight() >= 2);
    let t0 = std::time::Instant::now();
    drop(rt);
    assert!(t0.elapsed() < Duration::from_secs(5), "drop must not wait");
    // Spawning after shutdown drops the task instead of leaking it.
    let h = env.spawn(async { 1 });
    assert!(!h.is_finished());
    drop((env, peer, d));
    assert_eq!(open_fds(), before, "every descriptor is closed");
}

/// A waker that counts its wakes, then panics.
struct PanicWake(AtomicU32);

impl std::task::Wake for PanicWake {
    fn wake(self: std::sync::Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &std::sync::Arc<Self>) {
        self.0.fetch_add(1, Ordering::Relaxed);
        panic!("waker panicked");
    }
}

#[test]
fn a_panicking_waker_does_not_stop_the_shutdown_drain() {
    let before = open_fds();
    let (rt, d) = runtime();
    let env = rt.env();
    let (streams, peers) = rt
        .block_on(async move {
            let a = pair(&env).await;
            let b = pair(&env).await;
            (vec![a.0, b.0], vec![a.1, b.1])
        })
        .unwrap();
    let wake = std::sync::Arc::new(PanicWake(AtomicU32::new(0)));
    let waker = Waker::from(std::sync::Arc::clone(&wake));
    // Two receives wait with the panicking waker. Their futures outlive
    // the runtime, so its drain sees them as still pending.
    let mut reads: Vec<_> = streams
        .iter()
        .map(|s| Box::pin(s.read(vec![0; 8])))
        .collect();
    for read in &mut reads {
        let polled = read.as_mut().poll(&mut Context::from_waker(&waker));
        assert!(polled.is_pending());
    }
    assert_eq!(rt.rt.ring.borrow().as_ref().unwrap().in_flight(), 2);
    // The drain cancels both. The first cancellation panics in its waker
    // while the other receive is still in flight; the drain goes on, so
    // the second waker runs too, and only then does the panic propagate.
    let dropped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(rt)));
    let panic = dropped.expect_err("the waker's panic propagates");
    assert_eq!(panic.downcast_ref::<&str>(), Some(&"waker panicked"));
    assert_eq!(
        wake.0.load(Ordering::Relaxed),
        2,
        "both completions processed"
    );
    // Every slot was released, so the streams' descriptors close with them.
    drop(reads);
    drop((streams, peers, waker, d));
    assert_eq!(open_fds(), before);
}

#[test]
fn completed_but_unobserved_opens_are_closed() {
    let (rt, _d) = runtime();
    let env = rt.env();
    let before = open_fds();
    {
        // Submitted outside any task, completed while the runtime runs
        // something else, then dropped without being polled again.
        let mut open = pin!(env.disk().create("a"));
        assert!(poll_once(open.as_mut()).is_pending());
        let e2 = env.clone();
        rt.block_on(async move { e2.sleep(Duration::from_millis(10)).await })
            .unwrap();
    }
    assert_eq!(open_fds(), before, "dropping a finished open closes it");

    let d = env.disk();
    let mut open = Box::pin(d.create("b"));
    assert!(poll_once(open.as_mut()).is_pending());
    let e2 = env.clone();
    rt.block_on(async move { e2.sleep(Duration::from_millis(10)).await })
        .unwrap();
    // The runtime shuts down while the finished open is still unobserved.
    drop(rt);
    // The ring and the lock are gone too; `env` keeps the directory open.
    assert_eq!(open_fds(), before - 2, "shutdown closes it");
    assert!(matches!(poll_once(open.as_mut()), Poll::Ready(Err(_))));
}

#[test]
fn operations_after_shutdown_fail_cleanly() {
    let (rt, _d) = runtime();
    let env = rt.env();
    let e2 = env.clone();
    let f = rt
        .block_on(async move { e2.disk().create("f").await.unwrap() })
        .unwrap();
    drop(rt);
    let mut fut = pin!(env.disk().write_at(f, 0, AlignedBuf::zeroed(ALIGN)));
    match poll_once(fut.as_mut()) {
        Poll::Ready((r, _)) => assert_eq!(r, Err(SysError::Unsupported("runtime shut down"))),
        Poll::Pending => panic!("must fail immediately"),
    }
    let mut sleep = pin!(env.sleep(Duration::from_secs(1)));
    assert!(poll_once(sleep.as_mut()).is_ready());
    let mut len = pin!(env.disk().len(f));
    assert!(matches!(poll_once(len.as_mut()), Poll::Ready(Err(_))));
}

// ---- streams --------------------------------------------------------------------

/// A connected pair: a ring stream and a plain blocking std socket.
async fn pair(env: &UringEnv) -> (UringStream, std::net::TcpStream) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let s = env.net().connect(&addr).await.unwrap();
    let (peer, _) = l.accept().unwrap();
    (s, peer)
}

#[test]
fn a_dropped_read_keeps_the_bytes_it_received() {
    let (rt, _d) = runtime();
    let env = rt.env();
    rt.block_on(async move {
        let (s, mut peer) = pair(&env).await;
        {
            // The receive is queued, the peer's data arrives, then the read
            // is dropped: the receive and its cancel reach the kernel
            // together and the receive wins.
            let mut read = pin!(s.read(vec![0; 8]));
            assert!(poll_once(read.as_mut()).is_pending());
            peer.write_all(b"hello").unwrap();
        }
        // The next read waits for the cancelled one and gets its bytes, in
        // two parts because its buffer is smaller.
        let (r, b) = s.read(vec![0; 3]).await;
        assert_eq!(&b[..r.unwrap()], b"hel");
        let (r, b) = s.read(vec![0; 8]).await;
        assert_eq!(&b[..r.unwrap()], b"lo");
        assert!(format!("{s:?}").contains("poisoned: false"));
    })
    .unwrap();
}

#[test]
fn a_dropped_idle_read_is_cancelled_cleanly() {
    let (rt, _d) = runtime();
    let env = rt.env();
    rt.block_on(async move {
        let (s, mut peer) = pair(&env).await;
        {
            let mut read = pin!(s.read(vec![0; 8]));
            assert!(poll_once(read.as_mut()).is_pending());
        }
        env.sleep(Duration::from_millis(5)).await;
        peer.write_all(b"abc").unwrap();
        let (r, b) = s.read(vec![0; 8]).await;
        assert_eq!(&b[..r.unwrap()], b"abc");
    })
    .unwrap();
}

#[test]
fn a_dropped_read_reports_a_reset() {
    let (rt, _d) = runtime();
    let env = rt.env();
    rt.block_on(async move {
        let (s, peer) = pair(&env).await;
        {
            let mut read = pin!(s.read(vec![0; 8]));
            assert!(poll_once(read.as_mut()).is_pending());
            // Linger 0: closing sends a reset.
            socket_linger_zero(&peer);
            drop(peer);
        }
        let (r, _) = s.read(vec![0; 8]).await;
        assert!(matches!(r, Err(SysError::ConnectionReset) | Ok(0)), "{r:?}");
    })
    .unwrap();
}

fn socket_linger_zero(s: &std::net::TcpStream) {
    let l = libc::linger {
        l_onoff: 1,
        l_linger: 0,
    };
    // SAFETY: valid socket, valid option struct and length.
    unsafe {
        libc::setsockopt(
            std::os::fd::AsRawFd::as_raw_fd(s),
            libc::SOL_SOCKET,
            libc::SO_LINGER,
            (&raw const l).cast(),
            u32::try_from(size_of::<libc::linger>()).unwrap(),
        )
    };
}

#[test]
fn a_dropped_write_poisons_the_stream() {
    let (rt, _d) = runtime();
    let env = rt.env();
    rt.block_on(async move {
        let (c, _peer) = pair(&env).await;
        {
            let mut w = pin!(c.write(vec![1; 64]));
            let _ = poll_once(w.as_mut());
        }
        assert_eq!(c.write(vec![1]).await.0, Err(SysError::Poisoned));
        assert!(format!("{c:?}").contains("poisoned: true"));
    })
    .unwrap();
}

#[test]
fn concurrent_reads_are_refused() {
    let (rt, _d) = runtime();
    let env = rt.env();
    rt.block_on(async move {
        let (s, _peer) = pair(&env).await;
        let mut first = pin!(s.read(vec![0; 4]));
        assert!(poll_once(first.as_mut()).is_pending());
        assert!(matches!(
            s.read(vec![0; 4]).await.0,
            Err(SysError::InvalidInput(_))
        ));
        let mut w1 = pin!(s.write(vec![0; 4]));
        let _ = poll_once(w1.as_mut());
    })
    .unwrap();
}

#[test]
fn dropped_accept_and_open_do_not_leak() {
    let (rt, d) = runtime();
    let env = rt.env();
    let before = open_fds();
    rt.block_on(async move {
        let l = env.net().listen("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr();
        for _ in 0..5 {
            let mut a = pin!(l.accept());
            assert!(poll_once(a.as_mut()).is_pending());
            // Connect with a blocking socket while the accept is queued:
            // it completes in the same submission as its cancel.
            let _c = std::net::TcpStream::connect(&addr).unwrap();
        }
        for i in 0..5 {
            let name = format!("f{i}");
            let mut o = pin!(env.disk().create(&name));
            let _ = poll_once(o.as_mut());
        }
        env.sleep(Duration::from_millis(20)).await;
    })
    .unwrap();
    assert_eq!(open_fds(), before, "late accepts and opens are closed");
    drop(rt);
    drop(d);
}

#[test]
fn close_with_an_operation_in_flight() {
    let (rt, _d) = runtime();
    let env = rt.env();
    rt.block_on(async move {
        let d = env.disk();
        let f = d.create("f").await.unwrap();
        let mut w = pin!(d.write_at(f, 0, AlignedBuf::zeroed(ALIGN)));
        assert!(poll_once(w.as_mut()).is_pending());
        // Closing does not wait; the write keeps its own reference.
        d.close(f).await.unwrap();
        assert_eq!(w.await.0, Ok(ALIGN));
        assert_eq!(d.len(f).await, Err(SysError::BadHandle));
    })
    .unwrap();
}

// ---- errors and arguments -----------------------------------------------------------

#[test]
fn errors_map_to_portable_kinds() {
    assert_eq!(errno(libc::ENOENT), SysError::NotFound);
    assert_eq!(errno(libc::EEXIST), SysError::AlreadyExists);
    assert_eq!(errno(libc::EFBIG), SysError::TooLarge);
    assert!(matches!(errno(libc::EINVAL), SysError::InvalidInput(_)));
    assert!(matches!(errno(libc::EISDIR), SysError::InvalidInput(_)));
    assert!(matches!(errno(libc::ENOTDIR), SysError::InvalidInput(_)));
    assert_eq!(errno(libc::EBADF), SysError::BadHandle);
    assert_eq!(errno(libc::EIO), SysError::Io);
    assert_eq!(errno(libc::ENOSPC), SysError::NoSpace);
    assert_eq!(errno(libc::EDQUOT), SysError::NoSpace);
    assert_eq!(errno(libc::EPIPE), SysError::ConnectionReset);
    assert_eq!(errno(libc::ECONNREFUSED), SysError::ConnectionRefused);
    assert_eq!(errno(libc::EADDRINUSE), SysError::AddressInUse);
    assert_eq!(
        errno(libc::ECANCELED),
        SysError::Unsupported("runtime shut down")
    );
    assert_eq!(errno(libc::EPERM), SysError::Os(libc::EPERM));
    assert_eq!(io_error(&std::io::Error::other("x")), SysError::Io);
    assert_eq!(check(3), Ok(3));
    assert_eq!(check(-libc::ENOENT), Err(SysError::NotFound));
}

#[test]
fn net_argument_errors() {
    let (rt, _d) = runtime();
    let env = rt.env();
    rt.block_on(async move {
        let n = env.net();
        assert!(matches!(
            n.listen("nonsense").await,
            Err(SysError::InvalidInput(_))
        ));
        assert!(matches!(
            n.connect("nonsense").await,
            Err(SysError::InvalidInput(_))
        ));
        let l = n.listen("[::1]:0").await.unwrap();
        let c = n.connect(&l.local_addr()).await.unwrap();
        let s = l.accept().await.unwrap();
        c.write_all(b"v6").await.unwrap();
        let (r, b) = s.read(vec![0; 2]).await;
        assert_eq!(&b[..r.unwrap()], b"v6");
        assert!(matches!(
            n.listen(&l.local_addr()).await,
            Err(SysError::AddressInUse)
        ));
        // A send after the peer is gone is a reset, never SIGPIPE.
        drop(s);
        let mut reset = false;
        for _ in 0..100 {
            if c.write(vec![0; 1024]).await.0 == Err(SysError::ConnectionReset) {
                reset = true;
                break;
            }
            env.sleep(Duration::from_millis(1)).await;
        }
        assert!(reset);
    })
    .unwrap();
}

#[test]
fn disk_argument_errors() {
    let (rt, _d) = runtime();
    let env = rt.env();
    rt.block_on(async move {
        let d = env.disk();
        assert!(matches!(
            d.create("a\0b").await,
            Err(SysError::InvalidInput(_))
        ));
        assert!(matches!(
            d.list("/abs").await,
            Err(SysError::InvalidInput(_))
        ));
        assert!(matches!(
            d.sync_dir("..").await,
            Err(SysError::InvalidInput(_))
        ));
        d.create_dir("dir").await.unwrap();
        assert!(matches!(
            d.open("dir").await,
            Err(SysError::InvalidInput(_))
        ));
        assert!(matches!(
            d.remove("dir").await,
            Err(SysError::InvalidInput(_))
        ));
        assert!(matches!(
            d.rename("dir", "dir2").await,
            Err(SysError::InvalidInput(_))
        ));
        assert_eq!(d.rename("nope", "x").await, Err(SysError::NotFound));
        let f = d.create("dir/f").await.unwrap();
        assert!(matches!(
            d.list("dir/f").await,
            Err(SysError::InvalidInput(_))
        ));
        assert!(matches!(
            d.allocate(f, u64::MAX, 2).await,
            Err(SysError::InvalidInput(_))
        ));
        assert!(matches!(
            d.set_len(f, u64::MAX).await,
            Err(SysError::InvalidInput(_))
        ));
        d.allocate(f, 0, 0).await.unwrap();
        assert_eq!(d.list("").await.unwrap(), vec!["dir".to_owned()]);
        d.sync_dir("").await.unwrap();
        d.sync_dir("dir").await.unwrap();
        d.close(f).await.unwrap();
        assert_eq!(d.fsync(f).await, Err(SysError::BadHandle));
        assert_eq!(d.set_len(f, 0).await, Err(SysError::BadHandle));
        assert_eq!(
            d.read_at(f, 0, AlignedBuf::zeroed(ALIGN)).await.0,
            Err(SysError::BadHandle)
        );
    })
    .unwrap();
}

#[test]
fn ftruncate_without_the_ring_opcode() {
    let (rt, _d) = runtime();
    // Exercise the pre-6.9 path on a kernel that has the opcode.
    rt.rt.ring_ftruncate.set(false);
    let env = rt.env();
    rt.block_on(async move {
        let d = env.disk();
        let f = d.create("f").await.unwrap();
        d.set_len(f, 3 * ALIGN as u64).await.unwrap();
        assert_eq!(d.len(f).await.unwrap(), 3 * ALIGN as u64);
    })
    .unwrap();
}

// ---- adversarial review (lens A) ------------------------------------------------

/// Set while a `Bomb` payload should panic in its destructor (once).
static BOMB_ARMED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A panic payload whose destructor panics once.
struct Bomb;

impl Drop for Bomb {
    fn drop(&mut self) {
        assert!(
            !BOMB_ARMED.swap(false, Ordering::SeqCst),
            "panic payload destructor panicked"
        );
    }
}

/// A waker that panics with a `Bomb` payload.
struct BombWake;

impl std::task::Wake for BombWake {
    fn wake(self: std::sync::Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &std::sync::Arc<Self>) {
        std::panic::panic_any(Bomb);
    }
}

/// A waker that counts its wakes.
struct CountWake(AtomicU32);

impl std::task::Wake for CountWake {
    fn wake(self: std::sync::Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &std::sync::Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// Two wakers panic during the shutdown drain; the second panic's payload
/// panics when `Ring::drop` discards it. The drain must still finish (every
/// completion processed, the third operation's waker woken) and the first
/// panic must be the one re-raised. If the payload's destructor unwinds out
/// of `Ring::drop`, the ring is closed and the slots are freed while the
/// drain is incomplete.
#[test]
fn a_panicking_panic_payload_does_not_escape_the_drain() {
    let (rt, d) = runtime();
    let env = rt.env();
    let (streams, peers) = rt
        .block_on(async move {
            let a = pair(&env).await;
            let b = pair(&env).await;
            let c = pair(&env).await;
            (vec![a.0, b.0, c.0], vec![a.1, b.1, c.1])
        })
        .unwrap();
    let bomb = Waker::from(std::sync::Arc::new(BombWake));
    let count = std::sync::Arc::new(CountWake(AtomicU32::new(0)));
    let counting = Waker::from(std::sync::Arc::clone(&count));
    let mut reads: Vec<_> = streams
        .iter()
        .map(|s| Box::pin(s.read(vec![0; 8])))
        .collect();
    for (i, read) in reads.iter_mut().enumerate() {
        let waker = if i < 2 { &bomb } else { &counting };
        assert!(
            read.as_mut()
                .poll(&mut Context::from_waker(waker))
                .is_pending()
        );
    }
    assert_eq!(rt.rt.ring.borrow().as_ref().unwrap().in_flight(), 3);
    BOMB_ARMED.store(true, Ordering::SeqCst);
    let dropped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(rt)));
    let panic = dropped.expect_err("the first waker panic propagates");
    BOMB_ARMED.store(false, Ordering::SeqCst);
    assert_eq!(
        count.0.load(Ordering::SeqCst),
        1,
        "the drain stopped before the third completion was processed"
    );
    assert!(
        panic.downcast_ref::<Bomb>().is_some(),
        "the propagated panic is not the first one: {:?}",
        panic.downcast_ref::<&str>()
    );
    drop(reads);
    drop((streams, peers, d));
}

/// A forgotten read keeps the runtime's shared state alive through its
/// `Rc<Runtime>`, so the data-directory descriptor (and every registered
/// file) stays open after the runtime and every handle are dropped.
#[test]
fn a_forgotten_read_does_not_leak_descriptors_past_shutdown() {
    let before = open_fds();
    let (rt, d) = runtime();
    let env = rt.env();
    let e2 = env.clone();
    let (s, peer) = rt.block_on(async move { pair(&e2).await }).unwrap();
    let mut read = Box::pin(s.read(vec![0; 8]));
    assert!(poll_once(read.as_mut()).is_pending());
    std::mem::forget(read);
    drop(rt);
    drop((s, peer, env, d));
    let left: Vec<_> = std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|e| std::fs::read_link(e.ok()?.path()).ok())
        .collect();
    assert_eq!(
        open_fds(),
        before,
        "descriptors left open after shutdown: {left:?}"
    );
}

/// A read is queued (not yet handed to the kernel), its file is closed,
/// and a new file is opened synchronously. The read must still hit the
/// old file: the slot keeps the old descriptor number from being reused.
#[test]
fn a_queued_read_never_reaches_a_reused_descriptor() {
    let (rt, dir) = runtime();
    let env = rt.env();
    let root = dir.0.clone();
    let inner = Rc::clone(&rt.rt);
    rt.block_on(async move {
        let d = env.disk();
        let fill = |b: u8| {
            let mut buf = AlignedBuf::zeroed(ALIGN);
            buf.fill(b);
            buf
        };
        let a = d.create("a").await.unwrap();
        assert_eq!(d.write_at(a, 0, fill(0xAA)).await.0, Ok(ALIGN));
        let c = d.create("c").await.unwrap();
        assert_eq!(d.write_at(c, 0, fill(0xCC)).await.0, Ok(ALIGN));
        d.close(c).await.unwrap();
        let a_raw = inner.files.borrow()[&a.0].raw();
        let mut read = pin!(d.read_at(a, 0, AlignedBuf::zeroed(ALIGN)));
        assert!(poll_once(read.as_mut()).is_pending());
        d.close(a).await.unwrap();
        // Takes the lowest free descriptor number.
        let other = std::fs::File::open(root.join("c")).unwrap();
        let other_raw = std::os::fd::AsRawFd::as_raw_fd(&other);
        let (r, buf) = read.await;
        assert_eq!(r, Ok(ALIGN), "fds {a_raw} / {other_raw}");
        assert!(
            buf.iter().all(|&x| x == 0xAA),
            "stale read hit the new file"
        );
        drop(other);
    })
    .unwrap();
}

/// A NOP: the restriction set refuses it, so it completes at once with
/// `EACCES` and holds no pointers.
fn nop() -> Submission {
    Submission {
        entry: io_uring::opcode::Nop::new().build(),
        owned: Owned::None,
        fds: [None, None],
        on_abandon: Abandon::Free,
    }
}

/// The key of an earlier use of a slot never reaches a later use of the
/// same slot (S4 question 12): polling or abandoning the stale key, before
/// and after the later use completes, leaves the later use intact.
#[test]
fn a_stale_key_never_reaches_a_reused_slot() {
    let (rt, _d) = runtime();
    let inner = Rc::clone(&rt.rt);
    rt.block_on(async move {
        // SAFETY: a NOP holds no pointers.
        let first = unsafe { inner.submit(nop(), true) }
            .map_err(|(e, _)| e)
            .unwrap();
        let stale = first.key;
        assert_eq!(first.await.0, -libc::EACCES);
        // SAFETY: as above.
        let second = unsafe { inner.submit(nop(), true) }
            .map_err(|(e, _)| e)
            .unwrap();
        let ((i1, g1), (i2, g2)) = (crate::task::unpack(stale), crate::task::unpack(second.key));
        assert_eq!(i1, i2, "the slot is reused");
        assert_eq!(g2, g1.wrapping_add(1));
        {
            let mut ring = inner.ring.borrow_mut();
            let ring = ring.as_mut().unwrap();
            // Later use queued, not yet completed.
            ring.abandon(stale, true);
            assert!(matches!(
                ring.poll_op(stale, Waker::noop()),
                Poll::Ready((r, Owned::None)) if r == -libc::ECANCELED
            ));
            // Later use completed, not yet observed.
            ring.enter(1, None).unwrap();
            assert_eq!(ring.in_flight(), 0);
            assert!(matches!(
                ring.poll_op(stale, Waker::noop()),
                Poll::Ready((r, Owned::None)) if r == -libc::ECANCELED
            ));
            ring.abandon(stale, true);
        }
        assert_eq!(
            second.await.0,
            -libc::EACCES,
            "the stale key reached the later use"
        );
    })
    .unwrap();
}

// ---- S4 follow-up (lens B) ----------------------------------------------

/// A waker that panics when woken.
struct PushPanicWake;

impl std::task::Wake for PushPanicWake {
    fn wake(self: std::sync::Arc<Self>) {
        panic!("waker panicked inside push");
    }
}

/// A cancel of a key that does not exist: the kernel completes it inline
/// with `-ENOENT`, and it holds no memory.
fn bogus_cancel() -> Submission {
    Submission {
        entry: io_uring::opcode::AsyncCancel::new(u64::MAX - 1).build(),
        owned: Owned::None,
        fds: [None, None],
        on_abandon: Abandon::Free,
    }
}

/// The submission queue is full, so the next `submit` must enter the
/// kernel inside `push`. That reaps a pipe read that completed inline and
/// whose waker panics. The slot index `submit` had chosen must not be lost:
/// once everything is collected, `ENTRIES + 1` concurrent operations fit
/// into the `ENTRIES + 1` slots without growing the slab.
#[test]
fn a_waker_panic_inside_a_full_queue_push_loses_no_slot() {
    let (rt, _d) = runtime();
    let mut p = [0i32; 2];
    // SAFETY: test: `p` has room for two descriptors.
    assert_eq!(unsafe { libc::pipe(p.as_mut_ptr()) }, 0);
    let (rfd, wfd) = (Rc::new(Fd::new(p[0])), Fd::new(p[1]));
    // SAFETY: test: writes one byte from a static buffer.
    let written = unsafe { libc::write(wfd.raw(), b"x".as_ptr().cast(), 1) };
    assert_eq!(written, 1);
    let bomb = Waker::from(std::sync::Arc::new(PushPanicWake));
    let mut guard = rt.rt.ring.borrow_mut();
    let ring = guard.as_mut().unwrap();
    let mut keys = Vec::new();
    let mut buf = vec![0u8; 8];
    let entry =
        io_uring::opcode::Read::new(io_uring::types::Fd(rfd.raw()), buf.as_mut_ptr(), 8).build();
    let read = Submission {
        entry,
        owned: Owned::Bytes(buf),
        fds: [Some(Rc::clone(&rfd)), None],
        on_abandon: Abandon::Free,
    };
    // SAFETY: test: the entry points into the `Vec` heap data in `owned`.
    let key = unsafe { ring.submit(read) }.ok().unwrap();
    assert!(ring.poll_op(key, &bomb).is_pending());
    keys.push(key);
    for _ in 1..ENTRIES {
        // SAFETY: test: a cancel entry holds no pointers.
        keys.push(unsafe { ring.submit(bogus_cancel()) }.ok().unwrap());
    }
    // The queue is full: this submit enters the kernel, the read completes
    // and its waker panics while `push` is still looping.
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: test: a cancel entry holds no pointers.
        let _ = unsafe { ring.submit(bogus_cancel()) };
    }));
    assert!(panicked.is_err(), "the waker did not run inside push");
    while ring.in_flight() > 0 {
        ring.enter(1, None).unwrap();
    }
    for k in keys.drain(..) {
        assert!(ring.poll_op(k, Waker::noop()).is_ready());
    }
    // The slab grew to ENTRIES + 1 slots, and all of them are free now.
    let slab = ENTRIES as usize + 1;
    for _ in 0..slab {
        // SAFETY: test: a cancel entry holds no pointers.
        keys.push(unsafe { ring.submit(bogus_cancel()) }.ok().unwrap());
    }
    let highest = keys
        .iter()
        .map(|&k| crate::task::unpack(k).0)
        .max()
        .unwrap();
    assert!(
        (highest as usize) < slab,
        "slot index {highest} >= {slab}: a slot was lost by the panic"
    );
    while ring.in_flight() > 0 {
        ring.enter(1, None).unwrap();
    }
    for k in keys.drain(..) {
        assert!(ring.poll_op(k, Waker::noop()).is_ready());
    }
    drop(guard);
    drop((rfd, wfd));
}

// ---- S4 follow-up (lens A) ---------------------------------------

/// A connected Unix socket pair: a ring-owned descriptor and its peer.
fn unix_pair() -> (Rc<Fd>, std::os::unix::net::UnixStream) {
    let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
    (Rc::new(Fd::new(std::os::fd::IntoRawFd::into_raw_fd(a))), b)
}

/// A receive of 8 bytes on `fd` into an owned vector.
fn recv_sub(fd: &Rc<Fd>, on_abandon: Abandon) -> Submission {
    let mut buf = vec![0u8; 8];
    let entry =
        io_uring::opcode::Recv::new(io_uring::types::Fd(fd.raw()), buf.as_mut_ptr(), 8).build();
    Submission {
        entry,
        owned: Owned::Bytes(buf),
        fds: [Some(Rc::clone(fd)), None],
        on_abandon,
    }
}

/// a waker panics while `Ring::submit` reaps completions because
/// the submission queue is full. The index the failed submission chose
/// must stay on the free list (the fix in `submit`); otherwise its slot
/// is lost and the next submission grows the slab.
#[test]
fn waker_panic_in_a_full_queue_keeps_the_index() {
    let (rt, _d) = runtime();
    let (a, mut a_peer) = unix_pair();
    let (b, _b_peer) = unix_pair();
    // Data is there before the receive is submitted: it completes inline.
    a_peer.write_all(b"x").unwrap();
    let wake = std::sync::Arc::new(PanicWake(AtomicU32::new(0)));
    let waker = Waker::from(std::sync::Arc::clone(&wake));
    let mut guard = rt.rt.ring.borrow_mut();
    let ring = guard.as_mut().unwrap();
    // SAFETY: the entry points into the owned vector; the slot holds the fd.
    let k0 = unsafe { ring.submit(recv_sub(&a, Abandon::Free)) }
        .ok()
        .unwrap();
    assert!(ring.poll_op(k0, &waker).is_pending());
    // Fill the submission queue (256 entries) without entering.
    for _ in 0..255 {
        // SAFETY: as above.
        let _ = unsafe { ring.submit(recv_sub(&b, Abandon::Free)) }
            .ok()
            .unwrap();
    }
    // The 257th push finds the queue full, enters, reaps k0's completion
    // and the waker panics.
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: as above.
        let _ = unsafe { ring.submit(recv_sub(&b, Abandon::Free)) };
    }));
    assert!(r.is_err(), "the waker did not panic inside submit");
    assert_eq!(wake.0.load(Ordering::Relaxed), 1);
    // SAFETY: as above.
    let next = unsafe { ring.submit(recv_sub(&b, Abandon::Free)) }
        .ok()
        .unwrap();
    assert_eq!(
        crate::task::unpack(next).0,
        256,
        "the index chosen by the panicked submit was lost"
    );
    assert!(ring.poll_op(k0, Waker::noop()).is_ready());
    drop(guard);
    drop(rt);
}

/// while `submit` pushes into a full queue, an abandoned
/// operation completes and its slot goes back on the free list *after*
/// the index being submitted. `submit` must take its own index, not the
/// last free one; otherwise the next submission reuses the live slot and
/// overwrites (frees) memory the kernel still owns.
#[test]
fn release_during_push_does_not_hand_out_a_live_slot() {
    let (rt, _d) = runtime();
    let (a, mut a_peer) = unix_pair();
    let (b, _b_peer) = unix_pair();
    let (c, mut c_peer) = unix_pair();
    a_peer.write_all(b"x").unwrap();
    let mut guard = rt.rt.ring.borrow_mut();
    let ring = guard.as_mut().unwrap();
    // SAFETY: the entry points into the owned vector; the slot holds the fd.
    let ka = unsafe { ring.submit(recv_sub(&a, Abandon::Free)) }
        .ok()
        .unwrap();
    ring.abandon(ka, false);
    for _ in 0..255 {
        // SAFETY: as above.
        let _ = unsafe { ring.submit(recv_sub(&b, Abandon::Free)) }
            .ok()
            .unwrap();
    }
    // Full queue: this push enters; `ka` completes and is released.
    // SAFETY: as above.
    let kn = unsafe { ring.submit(recv_sub(&c, Abandon::Free)) }
        .ok()
        .unwrap();
    // SAFETY: as above.
    let km = unsafe { ring.submit(recv_sub(&b, Abandon::Free)) }
        .ok()
        .unwrap();
    assert_ne!(
        crate::task::unpack(km).0,
        crate::task::unpack(kn).0,
        "a live slot was handed out twice"
    );
    assert_eq!(crate::task::unpack(km).0, crate::task::unpack(ka).0);
    // The live operation still receives into its own buffer.
    c_peer.write_all(b"abcdefgh").unwrap();
    let (res, owned) = loop {
        ring.enter(1, Some(Duration::from_millis(100))).unwrap();
        if let Poll::Ready(r) = ring.poll_op(kn, Waker::noop()) {
            break r;
        }
    };
    assert_eq!(res, 8);
    assert_eq!(owned.into_bytes(), b"abcdefgh");
    drop(guard);
    drop(rt);
}

/// an `Op` that outlives the whole runtime (every strong
/// reference gone, so its `Weak` dangles) is polled and dropped. It must
/// resolve as cancelled and touch nothing; its slot was drained with the
/// ring and its descriptor closed.
#[test]
fn an_op_outliving_the_runtime_is_inert() {
    let before = open_fds();
    let (rt, d) = runtime();
    let (a, a_peer) = unix_pair();
    let weak = Rc::downgrade(&rt.rt);
    // SAFETY: the entry points into the owned vector; the slot holds the fd.
    let mut op = unsafe { rt.rt.submit(recv_sub(&a, Abandon::Free), true) }
        .ok()
        .unwrap();
    assert!(
        std::pin::Pin::new(&mut op)
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    drop(a);
    drop(rt);
    assert!(weak.upgrade().is_none(), "the op kept the runtime alive");
    let polled = std::pin::Pin::new(&mut op).poll(&mut Context::from_waker(Waker::noop()));
    assert!(matches!(polled, Poll::Ready((r, Owned::None)) if r == -libc::ECANCELED));
    drop(op);
    drop((a_peer, d));
    assert_eq!(open_fds(), before, "the drained slot closed its descriptor");
}

// ---- adversarial review (Gemini, lens B: kernel & io_uring) -------------------------

/// Overflows the 2048-entry completion queue (`ENTRIES * 8`) while the
/// submission queue is empty, then keeps a runnable task yielding. Under
/// `IORING_FEAT_NODROP`, the kernel holds the excess completions on its
/// internal overflow list (`IORING_SQ_CQ_OVERFLOW`) and only flushes them
/// into the shared CQ ring when user space calls `io_uring_enter` with
/// `IORING_ENTER_GETEVENTS`. `Ring::poll` must still flush those overflowed
/// completions when `submission().is_empty()` is true, so a busy task cannot
/// starve already-completed I/O.
#[test]
fn cq_overflow_with_empty_sq_does_not_starve_behind_busy_task() {
    // About 4,300 descriptors: two sockets per stream, plus the rest.
    raise_fd_limit(8192);
    let (rt, _d) = runtime();
    let env = rt.env();
    rt.block_on(async move {
        let cq_cap = (ENTRIES * 8) as usize;
        let total = cq_cap + 64;
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        let mut streams = Vec::with_capacity(total);
        let mut peers = Vec::with_capacity(total);
        for _ in 0..total {
            let s = env.net().connect(&addr).await.unwrap();
            let (peer, _) = l.accept().unwrap();
            streams.push(s);
            peers.push(peer);
        }
        let handles: Vec<_> = streams
            .into_iter()
            .map(|s| env.spawn(async move { s.read(vec![0; 8]).await.0 }))
            .collect();
        // Let every task poll once and let `Ring::poll` submit all 2112 Recv
        // SQEs to the kernel, leaving the submission queue empty.
        yield_now().await;
        yield_now().await;
        assert_eq!(env.rt.ring.borrow().as_ref().unwrap().in_flight(), total);
        // Close all 2112 peers synchronously (plain `close(2)`, no SQEs
        // pushed). Every `Recv` completes with EOF: 2048 fill the CQ ring and
        // 64 spill into the kernel's `NODROP` overflow list.
        drop(peers);
        std::thread::sleep(Duration::from_millis(30));
        // A busy task keeps yielding without submitting new SQEs. `run_until`
        // takes the `ready` branch and calls `Ring::poll` on each turn.
        for _ in 0..64 {
            yield_now().await;
        }
        let finished = handles.iter().filter(|h| h.is_finished()).count();
        assert_eq!(
            finished, total,
            "only {finished}/{total} reads completed; {} overflowed CQEs were starved while SQ was empty",
            total - finished
        );
        for h in handles {
            assert_eq!(h.await, Ok(0));
        }
    })
    .unwrap();
}

/// Regression (Gemini S4 F4): `UringRuntime::drop` used to destroy tasks
/// before taking the ring. With more than `ENTRIES` (256) tasks abandoning
/// socket operations, the 257th `AsyncCancel` found the SQ full and reaped
/// completions outside `catch_unwind`; a panicking waker there skipped the
/// drain. The ring must be drained and closed before the panic propagates.
#[test]
fn waker_panic_during_full_sq_task_teardown_still_drains_the_ring() {
    let (rt, d) = runtime();
    let env = rt.env();
    let e2 = env.clone();
    let (streams, mut peers, idle_listener) = rt
        .block_on(async move {
            let idle = Rc::new(e2.net().listen("127.0.0.1:0").await.unwrap());
            for _ in 0..=(ENTRIES as usize) {
                let l = Rc::clone(&idle);
                e2.spawn(async move {
                    let _ = l.accept().await;
                });
            }
            let a = pair(&e2).await;
            let b = pair(&e2).await;
            e2.sleep(Duration::from_millis(5)).await;
            (vec![a.0, b.0], vec![a.1, b.1], idle)
        })
        .unwrap();
    let wake = std::sync::Arc::new(PanicWake(AtomicU32::new(0)));
    let waker = Waker::from(std::sync::Arc::clone(&wake));
    let mut reads: Vec<_> = streams
        .iter()
        .map(|s| Box::pin(s.read(vec![0; 8])))
        .collect();
    for read in &mut reads {
        assert!(
            read.as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
    }
    // Flush the two `Recv` SQEs into the kernel, then make the first one
    // ready so the first `io_uring_enter` during `drop(tasks)` reaps it and
    // triggers `PanicWake`.
    rt.rt.ring.borrow_mut().as_mut().unwrap().poll().unwrap();
    peers[0].write_all(b"x").unwrap();
    std::thread::sleep(Duration::from_millis(5));

    let dropped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(rt)));
    assert!(dropped.is_err(), "waker panic must propagate");
    assert!(
        env.rt.ring.borrow().is_none(),
        "UringRuntime::drop unwound before taking and draining the ring (in_flight = {})",
        env.rt
            .ring
            .borrow()
            .as_ref()
            .map_or(0, super::ring::Ring::in_flight)
    );
    assert_eq!(
        wake.0.load(Ordering::Relaxed),
        2,
        "shutdown drain stopped early before cancelling and reaping the second read"
    );
    drop(reads);
    drop((streams, peers, idle_listener, env, waker, d));
}

type TestFuture = Pin<Box<dyn Future<Output = ()>>>;

thread_local! {
    static REENTRANT_SLOT: RefCell<Option<(UringEnv, TestFuture)>> =
        const { RefCell::new(None) };
}

/// A waker that re-entrantly touches the runtime while `process_completions`
/// holds `rt.ring.borrow_mut()` (attempting both a new submission and an `Op`
/// drop). The `RefCell` borrow check must reject the re-entrant access without
/// corrupting `in_flight` or leaking descriptors past shutdown.
struct ReentrantWake {
    ran: AtomicU32,
}

impl std::task::Wake for ReentrantWake {
    fn wake(self: std::sync::Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &std::sync::Arc<Self>) {
        self.ran.fetch_add(1, Ordering::SeqCst);
        let slot = REENTRANT_SLOT.with(|s| s.borrow_mut().take());
        if let Some((env, other_op)) = slot {
            // 1. Try to submit a new operation while `rt.ring` is borrowed.
            let mut create = pin!(env.disk().create("reentrant"));
            let r1 = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = poll_once(create.as_mut());
            }));
            assert!(
                r1.is_err(),
                "re-entrant submit must panic on RefCell borrow"
            );
            // 2. Drop an in-flight `Op` while `rt.ring` is borrowed; `Op::drop`
            //    panics at `rt.ring.borrow_mut()`, and that panic unwinds out
            //    of `wake_by_ref` into `process_completions`.
            drop(other_op);
        }
    }
}

#[test]
fn reentrant_waker_and_peer_write_to_forgotten_read_preserve_invariants() {
    let before = open_fds();
    let (rt, d) = runtime();
    let env = rt.env();

    // Part 1: forgotten socket read receives 4 KiB from the peer while heap
    // allocations churn, plus half-dropped file-open burst across a full SQ.
    let e2 = env.clone();
    let (s_forget, mut peer_forget, s_a, mut peer_a, s_b, peer_b) = rt
        .block_on(async move {
            let (s1, p1) = pair(&e2).await;
            let (s2, p2) = pair(&e2).await;
            let (s3, p3) = pair(&e2).await;
            (s1, p1, s2, p2, s3, p3)
        })
        .unwrap();

    let mut forgotten = Box::pin(s_forget.read(vec![0x11; ALIGN]));
    assert!(poll_once(forgotten.as_mut()).is_pending());
    rt.rt.ring.borrow_mut().as_mut().unwrap().poll().unwrap();
    std::mem::forget(forgotten);
    // Peer writes 4 KiB into the forgotten future's buffer while it is owned
    // solely by the ring slot; stream read claim stays locked.
    peer_forget.write_all(&[0xAB; ALIGN]).unwrap();
    let churn: Vec<Vec<u8>> = (0..64)
        .map(|i| vec![u8::try_from(i).unwrap(); ALIGN])
        .collect();
    assert!(matches!(
        poll_once(pin!(s_forget.read(vec![0; 8]))),
        Poll::Ready((Err(SysError::InvalidInput(_)), _))
    ));
    drop(churn);

    // Flood 300 file creates (> ENTRIES = 256) and drop half mid-flight.
    let mut opens: Vec<_> = (0..300)
        .map(|i| {
            let disk = env.disk().clone();
            Box::pin(async move { disk.create(&format!("flood-{i}")).await })
        })
        .collect();
    for o in &mut opens {
        let _ = poll_once(o.as_mut());
    }
    let kept = opens.split_off(150);
    drop(opens);
    let e3 = env.clone();
    rt.block_on(async move {
        for k in kept {
            let id = k.await.unwrap();
            e3.disk().close(id).await.unwrap();
        }
    })
    .unwrap();

    // Part 2: re-entrant waker called while `rt.ring` is mutably borrowed in
    // `process_completions`.
    let e_wake = env.clone();
    let mut other_read: Pin<Box<dyn Future<Output = ()>>> = Box::pin(async move {
        let _ = s_b.read(vec![0; 8]).await;
    });
    assert!(
        other_read
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    REENTRANT_SLOT.with(|s| *s.borrow_mut() = Some((e_wake, other_read)));

    let reentrant = std::sync::Arc::new(ReentrantWake {
        ran: AtomicU32::new(0),
    });
    let waker = Waker::from(std::sync::Arc::clone(&reentrant));
    let mut read_a = Box::pin(s_a.read(vec![0; 8]));
    assert!(
        read_a
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );
    rt.rt.ring.borrow_mut().as_mut().unwrap().poll().unwrap();
    peer_a.write_all(b"hi").unwrap();
    std::thread::sleep(Duration::from_millis(5));
    let poll_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        rt.rt.ring.borrow_mut().as_mut().unwrap().poll().unwrap();
    }));
    assert!(poll_res.is_err(), "re-entrant Op::drop must panic");
    assert_eq!(reentrant.ran.load(Ordering::SeqCst), 1);

    // Even after the re-entrant waker panic, `read_a` transitioned cleanly to
    // `Done` and `drop(rt)` drains `other_read` + `forgotten` and closes every fd.
    let (res_a, buf_a) = match poll_once(read_a.as_mut()) {
        Poll::Ready(out) => out,
        Poll::Pending => panic!("read_a completion was lost when its waker panicked"),
    };
    assert_eq!(&buf_a[..res_a.unwrap()], b"hi");

    drop(read_a);
    drop(rt);
    drop((
        s_forget,
        peer_forget,
        s_a,
        peer_a,
        peer_b,
        env,
        waker,
        reentrant,
        d,
    ));
    assert_eq!(open_fds(), before, "descriptors leaked after shutdown");
}

/// A waker that panics inside `block_on`'s loop must not leave the runtime
/// marked as running; the next `block_on` works. (A panicking task takes the
/// same path out of the loop.)
#[test]
fn block_on_works_again_after_a_waker_panics_in_the_loop() {
    let (rt, _d) = runtime();
    let env = rt.env();
    let e2 = env.clone();
    let (s, mut peer) = rt.block_on(async move { pair(&e2).await }).unwrap();
    let wake = std::sync::Arc::new(PanicWake(AtomicU32::new(0)));
    let waker = Waker::from(std::sync::Arc::clone(&wake));
    let mut read = Box::pin(s.read(vec![0; 8]));
    assert!(
        read.as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );
    peer.write_all(b"x").unwrap();
    let e3 = env.clone();
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        rt.block_on(async move { e3.sleep(Duration::from_millis(50)).await })
    }));
    assert!(r.is_err(), "the waker panic propagates out of block_on");
    assert_eq!(rt.block_on(async { 7 }), Ok(7));
    drop(read);
    drop((s, peer, env, waker));
}

/// Raises the soft descriptor limit to at least `want` (within the hard
/// limit), so tests with thousands of sockets do not depend on the host's
/// default of 1024.
fn raise_fd_limit(want: libc::rlim_t) {
    let mut lim = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `lim` is a valid, writable `rlimit`.
    let got = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut lim) };
    assert_eq!(got, 0);
    if lim.rlim_cur >= want {
        return;
    }
    assert!(
        lim.rlim_max >= want,
        "hard descriptor limit {} is below {want}",
        lim.rlim_max
    );
    lim.rlim_cur = want;
    // SAFETY: `lim` is a valid `rlimit` within the hard limit.
    let set = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const lim) };
    assert_eq!(set, 0);
}

/// The pointers the SQE builders hand to the kernel come from `Vec`s that
/// then move into a slot, and the slab reallocates while they are in
/// flight. Under Miri (Stacked and Tree Borrows), writing through the
/// statx pointer and reading the path and address pointers afterwards
/// must stay valid; a `Box` or `CString` here would fail under Stacked
/// Borrows. Run: `cargo +nightly miri test --target <linux triple> -p
/// columnite-sys uring::tests::kernel_pointers`.
#[test]
fn kernel_pointers_survive_moves_into_the_slab() {
    let path = disk::cpath("a/b").unwrap();
    let path_ptr = path.as_ptr();
    // SAFETY: `statx` is plain integers; all-zero is a valid value.
    let mut stat: Vec<libc::statx> = vec![unsafe { std::mem::zeroed() }];
    let stat_ptr = stat.as_mut_ptr();
    let addr = vec![net::SockAddr::new("127.0.0.1:80".parse().unwrap())];
    let addr_ptr = addr[0].as_ptr();
    let (how, name) = (vec![io_uring::types::OpenHow::new()], vec![7]);
    let (how_ptr, name_ptr) = (how.as_ptr(), name.as_ptr());
    let mut slab: Vec<ring::Owned> = Vec::new();
    slab.push(ring::Owned::Statx(stat, path));
    slab.push(ring::Owned::Open(how, name));
    slab.push(ring::Owned::Addr(addr));
    for _ in 0..64 {
        slab.push(ring::Owned::None); // reallocates the slab
    }
    // Stand-in for the kernel: each pointer targets live heap memory owned
    // by a slab entry.
    // SAFETY: as above; the statx buffer is writable.
    unsafe { (*stat_ptr).stx_size = 42 };
    // SAFETY: as above; the path has 4 bytes ("a/b" and NUL).
    let path_bytes = unsafe { std::slice::from_raw_parts(path_ptr, 4) };
    assert_eq!(path_bytes, b"a/b\0");
    // SAFETY: as above.
    let _ = unsafe { how_ptr.read() };
    // SAFETY: as above.
    assert_eq!(unsafe { name_ptr.read() }, 7);
    // SAFETY: as above.
    let family = unsafe { (*addr_ptr).sa_family };
    assert_eq!(i32::from(family), libc::AF_INET);
    match slab.swap_remove(0) {
        ring::Owned::Statx(stat, _) => assert_eq!(stat[0].stx_size, 42),
        _ => unreachable!(),
    }
}

// ---- S4 follow-up adversarial review (lens B) -------------------------------

/// Drops an in-flight `UringStream::read` while the 256-entry submission queue
/// is full and an already-completed operation's waker panics. The drop used
/// to enter the kernel to make room for its `ASYNC_CANCEL`, ran that waker,
/// and lost the cancel to its panic. Now the drop runs no waker and defers
/// the cancel; the next poll queues it, so dropping `UringStream` closes its
/// TCP socket and delivers `FIN` (EOF) to the peer.
#[test]
fn waker_panic_during_full_sq_cancel_on_drop_does_not_lose_async_cancel() {
    use std::io::Read as _;

    let (rt, _d) = runtime();
    let env = rt.env();
    let e2 = env.clone();
    let (s_victim, mut peer_victim, s_panic, mut peer_panic, idle) = rt
        .block_on(async move {
            let (sv, pv) = pair(&e2).await;
            let (sp, pp) = pair(&e2).await;
            let idle = e2.net().listen("127.0.0.1:0").await.unwrap();
            (sv, pv, sp, pp, idle)
        })
        .unwrap();

    let mut victim_read = Box::pin(s_victim.read(vec![0; 8]));
    assert!(poll_once(victim_read.as_mut()).is_pending());

    let wake = std::sync::Arc::new(PanicWake(AtomicU32::new(0)));
    let panic_waker = Waker::from(std::sync::Arc::clone(&wake));
    let mut panic_read = Box::pin(s_panic.read(vec![0; 8]));
    assert!(
        panic_read
            .as_mut()
            .poll(&mut Context::from_waker(&panic_waker))
            .is_pending()
    );

    // Submit both `Recv` SQEs to the kernel, leaving the user-space SQ empty.
    rt.block_on(async {}).unwrap();
    peer_panic.write_all(b"!").unwrap();
    std::thread::sleep(Duration::from_millis(5));

    // Fill all 256 user-space SQ slots without entering the kernel.
    let mut filler: Vec<_> = (0..(ENTRIES as usize))
        .map(|_| Box::pin(idle.accept()))
        .collect();
    for f in &mut filler {
        assert!(poll_once(f.as_mut()).is_pending());
    }

    // Dropping `victim_read` marks `s_victim` abandoned and finds the SQ
    // full: the cancel is deferred, and no waker runs inside the drop.
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        drop(victim_read);
    }));
    assert!(r.is_ok(), "dropping a future must not run a waker");

    // Clean up the filler accepts and let the runtime process all SQEs/CQEs.
    drop(filler);
    drop(panic_read);
    let e3 = env.clone();
    rt.block_on(async move { e3.sleep(Duration::from_millis(20)).await })
        .unwrap();

    // Drop the victim stream handle. If `AsyncCancel` was delivered, the slot
    // released its `Rc<Fd>` and `s_victim` closes the socket, sending FIN.
    drop(s_victim);
    peer_victim
        .set_read_timeout(Some(Duration::from_millis(50)))
        .unwrap();
    let mut byte = [0u8; 1];
    let eof = peer_victim.read(&mut byte);
    assert!(
        matches!(eof, Ok(0)),
        "socket stayed open after drop(s_victim) because AsyncCancel was lost: {eof:?}"
    );
}

/// Overflows the 2048-entry CQ ring (`2048` in user-space CQ + `64` on the
/// kernel's `NODROP` overflow list) and queues 1 new SQE, then calls
/// `Ring::poll()` once. Per `Ring::poll`'s contract, one non-blocking poll must
/// hand queued SQEs to the kernel and process completions already ready.
#[test]
fn single_ring_poll_under_full_cq_overflow_submits_sqes_and_drains_overflow() {
    let (rt, _d) = runtime();
    let (eof_fd, eof_peer) = unix_pair();
    let (ready_fd, mut ready_peer) = unix_pair();
    ready_peer.write_all(b"ok").unwrap();

    let cq_cap = (ENTRIES * 8) as usize;
    let total = cq_cap + 64;
    let mut guard = rt.rt.ring.borrow_mut();
    let ring = guard.as_mut().unwrap();

    let mut keys = Vec::with_capacity(total);
    for _ in 0..total {
        // SAFETY: `recv_sub` points into its owned `Vec` and holds `eof_fd`.
        let k = unsafe { ring.submit(recv_sub(&eof_fd, Abandon::Free)) }
            .ok()
            .unwrap();
        keys.push(k);
    }
    // Flush any remaining SQEs in the final batch so all 2112 Recvs are armed
    // in the kernel and the user-space SQ is empty.
    ring.enter(0, None).unwrap();
    assert_eq!(ring.in_flight(), total);

    // Closing `eof_peer` wakes all 2112 Recvs with EOF: 2048 fill the CQ ring
    // and 64 spill onto the kernel's `NODROP` overflow list.
    drop(eof_peer);
    std::thread::sleep(Duration::from_millis(20));

    // Queue 1 new ready SQE in user space while CQ is full + overflowed.
    // SAFETY: `recv_sub` points into its owned `Vec` and holds `ready_fd`.
    let ready_key = unsafe { ring.submit(recv_sub(&ready_fd, Abandon::Free)) }
        .ok()
        .unwrap();

    ring.poll().unwrap();
    assert_eq!(
        ring.in_flight(),
        0,
        "one Ring::poll() left {} ready/queued operations unprocessed under CQ overflow",
        ring.in_flight()
    );
    assert!(matches!(
        ring.poll_op(ready_key, Waker::noop()),
        Poll::Ready((2, _))
    ));
}

/// Drops `UringRuntime` inside a destructor while the thread is already
/// unwinding (`std::thread::panicking() == true`), with > `ENTRIES` live tasks,
/// an already-connected unobserved `accept` (`Abandon::CloseResult`), `statx`
/// and `connect` (`Vec`-backed `Owned` pointers), a `BombWake` whose panic
/// payload panics if dropped, and zero-capacity `O_DIRECT` transfers.
#[test]
fn runtime_drop_during_unwind_drains_live_tasks_and_leaks_bomb_without_abort() {
    struct DropRtOnUnwind(Option<UringRuntime>);
    impl Drop for DropRtOnUnwind {
        fn drop(&mut self) {
            drop(self.0.take());
        }
    }

    let before = open_fds();
    let (rt, d) = runtime();
    let env = rt.env();

    // Check zero-capacity `AlignedBuf::zeroed(0)` (`without_provenance(ALIGN_NZ)`)
    // through `O_DIRECT` read_at / write_at, including at the last aligned offset
    // below `i64::MAX`.
    let e_io = env.clone();
    rt.block_on(async move {
        let disk = e_io.disk();
        let f = disk.create("zero-cap").await.unwrap();
        let (w0, b0) = disk.write_at(f, 0, AlignedBuf::zeroed(0)).await;
        assert_eq!((w0, b0.capacity()), (Ok(0), 0));
        let (r0, b1) = disk.read_at(f, 0x7FFF_FFFF_FFFF_F000, b0).await;
        assert_eq!((r0, b1.capacity()), (Ok(0), 0));
        disk.close(f).await.unwrap();
    })
    .unwrap();

    let e2 = env.clone();
    let (s_bomb, mut peer_bomb, accept_client, idle_listener, active_listener) = rt
        .block_on(async move {
            let idle = Rc::new(e2.net().listen("127.0.0.1:0").await.unwrap());
            for _ in 0..=(ENTRIES as usize) {
                let l = Rc::clone(&idle);
                e2.spawn(async move {
                    let _ = l.accept().await;
                });
            }
            let active = Rc::new(e2.net().listen("127.0.0.1:0").await.unwrap());
            let active_addr = active.local_addr();
            let l_acc = Rc::clone(&active);
            e2.spawn(async move {
                let _ = l_acc.accept().await;
            });
            // Exercise `Vec`-backed `connect` and `statx` in concurrent tasks.
            let e_conn = e2.clone();
            let addr_copy = active_addr.clone();
            let s_client = e2.spawn(async move { e_conn.net().connect(&addr_copy).await.unwrap() });
            e2.disk().create("stat-me").await.unwrap();
            let f = e2.disk().open("stat-me").await.unwrap();
            assert_eq!(e2.disk().len(f).await.unwrap(), 0);
            e2.disk().close(f).await.unwrap();
            let client_stream = s_client.await;

            // Spawn another `accept` on `active` and connect a raw client so a
            // live task's `Accept` (`Abandon::CloseResult`) completes with a
            // real fd >= 0 during `Ring::drain`.
            let l_late = Rc::clone(&active);
            e2.spawn(async move {
                let _ = l_late.accept().await;
            });
            e2.sleep(Duration::from_millis(5)).await;
            let raw_client = std::net::TcpStream::connect(&active_addr).unwrap();

            let (sb, pb) = pair(&e2).await;
            (sb, pb, (client_stream, raw_client), idle, active)
        })
        .unwrap();

    let bomb = Waker::from(std::sync::Arc::new(BombWake));
    let mut bomb_read = Box::pin(s_bomb.read(vec![0; 8]));
    assert!(
        bomb_read
            .as_mut()
            .poll(&mut Context::from_waker(&bomb))
            .is_pending()
    );
    rt.rt.ring.borrow_mut().as_mut().unwrap().poll().unwrap();
    peer_bomb.write_all(b"z").unwrap();
    std::thread::sleep(Duration::from_millis(5));

    BOMB_ARMED.store(true, Ordering::SeqCst);
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = DropRtOnUnwind(Some(rt));
        panic!("outer unwind while dropping runtime");
    }));
    BOMB_ARMED.store(false, Ordering::SeqCst);

    let err = outcome.expect_err("outer panic must propagate without aborting");
    assert_eq!(
        err.downcast_ref::<&str>(),
        Some(&"outer unwind while dropping runtime")
    );

    drop(bomb_read);
    drop((
        s_bomb,
        peer_bomb,
        accept_client,
        idle_listener,
        active_listener,
        env,
        bomb,
        d,
    ));
    assert_eq!(
        open_fds(),
        before,
        "descriptors leaked after unwind shutdown"
    );
}

/// Regression (Gemini S4 follow-up F3): the drain panics with a payload
/// whose destructor panics, then two task destructors panic. Each must be
/// caught on its own: a panic escaping the task `Vec` would drop the
/// drain's payload while unwinding (or panic twice) and abort.
#[test]
fn panicking_task_destructors_after_a_drain_panic_do_not_abort() {
    struct PanicOnDrop;
    impl Drop for PanicOnDrop {
        fn drop(&mut self) {
            panic!("task destructor panicked");
        }
    }

    let (rt, d) = runtime();
    let env = rt.env();
    let e2 = env.clone();
    let (s, mut peer) = rt.block_on(async move { pair(&e2).await }).unwrap();
    for _ in 0..2 {
        let guard = PanicOnDrop;
        drop(env.spawn(async move {
            let _guard = guard;
            std::future::pending::<()>().await;
        }));
    }
    let bomb = Waker::from(std::sync::Arc::new(BombWake));
    let mut read = Box::pin(s.read(vec![0; 8]));
    assert!(
        read.as_mut()
            .poll(&mut Context::from_waker(&bomb))
            .is_pending()
    );
    rt.rt.ring.borrow_mut().as_mut().unwrap().poll().unwrap();
    peer.write_all(b"z").unwrap();
    std::thread::sleep(Duration::from_millis(5));

    BOMB_ARMED.store(true, Ordering::SeqCst);
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(rt)));
    let err = r.expect_err("the drain's panic propagates");
    assert!(err.is::<Bomb>(), "the first panic is the drain's");
    BOMB_ARMED.store(false, Ordering::SeqCst);
    drop(err);
    drop(read);
    drop((s, peer, env, bomb, d));
}

// ---- lock of the data directory, from the S4 review ---------------------------

/// Puts `/dev/null` in place of the ring's descriptor, so that every later
/// `io_uring_enter` fails, and returns a second descriptor of the real ring.
fn break_ring(ring: &Ring) -> Fd {
    use std::os::fd::AsRawFd as _;
    let raw = ring.uring_fd();
    let null = std::fs::File::open("/dev/null").unwrap();
    // SAFETY: plain system call on a descriptor the ring owns.
    let kept = unsafe { libc::fcntl(raw, libc::F_DUPFD_CLOEXEC, 0) };
    assert!(kept >= 0);
    // SAFETY: plain system call on two open descriptors.
    assert!(unsafe { libc::dup3(null.as_raw_fd(), raw, libc::O_CLOEXEC) } >= 0);
    Fd::new(kept)
}

/// A drain that fails while a request is in flight must not unlock.
#[test]
fn a_failed_drain_keeps_the_lock() {
    let (rt, d) = runtime();
    let (a, _peer) = unix_pair();
    // SAFETY: the entry points into the owned vector; the slot holds the fd.
    let op = unsafe { rt.rt.submit(recv_sub(&a, Abandon::Free), true) }
        .ok()
        .unwrap();
    rt.rt.ring.borrow_mut().as_mut().unwrap().poll().unwrap();
    let kept = break_ring(rt.rt.ring.borrow().as_ref().unwrap());
    drop(rt);
    lock_wait(Duration::ZERO);
    assert_in_use(&d.0);
    // The real ring goes away: now the kernel gives the lock back.
    drop((op, kept));
    lock_wait(LOCK_WAIT);
    drop(UringRuntime::new(&d.0).unwrap());
}

fn snapshot(dir: &std::path::Path) -> Vec<(String, Vec<u8>)> {
    let mut all: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            let bytes = std::fs::read(e.path()).unwrap_or_default();
            (e.file_name().into_string().unwrap(), bytes)
        })
        .collect();
    all.sort();
    all
}

/// Calls `set_len` when it is destroyed.
struct TruncateOnDrop(UringEnv, crate::env::FileId);

impl Drop for TruncateOnDrop {
    fn drop(&mut self) {
        let _ = poll_once(pin!(self.0.disk().set_len(self.1, 0)));
    }
}

/// Every call that changes something, begun before the end or after it, by a
/// handle, a future or the destructor of a task, while a new runtime owns
/// the directory.
#[test]
fn nothing_left_over_changes_a_file() {
    for through_ring in [true, false] {
        let (rt, dir) = runtime();
        rt.rt.ring_ftruncate.set(through_ring);
        let env = rt.env();
        let e2 = env.clone();
        let f = rt
            .block_on(async move {
                let d = e2.disk();
                let f = d.create("f").await.unwrap();
                let (n, _) = d.write_at(f, 0, AlignedBuf::zeroed(2 * ALIGN)).await;
                assert_eq!(n, Ok(2 * ALIGN));
                d.close(d.create("g").await.unwrap()).await.unwrap();
                f
            })
            .unwrap();
        // A task that never ends, with a destructor that truncates.
        let bomb = TruncateOnDrop(env.clone(), f);
        env.spawn(async move {
            let _bomb = bomb;
            std::future::pending::<()>().await;
        });
        rt.block_on(yield_now()).unwrap();
        let d = env.disk();
        // Begun (waiting for its `statx`), forgotten, or never polled.
        let mut rename = Box::pin(d.rename("g", "h"));
        assert!(poll_once(rename.as_mut()).is_pending());
        let mut read = Box::pin(d.read_at(f, 0, AlignedBuf::zeroed(ALIGN)));
        assert!(poll_once(read.as_mut()).is_pending());
        std::mem::forget(read);
        let mut late_len = Box::pin(d.set_len(f, 0));
        drop(rt);

        lock_wait(Duration::ZERO);
        let next = UringRuntime::new(&dir.0).unwrap();
        let before = snapshot(&dir.0);
        assert_eq!(before.len(), 2);
        assert_eq!(
            before[0].1.len(),
            2 * ALIGN,
            "a task's destructor truncated"
        );
        assert!(matches!(poll_once(rename.as_mut()), Poll::Ready(Err(_))));
        let mut ones = AlignedBuf::zeroed(ALIGN);
        ones.fill(1);
        assert!(matches!(poll_once(late_len.as_mut()), Poll::Ready(Err(_))));
        assert!(matches!(
            poll_once(pin!(d.write_at(f, 0, ones))),
            Poll::Ready((Err(_), _))
        ));
        assert!(matches!(
            poll_once(pin!(d.allocate(f, 0, 1 << 20))),
            Poll::Ready(Err(_))
        ));
        assert!(matches!(poll_once(pin!(d.fsync(f))), Poll::Ready(Err(_))));
        assert!(matches!(
            poll_once(pin!(d.remove("g"))),
            Poll::Ready(Err(_))
        ));
        assert!(matches!(
            poll_once(pin!(d.rename("g", "x"))),
            Poll::Ready(Err(_))
        ));
        assert!(matches!(
            poll_once(pin!(d.create("x"))),
            Poll::Ready(Err(_))
        ));
        assert!(matches!(
            poll_once(pin!(d.create_dir("x"))),
            Poll::Ready(Err(_))
        ));
        std::thread::sleep(Duration::from_millis(5));
        assert!(snapshot(&dir.0) == before, "the directory changed");
        drop(next);
    }
}

/// Many starts in parallel: never two owners, and everybody gets a turn.
#[test]
fn parallel_starts_never_overlap() {
    let d = TestDir::new();
    let owners = std::sync::Arc::new(AtomicU32::new(0));
    let threads: Vec<_> = (0..8)
        .map(|_| {
            let (dir, owners) = (d.0.clone(), std::sync::Arc::clone(&owners));
            std::thread::spawn(move || {
                lock_wait(Duration::from_secs(60));
                for _ in 0..10 {
                    let rt = UringRuntime::new(&dir).unwrap();
                    assert_eq!(owners.fetch_add(1, Ordering::SeqCst), 0, "two owners");
                    let env = rt.env();
                    rt.block_on(async move {
                        let f = env.disk().create("only").await.unwrap();
                        env.disk().close(f).await.unwrap();
                        env.disk().remove("only").await.unwrap();
                    })
                    .unwrap();
                    owners.fetch_sub(1, Ordering::SeqCst);
                    drop(rt);
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
}

/// A program started by the server does not inherit the lock, neither
/// through the directory nor through the ring.
#[test]
fn a_child_program_does_not_inherit_the_lock() {
    let (rt, d) = runtime();
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    // As after `kill -9`: nobody unlocks.
    drop(rt.rt.ring.borrow_mut().as_mut().unwrap().forget_lock());
    drop(rt);
    lock_wait(Duration::from_secs(3));
    let next = UringRuntime::new(&d.0).map(drop).map_err(|e| e.to_string());
    let running = child.try_wait().unwrap().is_none();
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(running);
    assert_eq!(next, Ok(()));
}

/// Like `lock_child`, but what is slow is an `fsync` of 4 MiB that were
/// written through the page cache.
#[test]
#[ignore = "helper process of the lock tests"]
fn fsync_child() {
    let dir = PathBuf::from(std::env::var_os("COLUMNITE_LOCK_CHILD").unwrap());
    let rt = UringRuntime::new(&dir).unwrap();
    let env = rt.env();
    rt.block_on(async move {
        let f = env.disk().open("data").await.unwrap();
        std::fs::write(dir.join("data"), vec![0xAB; LOCK_WRITE]).unwrap();
        let begun = std::time::Instant::now();
        let mut sync = pin!(env.disk().fsync(f));
        assert!(poll_once(sync.as_mut()).is_pending());
        env.sleep(Duration::from_millis(50)).await;
        std::fs::write(dir.join("ready"), b"").unwrap();
        let r = sync.await;
        eprintln!("child: fsync {r:?} after {:?}", begun.elapsed());
        std::fs::write(dir.join("synced"), b"").unwrap();
        wait_to_be_killed(&env).await;
    })
    .unwrap();
}

#[test]
#[ignore = "needs a throttled device: docker/lock-test.sh"]
fn the_lock_outlives_a_slow_fsync() {
    let d = TestDir::new();
    std::fs::write(d.0.join("data"), b"").unwrap();
    std::thread::sleep(Duration::from_secs(6));
    let mut child = Helper(
        std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "uring::tests::fsync_child", "--ignored"])
            .env("COLUMNITE_LOCK_CHILD", &d.0)
            .spawn()
            .unwrap(),
    );
    while !d.0.join("ready").exists() {
        assert!(child.0.try_wait().unwrap().is_none(), "the helper failed");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(!d.0.join("synced").exists(), "the fsync was not slow");
    let killed = std::time::Instant::now();
    child.0.kill().unwrap();
    // Reaped elsewhere, so that the lock is asked for at once.
    let reaper = std::thread::spawn(move || {
        child.0.wait().unwrap();
        killed.elapsed()
    });
    drop(UringRuntime::new(&d.0).unwrap());
    let waited = killed.elapsed();
    let gone = reaper.join().unwrap();
    println!("fsync: process gone after {gone:?}, lock after {waited:?}");
    // The process itself stays until the fsync is done, so this is the
    // guarantee as a whole, not the registration in the ring.
    assert!(
        waited + Duration::from_millis(100) > gone,
        "free before the process was gone"
    );
    assert!(
        waited > Duration::from_secs(3), // 4 MiB at 1 MB/s
        "free during the fsync: {waited:?}"
    );
}

/// `flock(-1, LOCK_EX | LOCK_NB)` returns `EBADF`
/// because `-1` is not an open file descriptor, never because a filesystem
/// lacks directory locking. `lock()` must not rewrite `EBADF` into
/// `ErrorKind::Unsupported` ("the file system cannot lock a directory").
#[test]
fn ebadf_from_flock_is_not_reported_as_an_unsupported_filesystem() {
    let invalid = Fd::new(-1);
    let err = lock(&invalid, Duration::ZERO).unwrap_err();
    // `-1` is not an owned descriptor; do not run `Fd::drop` (`close(-1)`).
    std::mem::forget(invalid);
    assert_eq!(
        err.raw_os_error(),
        Some(libc::EBADF),
        "EBADF from flock was misclassified as {err:?} ({err})"
    );
}

/// Passing a named pipe (FIFO) as `data_dir` must
/// fail immediately at `"open data directory"` with `ENOTDIR` (as `O_DIRECTORY`
/// guarantees in `do_filp_open`), rather than blocking indefinitely inside
/// `fifo_open` waiting for a pipe writer before `metadata().is_dir()` runs.
#[test]
fn opening_a_fifo_as_data_dir_does_not_block() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;

    let d = TestDir::new();
    let fifo = d.0.join("not-a-dir.fifo");
    let c_fifo = CString::new(fifo.as_os_str().as_bytes()).unwrap();
    // SAFETY: `c_fifo` is a valid NUL-terminated path owned by this frame.
    let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
    assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());

    let (tx, rx) = std::sync::mpsc::channel();
    let fifo_for_thread = fifo.clone();
    let opener = std::thread::spawn(move || {
        let res = UringRuntime::new(&fifo_for_thread)
            .map(drop)
            .map_err(|e| (e.step, e.source.raw_os_error()));
        let _ = tx.send(res);
    });

    let outcome = rx.recv_timeout(Duration::from_millis(250));
    if outcome.is_err() {
        // Unblock `fifo_open(O_RDONLY)` so the helper thread terminates cleanly.
        // SAFETY: `c_fifo` is a valid NUL-terminated path.
        let wake_fd = unsafe { libc::open(c_fifo.as_ptr(), libc::O_RDWR | libc::O_NONBLOCK) };
        if wake_fd >= 0 {
            // SAFETY: `wake_fd` is a valid open descriptor returned by `open`.
            unsafe { libc::close(wake_fd) };
        }
        let _ = opener.join();
        panic!("UringRuntime::new blocked in open(2) on a FIFO instead of failing with ENOTDIR");
    }
    opener.join().unwrap();
    assert_eq!(
        outcome.unwrap().unwrap_err(),
        ("open data directory", Some(libc::ENOTDIR))
    );
}

/// When the ring fails while a request for a name is in a slot, the slot is
/// leaked with its descriptor of the directory. The lock must not be: it is
/// free when the ring is gone, also while a handle is still alive.
#[test]
fn a_failed_drain_with_a_path_request_gives_the_lock_back() {
    let (rt, d) = runtime();
    let env = rt.env();
    let mut create = Box::pin(env.disk().create("never-submitted"));
    assert!(poll_once(create.as_mut()).is_pending());
    std::mem::forget(create);
    let kept = break_ring(rt.rt.ring.borrow().as_ref().unwrap());
    drop(rt);
    lock_wait(Duration::ZERO);
    assert_in_use(&d.0);
    drop(kept);
    lock_wait(LOCK_WAIT);
    drop(UringRuntime::new(&d.0).unwrap());
    drop(env);
}

/// What Linux calls success on these is a lock that no other machine sees.
#[test]
fn only_known_local_file_systems_are_accepted() {
    for fs in [
        "nfs",
        "nfs4",
        "cifs",
        "smb3",
        "9p",
        "ceph",
        "virtiofs",
        "fuse.sshfs",
        "ext3",
        "ext2",
        "ext",
        "",
    ] {
        let e = local_file_system(fs).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::Unsupported);
        assert!(e.to_string().contains(&format!("({fs})")), "{e}");
    }
    for fs in ["ext4", "xfs", "btrfs", "tmpfs", "overlay"] {
        local_file_system(fs).unwrap();
    }
    // The check is wired up, and comes before the lock.
    let e = UringRuntime::new(std::path::Path::new("/proc")).unwrap_err();
    assert_eq!(e.step, "data directory's file system");
    assert!(!e.io_uring);
    let text = e.to_string();
    assert!(
        text.contains("/proc: ") && text.contains("(proc)"),
        "{text}"
    );
}

#[test]
fn the_mount_table_names_the_file_system() {
    let fdinfo = "pos:\t0\nflags:\t02200000\nmnt_id:\t36\nino:\t2\n";
    assert_eq!(mount_id(fdinfo), Some("36"));
    assert_eq!(mount_id("pos:\t0\n"), None);
    // With and without optional fields; a 9p mount whose server is on ext4; a
    // path that looks like the separator; one that is not UTF-8.
    let mounts = b"3 1 0:5 / / rw - overlay overlay rw\n\
                  41 35 0:9 / /caf\xe9 rw - vfat /dev/sdb rw\n\
                  36 35 98:0 /a /m\\040t rw,noatime master:1 shared:2 - ext4 /dev/sda rw\n\
                  361 35 0:9 / /- rw - 9p ext4 rw\n\
                  40 35 0:9 / /broken rw";
    let known = |id| mounted_type(mounts, id);
    assert_eq!(known("3").as_deref(), Some("overlay"));
    assert_eq!(known("36").as_deref(), Some("ext4"));
    assert_eq!(known("361").as_deref(), Some("9p"));
    assert_eq!(known("40"), None);
    assert_eq!(known("4"), None);
}

/// Helper process: submits concurrent `O_DIRECT` writes alongside `io-wq`
/// operations (`allocate`, `fsync`, `rename`, `sync_dir`) and signals stdout
/// immediately so the parent can `SIGKILL` it while worker threads are active.
#[test]
#[ignore = "helper process of io-wq sigkill lock test"]
fn lock_iowq_storm_helper() {
    let dir = std::env::var_os("COLUMNITE_LOCK_CHILD").unwrap();
    let rt = UringRuntime::new(std::path::Path::new(&dir)).unwrap();
    let env = rt.env();
    rt.block_on(async move {
        let mut files = Vec::new();
        for i in 0..8 {
            let name = format!("seg-{i}.tmp");
            let f = env.disk().create(&name).await.unwrap();
            files.push((i, name, f));
        }
        for (i, name, f) in files {
            let e1 = env.clone();
            env.spawn(async move {
                let _ = e1.disk().allocate(f, 0, 512 * 1024).await;
                let mut buf = AlignedBuf::zeroed(512 * 1024);
                buf.fill(u8::try_from(0xA0 + i).unwrap());
                let _ = e1.disk().write_at(f, 0, buf).await;
                let _ = e1.disk().fsync(f).await;
            });
            let e2 = env.clone();
            let dst = format!("seg-{i}.wal");
            env.spawn(async move {
                let _ = e2.disk().rename(&name, &dst).await;
                let _ = e2.disk().sync_dir("").await;
            });
        }
        // Poll every spawned task once and flush all SQEs into the kernel / `io-wq`.
        yield_now().await;
        env.rt.ring.borrow_mut().as_mut().unwrap().poll().unwrap();
        std::io::stdout().write_all(b"R\n").unwrap();
        std::io::stdout().flush().unwrap();
        wait_to_be_killed(&env).await;
    })
    .unwrap();
}

/// Kills a child in the middle of writes and of requests that run on worker
/// threads (`allocate`, `fsync`, `rename`, `sync_dir`), and takes the lock as
/// soon as it is free. No name and no byte may change after that.
///
/// This checks the guarantee as a whole, not the registration in the ring:
/// the process seems to wait for its worker threads before it closes its
/// files. For that see `the_ring_holds_the_lock_without_the_descriptor` and
/// `the_lock_outlives_a_delayed_write`.
#[test]
fn a_process_killed_among_worker_requests_changes_nothing_later() {
    use std::io::BufRead as _;

    for _ in 0..5 {
        let d = TestDir::new();
        let probe_file = std::fs::File::open(&d.0).unwrap();
        let probe_fd = Fd::new(std::os::fd::IntoRawFd::into_raw_fd(probe_file));

        let mut child = Helper(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "uring::tests::lock_iowq_storm_helper",
                    "--ignored",
                    "--nocapture",
                ])
                .env("COLUMNITE_LOCK_CHILD", &d.0)
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut out = std::io::BufReader::new(child.0.stdout.take().unwrap());
        let mut line = String::new();
        while !line.starts_with('R') {
            line.clear();
            assert!(out.read_line(&mut line).unwrap() > 0, "storm helper failed");
        }

        child.0.kill().unwrap();
        let reaper = std::thread::spawn(move || child.0.wait().unwrap());

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            match probe_fd.try_lock() {
                Ok(()) => break,
                Err(e) if e.raw_os_error() == Some(libc::EWOULDBLOCK) => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "timed out waiting for killed storm helper lock"
                    );
                    std::thread::sleep(Duration::from_micros(100));
                }
                Err(e) => panic!("unexpected flock error: {e}"),
            }
        }

        let at_acquire = snapshot(&d.0);
        std::thread::sleep(Duration::from_millis(60));
        let after_settle = snapshot(&d.0);
        assert_eq!(
            at_acquire, after_settle,
            "file bytes or directory names changed AFTER flock became free!"
        );
        probe_fd.unlock().unwrap();
        reaper.join().unwrap();
    }
}

/// After a drain that failed, the lock comes back while the slots of the old
/// runtime are leaked. Nothing of the old runtime may change a file then.
#[test]
fn after_a_failed_drain_old_handles_change_nothing() {
    for through_ring in [true, false] {
        let (rt, dir) = runtime();
        rt.rt.ring_ftruncate.set(through_ring);
        let env = rt.env();
        let e2 = env.clone();
        let f = rt
            .block_on(async move { e2.disk().create("f").await.unwrap() })
            .unwrap();
        let d = env.disk();
        let mut ones = AlignedBuf::zeroed(256 * ALIGN);
        ones.fill(1);
        // One request in the kernel, one only queued, one before its first poll.
        let mut write = Box::pin(d.write_at(f, 0, ones));
        assert!(poll_once(write.as_mut()).is_pending());
        rt.rt
            .ring
            .borrow_mut()
            .as_mut()
            .unwrap()
            .enter(0, None)
            .unwrap();
        let mut create = Box::pin(d.create("queued"));
        assert!(poll_once(create.as_mut()).is_pending());
        let mut late = Box::pin(d.set_len(f, 0));
        let kept = break_ring(rt.rt.ring.borrow().as_ref().unwrap());
        drop(rt);
        lock_wait(Duration::ZERO);
        assert_in_use(&dir.0);
        drop(kept);
        lock_wait(LOCK_WAIT);
        let next = UringRuntime::new(&dir.0).unwrap();
        let before = snapshot(&dir.0);
        assert_eq!(before.len(), 1, "the queued create ran");
        // The exit of the ring may cancel the write, but not leave it running.
        assert!(matches!(poll_once(late.as_mut()), Poll::Ready(Err(_))));
        assert!(matches!(
            poll_once(write.as_mut()),
            Poll::Ready((Err(_), _))
        ));
        assert!(matches!(poll_once(create.as_mut()), Poll::Ready(Err(_))));
        assert!(matches!(
            poll_once(pin!(d.remove("f"))),
            Poll::Ready(Err(_))
        ));
        std::thread::sleep(Duration::from_millis(20));
        assert!(snapshot(&dir.0) == before, "the directory changed");
        drop(next);
    }
}

/// The lock is on the directory that the runtime uses, whatever happens to
/// the path.
#[test]
fn the_lock_follows_the_directory_not_the_path() {
    let base = TestDir::new();
    let (path, moved) = (base.0.join("data"), base.0.join("moved"));
    std::fs::create_dir(&path).unwrap();
    let rt = UringRuntime::new(&path).unwrap();
    std::fs::rename(&path, &moved).unwrap();
    std::fs::create_dir(&path).unwrap();
    lock_wait(Duration::ZERO);
    let other = UringRuntime::new(&path).map_err(|e| e.to_string()).unwrap();
    assert_in_use(&moved);
    drop(rt);
    drop(UringRuntime::new(&moved).unwrap());
    assert_in_use(&path);
    drop(other);
}

/// Links and other mounts below the data directory are refused, wherever they
/// are in a path (P1-A24).
/// Each flag is needed: without `BENEATH` an absolute link target, without
/// `NO_MAGICLINKS` a `/proc` link would be followed, and the test below sets
/// up neither (review 4A).
#[test]
fn every_resolve_flag_is_set() {
    for flag in [
        libc::RESOLVE_BENEATH,
        libc::RESOLVE_NO_SYMLINKS,
        libc::RESOLVE_NO_MAGICLINKS,
        libc::RESOLVE_NO_XDEV,
    ] {
        assert_eq!(super::disk::RESOLVE & flag, flag, "{flag:#x}");
    }
}

#[test]
fn links_and_mounts_are_not_followed() {
    use std::os::unix::fs::symlink;
    let refused = |e: SysError| assert_eq!(e, SysError::Foreign);
    let outside = TestDir::new();
    std::fs::write(outside.0.join("file"), "kept").unwrap();
    let (rt, dir) = runtime();
    symlink(&outside.0, dir.0.join("wal")).unwrap();
    symlink(outside.0.join("file"), dir.0.join("link")).unwrap();
    std::fs::create_dir(dir.0.join("real")).unwrap();
    symlink("real", dir.0.join("inside")).unwrap();
    let env = rt.env();
    rt.block_on(async move {
        let d = env.disk();
        for path in ["wal/file", "link", "inside/x"] {
            refused(d.open(path).await.unwrap_err());
        }
        for path in ["wal/new", "inside/new"] {
            refused(d.create(path).await.unwrap_err());
            refused(d.create_dir(path).await.unwrap_err());
        }
        for path in ["wal", "inside"] {
            refused(d.list(path).await.unwrap_err());
            refused(d.sync_dir(path).await.unwrap_err());
        }
        // The last part of a path may name a link, but never follows it.
        assert_eq!(d.create("link").await, Err(SysError::AlreadyExists));
        assert_eq!(d.create_dir("inside").await, Err(SysError::AlreadyExists));
        refused(d.remove("wal/file").await.unwrap_err());
        let file = d.create("real/a").await.unwrap();
        d.close(file).await.unwrap();
        refused(d.rename("real/a", "wal/a").await.unwrap_err());
        refused(d.rename("wal/file", "real/b").await.unwrap_err());
        d.rename("real/a", "link").await.unwrap();
        d.remove("link").await.unwrap();
        d.remove("inside").await.unwrap();
        assert_eq!(d.list("").await.unwrap(), ["real", "wal"]);
    })
    .unwrap();
    drop(rt);
    let names = std::fs::read_dir(&outside.0).unwrap().count();
    assert_eq!(names, 1);
    let kept = std::fs::read(outside.0.join("file")).unwrap();
    assert_eq!(kept, b"kept");

    // Every Linux has a mount below its root. Nothing is changed there. The
    // root must be on one of the file systems that the backend accepts.
    let rt = UringRuntime::new("/".as_ref()).unwrap_or_else(|e| panic!("{e}"));
    let env = rt.env();
    rt.block_on(async move {
        refused(env.disk().list("proc").await.unwrap_err());
        refused(env.disk().open("proc/version").await.unwrap_err());
    })
    .unwrap();
}

#[test]
fn forgotten_operations_and_swapped_links() {
    use std::os::unix::fs::symlink;
    use std::sync::atomic::AtomicBool;

    assert_eq!(std::mem::size_of::<libc::statx>(), 256);
    let outside = TestDir::new();
    let untouched = vec![("sentinel".into(), b"untouched".to_vec())];
    std::fs::write(outside.0.join("sentinel"), b"untouched").unwrap();
    let (rt, dir) = runtime();
    let env = rt.env();

    // 1. Rename onto a symlink to an outside directory replaces the symlink.
    symlink(&outside.0, dir.0.join("dir_link")).unwrap();
    let e1 = env.clone();
    rt.block_on(async move {
        let d = e1.disk();
        let f = d.create("src_file").await.unwrap();
        d.close(f).await.unwrap();
        d.rename("src_file", "dir_link").await.unwrap();
    })
    .unwrap();
    assert!(!dir.0.join("dir_link").is_symlink() && dir.0.join("dir_link").is_file());
    assert_eq!(snapshot(&outside.0), untouched);

    // 2. Concurrent thread swapping `wal` between a directory and a symlink.
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let (stop_bg, wal_path, out_path) = (stop.clone(), dir.0.join("wal"), outside.0.clone());
    let swapper = std::thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            let _ = std::fs::remove_dir_all(&wal_path);
            let _ = std::fs::remove_file(&wal_path);
            let _ = symlink(&out_path, &wal_path);
            std::thread::yield_now();
            let _ = std::fs::remove_file(&wal_path);
            let _ = std::fs::create_dir(&wal_path);
            std::thread::yield_now();
        }
    });
    let e2 = env.clone();
    let saw_foreign = rt
        .block_on(async move {
            let (d, mut hits) = (e2.disk(), 0u32);
            // Until the swapper was caught at least once: one pass of 80 misses
            // it now and then (review 5B's CI run).
            for i in 0..2000 {
                if i >= 80 && hits > 0 {
                    break;
                }
                let (tmp, dst) = (format!("wal/{i}.tmp"), format!("wal/{i}.wal"));
                match d.create(&tmp).await {
                    Ok(f) => {
                        let _ = d.write_at(f, 0, AlignedBuf::zeroed(ALIGN)).await.0;
                        let _ = d.fsync(f).await;
                        let _ = d.close(f).await;
                        hits += u32::from(d.rename(&tmp, &dst).await == Err(SysError::Foreign));
                        let _ = d.remove(&dst).await;
                    }
                    Err(SysError::Foreign) => hits += 1,
                    Err(_) => {}
                }
                hits += u32::from(d.list("wal").await == Err(SysError::Foreign));
            }
            hits
        })
        .unwrap();
    stop.store(true, Ordering::Relaxed);
    swapper.join().unwrap();
    assert!(saw_foreign > 0 && snapshot(&outside.0) == untouched);

    // 3. Forgotten (`mem::forget`) disk write and fsync drain before unlock.
    let _ = std::fs::remove_file(dir.0.join("wal"));
    let _ = std::fs::remove_dir_all(dir.0.join("wal"));
    let e3 = env.clone();
    let f = rt
        .block_on(async move { e3.disk().create("forgotten.dat").await.unwrap() })
        .unwrap();
    let mut payload = AlignedBuf::zeroed(64 * ALIGN);
    payload.fill(0xEE);
    let mut w_fut = Box::pin(env.disk().write_at(f, 0, payload));
    assert!(poll_once(w_fut.as_mut()).is_pending());
    let mut s_fut = Box::pin(env.disk().fsync(f));
    assert!(poll_once(s_fut.as_mut()).is_pending());
    rt.rt
        .ring
        .borrow_mut()
        .as_mut()
        .unwrap()
        .enter(0, None)
        .unwrap();
    std::mem::forget((w_fut, s_fut));
    drop(rt);

    lock_wait(Duration::ZERO);
    let next = UringRuntime::new(&dir.0).expect("lock must be free after clean drain");
    let at_lock = snapshot(&dir.0);
    std::thread::sleep(Duration::from_millis(30));
    assert_eq!(snapshot(&dir.0), at_lock);
    drop((next, env));
}

#[test]
fn broken_links_and_dropped_operations_in_a_directory() {
    use std::os::unix::fs::symlink;

    let before_fds = open_fds();
    let (rt, dir) = runtime();
    let env = rt.env();

    // 1. Broken symlinks (both relative inside `data_dir` and absolute, whose
    // targets do not exist) must still fail with `SysError::Foreign` (`ELOOP`
    // from `RESOLVE_NO_SYMLINKS`), never `NotFound`.
    symlink("missing-inside-wal", dir.0.join("broken_wal")).unwrap();
    symlink("missing-inside-manifest", dir.0.join("MANIFEST.b")).unwrap();
    symlink(dir.0.join("missing-abs-manifest"), dir.0.join("MANIFEST.a")).unwrap();
    let e1 = env.clone();
    rt.block_on(async move {
        let d = e1.disk();
        assert_eq!(d.open("MANIFEST.a").await, Err(SysError::Foreign));
        assert_eq!(d.open("MANIFEST.b").await, Err(SysError::Foreign));
        assert_eq!(d.list("broken_wal").await, Err(SysError::Foreign));
        assert_eq!(d.sync_dir("broken_wal").await, Err(SysError::Foreign));
        assert_eq!(d.create("broken_wal/1.wal").await, Err(SysError::Foreign));
        assert_eq!(d.create_dir("broken_wal/sub").await, Err(SysError::Foreign));
        assert_eq!(d.remove("broken_wal/1.wal").await, Err(SysError::Foreign));
        let real = d.create("real_src").await.unwrap();
        d.close(real).await.unwrap();
        assert_eq!(
            d.rename("real_src", "broken_wal/1.wal").await,
            Err(SysError::Foreign)
        );
        assert_eq!(
            d.rename("broken_wal/1.wal", "real_dst").await,
            Err(SysError::Foreign)
        );
        d.remove("real_src").await.unwrap();
        d.remove("MANIFEST.a").await.unwrap();
        d.remove("MANIFEST.b").await.unwrap();
        d.remove("broken_wal").await.unwrap();
    })
    .unwrap();

    // 2. Dropping multi-request futures (`create_dir`, `remove`, `rename` inside a
    // subdirectory) after polling once (before the final mutating SQE is submitted)
    // must be a complete filesystem no-op and leak zero descriptors.
    let e2 = env.clone();
    rt.block_on(async move {
        let d = e2.disk();
        d.create_dir("sub").await.unwrap();
        let f = d.create("sub/keep").await.unwrap();
        let (n, _) = d
            .write_at(f, 0, AlignedBuf::from_slice(&[0x5A; ALIGN]))
            .await;
        assert_eq!(n, Ok(ALIGN));
        d.close(f).await.unwrap();
    })
    .unwrap();

    let sub_path = dir.0.join("sub");
    let before_sub = snapshot(&sub_path);
    {
        let d = env.disk();
        let mut mkdir_fut = pin!(d.create_dir("sub/new_dir"));
        assert!(poll_once(mkdir_fut.as_mut()).is_pending());
        let mut rm_fut = pin!(d.remove("sub/keep"));
        assert!(poll_once(rm_fut.as_mut()).is_pending());
        let mut mv_fut = pin!(d.rename("sub/keep", "sub/moved"));
        assert!(poll_once(mv_fut.as_mut()).is_pending());
        // All three futures drop here while `directory_of("sub")` is in flight.
    }
    let e3 = env.clone();
    rt.block_on(async move {
        e3.sleep(Duration::from_millis(15)).await;
    })
    .unwrap();
    assert_eq!(
        snapshot(&sub_path),
        before_sub,
        "dropped multi-step path operation mutated the subdirectory"
    );

    drop((rt, env, dir));
    assert_eq!(
        open_fds(),
        before_fds,
        "descriptors leaked by dropped multi-step path operations"
    );
}
