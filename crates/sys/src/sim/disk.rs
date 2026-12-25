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
//!   to entries of `d`, and a crash keeps each change or not by itself (as
//!   far as what it depends on is kept), so a missing sync is caught.
//! * Phase 1 faults (decision P1-D12): a write that completes but never
//!   becomes durable (lost after `fsync`), a write that lands at another
//!   sector (misdirected), a bit flipped in durable data at a crash (bit
//!   rot), a capacity limit (disk full) and occasional slow operations.
//! * For the manifest (P1-A18): a write that is dropped at once, so that
//!   reads return the old contents, and a write of one file that lands in
//!   another ([`SimDisk::misdirect_write`]).
//!   Every injected fault is recorded in [`SimDisk::injected`] so a checker
//!   can classify what it observes.
//! * Direct-I/O alignment is enforced: offsets and lengths must be
//!   multiples of 4 KiB.
//! * Two in-flight operations on overlapping ranges where at least one is a
//!   write is an engine bug and panics.
//!
//! # Complexity
//! Reads and writes cost O(sectors touched); with a capacity, a write that
//! grows a file adds O(F log F + H) for F named files and H handles ever
//! opened. `fsync` costs O(dirty sectors + the file's durable sectors). A
//! crash costs O(sectors held + metadata log): it rebuilds every file the
//! disk has seen, also removed ones, whose sectors stay allocated for the
//! life of the disk. That is bounded by one seed's workload, so the
//! simulator does not keep counts or free lists for it (review 1B).

#![allow(clippy::unused_async_trait_impl)] // trait methods that complete synchronously

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use columnite_base::hash::FxHashMap;

use super::runtime::{Core, Sleep, Tag, Trace};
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
    /// Probability that a completed write is dropped and reads return the old
    /// contents at once, so that reading back finds it. The file still grows.
    pub dropped_write_ppm: u32,
    /// Probability that a completed write lands at a different, randomly
    /// chosen sector range of the same file instead of the requested one.
    /// The two ranges may overlap, as with a write that is off by a sector:
    /// requested sectors inside the other range then hold shifted data.
    pub misdirected_write_ppm: u32,
    /// Probability that a completed write also lands, as a copy, at a
    /// randomly chosen sector range inside the file [`Self::stray_into`]:
    /// the target half of a misdirected write without its lost source.
    /// Durable when the file written to is synced.
    pub stray_write_ppm: u32,
    /// The file that stray copies land in. Empty: none.
    pub stray_into: &'static str,
    /// Probability, per file and crash, that one bit of one durable sector
    /// flips.
    pub bit_rot_ppm: u32,
    /// Only files whose path starts with this can have bit rot. Empty: all.
    pub bit_rot_in: &'static str,
    /// Total bytes the device can hold, summed over file lengths. Growing a
    /// file beyond it fails with [`SysError::NoSpace`].
    pub capacity: Option<u64>,
    /// The largest length of a file. Growing a file beyond it fails with
    /// [`SysError::TooLarge`], as `EFBIG` does on Linux.
    pub max_file_len: Option<u64>,
    /// Probability that an operation takes 100 times the normal latency.
    pub slow_io_ppm: u32,
    /// `sync_dir(d)` commits only metadata changes to entries of `d`
    /// (rename: of either parent) instead of the whole journal, and a crash
    /// keeps any set of pending changes that is closed under dependencies.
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
    /// A completed write that was dropped, which reads show at once.
    DroppedWrite,
    /// A write that landed at another sector, or in another file.
    MisdirectedWrite,
    /// A write that landed where it was meant to, and as a copy elsewhere.
    StrayWrite,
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
    /// Number of sectors affected: those of the write, 1 for bit rot, 0 for
    /// a full disk. A write misdirected into a shorter file lands only on
    /// the sectors that file has, possibly none; this still counts the
    /// write's.
    pub sectors: u64,
    /// Where a misdirected write landed instead: the first of `sectors`
    /// sectors. `None` for every other fault.
    pub landed: Option<u64>,
    /// The other file, if the write landed in one
    /// ([`SimDisk::misdirect_write`]).
    pub landed_in: Option<String>,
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

