// SPDX-License-Identifier: AGPL-3.0-only

//! Simulated disk with a Linux-like crash model (decision D5).
//!
//! # Model
//! * Data is tracked per 4 KiB sector. A write is *in flight* from
//!   submission until a seeded completion time, then *pending* until an
//!   `fsync` that was submitted after it completed makes it *durable*.
//! * Every pending version of a sector since the last sync is kept. At a
//!   crash each sector independently ends up as its durable content, any
//!   pending or in-flight version, or (with probability
//!   [`DiskFaults::torn_ppm`]) a 512-byte-granular mix of two of them.
//! * The file length after a crash is chosen independently of the data,
//!   between the smaller and larger of the durable and current lengths
//!   (extended by any written data); unwritten bytes read as zero.
//! * Namespace changes (`create_dir`, `create`, `remove`, `rename`) form a
//!   journal; `sync_dir` commits it and a crash keeps a random prefix, as
//!   with an ordered metadata journal (ext4, xfs). With
//!   [`DiskFaults::strict_dir_sync`], `sync_dir(d)` commits only the changes
//!   to entries of `d`, so a missing per-directory sync is caught.
//! * Phase 1 faults (decision P1-D12): a write that completes but never
//!   becomes durable (lost after `fsync`), a write that lands at another
//!   sector (misdirected), a bit flipped in durable data at a crash (bit
//!   rot), a capacity limit (disk full) and occasional slow operations.
//!   Every injected fault is recorded in [`SimDisk::injected`] so a checker
//!   can classify what it observes.
//! * Direct-I/O alignment is enforced: offsets and lengths must be
//!   multiples of 4 KiB.
//! * Two in-flight operations on overlapping ranges where at least one is a
//!   write is an engine bug and panics.
//!
//! # Complexity
//! Reads and writes cost O(sectors touched); `fsync` costs O(dirty sectors);
//! a crash costs O(dirty sectors + metadata log).

#![allow(clippy::unused_async_trait_impl)] // trait methods that complete synchronously

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use columnite_base::hash::FxHashMap;

use super::runtime::{Core, Sleep, Tag};
use crate::buf::{ALIGN, AlignedBuf};
use crate::env::{Disk, FileId};
use crate::error::{Result, SysError};
use crate::path::{check_aligned, check_dir, check_len, check_path, check_range, parent};
use crate::rng::Rng;

/// Sector size of the simulated device.
pub const SECTOR: usize = ALIGN;
const SECTOR_U64: u64 = SECTOR as u64;
/// Granularity of torn sectors.
const TEAR: usize = 512;

type Sector = Rc<[u8; SECTOR]>;

/// Fault injection settings for the simulated disk. Probabilities are in
/// parts per million.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiskFaults {
    /// Crash at the N-th I/O operation (1-based): that operation and every
    /// later one fail with [`SysError::Crashed`] until [`super::SimEnv::crash`].
    pub crash_after_io: Option<u64>,
    /// Probability that an `fsync` fails. Unsynced sectors then become
    /// independently lost, persisted or torn, and the next `fsync` succeeds
    /// (Linux errseq semantics).
    pub fsync_error_ppm: u32,
    /// Probability that a read or write fails with [`SysError::Io`].
    pub io_error_ppm: u32,
    /// Probability that a multi-sector read or write is short.
    pub short_io_ppm: u32,
    /// Probability that a sector with several candidate versions is torn at
    /// crash time.
    pub torn_ppm: u32,
    /// Probability that a completed write is silently dropped by the device:
    /// it is visible until the next crash, `fsync` reports success, but it
    /// never becomes durable.
    pub lost_write_ppm: u32,
    /// Probability that a completed write lands at a different, randomly
    /// chosen sector range of the same file instead of the requested one.
    pub misdirected_write_ppm: u32,
    /// Probability, per file and crash, that one bit of one durable sector
    /// flips.
    pub bit_rot_ppm: u32,
    /// Total bytes the device can hold, summed over file lengths. Growing a
    /// file beyond it fails with [`SysError::NoSpace`].
    pub capacity: Option<u64>,
    /// Probability that an operation takes 100 times the normal latency.
    pub slow_io_ppm: u32,
    /// `sync_dir(d)` commits only metadata changes to entries of `d`
    /// (rename: of either parent) instead of the whole journal.
    pub strict_dir_sync: bool,
}

