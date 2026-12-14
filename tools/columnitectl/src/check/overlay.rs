// SPDX-License-Identifier: AGPL-3.0-only

//! A data directory that can be changed without changing it (P1-A23).
//!
//! Files are read from the real directory. All that is written stays in
//! memory, block by block. The simulator's environment does the rest: tasks,
//! time and file handles.

#![allow(clippy::unused_async_trait_impl)] // memory completes synchronously

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::future::Future;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use columnite_sys::buf::{ALIGN, AlignedBuf};
use columnite_sys::rng::Rng;
use columnite_sys::sim::{SimConfig, SimEnv};
use columnite_sys::time::Instant;
use columnite_sys::{Disk, Env, FileId, JoinHandle, Result, SysError};

const BLOCK: u64 = ALIGN as u64;

/// A file: what the real one contains, unless a block was written.
struct Inode {
    base: Option<File>,
    /// Bytes of the real file that are still part of this one.
    base_len: u64,
    len: u64,
    /// `None` is a block of zeros.
    blocks: BTreeMap<u64, Option<Box<[u8]>>>,
    /// The overlay's count of blocks in memory, which this one's leave when
    /// the file is gone: removed, renamed over, closed after that.
    used: Rc<Cell<u64>>,
}

impl Drop for Inode {
    fn drop(&mut self) {
        let mine = self.blocks.values().filter(|block| block.is_some()).count();
        self.used.set(self.used.get() - mine as u64);
    }
}

impl Inode {
    fn new(base: Option<File>, len: u64, used: &Rc<Cell<u64>>) -> Self {
        Self {
            base,
            base_len: len,
            len,
            blocks: BTreeMap::new(),
            used: Rc::clone(used),
        }
    }

    /// Fills `out`, a block, with the contents from `at` on.
    fn read(&self, at: u64, out: &mut [u8]) -> std::io::Result<()> {
        out.fill(0);
        if let Some(block) = self.blocks.get(&(at / BLOCK)) {
            if let Some(block) = block {
                out.copy_from_slice(block);
            }
            return Ok(());
        }
        let there = self.base_len.saturating_sub(at).min(out.len() as u64);
        if let (Some(mut base), true) = (self.base.as_ref(), there > 0) {
            base.seek(SeekFrom::Start(at))?;
            base.read_exact(&mut out[..usize::try_from(there).unwrap_or(0)])?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct State {
    directories: BTreeSet<String>,
    names: BTreeMap<String, Rc<RefCell<Inode>>>,
    open: BTreeMap<FileId, Rc<RefCell<Inode>>>,
    handles: u64,
}

/// The disk. Clones are the same one.
#[derive(Clone)]
pub struct Overlay {
    sim: SimEnv,
    state: Rc<RefCell<State>>,
    /// Blocks in memory, and how many there may be.
    used: Rc<Cell<u64>>,
    limit: u64,
    failure: Rc<RefCell<Option<String>>>,
}

/// The environment to open a database in without changing it.
#[derive(Clone)]
pub struct OverlayEnv {
    pub(super) sim: SimEnv,
    disk: Overlay,
}

impl OverlayEnv {
    /// Looks at all files of a data directory.
    ///
    /// # Arguments
    /// * `limit` - the most bytes of changes to keep in memory.
    ///
    /// # Errors
    /// What cannot be read, or is a link: the server does not open such a
    /// database either (P1-A24).
    #[expect(
        clippy::disallowed_methods,
        reason = "a tool, not the engine (rule M2 scope)"
    )]
    pub fn new(root: &Path, limit: u64) -> std::result::Result<Self, String> {
        let mut state = State::default();
        let used = Rc::<Cell<u64>>::default();
        let failed = |path: &Path, e: std::io::Error| format!("{}: {e}", path.display());
        let mut directories = vec![String::new()];
        while let Some(directory) = directories.pop() {
            let path = root.join(&directory);
            for found in std::fs::read_dir(&path).map_err(|e| failed(&path, e))? {
                let found = found.map_err(|e| failed(&path, e))?;
                let path = found.path();
                let Ok(name) = found.file_name().into_string() else {
                    return Err(format!("{}: not a name of Columnite", path.display()));
                };
                let name = if directory.is_empty() {
                    name
                } else {
                    format!("{directory}/{name}")
                };
                // Of the link itself.
                let metadata = std::fs::symlink_metadata(&path).map_err(|e| failed(&path, e))?;
                if metadata.is_dir() {
                    // Others, such as lost+found, are none of our business.
                    if directory.is_empty() && matches!(&*name, "wal" | "pages") {
                        directories.push(name.clone());
                    }
                    state.directories.insert(name);
                } else if metadata.is_file() {
                    let len = metadata.len();
                    let base = File::open(&path).map_err(|e| failed(&path, e))?;
                    // What was opened is what was looked at, not a link put in
                    // its place since.
                    if !same_file(&metadata, &base.metadata().map_err(|e| failed(&path, e))?) {
                        return Err(format!(
                            "{}: it changed while it was opened",
                            path.display()
                        ));
                    }
                    let inode = Inode::new(Some(base), len, &used);
                    state.names.insert(name, Rc::new(RefCell::new(inode)));
                } else {
                    return Err(format!("{}: neither file nor directory", path.display()));
                }
            }
        }
        let config = SimConfig {
            // A check may take as long as it takes.
            max_steps: u64::MAX,
            max_io_latency_ns: 0,
            ..SimConfig::default()
        };
        let sim = SimEnv::new(0, config);
        let disk = Overlay {
            sim: sim.clone(),
            state: Rc::new(RefCell::new(state)),
            used,
            limit: limit / BLOCK,
            failure: Rc::default(),
        };
        Ok(Self { sim, disk })
    }

    /// Runs a future to its end.
    ///
    /// # Errors
    /// If it waits for something that never comes.
    pub fn run<F: Future + 'static>(&self, f: F) -> std::result::Result<F::Output, String>
    where
        F::Output: 'static,
    {
        let done = self.sim.block_on(f);
        done.map_err(|e| format!("the check does not go on: {e:?}"))
    }

    /// What went wrong below an I/O error, in words.
    pub fn failure(&self) -> Option<String> {
        self.disk.failure.borrow().clone()
    }
}

impl Rng for OverlayEnv {
    fn next_u64(&self) -> u64 {
        self.sim.next_u64()
    }
}

impl Env for OverlayEnv {
    type Disk = Overlay;
    type Net = <SimEnv as Env>::Net;

