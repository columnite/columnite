// SPDX-License-Identifier: AGPL-3.0-only

//! The interfaces through which the engine sees the outside world.
//!
//! Everything that touches the operating system — files, sockets, time,
//! randomness, task spawning — goes through these traits (rule M2). The
//! engine is generic over [`Env`] (`Engine<E: Env>`), so calls are statically
//! dispatched (rule C10) and the same code runs on the `sim` and `uring`
//! backends.
//!
//! Futures returned here are deliberately not `Send`: a connection task stays
//! on the worker that accepted it (decision D3). The `async_fn_in_trait` lint
//! that warns about missing `Send` bounds is therefore allowed.
//!
//! # Must-complete operations
//! [`Disk::write_at`], [`Disk::fsync`] and [`Disk::sync_dir`] must be awaited
//! to completion. Dropping one in flight lets the I/O land later, possibly
//! after a newer write to the same range; the simulator panics when this
//! happens.

#![allow(async_fn_in_trait)]

use std::future::Future;
use std::time::Duration;

use crate::buf::AlignedBuf;
use crate::error::Result;
use crate::rng::Rng;
use crate::task::JoinHandle;
use crate::time::Instant;

/// Handle of an open file. Only valid on the [`Disk`] that issued it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FileId(pub(crate) u32);

/// File system access with direct-I/O semantics.
///
/// Paths are relative to the data directory and use `/` as separator. Reads
/// and writes take owned, [`crate::buf::ALIGN`]-aligned buffers; offsets and
/// lengths must be multiples of [`crate::buf::ALIGN`], otherwise the call
/// fails with [`crate::SysError::InvalidInput`] (as `O_DIRECT` fails with
/// `EINVAL`).
///
/// Durability follows Linux: data is durable after [`Disk::fsync`] on the
/// file; a file's *name* (creation, removal, rename) is durable after
/// [`Disk::sync_dir`] on its directory.
pub trait Disk {
    /// Creates a directory. Its parent must exist.
    async fn create_dir(&self, path: &str) -> Result<()>;
    /// Creates a new empty file and opens it. Fails if it exists.
    async fn create(&self, path: &str) -> Result<FileId>;
    /// Opens an existing file for reading and writing.
    async fn open(&self, path: &str) -> Result<FileId>;
    /// Closes a handle. Pending writes are unaffected (they are not synced).
    async fn close(&self, file: FileId) -> Result<()>;
    /// Reads up to `buf.len()` bytes at `offset`. Returns the bytes read,
    /// which is less than requested at end of file (and may be less for
    /// other reasons); the buffer is always returned.
    async fn read_at(
        &self,
        file: FileId,
        offset: u64,
        buf: AlignedBuf,
    ) -> (Result<usize>, AlignedBuf);
    /// Writes `buf.len()` bytes at `offset`. May write fewer (a short
    /// write); callers retry the rest. Must complete.
    async fn write_at(
        &self,
        file: FileId,
        offset: u64,
        buf: AlignedBuf,
    ) -> (Result<usize>, AlignedBuf);
    /// Makes the file's completed writes and size durable. Must complete.
    async fn fsync(&self, file: FileId) -> Result<()>;
    /// Sets the file length; new bytes read as zero.
    async fn set_len(&self, file: FileId, len: u64) -> Result<()>;
    /// Reserves space for `[offset, offset+len)` and extends the file if
    /// needed (like `fallocate` without `KEEP_SIZE`).
    async fn allocate(&self, file: FileId, offset: u64, len: u64) -> Result<()>;
    /// Current file length.
    async fn len(&self, file: FileId) -> Result<u64>;
    /// Removes a file name.
    async fn remove(&self, path: &str) -> Result<()>;
    /// Atomically renames `from` to `to`, replacing `to` if it exists.
    async fn rename(&self, from: &str, to: &str) -> Result<()>;
    /// Lists the entry names in a directory, sorted.
    async fn list(&self, dir: &str) -> Result<Vec<String>>;
    /// Makes the directory's entries (creations, removals, renames)
    /// durable. Must complete.
    async fn sync_dir(&self, dir: &str) -> Result<()>;
}

/// A listening socket.
pub trait Listener {
    /// The connection type it yields.
    type Stream: Stream;
    /// Waits for the next connection.
    async fn accept(&self) -> Result<Self::Stream>;
    /// The bound address (useful after binding port 0).
    fn local_addr(&self) -> String;
}

/// A connected byte stream.
pub trait Stream {
    /// Reads up to `buf.len()` bytes into `buf`; `Ok(0)` means end of stream.
    async fn read(&self, buf: Vec<u8>) -> (Result<usize>, Vec<u8>);
    /// Writes some prefix of `buf`, returning how many bytes were written.
    async fn write(&self, buf: Vec<u8>) -> (Result<usize>, Vec<u8>);

    /// Writes all of `data`.
    ///
    /// # Errors
    /// The first write error; [`crate::SysError::ConnectionReset`] if the
    /// peer stops accepting bytes (a write of zero).
    async fn write_all(&self, data: &[u8]) -> Result<()> {
        let mut off = 0;
        let mut buf = Vec::with_capacity(data.len());
        while off < data.len() {
            buf.clear();
            buf.extend_from_slice(&data[off..]);
            let (r, b) = self.write(buf).await;
            buf = b;
            match r? {
                0 => return Err(crate::SysError::ConnectionReset),
                n => off += n,
            }
        }
        Ok(())
    }
}

/// Network access.
pub trait Net {
    /// Listener type.
    type Listener: Listener<Stream = Self::Stream>;
    /// Stream type.
    type Stream: Stream;
    /// Binds a TCP listener to `addr` (`host:port`; port 0 picks one).
    async fn listen(&self, addr: &str) -> Result<Self::Listener>;
    /// Connects to `addr`.
    async fn connect(&self, addr: &str) -> Result<Self::Stream>;
}

/// The complete environment: time, randomness, tasks, disk and network.
pub trait Env: Rng {
    /// File system backend.
    type Disk: Disk;
    /// Network backend.
    type Net: Net;

    /// The file system.
    fn disk(&self) -> &Self::Disk;
    /// The network.
    fn net(&self) -> &Self::Net;
    /// Current engine time.
    fn now(&self) -> Instant;
    /// Completes after `d` of engine time.
    fn sleep(&self, d: Duration) -> impl Future<Output = ()> + 'static;
    /// Spawns a task on the current worker.
    fn spawn<F>(&self, fut: F) -> JoinHandle<F::Output>
    where
        F: Future + 'static,
        F::Output: 'static;
}

/// Marks one direction of a stream as busy, so that both backends refuse
/// concurrent reads (or writes) on one stream identically: neither the
/// kernel nor the simulator orders two in-flight receives on one socket.
pub(crate) struct Busy<'a>(&'a std::cell::Cell<bool>);

impl<'a> Busy<'a> {
    /// Claims `flag`.
    ///
    /// # Errors
    /// [`crate::SysError::InvalidInput`] if another operation holds it.
    pub(crate) fn claim(flag: &'a std::cell::Cell<bool>, what: &'static str) -> Result<Self> {
        if flag.replace(true) {
            Err(crate::SysError::InvalidInput(what))
        } else {
            Ok(Self(flag))
        }
    }
}

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

/// Shared argument rule for [`Stream::read`].
///
/// # Errors
/// [`crate::SysError::InvalidInput`] for an empty buffer, which could not
/// be told apart from end of stream.
pub(crate) fn check_read_buf(buf: &[u8]) -> Result<()> {
    if buf.is_empty() {
        Err(crate::SysError::InvalidInput("empty read buffer"))
    } else {
        Ok(())
    }
}