/// Draws a fault with probability `ppm`, consuming no randomness when the
/// fault is off, so that seeds recorded before a fault existed replay the
/// same way.
fn roll(rng: &impl Rng, ppm: u32) -> bool {
    ppm != 0 && rng.chance_ppm(ppm)
}

/// Kinds of injected faults, as recorded in [`SimDisk::injected`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FaultKind {
    /// A completed write that was dropped and will not survive a crash.
    LostWrite,
    /// A write that landed at another sector.
    MisdirectedWrite,
    /// A bit flipped in durable data at a crash.
    BitRot,
    /// A write, `allocate` or `set_len` refused for lack of space.
    DiskFull,
}

/// One injected fault: what, in which file (by its path when injected) and
/// at which sector (for a misdirected write, the intended sector).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InjectedFault {
    /// The kind of fault.
    pub kind: FaultKind,
    /// Path of the file, if it had one.
    pub path: Option<String>,
    /// First sector affected.
    pub sector: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Entry {
    Dir,
    File(usize),
}

#[derive(Clone, Debug)]
enum MetaOp {
    Insert(String, Entry),
    Remove(String),
    Rename(String, String),
}

fn apply_meta(names: &mut BTreeMap<String, Entry>, op: &MetaOp) {
    match op {
        MetaOp::Insert(p, e) => {
            names.insert(p.clone(), e.clone());
        }
        MetaOp::Remove(p) => {
            names.remove(p);
        }
        MetaOp::Rename(from, to) => {
            if let Some(e) = names.remove(from) {
                names.insert(to.clone(), e);
            }
        }
    }
}

struct Inflight {
    id: u64,
    first: u64,
    end: u64,
    /// Data of an in-flight write (one entry per sector); `None` for reads.
    data: Option<Vec<Sector>>,
}

#[derive(Default)]
struct Inode {
    current: FxHashMap<u64, Sector>,
    current_len: u64,
    durable: FxHashMap<u64, Sector>,
    durable_len: u64,
    /// Completed but unsynced versions, oldest first, per sector.
    pending: BTreeMap<u64, Vec<Sector>>,
    inflight: Vec<Inflight>,
}

impl Inode {
    fn check_overlap(&self, first: u64, end: u64, is_write: bool) {
        for f in &self.inflight {
            let overlaps = first < f.end && f.first < end;
            assert!(
                !(overlaps && (is_write || f.data.is_some())),
                "overlapping in-flight disk operations on sectors {first}..{end} and {}..{}: \
                 the engine must order them",
                f.first,
                f.end
            );
        }
    }

    fn dirty_end(&self) -> u64 {
        let pend = self
            .pending
            .keys()
            .next_back()
            .map_or(0, |s| (s + 1) * SECTOR_U64);
        let infl = self
            .inflight
            .iter()
            .filter(|f| f.data.is_some())
            .map(|f| f.end * SECTOR_U64);
        infl.fold(pend, u64::max)
    }
}

/// Zeroes sector contents at or beyond `len` and drops whole sectors past it.
fn truncate_map(map: &mut FxHashMap<u64, Sector>, len: u64) {
    let keep = len.div_ceil(SECTOR_U64);
    map.retain(|&s, _| s < keep);
    let partial = usize::try_from(len % SECTOR_U64).unwrap_or(0);
    if partial != 0
        && let Some(sec) = map.get_mut(&(len / SECTOR_U64))
    {
        Rc::make_mut(sec)[partial..].fill(0);
    }
}

struct State {
    inodes: Vec<Inode>,
    names: BTreeMap<String, Entry>,
    durable_names: BTreeMap<String, Entry>,
    meta_log: Vec<MetaOp>,
    /// Journal entries ever removed from the front of `meta_log`; a
    /// sequence number `n` names the `n`-th metadata change.
    meta_retired: u64,
    handles: Vec<Option<usize>>,
    io_count: u64,
    crashed: bool,
    next_op: u64,
    faults: DiskFaults,
    injected: Vec<InjectedFault>,
}

impl State {
    fn path_of(&self, ino: usize) -> Option<String> {
        self.names
            .iter()
            .find(|(_, e)| **e == Entry::File(ino))
            .map(|(p, _)| p.clone())
    }

    fn record(&mut self, kind: FaultKind, ino: usize, sector: u64) {
        let path = self.path_of(ino);
        self.injected.push(InjectedFault { kind, path, sector });
    }