/// A request to change names, checked and applied when it completes.
#[derive(Clone, Debug)]
enum NameChange {
    CreateDir(String),
    Create(String),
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
    /// Sectors of other files that writes of this one landed on since the
    /// last sync, with the version that landed. The device writes them out
    /// with this file's `fsync`; they stay here until one completes.
    strays: Vec<(usize, u64, Sector)>,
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
    /// Sequence number of each `meta_log` entry (the order of the changes).
    meta_seqs: Vec<u64>,
    /// Sequence number of the next metadata change.
    meta_next: u64,
    /// Journal entries committed or discarded so far. Without
    /// [`DiskFaults::strict_dir_sync`] they always leave from the front of
    /// `meta_log`, so a sequence number `n` names the `n`-th change.
    meta_retired: u64,
    handles: Vec<Option<usize>>,
    io_count: u64,
    /// Those that failed because of `DiskFaults::io_error_ppm`.
    io_errors: u64,
    crashed: bool,
    next_op: u64,
    /// Name changes submitted and not completed, oldest first.
    names_inflight: Vec<(u64, NameChange)>,
    faults: DiskFaults,
    injected: Vec<InjectedFault>,
    misdirect: Option<Misdirect>,
}

/// An armed [`SimDisk::misdirect_write`].
struct Misdirect {
    from: String,
    to: String,
    /// Writes of `from` that still go to the right place.
    skip: u32,
}

impl State {
    fn path_of(&self, ino: usize) -> Option<String> {
        self.names
            .iter()
            .find(|(_, e)| **e == Entry::File(ino))
            .map(|(p, _)| p.clone())
    }

    fn record(
        &mut self,
        kind: FaultKind,
        ino: usize,
        sector: u64,
        sectors: u64,
        landed: Option<u64>,
    ) {
        let path = self.path_of(ino);
        self.injected.push(InjectedFault {
            kind,
            path,
            sector,
            sectors,
            landed,
            landed_in: None,
        });
    }

    /// Puts the sectors of a write of `ino` into the file `to`, from the
    /// sector `first` on.
    fn land_elsewhere(&mut self, ino: usize, to: usize, first: u64, data: Vec<Sector>) {
        let end = self.inodes[to].current_len.div_ceil(SECTOR_U64);
        for (s, sec) in (first..end).zip(data) {
            self.inodes[to].current.insert(s, Rc::clone(&sec));
            self.inodes[to]
                .pending
                .entry(s)
                .or_default()
                .push(Rc::clone(&sec));
            self.inodes[ino].strays.push((to, s, sec));
        }
    }

    /// Takes the armed misdirection if it is due for this write of `ino`.
    ///
    /// # Returns
    /// The file it lands in.
    fn take_misdirect(&mut self, ino: usize) -> Option<(usize, String)> {
        let armed = self.misdirect.as_mut()?;
        if self.names.get(&armed.from) != Some(&Entry::File(ino)) {
            return None;
        }
        if armed.skip > 0 {
            armed.skip -= 1;
            return None;
        }
        let &Entry::File(to) = self.names.get(&armed.to)? else {
            return None;
        };
        Some((to, self.misdirect.take()?.to))
    }

    fn require_dir(&self, path: &str) -> Result<()> {
        match self.names.get(path) {
            Some(Entry::Dir) => Ok(()),
            Some(Entry::File(_)) => Err(SysError::InvalidInput("not a directory")),
            None => Err(SysError::NotFound),
        }
    }

    fn require_file(&self, path: &str) -> Result<()> {
        match self.names.get(path) {
            Some(Entry::File(_)) => Ok(()),
            Some(Entry::Dir) => Err(SysError::InvalidInput("is a directory")),
            None => Err(SysError::NotFound),
        }
    }

