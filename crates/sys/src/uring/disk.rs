// SPDX-License-Identifier: AGPL-3.0-only

//! [`Disk`] on `io_uring` with `O_DIRECT` files.
//!
//! Paths are resolved relative to the data directory descriptor, after
//! [`check_path`] has rejected absolute paths and `..`. Symbolic links and
//! mounts below the data directory are refused (P1-A24): the kernel checks
//! this while it resolves a path (`openat2` with [`RESOLVE`]). `mkdirat`,
//! `unlinkat`, `renameat` and `statx` cannot be told to, so they get the
//! directory of the file, opened that way, and a name without `/`. The last
//! three do not follow a link with that name, and `mkdirat` fails.
//!
//! Everything goes through the ring except three calls recorded in D6:
//! closing (`close(2)` once the last in-flight operation has released the
//! descriptor), reading directory entries (`getdents`, which has no ring
//! opcode; listing is rare), and `ftruncate` on kernels before 6.9.

#![allow(clippy::unused_async_trait_impl)] // close completes synchronously

use std::ffi::CString;
use std::rc::Rc;

use io_uring::{opcode, squeue, types};

use super::fd::Fd;
use super::ring::{Abandon, Owned};
use super::{MAX_IO, Runtime, io_error};
use crate::buf::{ALIGN, AlignedBuf};
use crate::env::{Disk, FileId};
use crate::error::{Result, SysError};
use crate::path::{check_aligned, check_dir, check_len, check_path, check_range};

const _: () = assert!(MAX_IO.is_multiple_of(ALIGN));

/// How paths are resolved: never through a link, to another mount or out of
/// the data directory.
pub(super) const RESOLVE: u64 = libc::RESOLVE_BENEATH
    | libc::RESOLVE_NO_SYMLINKS
    | libc::RESOLVE_NO_MAGICLINKS
    | libc::RESOLVE_NO_XDEV;

/// The data directory's files, accessed through the ring.
#[derive(Clone)]
pub struct UringDisk {
    rt: Rc<Runtime>,
}

impl std::fmt::Debug for UringDisk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UringDisk").finish_non_exhaustive()
    }
}

/// `path` as NUL-terminated bytes in a `Vec`, which the slot can hold
/// without retagging (see [`Owned`]).
pub(super) fn cpath(path: &str) -> Result<Vec<u8>> {
    CString::new(path)
        .map(CString::into_bytes_with_nul)
        .map_err(|_| SysError::InvalidInput("path contains a NUL byte"))
}

impl UringDisk {
    pub(crate) fn new(rt: Rc<Runtime>) -> Self {
        Self { rt }
    }

    fn root(&self) -> types::Fd {
        types::Fd(self.rt.root.raw())
    }

    /// The root descriptor, for a slot that uses it.
    fn root_ref(&self) -> [Option<Rc<Fd>>; 2] {
        [Some(Rc::clone(&self.rt.root)), None]
    }

    fn handle(&self, file: FileId) -> Result<Rc<Fd>> {
        self.rt
            .files
            .borrow()
            .get(&file.0)
            .cloned()
            .ok_or(SysError::BadHandle)
    }

    /// Stores an open descriptor under a fresh id. Ids are never reused
    /// while still open, even after the counter wraps.
    fn register(&self, fd: Fd) -> FileId {
        let mut files = self.rt.files.borrow_mut();
        let mut id = self.rt.next_file.get();
        while files.contains_key(&id) {
            id = id.wrapping_add(1);
        }
        self.rt.next_file.set(id.wrapping_add(1));
        files.insert(id, Rc::new(fd));
        FileId(id)
    }

    /// Runs a disk operation. Disk operations are not cancelled when their
    /// future is dropped: writes and syncs must complete (decision D3), and
    /// the rest finish quickly.
    ///
    /// # Safety
    /// As [`Runtime::submit`].
    async unsafe fn run(
        &self,
        entry: squeue::Entry,
        owned: Owned,
        fds: [Option<Rc<Fd>>; 2],
        on_abandon: Abandon,
    ) -> (Result<u32>, Owned) {
        // SAFETY: forwarded from the caller's contract.
        unsafe { self.rt.run(entry, owned, fds, on_abandon, false) }.await
    }

