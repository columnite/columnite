// SPDX-License-Identifier: AGPL-3.0-only

//! [`Net`] on `io_uring`: TCP accept, connect, send and receive.
//!
//! Socket creation (`socket`, `bind`, `listen`, `setsockopt`) is
//! synchronous: it happens once per listener or connection, and the ring
//! opcodes for bind and listen need Linux 6.11 (recorded in D6). Every
//! transfer goes through the ring.

#![allow(clippy::unused_async_trait_impl)] // listen completes synchronously

use std::net::SocketAddr;
use std::os::fd::IntoRawFd;
use std::rc::Rc;

use io_uring::{opcode, squeue, types};

use super::fd::Fd;
use super::ring::{Abandon, Owned, StreamState};
use super::{MAX_IO, Runtime, errno, io_error};
use crate::env::{Busy, Listener, Net, Stream, check_read_buf};
use crate::error::{Result, SysError};

/// A socket address in kernel layout, held in a one-element `Vec` while
/// `connect` is in flight.
pub(crate) enum SockAddr {
    V4(libc::sockaddr_in),
    V6(libc::sockaddr_in6),
}

impl SockAddr {
    #[allow(clippy::cast_possible_truncation)] // AF_INET and AF_INET6 fit sa_family_t
    pub(super) fn new(addr: SocketAddr) -> Self {
        match addr {
            SocketAddr::V4(a) => Self::V4(libc::sockaddr_in {
                sin_family: libc::AF_INET as libc::sa_family_t,
                sin_port: a.port().to_be(),
                sin_addr: libc::in_addr {
                    s_addr: u32::from_ne_bytes(a.ip().octets()),
                },
                sin_zero: [0; 8],
            }),
            SocketAddr::V6(a) => Self::V6(libc::sockaddr_in6 {
                sin6_family: libc::AF_INET6 as libc::sa_family_t,
                sin6_port: a.port().to_be(),
                sin6_flowinfo: a.flowinfo(),
                sin6_addr: libc::in6_addr {
                    s6_addr: a.ip().octets(),
                },
                sin6_scope_id: a.scope_id(),
            }),
        }
    }

    fn domain(&self) -> i32 {
        match self {
            Self::V4(_) => libc::AF_INET,
            Self::V6(_) => libc::AF_INET6,
        }
    }

    pub(super) fn as_ptr(&self) -> *const libc::sockaddr {
        match self {
            Self::V4(a) => (&raw const *a).cast(),
            Self::V6(a) => (&raw const *a).cast(),
        }
    }

    #[allow(clippy::cast_possible_truncation)] // struct sizes fit socklen_t
    fn len(&self) -> libc::socklen_t {
        match self {
            Self::V4(_) => size_of::<libc::sockaddr_in>() as libc::socklen_t,
            Self::V6(_) => size_of::<libc::sockaddr_in6>() as libc::socklen_t,
        }
    }
}

fn parse(addr: &str) -> Result<SocketAddr> {
    addr.parse()
        .map_err(|_| SysError::InvalidInput("expected an IP socket address such as 127.0.0.1:5432"))
}

/// Disables Nagle's algorithm: Columnite writes whole protocol messages, so
/// delaying small segments only adds latency.
#[allow(clippy::cast_possible_truncation)] // size_of::<c_int>() fits socklen_t
fn set_nodelay(fd: &Fd) {
    let one: libc::c_int = 1;
    // SAFETY: `one` is a valid c_int for the duration of the call and the
    // length matches its size. Failure only affects latency, so it is
    // ignored.
    unsafe {
        libc::setsockopt(
            fd.raw(),
            libc::IPPROTO_TCP,
            libc::TCP_NODELAY,
            (&raw const one).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
}

/// Runs a socket operation; dropping its future cancels it.
///
/// # Safety
/// As [`Runtime::submit`].
async unsafe fn run(
    rt: &Rc<Runtime>,
    entry: squeue::Entry,
    owned: Owned,
    fd: Rc<Fd>,
    on_abandon: Abandon,
) -> (Result<u32>, Owned) {
    // SAFETY: forwarded from the caller's contract.
    unsafe { rt.run(entry, owned, [Some(fd), None], on_abandon, true) }.await
}

/// TCP networking through the ring.
#[derive(Clone)]
pub struct UringNet {
    rt: Rc<Runtime>,
}

impl std::fmt::Debug for UringNet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UringNet").finish_non_exhaustive()
    }
}

impl UringNet {
    pub(crate) fn new(rt: Rc<Runtime>) -> Self {
        Self { rt }
    }

    fn stream(&self, fd: Rc<Fd>) -> UringStream {
        set_nodelay(&fd);
        UringStream {
            rt: Rc::clone(&self.rt),
            fd,
            state: Rc::default(),
        }
    }
}

impl Net for UringNet {
    type Listener = UringListener;
    type Stream = UringStream;

    /// Binds and listens with the standard library's settings
    /// (`SO_REUSEADDR`, backlog 128).
    async fn listen(&self, addr: &str) -> Result<UringListener> {
        let addr = parse(addr)?;
        let listener = std::net::TcpListener::bind(addr).map_err(|e| io_error(&e))?;
        let local = listener.local_addr().map_err(|e| io_error(&e))?;
        Ok(UringListener {
            net: self.clone(),
            fd: Rc::new(Fd::new(listener.into_raw_fd())),
            addr: local.to_string(),
        })
    }