    /// Fails with `NoSpace` if growing `ino` to `new_len` exceeds capacity.
    fn check_space(&mut self, ino: usize, new_len: u64) -> Result<()> {
        let Some(cap) = self.faults.capacity else {
            return Ok(());
        };
        let total: u64 = self
            .inodes
            .iter()
            .enumerate()
            .map(|(i, n)| {
                if i == ino {
                    new_len.max(n.current_len)
                } else {
                    n.current_len
                }
            })
            .sum();
        if total > cap {
            self.record(FaultKind::DiskFull, ino, new_len / SECTOR_U64);
            return Err(SysError::NoSpace);
        }
        Ok(())
    }
}

/// The simulated disk. Cloning shares the same device.
#[derive(Clone)]
pub struct SimDisk {
    core: Rc<Core>,
    st: Rc<RefCell<State>>,
}

/// Panics if dropped before [`MustComplete::done`], unless the simulator is
/// tearing tasks down for a crash.
struct MustComplete<'a> {
    core: &'a Core,
    what: &'static str,
    done: bool,
}

impl MustComplete<'_> {
    fn done(mut self) {
        self.done = true;
    }
}

impl Drop for MustComplete<'_> {
    fn drop(&mut self) {
        assert!(
            !(!self.done && !self.core.tearing_down() && !std::thread::panicking()),
            "{} future dropped before completion; it must be awaited",
            self.what
        );
    }
}

/// Op codes recorded in the trace.
mod op {
    pub const READ: u64 = 1;
    pub const WRITE: u64 = 2;
    pub const FSYNC: u64 = 3;
    pub const META: u64 = 4;
    pub const SYNC_DIR: u64 = 5;
    pub const SET_LEN: u64 = 6;
}

impl SimDisk {
    pub(crate) fn new(core: Rc<Core>, faults: DiskFaults) -> Self {
        let mut names = BTreeMap::new();
        names.insert(String::new(), Entry::Dir);
        Self {
            core,
            st: Rc::new(RefCell::new(State {
                inodes: Vec::new(),
                durable_names: names.clone(),
                names,
                meta_log: Vec::new(),
                meta_retired: 0,
                handles: Vec::new(),
                io_count: 0,
                crashed: false,
                next_op: 0,
                faults,
                injected: Vec::new(),
            })),
        }
    }

    /// Replaces the fault settings (for example to arm a new crash point
    /// after recovery).
    pub fn set_faults(&self, faults: DiskFaults) {
        self.st.borrow_mut().faults = faults;
    }

    /// The current fault settings.
    pub fn faults(&self) -> DiskFaults {
        self.st.borrow().faults.clone()
    }

    /// Every fault injected so far, oldest first.
    pub fn injected(&self) -> Vec<InjectedFault> {
        self.st.borrow().injected.clone()
    }

    /// Number of I/O operations issued so far.
    pub fn io_count(&self) -> u64 {
        self.st.borrow().io_count
    }

    /// `true` once a crash point has been reached and before the simulator
    /// applies the crash.
    pub fn has_crashed(&self) -> bool {
        self.st.borrow().crashed
    }

    /// Counts an I/O and applies the crash point and error injection.
    fn begin(&self, code: u64, detail: u64, inject_io_error: bool) -> Result<()> {
        let mut st = self.st.borrow_mut();
        st.io_count += 1;
        self.core.trace.record(Tag::DiskSubmit, code, detail);
        if st.crashed {
            return Err(SysError::Crashed);
        }
        if st.faults.crash_after_io == Some(st.io_count) {
            st.crashed = true;
            self.core.trace.record(Tag::Fault, 1, st.io_count);
            return Err(SysError::Crashed);
        }
        if inject_io_error && self.core.faults.chance_ppm(st.faults.io_error_ppm) {
            self.core.trace.record(Tag::Fault, 2, st.io_count);
            return Err(SysError::Io);
        }
        Ok(())
    }

    fn latency(&self) -> Sleep {
        let max = self.core.cfg.max_io_latency_ns;
        let mut ns = self.core.faults.below(max.max(1));
        if roll(&self.core.faults, self.st.borrow().faults.slow_io_ppm) {
            ns = ns.saturating_mul(100).max(max.saturating_mul(10));
            self.core.trace.record(Tag::Fault, 7, ns);
        }
        Sleep::new(Rc::clone(&self.core), ns)
    }

    fn inode_of(&self, f: FileId) -> Result<usize> {
        self.st
            .borrow()
            .handles
            .get(f.0 as usize)
            .copied()
            .flatten()
            .ok_or(SysError::BadHandle)
    }