    /// Opens `path` relative to the data directory, see [`RESOLVE`].
    async fn open_at(&self, path: &str, flags: i32, mode: u32) -> Result<Fd> {
        let p = cpath(path)?;
        let how = vec![
            types::OpenHow::new()
                .flags(u64::from((flags | libc::O_CLOEXEC).cast_unsigned()))
                .mode(mode.into())
                .resolve(RESOLVE),
        ];
        let entry = opcode::OpenAt2::new(self.root(), p.as_ptr().cast(), how.as_ptr()).build();
        // SAFETY: the entry points into the path and the `OpenHow`, both
        // `Vec`s owned by the slot, which also holds the root descriptor.
        // Moving a `Vec` keeps its heap address and does not retag it. A
        // late result is closed if the future is gone.
        let (res, _) = unsafe {
            self.run(
                entry,
                Owned::Open(how, p),
                self.root_ref(),
                Abandon::CloseResult,
            )
        }
        .await;
        match res {
            Ok(fd) => Ok(Fd::new(fd.cast_signed())),
            // Only here: `renameat` returns `EXDEV` for other reasons too.
            Err(SysError::Os(libc::ELOOP | libc::EXDEV)) => Err(SysError::Foreign),
            Err(e) => Err(e),
        }
    }

    /// Opens the directory that `path` is in, only to name files in it.
    ///
    /// # Returns
    /// The directory and the name in it, which has no `/`.
    async fn directory_of<'p>(&self, path: &'p str) -> Result<(Rc<Fd>, &'p str)> {
        check_path(path)?;
        let Some((directory, name)) = path.rsplit_once('/') else {
            return Ok((Rc::clone(&self.rt.root), path));
        };
        let flags = libc::O_PATH | libc::O_DIRECTORY;
        let fd = self.open_at(directory, flags, 0).await?;
        Ok((Rc::new(fd), name))
    }

    async fn open_file(&self, path: &str, flags: i32, mode: u32) -> Result<FileId> {
        check_path(path)?;
        let fd = self.open_at(path, flags, mode).await?;
        Ok(self.register(fd))
    }

    /// Runs `statx` on the name `path` in the directory `fd` or, for `""`,
    /// on `fd` itself.
    async fn statx(&self, fd: &Rc<Fd>, path: &str, flags: i32) -> Result<libc::statx> {
        let p = cpath(path)?;
        // SAFETY: `statx` is plain integers; all-zero is a valid value.
        let mut stat: Vec<libc::statx> = vec![unsafe { std::mem::zeroed() }];
        let entry = opcode::Statx::new(
            types::Fd(fd.raw()),
            p.as_ptr().cast(),
            stat.as_mut_ptr().cast::<types::statx>(),
        )
        .flags(flags)
        .mask(libc::STATX_SIZE | libc::STATX_TYPE)
        .build();
        // SAFETY: the entry points into the statx buffer and the path, both
        // `Vec`s owned by the slot, which also holds the descriptor. Moving
        // a `Vec` keeps its heap address and does not retag it, and
        // `as_mut_ptr` creates no reference; the result is read only after
        // the completion.
        let (res, owned) = unsafe {
            self.run(
                entry,
                Owned::Statx(stat, p),
                [Some(Rc::clone(fd)), None],
                Abandon::Free,
            )
        }
        .await;
        res?;
        match owned {
            // Built above with exactly one element.
            Owned::Statx(stat, _) => Ok(stat[0]),
            _ => Err(SysError::Unsupported("runtime shut down")),
        }
    }

    async fn transfer(
        &self,
        write: bool,
        file: FileId,
        offset: u64,
        mut buf: AlignedBuf,
    ) -> (Result<usize>, AlignedBuf) {
        if let Err(e) = check_aligned(offset, buf.len()) {
            return (Err(e), buf);
        }
        let fd = match self.handle(file) {
            Ok(fd) => fd,
            Err(e) => return (Err(e), buf),
        };
        #[allow(clippy::cast_possible_truncation)] // bounded by MAX_IO
        let len = buf.len().min(MAX_IO) as u32;
        let target = types::Fd(fd.raw());
        let entry = if write {
            opcode::Write::new(target, buf.as_ptr(), len)
                .offset(offset)
                .build()
        } else {
            opcode::Read::new(target, buf.as_mut_ptr(), len)
                .offset(offset)
                .build()
        };
        // SAFETY: the entry points into the aligned buffer, owned by the
        // operation until it completes; the slot holds the descriptor.
        let (res, owned) =
            unsafe { self.run(entry, Owned::Buf(buf), [Some(fd), None], Abandon::Free) }.await;
        (res.map(|n| n as usize), owned.into_buf())
    }

    async fn on_file(&self, fd: Rc<Fd>, entry: squeue::Entry) -> Result<()> {
        // SAFETY: the entry holds no pointers besides the descriptor, which
        // the slot keeps open.
        let (res, _) =
            unsafe { self.run(entry, Owned::None, [Some(fd), None], Abandon::Free) }.await;
        res.map(drop)
    }

    /// Runs an operation on names.
    ///
    /// # Safety
    /// `entry` must point to nothing but the paths in `owned`, and use no
    /// descriptors but those in `fds`: the slot holds both.
    async unsafe fn path_op(
        &self,
        entry: squeue::Entry,
        owned: Owned,
        fds: [Option<Rc<Fd>>; 2],
    ) -> Result<()> {
        // SAFETY: the caller's contract.
        let (res, _) = unsafe { self.run(entry, owned, fds, Abandon::Free) }.await;
        res.map(drop)
    }
}