    /// Applies a name change to the visible names and the journal, if it is
    /// valid now.
    fn change_name(&mut self, change: &NameChange) -> Result<Option<usize>> {
        let mut created = None;
        let op = match change {
            NameChange::CreateDir(p) | NameChange::Create(p) => {
                self.require_dir(parent(p))?;
                if self.names.contains_key(p) {
                    return Err(SysError::AlreadyExists);
                }
                let entry = if matches!(change, NameChange::Create(_)) {
                    self.inodes.push(Inode::default());
                    created = Some(self.inodes.len() - 1);
                    Entry::File(self.inodes.len() - 1)
                } else {
                    Entry::Dir
                };
                MetaOp::Insert(p.clone(), entry)
            }
            NameChange::Remove(p) => {
                self.require_file(p)?;
                MetaOp::Remove(p.clone())
            }
            NameChange::Rename(from, to) => {
                self.require_file(from)?;
                self.require_dir(parent(to))?;
                if matches!(self.names.get(to), Some(Entry::Dir)) {
                    return Err(SysError::InvalidInput("is a directory"));
                }
                MetaOp::Rename(from.clone(), to.clone())
            }
        };
        apply_meta(&mut self.names, &op);
        self.meta_log.push(op);
        self.meta_seqs.push(self.meta_next);
        self.meta_next += 1;
        debug_assert_eq!(self.meta_log.len(), self.meta_seqs.len());
        Ok(created)
    }

    /// Decides the fate of the name changes in flight when the process dies:
    /// each one is applied or not. One that is no longer valid has failed.
    fn settle_names(&mut self, rng: &impl Rng) {
        for (_, change) in std::mem::take(&mut self.names_inflight) {
            if rng.below(2) == 1 {
                let _ = self.change_name(&change);
            }
        }
    }

    /// What a restart does after a crash and after a kill: no handle is left,
    /// and a crash point that was reached is used up.
    fn restart(&mut self) {
        self.handles.iter_mut().for_each(|h| *h = None);
        self.crashed = false;
        if self
            .faults
            .crash_after_io
            .is_some_and(|n| n <= self.io_count)
        {
            self.faults.crash_after_io = None;
        }
    }

    /// Fails with `NoSpace` if growing `ino` to `new_len` exceeds capacity;
    /// the refusal is a fault in the trace too.
    fn check_space(&mut self, trace: &Trace, ino: usize, new_len: u64) -> Result<()> {
        if self.faults.max_file_len.is_some_and(|max| new_len > max) {
            return Err(SysError::TooLarge);
        }
        let Some(cap) = self.faults.capacity else {
            return Ok(());
        };
        // Overwriting or shrinking takes no space, even on a device that is
        // over capacity (after the capacity was lowered).
        if new_len <= self.space_of(ino) {
            return Ok(());
        }
        if self.space(Some((ino, new_len))) > cap {
            self.record(FaultKind::DiskFull, ino, new_len / SECTOR_U64, 0, None);
            trace.record(Tag::Fault, 12, new_len);
            return Err(SysError::NoSpace);
        }
        Ok(())
    }

    /// Bytes in use, also if a file had a certain length.
    fn space(&self, grown: Option<(usize, u64)>) -> u64 {
        // Space is held by files that have a name or an open handle; a
        // removed and closed file frees its space. In-flight writes count.
        let mut live: BTreeSet<usize> = self
            .names
            .values()
            .filter_map(|e| match e {
                Entry::File(i) => Some(*i),
                Entry::Dir => None,
            })
            .collect();
        live.extend(self.handles.iter().flatten().copied());
        live.extend(grown.map(|(ino, _)| ino));
        live.into_iter()
            .map(|i| {
                let len = self.space_of(i);
                match grown {
                    Some((ino, new_len)) if i == ino => len.max(new_len),
                    _ => len,
                }
            })
            .fold(0, u64::saturating_add)
    }