    fn after_crash_check(&self) -> Result<()> {
        if self.st.borrow().crashed {
            Err(SysError::Crashed)
        } else {
            Ok(())
        }
    }

    fn short(&self, sectors: u64) -> u64 {
        let ppm = self.st.borrow().faults.short_io_ppm;
        if sectors > 1 && self.core.faults.chance_ppm(ppm) {
            self.core.trace.record(Tag::Fault, 3, sectors);
            1 + self.core.faults.below(sectors - 1)
        } else {
            sectors
        }
    }

    fn meta(&self, op: MetaOp) {
        let mut st = self.st.borrow_mut();
        apply_meta(&mut st.names, &op);
        st.meta_log.push(op);
    }

    fn lookup(&self, path: &str) -> Option<Entry> {
        self.st.borrow().names.get(path).cloned()
    }

    fn require_dir(&self, path: &str) -> Result<()> {
        match self.lookup(path) {
            Some(Entry::Dir) => Ok(()),
            Some(Entry::File(_)) => Err(SysError::InvalidInput("not a directory")),
            None => Err(SysError::NotFound),
        }
    }

    fn open_handle(&self, ino: usize) -> FileId {
        let mut st = self.st.borrow_mut();
        st.handles.push(Some(ino));
        FileId(u32::try_from(st.handles.len() - 1).unwrap_or(u32::MAX))
    }

    fn register(&self, ino: usize, first: u64, end: u64, data: Option<Vec<Sector>>) -> u64 {
        let mut st = self.st.borrow_mut();
        let id = st.next_op;
        st.next_op += 1;
        let inode = &mut st.inodes[ino];
        inode.check_overlap(first, end, data.is_some());
        inode.inflight.push(Inflight {
            id,
            first,
            end,
            data,
        });
        id
    }

    fn unregister(&self, ino: usize, id: u64) -> Option<Inflight> {
        let mut st = self.st.borrow_mut();
        let v = &mut st.inodes[ino].inflight;
        let pos = v.iter().position(|f| f.id == id)?;
        Some(v.swap_remove(pos))
    }

    /// Applies crash semantics to the device (called by the simulator after
    /// all tasks are destroyed).
    pub(crate) fn crash(&self) {
        let mut guard = self.st.borrow_mut();
        let st = &mut *guard;
        let rng = &self.core.faults;
        let torn_ppm = st.faults.torn_ppm;
        for inode in &mut st.inodes {
            // Must be computed before pending and in-flight data are consumed.
            let dirty_end = inode.dirty_end();
            let mut candidates: BTreeMap<u64, Vec<Sector>> = std::mem::take(&mut inode.pending);
            for f in inode.inflight.drain(..) {
                if let Some(data) = f.data {
                    for (i, sec) in data.into_iter().enumerate() {
                        candidates.entry(f.first + i as u64).or_default().push(sec);
                    }
                }
            }
            let zero: Sector = Rc::new([0u8; SECTOR]);
            for (s, versions) in candidates {
                let mut all = Vec::with_capacity(versions.len() + 1);
                all.push(
                    inode
                        .durable
                        .get(&s)
                        .cloned()
                        .unwrap_or_else(|| Rc::clone(&zero)),
                );
                all.extend(versions);
                #[allow(clippy::cast_possible_truncation)]
                let pick = |n: usize| rng.below(n as u64) as usize;
                let chosen = if all.len() >= 2 && rng.chance_ppm(torn_ppm) {
                    let (a, b) = (pick(all.len()), pick(all.len()));
                    let mut mixed = *all[a];
                    for (i, chunk) in mixed.as_chunks_mut::<TEAR>().0.iter_mut().enumerate() {
                        if rng.below(2) == 1 {
                            chunk.copy_from_slice(&all[b][i * TEAR..(i + 1) * TEAR]);
                        }
                    }
                    self.core.trace.record(Tag::Fault, 4, s);
                    Rc::new(mixed)
                } else {
                    Rc::clone(&all[pick(all.len())])
                };
                inode.durable.insert(s, chosen);
            }
            let lo = inode.durable_len.min(inode.current_len);
            let hi = inode.durable_len.max(inode.current_len).max(dirty_end);
            // Choose among sector boundaries in [lo, hi] plus `hi` itself.
            let steps = (hi - lo) / SECTOR_U64 + 1;
            let k = rng.below(steps + 1);
            let len = if k == steps {
                hi
            } else {
                (lo + k * SECTOR_U64).min(hi)
            };
            inode.durable_len = len;
            truncate_map(&mut inode.durable, len);
            inode.current = inode.durable.clone();
            inode.current_len = len;
        }
        let rot_ppm = st.faults.bit_rot_ppm;
        for ino in 0..st.inodes.len() {
            let mut sectors: Vec<u64> = st.inodes[ino].durable.keys().copied().collect();
            if sectors.is_empty() || !roll(rng, rot_ppm) {
                continue;
            }
            sectors.sort_unstable();
            #[allow(clippy::cast_possible_truncation)] // below(len) < len
            let s = sectors[rng.below(sectors.len() as u64) as usize];
            #[allow(clippy::cast_possible_truncation)] // below(SECTOR * 8) fits
            let bit = rng.below(SECTOR_U64 * 8) as usize;
            let inode = &mut st.inodes[ino];
            for map in [&mut inode.durable, &mut inode.current] {
                if let Some(sec) = map.get_mut(&s) {
                    Rc::make_mut(sec)[bit / 8] ^= 1 << (bit % 8);
                }
            }
            self.core.trace.record(Tag::Fault, 8, s);
            st.record(FaultKind::BitRot, ino, s);
        }
        #[allow(clippy::cast_possible_truncation)]
        let keep = rng.below(st.meta_log.len() as u64 + 1) as usize;
        for op in &st.meta_log[..keep] {
            apply_meta(&mut st.durable_names, op);
        }
        st.meta_retired += st.meta_log.len() as u64;
        st.meta_log.clear();
        st.names = st.durable_names.clone();
        st.handles.iter_mut().for_each(|h| *h = None);
        st.crashed = false;
        if st.faults.crash_after_io.is_some_and(|n| n <= st.io_count) {
            st.faults.crash_after_io = None;
        }
        self.core.trace.record(Tag::Crash, st.io_count, keep as u64);
    }