fn is_dir(stat: &libc::statx) -> bool {
    u32::from(stat.stx_mode) & libc::S_IFMT == libc::S_IFDIR
}

impl Disk for UringDisk {
    async fn create_dir(&self, path: &str) -> Result<()> {
        let (directory, name) = self.directory_of(path).await?;
        let p = cpath(name)?;
        let entry = opcode::MkDirAt::new(types::Fd(directory.raw()), p.as_ptr().cast())
            .mode(0o755)
            .build();
        // SAFETY: the entry uses `p` and `directory`, which are handed over.
        unsafe { self.path_op(entry, Owned::Path(p), [Some(directory), None]) }.await
    }

    async fn create(&self, path: &str) -> Result<FileId> {
        self.open_file(
            path,
            libc::O_CREAT | libc::O_EXCL | libc::O_RDWR | libc::O_DIRECT,
            0o644,
        )
        .await
    }

    async fn open(&self, path: &str) -> Result<FileId> {
        self.open_file(path, libc::O_RDWR | libc::O_DIRECT, 0).await
    }

    /// Closes the handle. If operations on it are still in flight, the
    /// descriptor is closed when the last one completes and a close error
    /// is not reported (it is a no-op for local files).
    async fn close(&self, file: FileId) -> Result<()> {
        let fd = self
            .rt
            .files
            .borrow_mut()
            .remove(&file.0)
            .ok_or(SysError::BadHandle)?;
        match Rc::try_unwrap(fd) {
            Ok(fd) => fd.close().map_err(|e| io_error(&e)),
            Err(_) => Ok(()),
        }
    }

    async fn read_at(
        &self,
        file: FileId,
        offset: u64,
        buf: AlignedBuf,
    ) -> (Result<usize>, AlignedBuf) {
        self.transfer(false, file, offset, buf).await
    }

    async fn write_at(
        &self,
        file: FileId,
        offset: u64,
        buf: AlignedBuf,
    ) -> (Result<usize>, AlignedBuf) {
        self.transfer(true, file, offset, buf).await
    }

    async fn fsync(&self, file: FileId) -> Result<()> {
        let fd = self.handle(file)?;
        let entry = opcode::Fsync::new(types::Fd(fd.raw())).build();
        self.on_file(fd, entry).await
    }

