// SPDX-License-Identifier: AGPL-3.0-only

//! In-memory network for the simulator.
//!
//! Streams deliver bytes in order but in randomly sized pieces (short reads
//! and writes chosen by the scheduling stream), so protocol code must handle
//! arbitrary framing. Network faults (latency, resets, partitions) arrive
//! with the protocol layer in Phase 2.

#![allow(clippy::unused_async_trait_impl)] // trait methods that complete synchronously

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::future::poll_fn;
use std::rc::Rc;
use std::task::{Poll, Waker};

use super::runtime::{Core, Tag};
use crate::env::{Busy, Listener, Net, Stream, check_read_buf};
use crate::error::{Result, SysError};
use crate::rng::Rng;

#[derive(Default)]
struct Pipe {
    buf: VecDeque<u8>,
    /// Writer side closed: the reader sees end of stream after draining.
    closed: bool,
    /// Reader side dropped: writes fail with a reset.
    reader_gone: bool,
    reader: Option<Waker>,
}

/// One end of a simulated TCP connection.
pub struct SimStream {
    core: Rc<Core>,
    rx: Rc<RefCell<Pipe>>,
    tx: Rc<RefCell<Pipe>>,
    reading: Cell<bool>,
}

impl Drop for SimStream {
    fn drop(&mut self) {
        let w = {
            let mut tx = self.tx.borrow_mut();
            tx.closed = true;
            tx.reader.take()
        };
        self.rx.borrow_mut().reader_gone = true;
        if let Some(w) = w {
            w.wake();
        }
    }
}

impl Stream for SimStream {
    async fn read(&self, mut buf: Vec<u8>) -> (Result<usize>, Vec<u8>) {
        if let Err(e) = check_read_buf(&buf) {
            return (Err(e), buf);
        }
        let _busy = match Busy::claim(&self.reading, "concurrent reads on one stream") {
            Ok(b) => b,
            Err(e) => return (Err(e), buf),
        };
        let r = poll_fn(|cx| {
            let mut rx = self.rx.borrow_mut();
            if rx.buf.is_empty() {
                if rx.closed {
                    return Poll::Ready(0);
                }
                rx.reader = Some(cx.waker().clone());
                return Poll::Pending;
            }
            let max = rx.buf.len().min(buf.len()) as u64;
            #[allow(clippy::cast_possible_truncation)]
            let n = (1 + self.core.workload.below(max)) as usize;
            for (dst, src) in buf.iter_mut().zip(rx.buf.drain(..n)) {
                *dst = src;
            }
            Poll::Ready(n)
        })
        .await;
        self.core.trace.record(Tag::Net, 1, r as u64);
        (Ok(r), buf)
    }

    async fn write(&self, buf: Vec<u8>) -> (Result<usize>, Vec<u8>) {
        let waker = {
            let mut tx = self.tx.borrow_mut();
            if tx.reader_gone || tx.closed {
                return (Err(SysError::ConnectionReset), buf);
            }
            if buf.is_empty() {
                return (Ok(0), buf);
            }
            #[allow(clippy::cast_possible_truncation)]
            let n = (1 + self.core.workload.below(buf.len() as u64)) as usize;
            tx.buf.extend(&buf[..n]);
            self.core.trace.record(Tag::Net, 2, n as u64);
            (tx.reader.take(), n)
        };
        if let Some(w) = waker.0 {
            w.wake();
        }
        (Ok(waker.1), buf)
    }
}

#[derive(Default)]
struct Backlog {
    queue: VecDeque<SimStream>,
    waker: Option<Waker>,
}

/// A simulated listening socket. Dropping it unbinds the address.
pub struct SimListener {
    addr: String,
    backlog: Rc<RefCell<Backlog>>,
    net: Rc<RefCell<NetState>>,
}

impl Drop for SimListener {
    fn drop(&mut self) {
        self.net.borrow_mut().listeners.remove(&self.addr);
    }
}

impl Listener for SimListener {
    type Stream = SimStream;

    async fn accept(&self) -> Result<SimStream> {
        poll_fn(|cx| {
            let mut b = self.backlog.borrow_mut();
            if let Some(s) = b.queue.pop_front() {
                Poll::Ready(Ok(s))
            } else {
                b.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        })
        .await
    }

    fn local_addr(&self) -> String {
        self.addr.clone()
    }
}

#[derive(Default)]
struct NetState {
    listeners: BTreeMap<String, Rc<RefCell<Backlog>>>,
    next_port: u16,
}

/// The simulated network. Cloning shares it.
#[derive(Clone)]
pub struct SimNet {
    core: Rc<Core>,
    st: Rc<RefCell<NetState>>,
}

impl SimNet {
    pub(crate) fn new(core: Rc<Core>) -> Self {
        Self {
            core,
            st: Rc::new(RefCell::new(NetState {
                listeners: BTreeMap::new(),
                next_port: 40_000,
            })),
        }
    }

    /// Forgets all listeners, as a process crash does.
    pub(crate) fn crash(&self) {
        self.st.borrow_mut().listeners.clear();
    }
}

impl Net for SimNet {
    type Listener = SimListener;
    type Stream = SimStream;

    async fn listen(&self, addr: &str) -> Result<SimListener> {
        let mut st = self.st.borrow_mut();
        let addr = match addr.strip_suffix(":0") {
            Some(host) => {
                st.next_port = st.next_port.wrapping_add(1);
                format!("{host}:{}", st.next_port)
            }
            None => addr.to_owned(),
        };
        if st.listeners.contains_key(&addr) {
            return Err(SysError::AddressInUse);
        }
        let backlog = Rc::new(RefCell::new(Backlog::default()));
        st.listeners.insert(addr.clone(), Rc::clone(&backlog));
        Ok(SimListener {
            addr,
            backlog,
            net: Rc::clone(&self.st),
        })
    }

    async fn connect(&self, addr: &str) -> Result<SimStream> {
        let backlog = self
            .st
            .borrow()
            .listeners
            .get(addr)
            .cloned()
            .ok_or(SysError::ConnectionRefused)?;
        let a = Rc::new(RefCell::new(Pipe::default()));
        let b = Rc::new(RefCell::new(Pipe::default()));
        let server = SimStream {
            core: Rc::clone(&self.core),
            rx: Rc::clone(&a),
            tx: Rc::clone(&b),
            reading: Cell::new(false),
        };
        let client = SimStream {
            core: Rc::clone(&self.core),
            rx: b,
            tx: a,
            reading: Cell::new(false),
        };
        let w = {
            let mut bl = backlog.borrow_mut();
            bl.queue.push_back(server);
            bl.waker.take()
        };
        if let Some(w) = w {
            w.wake();
        }
        self.core.trace.record(Tag::Net, 3, 0);
        Ok(client)
    }
}