    /// Flips one bit of the durable and current content at `offset` of
    /// `path` (bit rot at rest). Returns `false` if the file or sector does
    /// not exist. Test helper for checksum verification.
    pub fn corrupt(&self, path: &str, offset: u64, bit: u8) -> bool {
        let Some(Entry::File(ino)) = self.lookup(path) else {
            return false;
        };
        let mut st = self.st.borrow_mut();
        let inode = &mut st.inodes[ino];
        let s = offset / SECTOR_U64;
        let byte = usize::try_from(offset % SECTOR_U64).unwrap_or(0);
        let mut hit = false;
        for map in [&mut inode.durable, &mut inode.current] {
            if let Some(sec) = map.get_mut(&s) {
                Rc::make_mut(sec)[byte] ^= 1 << (bit % 8);
                hit = true;
            }
        }
        hit
    }
}

impl SimDisk {
    /// `sync_dir` under [`DiskFaults::strict_dir_sync`]: commits, in journal
    /// order, only the changes whose entry (either entry, for a rename) is in
    /// `dir`; other changes stay in the journal.
    async fn sync_one_dir(&self, dir: &str) -> Result<()> {
        let snapshot = self.st.borrow().meta_log.len();
        let guard = MustComplete {
            core: &self.core,
            what: "sync_dir",
            done: false,
        };
        self.latency().await;
        guard.done();
        self.after_crash_check()?;
        let mut guard = self.st.borrow_mut();
        let st = &mut *guard;
        let in_dir = |op: &MetaOp| match op {
            MetaOp::Insert(p, _) | MetaOp::Remove(p) => parent(p) == dir,
            MetaOp::Rename(a, b) => parent(a) == dir || parent(b) == dir,
        };
        let limit = snapshot.min(st.meta_log.len());
        let mut kept = Vec::with_capacity(st.meta_log.len());
        for (i, op) in std::mem::take(&mut st.meta_log).into_iter().enumerate() {
            if i < limit && in_dir(&op) {
                apply_meta(&mut st.durable_names, &op);
                st.meta_retired += 1;
            } else {
                kept.push(op);
            }
        }
        st.meta_log = kept;
        self.core
            .trace
            .record(Tag::DiskDone, op::SYNC_DIR, st.meta_retired);
        Ok(())
    }
}