    async fn connect(&self, addr: &str) -> Result<UringStream> {
        let addr = vec![SockAddr::new(parse(addr)?)];
        // SAFETY: socket(2) with a valid domain and constant type and
        // protocol; the result is checked below.
        let raw =
            unsafe { libc::socket(addr[0].domain(), libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
        if raw < 0 {
            return Err(io_error(&std::io::Error::last_os_error()));
        }
        let fd = Rc::new(Fd::new(raw));
        let entry = opcode::Connect::new(types::Fd(raw), addr[0].as_ptr(), addr[0].len()).build();
        // SAFETY: the entry points into the address `Vec` it owns (through a
        // shared reference into the `Vec`'s heap; the kernel only reads it,
        // and nothing writes it before it is freed); the slot holds the
        // socket. Moving a `Vec` keeps its heap address and does not retag
        // it (see `Owned`).
        let (res, _) = unsafe {
            run(
                &self.rt,
                entry,
                Owned::Addr(addr),
                Rc::clone(&fd),
                Abandon::Free,
            )
        }
        .await;
        res?;
        Ok(self.stream(fd))
    }
}

/// A listening TCP socket.
#[derive(Debug)]
pub struct UringListener {
    net: UringNet,
    fd: Rc<Fd>,
    addr: String,
}

impl Listener for UringListener {
    type Stream = UringStream;

    async fn accept(&self) -> Result<UringStream> {
        let entry = opcode::Accept::new(
            types::Fd(self.fd.raw()),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
        .flags(libc::SOCK_CLOEXEC)
        .build();
        // SAFETY: the entry holds no pointers (the peer address is not
        // requested); the slot holds the listening socket. A late accept
        // has its descriptor closed.
        let (res, _) = unsafe {
            run(
                &self.net.rt,
                entry,
                Owned::None,
                Rc::clone(&self.fd),
                Abandon::CloseResult,
            )
        }
        .await;
        Ok(self.net.stream(Rc::new(Fd::new(res?.cast_signed()))))
    }

    fn local_addr(&self) -> String {
        self.addr.clone()
    }
}

/// A connected TCP stream.
///
/// One read and one write may be in progress at a time; a second
/// concurrent read (or write) fails with [`SysError::InvalidInput`], as on
/// the simulator. Dropping a pending read is safe: bytes the cancelled
/// receive got anyway are returned by the next read. Dropping a pending
/// write poisons the stream, because how much was sent is unknown.
pub struct UringStream {
    rt: Rc<Runtime>,
    fd: Rc<Fd>,
    state: Rc<StreamState>,
}

impl std::fmt::Debug for UringStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UringStream")
            .field("fd", &self.fd.raw())
            .field("poisoned", &self.state.poisoned.get())
            .finish_non_exhaustive()
    }
}

impl UringStream {
    /// Waits until an abandoned receive has completed. This is the only
    /// waiter: reads are exclusive.
    async fn settle(&self) {
        std::future::poll_fn(|cx| {
            if self.state.abandoned_read.get() {
                self.state.waiter.set(Some(cx.waker().clone()));
                std::task::Poll::Pending
            } else {
                std::task::Poll::Ready(())
            }
        })
        .await;
    }

    /// Serves what an abandoned receive got, if anything.
    fn salvaged(&self, buf: &mut [u8]) -> Option<Result<usize>> {
        let mut salvage = self.state.salvage.borrow_mut();
        match salvage.take()? {
            Ok(mut bytes) => {
                let n = bytes.len().min(buf.len());
                buf[..n].copy_from_slice(&bytes[..n]);
                if n < bytes.len() {
                    bytes.drain(..n);
                    *salvage = Some(Ok(bytes));
                }
                Some(Ok(n))
            }
            Err(code) => Some(Err(errno(code))),
        }
    }
}

impl Stream for UringStream {
    async fn read(&self, mut buf: Vec<u8>) -> (Result<usize>, Vec<u8>) {
        if let Err(e) = check_read_buf(&buf) {
            return (Err(e), buf);
        }
        let _busy = match Busy::claim(&self.state.reading, "concurrent reads on one stream") {
            Ok(b) => b,
            Err(e) => return (Err(e), buf),
        };
        self.settle().await;
        if let Some(r) = self.salvaged(&mut buf) {
            return (r, buf);
        }
        #[allow(clippy::cast_possible_truncation)] // bounded by MAX_IO
        let len = buf.len().min(MAX_IO) as u32;
        let entry = opcode::Recv::new(types::Fd(self.fd.raw()), buf.as_mut_ptr(), len).build();
        // SAFETY: the entry points into the vector's heap buffer, owned by
        // the operation until completion; the slot holds the socket.
        let (res, owned) = unsafe {
            run(
                &self.rt,
                entry,
                Owned::Bytes(buf),
                Rc::clone(&self.fd),
                Abandon::Read(Rc::clone(&self.state)),
            )
        }
        .await;
        (res.map(|n| n as usize), owned.into_bytes())
    }

    async fn write(&self, buf: Vec<u8>) -> (Result<usize>, Vec<u8>) {
        if self.state.poisoned.get() {
            return (Err(SysError::Poisoned), buf);
        }
        let _busy = match Busy::claim(&self.state.writing, "concurrent writes on one stream") {
            Ok(b) => b,
            Err(e) => return (Err(e), buf),
        };
        #[allow(clippy::cast_possible_truncation)] // bounded by MAX_IO
        let len = buf.len().min(MAX_IO) as u32;
        let entry = opcode::Send::new(types::Fd(self.fd.raw()), buf.as_ptr(), len)
            .flags(libc::MSG_NOSIGNAL)
            .build();
        // SAFETY: the entry points into the vector's heap buffer, owned by
        // the operation until completion; the slot holds the socket.
        let (res, owned) = unsafe {
            run(
                &self.rt,
                entry,
                Owned::Bytes(buf),
                Rc::clone(&self.fd),
                Abandon::Write(Rc::clone(&self.state)),
            )
        }
        .await;
        (res.map(|n| n as usize), owned.into_bytes())
    }
}