    async fn set_len(&self, file: FileId, len: u64) -> Result<()> {
        let fd = self.handle(file)?;
        check_len(len)?;
        if self.rt.ring_ftruncate.get() {
            let entry = opcode::Ftruncate::new(types::Fd(fd.raw()), len).build();
            self.on_file(fd, entry).await
        } else {
            // Linux before 6.9 has no ring opcode; metadata-only and rare.
            // Past the ring, so nothing else refuses it after the runtime
            // has given up the lock of the directory.
            if self.rt.closed.get() {
                return Err(super::errno(libc::ECANCELED));
            }
            // SAFETY: plain system call on a descriptor this handle owns.
            let r = unsafe { libc::ftruncate(fd.raw(), len.cast_signed()) };
            if r == 0 {
                Ok(())
            } else {
                Err(io_error(&std::io::Error::last_os_error()))
            }
        }
    }

    async fn allocate(&self, file: FileId, offset: u64, len: u64) -> Result<()> {
        let fd = self.handle(file)?;
        check_range(offset, len)?;
        if len == 0 {
            // `fallocate` rejects empty ranges; the contract accepts them.
            return Ok(());
        }
        let entry = opcode::Fallocate::new(types::Fd(fd.raw()), len)
            .offset(offset)
            .build();
        self.on_file(fd, entry).await
    }

    async fn len(&self, file: FileId) -> Result<u64> {
        let fd = self.handle(file)?;
        let stat = self.statx(&fd, "", libc::AT_EMPTY_PATH).await?;
        Ok(stat.stx_size)
    }

    async fn remove(&self, path: &str) -> Result<()> {
        let (directory, name) = self.directory_of(path).await?;
        let p = cpath(name)?;
        let entry = opcode::UnlinkAt::new(types::Fd(directory.raw()), p.as_ptr().cast()).build();
        // SAFETY: the entry uses `p` and `directory`, which are handed over.
        unsafe { self.path_op(entry, Owned::Path(p), [Some(directory), None]) }.await
    }

    /// Renames a file. Like the simulator, refuses to rename directories
    /// (the crash model covers files only).
    async fn rename(&self, from: &str, to: &str) -> Result<()> {
        check_path(to)?;
        let (old, from) = self.directory_of(from).await?;
        if is_dir(&self.statx(&old, from, libc::AT_SYMLINK_NOFOLLOW).await?) {
            return Err(SysError::InvalidInput("cannot rename a directory"));
        }
        let (new, to) = self.directory_of(to).await?;
        let (a, b) = (cpath(from)?, cpath(to)?);
        let entry = opcode::RenameAt::new(
            types::Fd(old.raw()),
            a.as_ptr().cast(),
            types::Fd(new.raw()),
            b.as_ptr().cast(),
        )
        .build();
        // SAFETY: the entry uses both names and both directories, which are
        // handed over.
        unsafe { self.path_op(entry, Owned::Paths(a, b), [Some(old), Some(new)]) }.await
    }

    /// Lists a directory, sorted. The directory is opened through the
    /// ring relative to the data directory; its entries are read with
    /// `getdents` (through `/proc/self/fd`), which has no ring opcode.
    async fn list(&self, dir: &str) -> Result<Vec<String>> {
        check_dir(dir)?;
        let fd = self
            .open_at(
                if dir.is_empty() { "." } else { dir },
                libc::O_RDONLY | libc::O_DIRECTORY,
                0,
            )
            .await?;
        let mut names = Vec::new();
        for entry in
            std::fs::read_dir(format!("/proc/self/fd/{}", fd.raw())).map_err(|e| io_error(&e))?
        {
            let name = entry.map_err(|e| io_error(&e))?.file_name();
            names.push(
                name.into_string()
                    .map_err(|_| SysError::InvalidInput("file name is not UTF-8"))?,
            );
        }
        names.sort_unstable();
        Ok(names)
    }

    async fn sync_dir(&self, dir: &str) -> Result<()> {
        check_dir(dir)?;
        let fd = if dir.is_empty() {
            Rc::clone(&self.rt.root)
        } else {
            Rc::new(
                self.open_at(dir, libc::O_RDONLY | libc::O_DIRECTORY, 0)
                    .await?,
            )
        };
        let entry = opcode::Fsync::new(types::Fd(fd.raw())).build();
        self.on_file(fd, entry).await
    }
}