impl Disk for SimDisk {
    async fn create_dir(&self, path: &str) -> Result<()> {
        check_path(path)?;
        self.begin(op::META, 1, false)?;
        self.latency().await;
        self.after_crash_check()?;
        self.require_dir(parent(path))?;
        if self.lookup(path).is_some() {
            return Err(SysError::AlreadyExists);
        }
        self.meta(MetaOp::Insert(path.to_owned(), Entry::Dir));
        Ok(())
    }

    async fn create(&self, path: &str) -> Result<FileId> {
        check_path(path)?;
        self.begin(op::META, 2, false)?;
        self.latency().await;
        self.after_crash_check()?;
        self.require_dir(parent(path))?;
        if self.lookup(path).is_some() {
            return Err(SysError::AlreadyExists);
        }
        let ino = {
            let mut st = self.st.borrow_mut();
            st.inodes.push(Inode::default());
            st.inodes.len() - 1
        };
        self.meta(MetaOp::Insert(path.to_owned(), Entry::File(ino)));
        Ok(self.open_handle(ino))
    }

    async fn open(&self, path: &str) -> Result<FileId> {
        check_path(path)?;
        match self.lookup(path) {
            Some(Entry::File(ino)) => Ok(self.open_handle(ino)),
            Some(Entry::Dir) => Err(SysError::InvalidInput("is a directory")),
            None => Err(SysError::NotFound),
        }
    }

    async fn close(&self, file: FileId) -> Result<()> {
        let mut st = self.st.borrow_mut();
        match st.handles.get_mut(file.0 as usize) {
            Some(h @ Some(_)) => {
                *h = None;
                Ok(())
            }
            _ => Err(SysError::BadHandle),
        }
    }

    async fn read_at(
        &self,
        file: FileId,
        offset: u64,
        mut buf: AlignedBuf,
    ) -> (Result<usize>, AlignedBuf) {
        let ino = match self
            .inode_of(file)
            .and_then(|i| check_aligned(offset, buf.len()).map(|()| i))
        {
            Ok(i) => i,
            Err(e) => return (Err(e), buf),
        };
        if let Err(e) = self.begin(op::READ, ino as u64, true) {
            return (Err(e), buf);
        }
        let first = offset / SECTOR_U64;
        let sectors = self.short(buf.len() as u64 / SECTOR_U64);
        let id = self.register(ino, first, first + sectors, None);
        self.latency().await;
        self.unregister(ino, id);
        if let Err(e) = self.after_crash_check() {
            return (Err(e), buf);
        }
        let st = self.st.borrow();
        let inode = &st.inodes[ino];
        let avail = inode.current_len.saturating_sub(offset);
        let n = usize::try_from(avail.min(sectors * SECTOR_U64)).unwrap_or(0);
        for (i, chunk) in buf[..n].chunks_mut(SECTOR).enumerate() {
            match inode.current.get(&(first + i as u64)) {
                Some(sec) => chunk.copy_from_slice(&sec[..chunk.len()]),
                None => chunk.fill(0),
            }
        }
        self.core.trace.record(Tag::DiskDone, op::READ, n as u64);
        (Ok(n), buf)
    }

    async fn write_at(
        &self,
        file: FileId,
        offset: u64,
        buf: AlignedBuf,
    ) -> (Result<usize>, AlignedBuf) {
        let ino = match self
            .inode_of(file)
            .and_then(|i| check_aligned(offset, buf.len()).map(|()| i))
        {
            Ok(i) => i,
            Err(e) => return (Err(e), buf),
        };
        if let Err(e) = self.begin(op::WRITE, ino as u64, true) {
            return (Err(e), buf);
        }
        let first = offset / SECTOR_U64;
        let sectors = self.short(buf.len() as u64 / SECTOR_U64);
        if let Err(e) = self
            .st
            .borrow_mut()
            .check_space(ino, (first + sectors) * SECTOR_U64)
        {
            return (Err(e), buf);
        }
        let n = usize::try_from(sectors).unwrap_or(0);
        let (chunks, _) = buf.as_chunks::<SECTOR>();
        let data: Vec<Sector> = chunks[..n].iter().map(|c| Rc::new(*c)).collect();
        let id = self.register(ino, first, first + sectors, Some(data));
        let guard = MustComplete {
            core: &self.core,
            what: "write_at",
            done: false,
        };
        self.latency().await;
        guard.done();
        if let Err(e) = self.after_crash_check() {
            // The process crashed while this write was in flight; the crash
            // decides its fate.
            return (Err(e), buf);
        }
        let Some(done) = self.unregister(ino, id) else {
            return (Err(SysError::Crashed), buf);
        };
        let mut guard = self.st.borrow_mut();
        let st = &mut *guard;
        let lost = roll(&self.core.faults, st.faults.lost_write_ppm);
        let mut target = first;
        if roll(&self.core.faults, st.faults.misdirected_write_ppm) {
            // Anywhere within the file as it is, other than the intended place.
            let span = (st.inodes[ino].current_len / SECTOR_U64).max(first + sectors);
            let other = self.core.faults.below(span);
            if other != first {
                target = other;
                st.record(FaultKind::MisdirectedWrite, ino, first);
                self.core.trace.record(Tag::Fault, 9, first);
            }
        }
        if lost {
            st.record(FaultKind::LostWrite, ino, first);
            self.core.trace.record(Tag::Fault, 6, first);
        }
        let inode = &mut st.inodes[ino];
        for (i, sec) in done.data.unwrap_or_default().into_iter().enumerate() {
            let s = target + i as u64;
            inode.current.insert(s, Rc::clone(&sec));
            if !lost {
                inode.pending.entry(s).or_default().push(sec);
            }
        }
        inode.current_len = inode.current_len.max((target + sectors) * SECTOR_U64);
        self.core.trace.record(Tag::DiskDone, op::WRITE, sectors);
        (Ok(n * SECTOR), buf)
    }