    /// Bytes that `ino` holds, writes in flight included.
    fn space_of(&self, ino: usize) -> u64 {
        let n = &self.inodes[ino];
        let inflight = n
            .inflight
            .iter()
            .filter(|f| f.data.is_some())
            .map(|f| f.end * SECTOR_U64)
            .max()
            .unwrap_or(0);
        n.current_len.max(inflight)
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

/// Forgets a name change when its future ends. If the process is killed or
/// has crashed instead, the change stays registered for
/// [`State::settle_names`].
struct NameInFlight<'a> {
    disk: &'a SimDisk,
    id: u64,
}

impl Drop for NameInFlight<'_> {
    fn drop(&mut self) {
        if self.disk.core.tearing_down() {
            return;
        }
        let mut st = self.disk.st.borrow_mut();
        if !st.crashed {
            st.names_inflight.retain(|(id, _)| *id != self.id);
        }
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
                meta_seqs: Vec::new(),
                meta_next: 0,
                meta_retired: 0,
                handles: Vec::new(),
                io_count: 0,
                io_errors: 0,
                crashed: false,
                next_op: 0,
                names_inflight: Vec::new(),
                faults,
                injected: Vec::new(),
                misdirect: None,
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

    /// Puts one write of the file `from` into the file `to`, at the same
    /// offset: the first one that completes after `skip` others, while both
    /// files exist. Sectors beyond the end of `to` are lost. An `fsync` of
    /// `from` makes it durable. Replaces a misdirection armed before.
    ///
    /// # Panics
    /// If `from` and `to` are the same path.
    pub fn misdirect_write(&self, from: &str, to: &str, skip: u32) {
        assert_ne!(from, to, "a write of a file that lands in that file");
        self.st.borrow_mut().misdirect = Some(Misdirect {
            from: from.to_owned(),
            to: to.to_owned(),
            skip,
        });
    }

    /// Bytes in use, as counted against [`DiskFaults::capacity`].
    pub fn used(&self) -> u64 {
        self.st.borrow().space(None)
    }

    /// Number of I/O operations issued so far.
    pub fn io_count(&self) -> u64 {
        self.st.borrow().io_count
    }

    /// Number of I/Os that failed because of [`DiskFaults::io_error_ppm`].
    pub fn io_errors(&self) -> u64 {
        self.st.borrow().io_errors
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
            st.io_errors += 1;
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

    /// Runs a name change: submission, latency, then the change itself.
    ///
    /// # Returns
    /// The inode of a created file.
    async fn change_name(&self, detail: u64, change: NameChange) -> Result<Option<usize>> {
        self.begin(op::META, detail, false)?;
        let id = {
            let mut st = self.st.borrow_mut();
            let id = st.next_op;
            st.next_op += 1;
            st.names_inflight.push((id, change.clone()));
            id
        };
        let in_flight = NameInFlight { disk: self, id };
        self.latency().await;
        self.after_crash_check()?;
        drop(in_flight);
        self.st.borrow_mut().change_name(&change)
    }

    fn lookup(&self, path: &str) -> Option<Entry> {
        self.st.borrow().names.get(path).cloned()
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
        st.settle_names(rng);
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
            inode.strays.clear();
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
        let keep = crash_keeps(&st.meta_log, st.faults.strict_dir_sync, rng);
        for (op, _) in st.meta_log.iter().zip(&keep).filter(|(_, k)| **k) {
            apply_meta(&mut st.durable_names, op);
        }
        st.meta_retired += st.meta_log.len() as u64;
        st.meta_log.clear();
        st.meta_seqs.clear();
        st.names = st.durable_names.clone();
        // Bit rot after the names are settled, so a fault is recorded under
        // the name the file has after the restart; only bytes inside the
        // file can rot.
        let (rot_ppm, rot_in) = (st.faults.bit_rot_ppm, st.faults.bit_rot_in);
        // Without rot nothing below draws, so skipping it changes no trace.
        let rotting = if rot_ppm == 0 { 0 } else { st.inodes.len() };
        for ino in 0..rotting {
            // A removed file is gone from the device.
            if !st.path_of(ino).is_some_and(|p| p.starts_with(rot_in)) {
                continue;
            }
            let len = st.inodes[ino].durable_len;
            let mut sectors: Vec<u64> = st.inodes[ino]
                .durable
                .keys()
                .copied()
                .filter(|&s| s * SECTOR_U64 < len)
                .collect();
            if sectors.is_empty() || !roll(rng, rot_ppm) {
                continue;
            }
            sectors.sort_unstable();
            #[allow(clippy::cast_possible_truncation)] // below(len) < len
            let s = sectors[rng.below(sectors.len() as u64) as usize];
            let in_sector = (len - s * SECTOR_U64).min(SECTOR_U64);
            #[allow(clippy::cast_possible_truncation)] // below(SECTOR * 8) fits
            let bit = rng.below(in_sector * 8) as usize;
            let inode = &mut st.inodes[ino];
            for map in [&mut inode.durable, &mut inode.current] {
                if let Some(sec) = map.get_mut(&s) {
                    Rc::make_mut(sec)[bit / 8] ^= 1 << (bit % 8);
                }
            }
            self.core.trace.record(Tag::Fault, 8, s);
            st.record(FaultKind::BitRot, ino, s, 1, None);
        }
        st.restart();
        let kept = keep.iter().filter(|k| **k).count() as u64;
        self.core.trace.record(Tag::Crash, st.io_count, kept);
    }

    /// Draws whether a completed write of `ino` also lands, as a copy, in
    /// the file [`DiskFaults::stray_into`], and puts it there.
    fn stray(&self, st: &mut State, ino: usize, first: u64, data: &[Sector]) {
        let sectors = data.len() as u64;
        let path = st.faults.stray_into;
        if sectors == 0 || path.is_empty() || !roll(&self.core.faults, st.faults.stray_write_ppm) {
            return;
        }
        let Some(&Entry::File(to)) = st.names.get(path) else {
            return;
        };
        // Inside the file as it is, never where the write itself went.
        let span = st.inodes[to].current_len / SECTOR_U64;
        if span < sectors {
            return;
        }
        let at = self.core.faults.below(span - sectors + 1);
        if to == ino && at == first {
            return;
        }
        st.record(FaultKind::StrayWrite, ino, first, sectors, Some(at));
        if let Some(fault) = st.injected.last_mut() {
            fault.landed_in = Some(path.to_owned());
        }
        self.core.trace.record(Tag::Fault, 12, at);
        if to == ino {
            let inode = &mut st.inodes[ino];
            for (s, sec) in (at..).zip(data) {
                inode.current.insert(s, Rc::clone(sec));
                inode.pending.entry(s).or_default().push(Rc::clone(sec));
            }
        } else {
            st.land_elsewhere(ino, to, at, data.to_vec());
        }
    }

    /// Draws whether a completed write of `ino` lands elsewhere in the file.
    ///
    /// # Returns
    /// The first sector it lands on.
    fn misdirect_within(&self, st: &mut State, ino: usize, first: u64, sectors: u64) -> u64 {
        let mut target = first;
        if sectors > 0 && roll(&self.core.faults, st.faults.misdirected_write_ppm) {
            // Anywhere inside the file (as it is, or as this write extends
            // it) other than the intended place.
            let span = (st.inodes[ino].current_len / SECTOR_U64).max(first + sectors);
            let other = self.core.faults.below(span - sectors + 1);
            if other != first {
                target = other;
                st.record(
                    FaultKind::MisdirectedWrite,
                    ino,
                    first,
                    sectors,
                    Some(target),
                );
                self.core.trace.record(Tag::Fault, 9, first);
            }
        }
        target
    }

    /// Applies the death of the process to the device (called by the
    /// simulator after all tasks are destroyed). The operating system lives
    /// on: names and completed writes stay, and what is not synced stays
    /// pending, so that a later [`SimDisk::crash`] can still lose it. Each
    /// sector of a write in flight, and each name change in flight, is
    /// applied or not.
    ///
    /// All I/O of the dead process is over when this returns.
    pub(crate) fn kill(&self) {
        let mut guard = self.st.borrow_mut();
        let st = &mut *guard;
        let rng = &self.core.faults;
        st.settle_names(rng);
        for inode in &mut st.inodes {
            for f in std::mem::take(&mut inode.inflight) {
                for (s, sec) in (f.first..).zip(f.data.into_iter().flatten()) {
                    if rng.below(2) == 1 {
                        inode.current.insert(s, Rc::clone(&sec));
                        inode.pending.entry(s).or_default().push(sec);
                        inode.current_len = inode.current_len.max((s + 1) * SECTOR_U64);
                    }
                }
            }
        }
        st.restart();
        self.core.trace.record(Tag::Kill, st.io_count, 0);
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

    /// What reads of `path` return now, from its start to its length.
    /// `None` if there is no such file. Test helper for checkers that judge
    /// what is on the disk.
    ///
    /// # Complexity
    /// O(length).
    pub fn contents(&self, path: &str) -> Option<Vec<u8>> {
        let Some(Entry::File(ino)) = self.lookup(path) else {
            return None;
        };
        let st = self.st.borrow();
        let inode = &st.inodes[ino];
        let len = usize::try_from(inode.current_len).ok()?;
        let mut out = vec![0; len];
        for (i, chunk) in out.chunks_mut(SECTOR).enumerate() {
            if let Some(sector) = inode.current.get(&(i as u64)) {
                chunk.copy_from_slice(&sector[..chunk.len()]);
            }
        }
        Some(out)
    }
}

impl SimDisk {
    /// `sync_dir` under [`DiskFaults::strict_dir_sync`]. Commits, in journal
    /// order, the changes made before the call whose entry (either entry, for
    /// a rename) is in `dir`, together with every earlier change to the same
    /// paths they depend on. A change stays in the journal while the creation
    /// of one of its ancestor directories is not durable, so a missing
    /// `sync_dir` of a parent is caught.
    async fn sync_one_dir(&self, dir: &str) -> Result<()> {
        let cutoff = self.st.borrow().meta_next;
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
        let commit = strict_commit_set(&st.meta_log, &st.meta_seqs, dir, cutoff);
        let log = std::mem::take(&mut st.meta_log);
        let seqs = std::mem::take(&mut st.meta_seqs);
        for ((op, seq), c) in log.into_iter().zip(seqs).zip(commit) {
            if c {
                apply_meta(&mut st.durable_names, &op);
                st.meta_retired += 1;
            } else {
                st.meta_log.push(op);
                st.meta_seqs.push(seq);
            }
        }
        self.core
            .trace
            .record(Tag::DiskDone, op::SYNC_DIR, st.meta_retired);
        Ok(())
    }
}

/// The paths a journal entry names.
fn op_paths(op: &MetaOp) -> [Option<&str>; 2] {
    match op {
        MetaOp::Insert(p, _) | MetaOp::Remove(p) => [Some(p), None],
        MetaOp::Rename(a, b) => [Some(a), Some(b)],
    }
}

/// `true` if `a` and `b` name a common path.
fn shares_path(a: &MetaOp, b: &MetaOp) -> bool {
    op_paths(a)
        .iter()
        .flatten()
        .any(|p| op_paths(b).iter().flatten().any(|q| p == q))
}

/// `true` if `a` creates a directory that is an ancestor of a path of `b`.
fn creates_ancestor(a: &MetaOp, b: &MetaOp) -> bool {
    let MetaOp::Insert(d, Entry::Dir) = a else {
        return false;
    };
    op_paths(b)
        .iter()
        .flatten()
        .any(|p| p.len() > d.len() && p.starts_with(d.as_str()) && p.as_bytes()[d.len()] == b'/')
}

/// Which journal entries a strict `sync_dir(dir)`, submitted when the next
/// sequence number was `cutoff`, commits (see [`SimDisk::sync_one_dir`]).
///
/// # Complexity
/// O(n²) in the journal length, which syncs and crashes keep short.
fn strict_commit_set(log: &[MetaOp], seqs: &[u64], dir: &str, cutoff: u64) -> Vec<bool> {
    let in_dir = |op: &MetaOp| op_paths(op).iter().flatten().any(|p| parent(p) == dir);
    let n = log.len();
    // Wanted: the directory's own changes and, transitively, earlier changes
    // to the same paths.
    let mut want: Vec<bool> = (0..n)
        .map(|i| seqs[i] < cutoff && in_dir(&log[i]))
        .collect();
    for j in (0..n).rev() {
        if want[j] {
            for i in 0..j {
                if shares_path(&log[i], &log[j]) {
                    want[i] = true;
                }
            }
        }
    }
    committable(log, &want)
}

/// Which pending name changes a crash keeps. An ordered journal keeps a
/// prefix; under strict directory syncs each change is kept or not by
/// itself (D5), as far as what it depends on was kept too.
fn crash_keeps(log: &[MetaOp], strict: bool, rng: &impl Rng) -> Vec<bool> {
    if strict {
        let want: Vec<bool> = log.iter().map(|_| rng.below(2) == 1).collect();
        committable(log, &want)
    } else {
        #[allow(clippy::cast_possible_truncation)]
        let n = rng.below(log.len() as u64 + 1) as usize;
        (0..log.len()).map(|i| i < n).collect()
    }
}

/// Of the `wanted` journal entries, those whose ancestors' creations and
/// same-path predecessors are durable already or committed with them.
fn committable(log: &[MetaOp], want: &[bool]) -> Vec<bool> {
    let mut commit = vec![false; log.len()];
    for i in 0..log.len() {
        commit[i] = want[i]
            && (0..i).all(|k| {
                commit[k] || !(creates_ancestor(&log[k], &log[i]) || shares_path(&log[k], &log[i]))
            });
    }
    commit
}

impl Disk for SimDisk {
    async fn create_dir(&self, path: &str) -> Result<()> {
        check_path(path)?;
        self.change_name(1, NameChange::CreateDir(path.to_owned()))
            .await?;
        Ok(())
    }

    async fn create(&self, path: &str) -> Result<FileId> {
        check_path(path)?;
        let ino = self
            .change_name(2, NameChange::Create(path.to_owned()))
            .await?
            .ok_or(SysError::Io)?;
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
        if let Err(e) =
            self.st
                .borrow_mut()
                .check_space(&self.core.trace, ino, (first + sectors) * SECTOR_U64)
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
        // An armed misdirection counts every completed write; empty ones lose nothing.
        let misdirect = st.take_misdirect(ino);
        let lost = sectors > 0 && roll(&self.core.faults, st.faults.lost_write_ppm);
        if misdirect.is_none()
            && sectors > 0
            && roll(&self.core.faults, st.faults.dropped_write_ppm)
        {
            st.record(FaultKind::DroppedWrite, ino, first, sectors, None);
            self.core.trace.record(Tag::Fault, 10, first);
            let inode = &mut st.inodes[ino];
            inode.current_len = inode.current_len.max((first + sectors) * SECTOR_U64);
            return (Ok(n * SECTOR), buf);
        }
        if let Some((to, path)) = misdirect {
            st.record(
                FaultKind::MisdirectedWrite,
                ino,
                first,
                sectors,
                Some(first),
            );
            if let Some(fault) = st.injected.last_mut() {
                fault.landed_in = Some(path);
            }
            self.core.trace.record(Tag::Fault, 11, first);
            st.land_elsewhere(ino, to, first, done.data.unwrap_or_default());
            let inode = &mut st.inodes[ino];
            inode.current_len = inode.current_len.max((first + sectors) * SECTOR_U64);
            return (Ok(n * SECTOR), buf);
        }
        let target = self.misdirect_within(st, ino, first, sectors);
        let lost = lost && target == first; // one fault per write
        // Copied only when strays are on: most runs never draw one.
        let copies = match (&done.data, st.faults.stray_write_ppm) {
            (Some(data), 1..) => data.clone(),
            _ => Vec::new(),
        };
        if lost {
            st.record(FaultKind::LostWrite, ino, first, sectors, None);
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
        // The file system records the intended length wherever the data went.
        inode.current_len = inode.current_len.max((first + sectors) * SECTOR_U64);
        if !lost && target == first {
            self.stray(st, ino, first, &copies);
        }
        self.core.trace.record(Tag::DiskDone, op::WRITE, sectors);
        (Ok(n * SECTOR), buf)
    }

    async fn fsync(&self, file: FileId) -> Result<()> {
        let ino = self.inode_of(file)?;
        self.begin(op::FSYNC, ino as u64, false)?;
        // Only writes completed before submission are covered.
        let (cut, strays, len) = {
            let st = self.st.borrow();
            let inode = &st.inodes[ino];
            let cut: Vec<(u64, usize)> = inode.pending.iter().map(|(&s, v)| (s, v.len())).collect();
            (cut, inode.strays.clone(), inode.current_len)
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
        for (s, n) in cut {
            let inode = &mut st.inodes[ino];
            let Some(versions) = inode.pending.get_mut(&s) else {
                continue;
            };
            let n = n.min(versions.len());
            let synced: Vec<Sector> = versions.drain(..n).collect();
            if versions.is_empty() {
                inode.pending.remove(&s);
            }
            let Some(last) = synced.last() else { continue };
            // On failure each sector is independently lost, persisted or
            // torn between its durable content and the new version.
            let fate = if fail { self.core.faults.below(3) } else { 1 };
            if fate == 1 {
                inode.durable.insert(s, Rc::clone(last));
            } else if fate == 2 {
                let old = inode.durable.get(&s).map_or([0; SECTOR], |d| **d);
                let mut mixed = old;
                for (i, chunk) in mixed.as_chunks_mut::<TEAR>().0.iter_mut().enumerate() {
                    if self.core.faults.below(2) == 1 {
                        chunk.copy_from_slice(&last[i * TEAR..(i + 1) * TEAR]);
                    }
                }
                inode.durable.insert(s, Rc::new(mixed));
            }
        }
        // A stray covers only itself: later writes of the other file to the
        // sector stay pending, and earlier ones are behind it.
        st.inodes[ino]
            .strays
            .retain(|(_, _, sec)| !strays.iter().any(|(_, _, taken)| Rc::ptr_eq(sec, taken)));
        for (to, s, sec) in strays {
            let inode = &mut st.inodes[to];
            let Some(versions) = inode.pending.get_mut(&s) else {
                continue;
            };
            let Some(at) = versions.iter().position(|v| Rc::ptr_eq(v, &sec)) else {
                continue;
            };
            if !fail || self.core.faults.below(2) == 1 {
                versions.drain(..=at);
                inode.durable.insert(s, sec);
            } else {
                versions.remove(at);
            }
            if versions.is_empty() {
                inode.pending.remove(&s);
            }
        }
        let inode = &mut st.inodes[ino];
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
        st.check_space(&self.core.trace, ino, len)?;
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
        st.check_space(&self.core.trace, ino, end)?;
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
        self.change_name(3, NameChange::Remove(path.to_owned()))
            .await?;
        Ok(())
    }

    async fn rename(&self, from: &str, to: &str) -> Result<()> {
        check_path(from)?;
        check_path(to)?;
        self.change_name(4, NameChange::Rename(from.to_owned(), to.to_owned()))
            .await?;
        Ok(())
    }

    async fn list(&self, dir: &str) -> Result<Vec<String>> {
        check_dir(dir)?;
        self.st.borrow().require_dir(dir)?;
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
        self.st.borrow().require_dir(dir)?;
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
        st.meta_seqs.drain(..n);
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

    fn ins(p: &str) -> MetaOp {
        MetaOp::Insert(p.into(), Entry::File(0))
    }

    fn mkdir(p: &str) -> MetaOp {
        MetaOp::Insert(p.into(), Entry::Dir)
    }

    #[test]
    fn strict_commit_follows_dependencies() {
        let seqs = |n: u64| (0..n).collect::<Vec<_>>();
        // A rename into `b` brings the creation of its source with it.
        let log = [
            ins("a/tmp"),
            MetaOp::Rename("a/tmp".into(), "b/final".into()),
        ];
        assert_eq!(strict_commit_set(&log, &seqs(2), "b", 2), vec![true, true]);
        // ...and a later sync of `a` finds nothing left that undoes it.
        assert_eq!(
            strict_commit_set(&log[..0], &[], "a", 2),
            Vec::<bool>::new()
        );
        // A rename over an existing name commits the earlier creation first.
        let log = [ins("d2/y"), MetaOp::Rename("d1/x".into(), "d2/y".into())];
        assert_eq!(strict_commit_set(&log, &seqs(2), "d1", 2), vec![true, true]);
        // Changes made after the sync was submitted stay in the journal.
        let log = [ins("d2/early"), ins("d2/late")];
        assert_eq!(strict_commit_set(&log, &[5, 9], "d2", 6), vec![true, false]);
        // A file in a directory whose creation is not durable stays too.
        let log = [mkdir("d"), ins("d/f")];
        assert_eq!(
            strict_commit_set(&log, &seqs(2), "d", 2),
            vec![false, false]
        );
        // Syncing the parent first makes both committable in turn.
        assert_eq!(strict_commit_set(&log, &seqs(2), "", 2), vec![true, false]);
        assert_eq!(strict_commit_set(&log[1..], &[1], "d", 2), vec![true]);
        // Nested: `d/e/f` waits for `d` as well as `d/e`; names that merely
        // share a prefix are not ancestors.
        let log = [mkdir("d"), mkdir("dx"), ins("dx/f")];
        assert_eq!(
            strict_commit_set(&log, &seqs(3), "dx", 3),
            vec![false, false, false]
        );
        assert!(!creates_ancestor(&mkdir("d"), &ins("dx/f")));
        assert!(creates_ancestor(&mkdir("d"), &ins("d/e/f")));
        assert!(!creates_ancestor(&ins("d"), &ins("d/f")));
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
