// SPDX-License-Identifier: AGPL-3.0-only

//! Owned file descriptors.

/// An owned file descriptor, closed when the last reference drops.
///
/// Every in-flight operation holds an `Rc<Fd>` in its ring slot, so the
/// descriptor is closed only after all operations on it have completed and
/// its number cannot be reused under a pending SQE (decision D6). An
/// operation whose future was passed to `mem::forget` keeps its slot, and
/// so the descriptor, open until the runtime drops; if the runtime cannot
/// drain, the descriptor is never closed. Closing a
/// descriptor nobody else uses never blocks on a socket without
/// `SO_LINGER` or a local file opened with `O_DIRECT`, so `close(2)` is
/// called directly rather than through the ring.
#[derive(Debug)]
pub(crate) struct Fd(i32);

impl Fd {
    /// Takes ownership of `raw`.
    pub(crate) fn new(raw: i32) -> Self {
        Self(raw)
    }

    /// The raw descriptor, valid while `self` lives.
    pub(crate) fn raw(&self) -> i32 {
        self.0
    }

    /// Takes the exclusive lock of the open file, without waiting.
    ///
    /// The lock belongs to the open file description: it lasts until
    /// [`Fd::unlock`], or until every descriptor of it is closed and every
    /// ring it is registered in has finished its last request.
    ///
    /// # Errors
    /// `EWOULDBLOCK` if another open file holds it. Success does not mean
    /// that other machines see the lock: see `local_file_system`.
    pub(crate) fn try_lock(&self) -> std::io::Result<()> {
        self.flock(libc::LOCK_EX | libc::LOCK_NB)
    }

    /// Releases the lock at once, whatever else refers to the open file.
    /// Only for a ring that has drained: no request may still be running.
    ///
    /// # Errors
    /// The error of `flock(2)`.
    pub(crate) fn unlock(&self) -> std::io::Result<()> {
        self.flock(libc::LOCK_UN)
    }

    fn flock(&self, operation: i32) -> std::io::Result<()> {
        // SAFETY: plain system call on a descriptor this value owns.
        if unsafe { libc::flock(self.0, operation) } == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    /// Closes the descriptor and reports the result.
    ///
    /// # Errors
    /// The error of `close(2)`. The descriptor is released either way.
    pub(crate) fn close(self) -> std::io::Result<()> {
        let raw = self.0;
        std::mem::forget(self);
        // SAFETY: `raw` is owned by this value, which was just consumed
        // without running its destructor, so it is closed exactly once.
        if unsafe { libc::close(raw) } == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
}

impl Drop for Fd {
    fn drop(&mut self) {
        // SAFETY: the descriptor is owned by this value and closed once.
        unsafe { libc::close(self.0) };
    }
}