    async fn fsync(&self, file: FileId) -> Result<()> {
        let ino = self.inode_of(file)?;
        self.begin(op::FSYNC, ino as u64, false)?;
        // Only writes completed before submission are covered.
        let (cut, len) = {
            let st = self.st.borrow();
            let inode = &st.inodes[ino];
            let cut: Vec<(u64, usize)> = inode.pending.iter().map(|(&s, v)| (s, v.len())).collect();
            (cut, inode.current_len)
        };
        let guard = MustComplete {
            core: &self.core,
            what: "fsync",
            done: false,
        };
        self.latency().await;
        guard.done();
        self.after_crash_check()?;
        let mut st = self.st.borrow_mut();
        let fail = self.core.faults.chance_ppm(st.faults.fsync_error_ppm);
        let inode = &mut st.inodes[ino];
        for (s, n) in cut {
            let Some(versions) = inode.pending.get_mut(&s) else {
                continue;
            };
            let n = n.min(versions.len());
            let synced: Vec<Sector> = versions.drain(..n).collect();
            if versions.is_empty() {
                inode.pending.remove(&s);
            }
            let Some(last) = synced.last() else { continue };
            // On failure each sector is independently lost or persisted.
            if !fail || self.core.faults.below(2) == 1 {
                inode.durable.insert(s, Rc::clone(last));
            }
        }
        if !fail || self.core.faults.below(2) == 1 {
            inode.durable_len = len;
            truncate_map(&mut inode.durable, len);
        }
        if fail {
            self.core.trace.record(Tag::Fault, 5, ino as u64);
            return Err(SysError::Io);
        }
        self.core.trace.record(Tag::DiskDone, op::FSYNC, ino as u64);
        Ok(())
    }

    async fn set_len(&self, file: FileId, len: u64) -> Result<()> {
        let ino = self.inode_of(file)?;
        check_len(len)?;
        self.begin(op::SET_LEN, len, false)?;
        self.latency().await;
        self.after_crash_check()?;
        let mut st = self.st.borrow_mut();
        st.check_space(ino, len)?;
        let inode = &mut st.inodes[ino];
        inode.current_len = len;
        truncate_map(&mut inode.current, len);
        Ok(())
    }

    async fn allocate(&self, file: FileId, offset: u64, len: u64) -> Result<()> {
        let ino = self.inode_of(file)?;
        let end = check_range(offset, len)?;
        self.begin(op::SET_LEN, end, false)?;
        self.latency().await;
        self.after_crash_check()?;
        let mut st = self.st.borrow_mut();
        st.check_space(ino, end)?;
        let inode = &mut st.inodes[ino];
        inode.current_len = inode.current_len.max(end);
        Ok(())
    }

    async fn len(&self, file: FileId) -> Result<u64> {
        let ino = self.inode_of(file)?;
        Ok(self.st.borrow().inodes[ino].current_len)
    }

