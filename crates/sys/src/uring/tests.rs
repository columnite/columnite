// SPDX-License-Identifier: AGPL-3.0-only

//! Tests run on Linux only. They fail, never skip, when `io_uring` is
//! unavailable (decision D6). `KARS_TEST_DIR` selects a directory on a file
//! system with `O_DIRECT` support (inside Docker: a named volume).

#![allow(clippy::many_single_char_names)]

use std::future::Future;
use std::io::Write as _;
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
        let base = std::env::var_os("KARS_TEST_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
        let dir = base.join(format!(
            "kars-uring-{}-{}",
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
    let missing = std::env::temp_dir().join("kars-definitely-missing-dir");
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
    FAIL_STEP.with(|f| f.set(Some("getrandom")));
    let e = UringRuntime::new(&d.0).unwrap_err();
    FAIL_STEP.with(|f| f.set(None));
    assert!(!e.io_uring);
    assert!(require(false).is_err());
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
    // The ring descriptor is gone too; `env` keeps the data directory open.
    assert_eq!(open_fds(), before - 1, "shutdown closes it");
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