    fn disk(&self) -> &Overlay {
        &self.disk
    }
    fn net(&self) -> &Self::Net {
        self.sim.net()
    }
    fn now(&self) -> Instant {
        self.sim.now()
    }
    fn sleep(&self, d: Duration) -> impl Future<Output = ()> + 'static {
        self.sim.sleep(d)
    }
    fn spawn<F>(&self, fut: F) -> JoinHandle<F::Output>
    where
        F: Future + 'static,
        F::Output: 'static,
    {
        self.sim.spawn(fut)
    }
}

impl Overlay {
    fn file(&self, file: FileId) -> Result<Rc<RefCell<Inode>>> {
        let state = self.state.borrow();
        state.open.get(&file).cloned().ok_or(SysError::BadHandle)
    }

    /// Gives a file a handle. Only the simulator can make one, so it gets an
    /// empty file for each.
    async fn handle(&self, inode: Rc<RefCell<Inode>>) -> Result<FileId> {
        let number = self.state.borrow().handles;
        self.state.borrow_mut().handles += 1;
        let file = self.sim.disk().create(&format!("{number}")).await?;
        self.state.borrow_mut().open.insert(file, inode);
        Ok(file)
    }

    fn parent_exists(state: &State, path: &str) -> Result<()> {
        match path.rsplit_once('/') {
            Some((parent, _)) if !state.directories.contains(parent) => Err(SysError::NotFound),
            _ => Ok(()),
        }
    }

    fn fail(&self, why: String) -> SysError {
        self.failure.borrow_mut().get_or_insert(why);
        SysError::Io
    }

    fn write(&self, inode: &mut Inode, offset: u64, bytes: &[u8]) -> Result<()> {
        for (number, block) in (offset / BLOCK..).zip(bytes.chunks(ALIGN)) {
            let zero = block.iter().all(|&b| b == 0);
            let old = inode.blocks.insert(number, (!zero).then(|| block.into()));
            let before = u64::from(matches!(old, Some(Some(_))));
            self.used.set(self.used.get() + u64::from(!zero) - before);
        }
        inode.len = inode.len.max(offset + bytes.len() as u64);
        if self.used.get() > self.limit {
            let limit = (self.limit * BLOCK) >> 20;
            return Err(self.fail(format!(
                "the log since the last checkpoint changes more than {limit} MiB, \
                 the limit of this check"
            )));
        }
        Ok(())
    }
}

/// Whether two looks were at the same file.
#[cfg(unix)]
fn same_file(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    (a.dev(), a.ino()) == (b.dev(), b.ino()) && b.is_file()
}

#[cfg(not(unix))]
fn same_file(_: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    b.is_file()
}

fn aligned(offset: u64, len: usize) -> Result<()> {
    if offset.is_multiple_of(BLOCK) && len.is_multiple_of(ALIGN) {
        Ok(())
    } else {
        Err(SysError::InvalidInput("not aligned"))
    }
}

impl Disk for Overlay {
    async fn create_dir(&self, path: &str) -> Result<()> {
        let mut state = self.state.borrow_mut();
        Self::parent_exists(&state, path)?;
        if state.names.contains_key(path) || !state.directories.insert(path.to_owned()) {
            return Err(SysError::AlreadyExists);
        }
        Ok(())
    }