    async fn remove(&self, path: &str) -> Result<()> {
        check_path(path)?;
        self.begin(op::META, 3, false)?;
        self.latency().await;
        self.after_crash_check()?;
        match self.lookup(path) {
            Some(Entry::File(_)) => {
                self.meta(MetaOp::Remove(path.to_owned()));
                Ok(())
            }
            Some(Entry::Dir) => Err(SysError::InvalidInput("is a directory")),
            None => Err(SysError::NotFound),
        }
    }

    async fn rename(&self, from: &str, to: &str) -> Result<()> {
        check_path(from)?;
        check_path(to)?;
        self.begin(op::META, 4, false)?;
        self.latency().await;
        self.after_crash_check()?;
        match self.lookup(from) {
            Some(Entry::File(_)) => {}
            Some(Entry::Dir) => return Err(SysError::InvalidInput("is a directory")),
            None => return Err(SysError::NotFound),
        }
        self.require_dir(parent(to))?;
        if matches!(self.lookup(to), Some(Entry::Dir)) {
            return Err(SysError::InvalidInput("is a directory"));
        }
        self.meta(MetaOp::Rename(from.to_owned(), to.to_owned()));
        Ok(())
    }

    async fn list(&self, dir: &str) -> Result<Vec<String>> {
        check_dir(dir)?;
        self.require_dir(dir)?;
        let st = self.st.borrow();
        let set: BTreeSet<String> = st
            .names
            .keys()
            .filter(|p| !p.is_empty() && parent(p) == dir)
            .map(|p| p.rsplit('/').next().unwrap_or(p).to_owned())
            .collect();
        Ok(set.into_iter().collect())
    }

    async fn sync_dir(&self, dir: &str) -> Result<()> {
        check_dir(dir)?;
        self.require_dir(dir)?;
        self.begin(op::SYNC_DIR, 0, false)?;
        if self.st.borrow().faults.strict_dir_sync {
            return self.sync_one_dir(dir).await;
        }
        let committed = {
            let st = self.st.borrow();
            st.meta_retired + st.meta_log.len() as u64
        };
        let guard = MustComplete {
            core: &self.core,
            what: "sync_dir",
            done: false,
        };
        self.latency().await;
        guard.done();
        self.after_crash_check()?;
        // Ordered journal: syncing commits every metadata change so far.
        // A concurrent sync_dir may already have committed part of the range.
        let mut st = self.st.borrow_mut();
        #[allow(clippy::cast_possible_truncation)] // bounded by meta_log.len()
        let n = committed.saturating_sub(st.meta_retired) as usize;
        st.meta_retired += n as u64;
        let ops: Vec<MetaOp> = st.meta_log.drain(..n).collect();
        for op in &ops {
            apply_meta(&mut st.durable_names, op);
        }
        self.core
            .trace
            .record(Tag::DiskDone, op::SYNC_DIR, committed);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_rules() {
        assert!(check_path("a/b.wal").is_ok());
        for bad in ["", "/a", "a/", "a//b", "./a", "a/../b"] {
            assert!(check_path(bad).is_err(), "{bad}");
        }
        assert_eq!(parent("a/b/c"), "a/b");
        assert_eq!(parent("a"), "");
    }

    #[test]
    fn alignment_rules() {
        assert!(check_aligned(0, SECTOR).is_ok());
        assert!(check_aligned(SECTOR_U64, 0).is_ok());
        assert!(check_aligned(1, SECTOR).is_err());
        assert!(check_aligned(0, 100).is_err());
    }

    #[test]
    fn truncate_zeroes_tail() {
        let mut m: FxHashMap<u64, Sector> = FxHashMap::default();
        m.insert(0, Rc::new([1u8; SECTOR]));
        m.insert(1, Rc::new([2u8; SECTOR]));
        truncate_map(&mut m, 100);
        assert_eq!(m.len(), 1);
        assert_eq!(m[&0][99], 1);
        assert_eq!(m[&0][100], 0);
        truncate_map(&mut m, 0);
        assert!(m.is_empty());
    }

    #[test]
    fn meta_replay() {
        let mut n = BTreeMap::new();
        apply_meta(&mut n, &MetaOp::Insert("a".into(), Entry::File(0)));
        apply_meta(&mut n, &MetaOp::Rename("a".into(), "b".into()));
        apply_meta(&mut n, &MetaOp::Rename("missing".into(), "c".into()));
        assert_eq!(n.get("b"), Some(&Entry::File(0)));
        apply_meta(&mut n, &MetaOp::Remove("b".into()));
        assert!(n.is_empty());
    }
}