    async fn create(&self, path: &str) -> Result<FileId> {
        let inode = Rc::new(RefCell::new(Inode::new(None, 0, &self.used)));
        {
            let mut state = self.state.borrow_mut();
            Self::parent_exists(&state, path)?;
            if state.directories.contains(path) || state.names.contains_key(path) {
                return Err(SysError::AlreadyExists);
            }
            state.names.insert(path.to_owned(), Rc::clone(&inode));
        }
        self.handle(inode).await
    }

    async fn open(&self, path: &str) -> Result<FileId> {
        let found = self.state.borrow().names.get(path).cloned();
        self.handle(found.ok_or(SysError::NotFound)?).await
    }

    async fn close(&self, file: FileId) -> Result<()> {
        let closed = self.state.borrow_mut().open.remove(&file);
        closed.ok_or(SysError::BadHandle)?;
        self.sim.disk().close(file).await
    }

    async fn read_at(
        &self,
        file: FileId,
        offset: u64,
        mut buf: AlignedBuf,
    ) -> (Result<usize>, AlignedBuf) {
        let inode = match self
            .file(file)
            .and_then(|f| aligned(offset, buf.len()).map(|()| f))
        {
            Ok(inode) => inode,
            Err(e) => return (Err(e), buf),
        };
        let inode = inode.borrow();
        let there = inode.len.saturating_sub(offset).min(buf.len() as u64);
        let there = usize::try_from(there).unwrap_or(0);
        for (at, block) in (offset..).step_by(ALIGN).zip(buf[..].chunks_mut(ALIGN)) {
            if at >= inode.len {
                break;
            }
            if let Err(e) = inode.read(at, block) {
                return (Err(self.fail(e.to_string())), buf);
            }
        }
        (Ok(there), buf)
    }

    async fn write_at(
        &self,
        file: FileId,
        offset: u64,
        buf: AlignedBuf,
    ) -> (Result<usize>, AlignedBuf) {
        let written = self.file(file).and_then(|inode| {
            aligned(offset, buf.len())?;
            self.write(&mut inode.borrow_mut(), offset, &buf)?;
            Ok(buf.len())
        });
        (written, buf)
    }

    async fn fsync(&self, file: FileId) -> Result<()> {
        self.file(file).map(|_| ())
    }

    async fn set_len(&self, file: FileId, len: u64) -> Result<()> {
        let inode = self.file(file)?;
        let mut inode = inode.borrow_mut();
        if len < inode.len {
            // What is cut off never comes back, not even when it grows again.
            let mut gone = inode.blocks.split_off(&len.div_ceil(BLOCK));
            gone.retain(|_, block| block.is_some());
            self.used.set(self.used.get() - gone.len() as u64);
            let rest = usize::try_from(len % BLOCK).unwrap_or(0);
            if let Some(Some(block)) = inode.blocks.get_mut(&(len / BLOCK)) {
                block[rest..].fill(0);
            }
            inode.base_len = inode.base_len.min(len);
        }
        inode.len = len;
        Ok(())
    }

    async fn allocate(&self, file: FileId, offset: u64, len: u64) -> Result<()> {
        let inode = self.file(file)?;
        let mut inode = inode.borrow_mut();
        inode.len = inode.len.max(offset + len);
        Ok(())
    }

    async fn len(&self, file: FileId) -> Result<u64> {
        Ok(self.file(file)?.borrow().len)
    }

    async fn remove(&self, path: &str) -> Result<()> {
        let removed = self.state.borrow_mut().names.remove(path);
        // An open file goes on without a name.
        removed.map(|_| ()).ok_or(SysError::NotFound)
    }

    async fn rename(&self, from: &str, to: &str) -> Result<()> {
        let mut state = self.state.borrow_mut();
        Self::parent_exists(&state, to)?;
        if state.directories.contains(to) {
            return Err(SysError::AlreadyExists);
        }
        let inode = state.names.remove(from).ok_or(SysError::NotFound)?;
        // A file that was there goes on only while it is open.
        let replaced = state.names.insert(to.to_owned(), inode);
        drop(state);
        drop(replaced);
        Ok(())
    }

    async fn list(&self, dir: &str) -> Result<Vec<String>> {
        let state = self.state.borrow();
        if !dir.is_empty() && !state.directories.contains(dir) {
            return Err(SysError::NotFound);
        }
        let paths = state.names.keys().chain(&state.directories);
        let names = paths.filter_map(|path| {
            let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
            (parent == dir).then(|| name.to_owned())
        });
        let mut names: Vec<_> = names.collect();
        names.sort();
        Ok(names)
    }

    async fn sync_dir(&self, dir: &str) -> Result<()> {
        self.list(dir).await.map(|_| ())
    }
}
