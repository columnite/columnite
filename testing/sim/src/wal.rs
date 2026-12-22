// SPDX-License-Identifier: AGPL-3.0-only

//! The write-ahead log under crashes, kills, I/O errors and full disks
//! (P1-A17, Verification).
//!
//! Each seed is one database that goes through several rounds. In a round
//! the log is opened, several tasks append groups and wait for them, one
//! takes checkpoints and removes segments, and the round ends in a crash,
//! the death of the process, a stop or a clean close. The manifest is a value
//! of the model: it changes in one step when a checkpoint is durable.
//!
//! After every successful opening:
//!
//! 1. the groups found are a prefix of those appended, in the order of the
//!    log, byte for byte and at the same positions;
//! 2. every group that was acknowledged, or found once before, is there;
//! 3. the second read sees the same as the first.
//!
//! Without injected silent faults the log is never corrupt. On a full disk
//! the tasks must get on after checkpoints have freed space, also after many
//! openings in a row.
//!
//! # Silent faults
//! Some seeds also lose writes, misdirect them or flip bits. Before each
//! opening [`World::judge`] compares the bytes on the disk with those that
//! were written, so that the checker knows what the log can notice. Let *d*
//! be the first damaged record below the position that was durable:
//!
//! * every group before *d* must be found;
//! * if *d* lies before the end of the checkpoint, or a segment header is
//!   damaged, the log must be refused as corrupt;
//! * likewise if an intact record behind the end claims that more was
//!   durable. Only without such a record may the groups from *d* on be
//!   missing silently: the fault hit the last durable batch;
//! * damage must be explained by an injected fault, and without damage the log
//!   must not be refused, unless a loss that was silent at first shows later.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::future::Future;
use std::rc::Rc;
use std::time::Duration;

use columnite_base::error::{SqlError, SqlState};
use columnite_base::id::Lsn;
use columnite_base::memory::{Limit, MemoryBudget};
use columnite_sys::buf::AlignedBuf;
use columnite_sys::rng::Rng;
use columnite_sys::sim::{DiskFaults, FaultKind, InjectedFault, SECTOR, SimConfig, SimEnv};
use columnite_sys::time::Instant;
use columnite_sys::{Disk, Env, FileId, JoinHandle, Result as SysResult, SysError};
use columnite_wal::error::WalError;
use columnite_wal::open::{Config, Opening, create};
use columnite_wal::record::{MAX_CHECKPOINT, Record, RecordHeader, Seed};
use columnite_wal::scan::Anchor;
use columnite_wal::segment::{Geometry, LogId, SEGMENT_HEADER, file_name, parse_file_name};
use columnite_wal::writer::Wal;

use crate::Failure;

const SCENARIO: &str = "wal";
const SEGMENT: u32 = 128 << 10;
/// A refused request is made again this often before the disk counts as
/// stuck.
const MAX_REFUSALS: u32 = 5000;

/// Scenario parameters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Params {
    /// Seed of the environment.
    pub seed: u64,
    /// Rounds before the last one, which has no faults.
    pub rounds: u32,
    /// Most groups that one task appends in a round.
    pub ops: u32,
    /// Deliberate bug, used to prove the checker catches violations.
    pub bug: Bug,
}

/// Deliberately wrong behaviour between the log and the disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bug {
    /// None.
    None,
    /// Every eighth fsync reports success and does nothing.
    SkipFsync,
    /// Syncs of the directory do nothing.
    SkipSyncDir,
    /// Writes that change nothing are left out, as if an opening trusted
    /// the bytes it has read to be durable.
    SkipRewrite,
}

impl Params {
    /// Default parameters for `seed`.
    pub fn new(seed: u64) -> Self {
        Self {
            seed,
            rounds: 5,
            ops: 12,
            bug: Bug::None,
        }
    }
}

/// The simulator with a [`Bug`].
#[derive(Clone)]
struct BugEnv {
    sim: SimEnv,
    disk: BugDisk,
}

#[derive(Clone)]
struct BugDisk {
    sim: SimEnv,
    bug: Bug,
    fsyncs: Rc<Cell<u32>>,
    written: Rc<RefCell<Written>>,
}

/// What the files should contain: every byte as it was last written, whether
/// or not it has reached the disk.
#[derive(Default)]
struct Written {
    open: BTreeMap<FileId, String>,
    files: BTreeMap<String, Vec<u8>>,
    /// Every creation, write, removal and renaming of a segment, under its
    /// own name (leftover `.tmp` files are not part of the log).
    changes: u64,
    /// Writes that took effect, as (path, end offset), and fsyncs that
    /// succeeded, as (path, `None`).
    events: Vec<(String, Option<u64>)>,
}

impl Written {
    fn write(&mut self, file: FileId, offset: u64, bytes: &[u8]) {
        let path = self.open.get(&file);
        let Some(contents) = path.and_then(|p| self.files.get_mut(p)) else {
            return;
        };
        let (from, to) = (index(offset), index(offset) + bytes.len());
        if contents.len() < to {
            contents.resize(to, 0);
        }
        contents[from..to].copy_from_slice(bytes);
    }
}

impl Rng for BugEnv {
    fn next_u64(&self) -> u64 {
        self.sim.next_u64()
    }
}

impl Env for BugEnv {
    type Disk = BugDisk;
    type Net = <SimEnv as Env>::Net;

    fn disk(&self) -> &BugDisk {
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

/// Whether `path` names a file in which a segment is made.
fn is_tmp(path: &str) -> bool {
    std::path::Path::new(path)
        .extension()
        .is_some_and(|e| e == "tmp")
}

/// Whether `path` names a segment of the log.
fn is_segment(path: &str) -> bool {
    path.starts_with("wal/")
        && std::path::Path::new(path)
            .extension()
            .is_some_and(|e| e == "wal")
}

impl Disk for BugDisk {
    async fn create_dir(&self, path: &str) -> SysResult<()> {
        self.sim.disk().create_dir(path).await
    }
    async fn create(&self, path: &str) -> SysResult<FileId> {
        let file = self.sim.disk().create(path).await?;
        let w = &mut *self.written.borrow_mut();
        w.open.insert(file, path.to_owned());
        w.files.insert(path.to_owned(), Vec::new());
        w.changes += u64::from(is_segment(path));
        Ok(file)
    }
    async fn open(&self, path: &str) -> SysResult<FileId> {
        let file = self.sim.disk().open(path).await?;
        self.written.borrow_mut().open.insert(file, path.to_owned());
        Ok(file)
    }
    async fn close(&self, file: FileId) -> SysResult<()> {
        self.sim.disk().close(file).await
    }
    async fn read_at(
        &self,
        file: FileId,
        offset: u64,
        buf: AlignedBuf,
    ) -> (SysResult<usize>, AlignedBuf) {
        self.sim.disk().read_at(file, offset, buf).await
    }
    async fn write_at(
        &self,
        file: FileId,
        offset: u64,
        buf: AlignedBuf,
    ) -> (SysResult<usize>, AlignedBuf) {
        if self.bug == Bug::SkipRewrite {
            let there = AlignedBuf::zeroed(buf.len());
            let (read, there) = self.sim.disk().read_at(file, offset, there).await;
            if read == Ok(buf.len()) && *there == *buf {
                return (read, buf);
            }
        }
        // A write at the crash point, or after the crash, does nothing
        // (review 3B); one in flight when the crash comes may still land.
        let disk = self.sim.sim_disk();
        let takes_effect =
            !disk.has_crashed() && disk.faults().crash_after_io != Some(disk.io_count() + 1);
        if takes_effect {
            let w = &mut *self.written.borrow_mut();
            w.write(file, offset, &buf);
            w.changes += u64::from(w.open.get(&file).is_some_and(|p| is_segment(p)));
            if let Some(path) = w.open.get(&file).cloned() {
                w.events.push((path, Some(offset + buf.len() as u64)));
            }
        }
        self.sim.disk().write_at(file, offset, buf).await
    }
    async fn fsync(&self, file: FileId) -> SysResult<()> {
        self.fsyncs.set(self.fsyncs.get() + 1);
        if self.bug == Bug::SkipFsync && self.fsyncs.get().is_multiple_of(8) {
            return Ok(());
        }
        self.sim.disk().fsync(file).await?;
        let w = &mut *self.written.borrow_mut();
        if let Some(path) = w.open.get(&file).cloned() {
            w.events.push((path, None));
        }
        Ok(())
    }
    async fn set_len(&self, file: FileId, len: u64) -> SysResult<()> {
        self.sim.disk().set_len(file, len).await
    }
    async fn allocate(&self, file: FileId, offset: u64, len: u64) -> SysResult<()> {
        self.sim.disk().allocate(file, offset, len).await
    }
    async fn len(&self, file: FileId) -> SysResult<u64> {
        self.sim.disk().len(file).await
    }
    async fn remove(&self, path: &str) -> SysResult<()> {
        self.written.borrow_mut().changes += u64::from(is_segment(path));
        self.sim.disk().remove(path).await
    }
    async fn rename(&self, from: &str, to: &str) -> SysResult<()> {
        {
            // Under both names until the next creation: a process that dies
            // here may have renamed the file or not.
            let w = &mut *self.written.borrow_mut();
            w.changes += u64::from(is_segment(from) || is_segment(to));
            if let Some(contents) = w.files.get(from).cloned() {
                w.files.insert(to.to_owned(), contents);
            }
            let names = w.open.values_mut().filter(|name| *name == from);
            names.for_each(|name| to.clone_into(name));
        }
        self.sim.disk().rename(from, to).await
    }
    async fn list(&self, dir: &str) -> SysResult<Vec<String>> {
        self.sim.disk().list(dir).await
    }
    async fn sync_dir(&self, dir: &str) -> SysResult<()> {
        if self.bug == Bug::SkipSyncDir {
            return Ok(());
        }
        self.sim.disk().sync_dir(dir).await
    }
}

/// An atomic group: where it ends, and where each record ends, with its
/// manager and body.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Group {
    end: Lsn,
    records: Vec<(Lsn, u8, Vec<u8>)>,
}

/// Collects the groups of a read.
#[derive(Default, PartialEq, Eq)]
struct Reader {
    groups: Vec<Group>,
    /// The group that is being read.
    open: Vec<(Lsn, u8, Vec<u8>)>,
    /// Open records are the log's own: the model does not know them, but
    /// both reads must find the same.
    of_the_log: Vec<(Lsn, Vec<u8>)>,
}

impl Reader {
    fn record(&mut self, geometry: Geometry, r: &Record<'_>) {
        if r.is_open() {
            self.of_the_log.push((r.start(), r.body().to_vec()));
            return;
        }
        let header = r.header();
        let end = geometry.normalize(r.end());
        self.open.push((end, header.rm, r.body().to_vec()));
        if header.group_end {
            self.groups.push(Group {
                end,
                records: std::mem::take(&mut self.open),
            });
        }
    }
}

/// What must be true of the log, and the manifest.
struct Model {
    /// Every group appended that may still be in the log, in its order.
    groups: Vec<Group>,
    /// Groups that end at or below this position must be found.
    durable: Lsn,
    anchor: Anchor,
    /// The older manifest copy.
    older: Anchor,
    /// Durable groups were lost and the log could not notice it. It may
    /// still do so later: a crash can bring back older sectors, with records
    /// that show the loss.
    silent_loss: bool,
}

/// Counts of what happened, to prove that the scenario reaches it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Coverage {
    /// Successful openings.
    pub opened: u32,
    /// Openings that failed with an I/O error or for lack of space.
    pub not_opened: u32,
    /// Groups acknowledged.
    pub acknowledged: u32,
    /// Checkpoints that reached the manifest.
    pub checkpoints: u32,
    /// Requests refused because the disk was full.
    pub refused: u32,
    /// Groups found although they had not been acknowledged.
    pub found_unacknowledged: u32,
    /// Groups appended and lost, all of them unacknowledged.
    pub lost: u32,
    /// Openings of a log with damaged durable bytes or headers.
    pub damaged: u32,
    /// Of these, those that were refused as corrupt.
    pub corrupt: u32,
    /// Of these, those in which the last durable batch was lost silently.
    pub lost_silently: u32,
    /// Openings from the older manifest copy.
    pub older_copy: u32,
    /// Openings in a row on a full disk.
    pub openings_when_full: u32,
}

/// What the faults did to the log, as far as it matters for an opening.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Verdict {
    /// The header of a segment that is read differs.
    header: bool,
    /// Start of the first damaged record that was durable.
    first: Option<Lsn>,
    /// Where the log ends for a reader: before the first group that is not
    /// whole.
    end: Lsn,
    /// An intact record shows that more was durable than can be read.
    proof: bool,
}

impl Verdict {
    const fn damaged(&self) -> bool {
        self.header || self.first.is_some()
    }
}

/// A record as it was written.
struct WrittenRecord {
    start: Lsn,
    end: Lsn,
    claim: Lsn,
    ends_group: bool,
    filler: bool,
    intact: bool,
}

/// How an attempt to open the log ended.
enum Opened {
    Log(Wal<BugEnv>),
    /// An I/O error or a full disk: it can be tried again.
    NotNow,
    /// Refused as corrupt, rightly. The database is lost.
    Corrupt,
}

/// How a round ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    /// The log is closed and may be opened again in the same process.
    Closed,
    /// It is in use.
    Running,
    /// See [`Opened::Corrupt`].
    Corrupt,
}

struct World {
    env: BugEnv,
    log: LogId,
    /// Silent faults are injected.
    silent: bool,
    model: RefCell<Model>,
    coverage: Cell<Coverage>,
}

impl World {
    fn count(&self, f: impl FnOnce(&mut Coverage)) {
        let mut c = self.coverage.get();
        f(&mut c);
        self.coverage.set(c);
    }

    /// Finds out what an opening can know, from the bytes on the disk.
    ///
    /// # Errors
    /// Damage that no injected fault explains.
    async fn judge(&self) -> Result<Verdict, String> {
        let disk = self.env.sim.sim_disk();
        let mut faults = disk.faults();
        let before = disk.io_count();
        disk.set_faults(DiskFaults::default());
        let on_disk = self.read_segments().await;
        // These reads are not the log's: a crash point moves behind them.
        let used = disk.io_count() - before;
        faults.crash_after_io = faults.crash_after_io.map(|n| n + used);
        disk.set_faults(faults);
        let on_disk = on_disk.map_err(|e| format!("reading the files failed: {e}"))?;
        let geometry = self.log.geometry;
        let (redo, checkpoint_end, durable) = {
            let m = self.model.borrow();
            (m.anchor.redo, m.anchor.end, m.durable)
        };
        let written = self.env.disk.written.borrow();
        let contents = |number: u64| written.files.get(&format!("wal/{}", file_name(number)));
        let mut verdict = Verdict::default();
        for (&number, file) in on_disk.range(geometry.locate(redo).0..) {
            let want = contents(number).map(|w| &w[..SEGMENT_HEADER]);
            if want != file.get(..SEGMENT_HEADER) || file.len() != geometry.segment_size() {
                verdict.header = true;
                self.explain(number, 0, 1)?;
            }
        }
        // The chain of records as it was written.
        let seed = Seed::new(&self.log);
        let mut records: Vec<WrittenRecord> = Vec::new();
        let (mut at, mut prev_crc) = (redo, None);
        loop {
            let (number, offset) = geometry.locate(at);
            let file = contents(number).filter(|f| f.len() == geometry.segment_size());
            let record = file.and_then(|f| Record::decode(seed, &f[offset..], at));
            let linked = record.filter(|r| prev_crc.is_none_or(|crc| crc == r.prev_crc()));
            let Some(r) = linked else { break };
            let there = on_disk.get(&number);
            let there = there.and_then(|f| f.get(offset..offset + r.bytes().len()));
            at = geometry.normalize(r.end());
            prev_crc = Some(r.crc());
            records.push(WrittenRecord {
                start: r.start(),
                end: at,
                claim: geometry.normalize(r.durable_claim()),
                ends_group: r.header().group_end,
                filler: r.is_filler(),
                intact: there == Some(r.bytes()),
            });
        }
        // What the log knew to be durable can be more than the model knows.
        let claims = records.iter().map(|r| r.claim);
        let durable = claims.fold(durable, Lsn::max);
        let mut end = redo;
        let mut in_group = false;
        for r in records.iter().take_while(|r| r.intact) {
            in_group = !(r.ends_group || (r.filler && !in_group));
            if !in_group {
                end = r.end;
            }
        }
        verdict.end = end;
        for d in records.iter().filter(|r| r.start < durable && !r.intact) {
            verdict.first.get_or_insert(d.start);
            let (number, offset) = geometry.locate(d.start);
            let len = index(d.end.get() - d.start.get());
            let last = (offset + len - 1).min(geometry.segment_size() - 1) / SECTOR;
            self.explain(number, offset / SECTOR, last + 1)?;
        }
        verdict.proof = end < checkpoint_end || self.claims_more(&on_disk, end);
        if verdict.proof && !verdict.damaged() && !self.model.borrow().silent_loss {
            return Err(format!(
                "a record claims more than {end:?}, but nothing was lost"
            ));
        }
        Ok(verdict)
    }

    /// Looks behind `end` for an intact record, of whatever age, that shows
    /// that more was durable.
    fn claims_more(&self, on_disk: &BTreeMap<u64, Vec<u8>>, end: Lsn) -> bool {
        let geometry = self.log.geometry;
        let seed = Seed::new(&self.log);
        let (segment, offset) = geometry.locate(end);
        on_disk.range(segment..).any(|(&number, file)| {
            let from = if number == segment {
                offset
            } else {
                SEGMENT_HEADER
            };
            let start = geometry.segment_start(number).unwrap_or(Lsn::ZERO).get();
            (from..file.len()).step_by(8).any(|at| {
                let lsn = Lsn::new(start + (at - SEGMENT_HEADER) as u64);
                let record = Record::decode(seed, &file[at..], lsn);
                record.is_some_and(|r| geometry.normalize(r.durable_claim()) > end)
            })
        })
    }

    /// The segments that exist, as a reader sees them.
    async fn read_segments(&self) -> SysResult<BTreeMap<u64, Vec<u8>>> {
        let disk = self.env.sim.disk();
        let mut files = BTreeMap::new();
        for name in disk.list("wal").await? {
            let Some(number) = parse_file_name(&name) else {
                continue;
            };
            let file = disk.open(&format!("wal/{name}")).await?;
            let len = index(disk.len(file).await?);
            let (read, buf) = disk.read_at(file, 0, AlignedBuf::zeroed(len)).await;
            files.insert(number, buf[..read?.min(len)].to_vec());
            disk.close(file).await?;
        }
        Ok(files)
    }

    /// Whether what happened since event `since` loses the damaged record at
    /// `at`: an fsync of its segment makes damage that only the page cache
    /// held durable, and a write over it may land even without one
    /// (review 3B). Writes below it, without an fsync, lose nothing.
    fn lost_by(&self, at: Lsn, since: usize) -> bool {
        let (number, offset) = self.log.geometry.locate(at);
        let path = format!("wal/{}", file_name(number));
        let written = self.env.disk.written.borrow();
        written.events[since..]
            .iter()
            .any(|(p, end)| *p == path && end.is_none_or(|end| end > offset as u64))
    }

    /// After an opening, `wal/` holds no `.tmp` file and the segments form
    /// one run that starts no lower than what the opening keeps (review 3B).
    async fn check_files(&self, anchor: Anchor, keep: Lsn) -> Result<(), String> {
        let names = self.env.sim.disk().list("wal").await;
        let names = names.map_err(|e| format!("cannot list the log: {e}"))?;
        if let Some(tmp) = names.iter().find(|n| is_tmp(n)) {
            return Err(format!("the opening left {tmp}"));
        }
        let mut numbers: Vec<u64> = names.iter().filter_map(|n| parse_file_name(n)).collect();
        numbers.sort_unstable();
        let geometry = self.log.geometry;
        let oldest = geometry.locate(keep).0.min(geometry.locate(anchor.redo).0);
        let run = numbers.windows(2).all(|w| w[1] == w[0] + 1);
        if !run || numbers.first().is_some_and(|&n| n < oldest) {
            return Err(format!(
                "after the opening the log has segments {numbers:?}, keeps from {oldest}"
            ));
        }
        Ok(())
    }

    /// Checks that a silent fault hit one of the sectors `from..to` of a
    /// segment, or what was meant for them. A fault counts for ever, also
    /// after its sector was written again.
    fn explain(&self, number: u64, from: usize, to: usize) -> Result<(), String> {
        let name = file_name(number);
        let stem = name.trim_end_matches(".wal");
        let hits = |first: u64, sectors: u64| first < to as u64 && (from as u64) < first + sectors;
        let faults = self.env.sim.sim_disk().injected();
        // A segment is made as a `.tmp` file of zeros with a header: a write
        // of zeros that is lost or dropped there changes nothing, unless it
        // was the header's (review 3B).
        let harmless = |f: &InjectedFault| {
            f.path.as_deref().is_some_and(is_tmp)
                && matches!(f.kind, FaultKind::LostWrite | FaultKind::DroppedWrite)
                && f.sector > 0
        };
        let explained = faults.iter().any(|f| {
            f.kind != FaultKind::DiskFull
                && !harmless(f)
                && f.path.as_deref().is_some_and(|p| p.contains(stem))
                && (hits(f.sector, f.sectors) || f.landed.is_some_and(|l| hits(l, f.sectors)))
        });
        if explained {
            Ok(())
        } else {
            Err(format!(
                "sectors {from}..{to} of {name} are damaged, but no fault hit them"
            ))
        }
    }

    /// Opens the log and checks what is in it.
    ///
    /// # Arguments
    /// * `may_fail` - I/O errors and a full disk are possible.
    async fn open(&self, may_fail: bool) -> Result<Opened, String> {
        let geometry = self.log.geometry;
        let (anchor, keep) = {
            let m = &mut *self.model.borrow_mut();
            if self.env.below(8) == 0 && m.anchor != m.older {
                // The newer manifest copy cannot be read.
                m.anchor = m.older;
                self.count(|c| c.older_copy += 1);
            }
            (m.anchor, m.older.redo)
        };
        let verdict = if self.silent {
            self.judge().await?
        } else {
            Verdict::default()
        };
        self.count(|c| c.damaged += u32::from(verdict.damaged()));
        let config = Config {
            log: self.log,
            buffer_limit: 64 << 10,
            budget: MemoryBudget::root("wal", Limit::Unlimited),
        };
        let mut first = Reader::default();
        let mut visit = |r: &Record<'_>| first.record(geometry, r);
        let events = || self.env.disk.written.borrow().events.len();
        let changes = || self.env.disk.written.borrow().changes;
        let (before, unchanged) = (events(), changes());
        let opened = Opening::start(self.env.clone(), config, anchor, keep, &mut visit).await;
        // A damaged log is refused before anything is written or removed.
        if opened.is_err() && (verdict.header || verdict.proof) && changes() != unchanged {
            return Err(format!(
                "the opening changed a damaged log: {verdict:?} {:?}",
                opened.as_ref().err()
            ));
        }
        let opening = match opened {
            Ok(opening) => opening,
            Err(WalError::Stopped { .. } | WalError::DiskFull) if may_fail => {
                self.count(|c| c.not_opened += 1);
                // If it has made the damage durable, or written over what was
                // damaged, the model cannot see the damage any more. The
                // loss, which could not be noticed, has happened now.
                let cut = verdict.first.is_some_and(|at| self.lost_by(at, before));
                if cut && !verdict.header && !verdict.proof {
                    let m = &mut *self.model.borrow_mut();
                    m.durable = m.durable.min(verdict.end);
                    m.silent_loss = true;
                }
                return Ok(Opened::NotNow);
            }
            Err(WalError::Corrupt(e))
                if (verdict.header || verdict.proof)
                    && e.sqlstate() == SqlState::DATA_CORRUPTED =>
            {
                self.count(|c| c.corrupt += 1);
                return Ok(Opened::Corrupt);
            }
            Err(e) => return Err(format!("the log does not open: {e} ({verdict:?})")),
        };
        if verdict.header || verdict.proof {
            return Err(format!(
                "the log opened although it is damaged: {verdict:?}"
            ));
        }
        self.check_files(anchor, keep).await?;
        self.check(&first, &opening, verdict)?;
        let mut second = Reader::default();
        let read = async {
            let mut replay = opening.replay()?;
            while let Some(groups) = replay.next().await? {
                for r in groups.records() {
                    second.record(geometry, &r);
                }
            }
            Ok::<(), WalError>(())
        };
        match read.await {
            Ok(()) if second == first => {}
            Ok(()) => return Err("the second read differs from the first".into()),
            Err(WalError::Stopped { .. }) if may_fail => {
                opening.close().await;
                return Ok(Opened::NotNow);
            }
            // A write of the opening itself can have been misdirected.
            Err(WalError::Corrupt(_)) if self.silent && self.judge().await?.damaged() => {
                opening.close().await;
                self.count(|c| c.corrupt += 1);
                return Ok(Opened::Corrupt);
            }
            Err(e) => return Err(format!("the second read failed: {e}")),
        }
        self.count(|c| c.opened += 1);
        Ok(Opened::Log(opening.into_wal()))
    }

    /// Compares the groups found with the model, which then continues from
    /// them: what was found once must be found again.
    fn check(
        &self,
        read: &Reader,
        opening: &Opening<BugEnv>,
        verdict: Verdict,
    ) -> Result<(), String> {
        if !read.open.is_empty() {
            let n = read.open.len();
            return Err(format!(
                "{n} records of a group that is not whole were read"
            ));
        }
        let found = &read.groups[..];
        let m = &mut *self.model.borrow_mut();
        m.groups.retain(|g| g.end > m.older.redo);
        let before = m.groups.partition_point(|g| g.end <= m.anchor.redo);
        let groups = &m.groups[before..];
        if let Some(i) = (0..found.len()).find(|&i| groups.get(i) != Some(&found[i])) {
            let want = groups.get(i).map(|g| g.end);
            return Err(format!(
                "group {i} found, ending at {:?}, is not the one appended, ending at {want:?}",
                found[i].end
            ));
        }
        let acknowledged = groups.partition_point(|g| g.end <= m.durable);
        let readable = verdict.first.unwrap_or(m.durable).min(m.durable);
        let must = groups.partition_point(|g| g.end <= readable);
        if found.len() < must {
            return Err(format!(
                "{} groups found, but {must} were durable ({verdict:?})",
                found.len()
            ));
        }
        let end = found.last().map_or(m.anchor.redo, |g| g.end);
        if opening.end() < end || opening.durable() <= opening.end() {
            return Err(format!("impossible end of the log {:?}", opening.end()));
        }
        // With silent faults the judge knows where a reader must stop.
        if self.silent && opening.end() != verdict.end {
            return Err(format!(
                "the log ends at {:?}, a reader at {:?}",
                opening.end(),
                verdict.end
            ));
        }
        let lost = groups.len() - found.len();
        let silently = found.len() < acknowledged;
        m.groups.truncate(before + found.len());
        m.durable = opening.durable();
        m.silent_loss |= silently;
        self.count(|c| {
            let extra = found.len().saturating_sub(acknowledged);
            c.found_unacknowledged += u32::try_from(extra).unwrap_or(0);
            c.lost += u32::try_from(lost).unwrap_or(0);
            c.lost_silently += u32::from(silently);
        });
        Ok(())
    }

    fn acknowledge(&self, end: Lsn) {
        let mut m = self.model.borrow_mut();
        m.durable = m.durable.max(end);
        drop(m);
        self.count(|c| c.acknowledged += 1);
    }
}

fn index(n: u64) -> usize {
    usize::try_from(n).unwrap_or(0)
}

/// A body as it is read back: filled up with zeros to a multiple of 8.
fn padded(mut body: Vec<u8>) -> Vec<u8> {
    body.resize(body.len().next_multiple_of(8), 0);
    body
}

/// Contents of the records of a random group.
fn random_group(env: &BugEnv) -> Vec<Vec<u8>> {
    (0..=env.below(4))
        .map(|_| {
            let most = [64, 2000, 12_000][index(env.below(3))];
            let mut body = vec![0; index(env.below(most))];
            env.fill(&mut body);
            body
        })
        .collect()
}

/// What an operation on the log came to, or why the scenario failed.
type Outcome<T> = Result<Result<T, WalError>, String>;

/// Passes on the errors that the scenario expects.
fn expected<T>(what: &str, result: Result<T, WalError>) -> Outcome<T> {
    match result {
        Ok(_) | Err(WalError::Stopped { .. } | WalError::Closed | WalError::DiskFull) => Ok(result),
        Err(e) => Err(format!("{what} failed: {e}")),
    }
}

/// Appends a random group. A few are given up before they are placed.
///
/// # Returns
/// The end of the group, if there is one.
async fn append(world: &World, wal: &Wal<BugEnv>) -> Outcome<Option<Lsn>> {
    let env = &world.env;
    let header = RecordHeader {
        rm: 9,
        kind: 1,
        ..RecordHeader::OPEN
    };
    let bodies = random_group(env);
    let lens = bodies.iter().map(|b| header.record_len(b.len()));
    let Some(bytes) = lens.sum::<Option<usize>>() else {
        return Err("the scenario made a record that is too long".into());
    };
    let credit = match expected("credit", wal.credit(bytes).await)? {
        Ok(credit) => credit,
        Err(e) => return Ok(Err(e)),
    };
    if env.below(16) == 0 {
        return Ok(Ok(None));
    }
    let mut group = match expected("begin", wal.begin(credit))? {
        Ok(group) => group,
        Err(e) => return Ok(Err(e)),
    };
    for body in &bodies {
        let appended = group.append(&header, body);
        appended.map_err(|e| format!("append failed: {e}"))?;
    }
    let placed = group.finish();
    let end = placed.end();
    world.model.borrow_mut().groups.push(Group {
        end,
        records: (0..)
            .zip(bodies)
            .map(|(i, b)| (placed.end_of(i), 9, padded(b)))
            .collect(),
    });
    Ok(Ok(Some(end)))
}

/// Waits for a group, and tells the model.
async fn acknowledged(world: &World, wal: &Wal<BugEnv>, end: Lsn) -> Outcome<()> {
    let outcome = expected("waiting", wal.wait_durable(end).await)?;
    if outcome.is_ok() {
        world.acknowledge(end);
    }
    Ok(outcome)
}

/// Appends until it works: somebody else frees the disk.
async fn append_retrying(world: &World, wal: &Wal<BugEnv>) -> Outcome<Option<Lsn>> {
    for _ in 0..MAX_REFUSALS {
        match append(world, wal).await? {
            Err(WalError::DiskFull) => {
                world.count(|c| c.refused += 1);
                world.env.sleep(Duration::from_micros(200)).await;
            }
            outcome => return Ok(outcome),
        }
    }
    Err("the full disk was never freed".into())
}

/// Appends groups until `ops` are done or the log ends.
async fn appender(world: Rc<World>, wal: Wal<BugEnv>, ops: u64) -> Result<(), String> {
    for _ in 0..ops {
        let Ok(end) = append_retrying(&world, &wal).await? else {
            return Ok(());
        };
        if let Some(end) = end
            && world.env.below(4) > 0
            && acknowledged(&world, &wal, end).await?.is_err()
        {
            return Ok(());
        }
    }
    Ok(())
}

/// Takes a checkpoint, changes the manifest and removes old segments.
async fn checkpoint(world: &Rc<World>, wal: &Wal<BugEnv>) -> Outcome<()> {
    let env = &world.env;
    let redo = wal.insert_position();
    let mut body = vec![0; index(env.below(MAX_CHECKPOINT as u64 + 1))];
    env.fill(&mut body);
    let (placed, at) = (Rc::clone(world), wal.clone());
    let taken = wal.checkpoint(move || {
        // The record is placed right after this: nothing can come between.
        let len = RecordHeader::CHECKPOINT.record_len(body.len());
        let end = end_of(placed.log.geometry, at.insert_position(), len.unwrap_or(0));
        placed.model.borrow_mut().groups.push(Group {
            end,
            records: vec![(end, 0, padded(body.clone()))],
        });
        body
    });
    let end = match expected("checkpoint", taken.await)? {
        Ok(end) => end,
        Err(e) => return Ok(Err(e)),
    };
    let keep = {
        let m = &mut *world.model.borrow_mut();
        let there = |g: &Group| g.end == end.end && g.records[0].1 == 0;
        if !m.groups.iter().any(there) {
            return Err(format!("no checkpoint was placed at {:?}", end.end));
        }
        m.older = m.anchor;
        m.anchor = Anchor {
            undo_from: redo,
            redo,
            end: end.end,
            crc: end.crc,
        };
        m.older.redo
    };
    world.acknowledge(end.end);
    world.count(|c| c.checkpoints += 1);
    expected("removal", wal.remove_below(keep).await)
}

/// Takes checkpoints whenever space is short, or after every `pause`.
async fn checkpointer(world: Rc<World>, wal: Wal<BugEnv>, pause: Duration) -> Result<(), String> {
    loop {
        if !pause.is_zero() {
            world.env.sleep(pause).await;
        } else if wal.space_short().await.is_err() {
            return Ok(());
        }
        match checkpoint(&world, &wal).await? {
            Ok(()) => {}
            Err(WalError::DiskFull) => {
                world.count(|c| c.refused += 1);
                world.env.sleep(Duration::from_micros(200)).await;
            }
            Err(_) => return Ok(()),
        }
    }
}

/// Where a record of `len` bytes appended at `at` ends.
fn end_of(geometry: Geometry, at: Lsn, len: usize) -> Lsn {
    let (segment, offset) = geometry.locate(at);
    let start = if offset + len > geometry.segment_size() {
        geometry.segment_start(segment + 1).unwrap_or(at)
    } else {
        at
    };
    geometry.normalize(Lsn::new(start.get() + len as u64))
}

/// Faults of a round.
fn round_faults(env: &SimEnv, silent: bool) -> DiskFaults {
    let mut f = DiskFaults {
        torn_ppm: 300_000,
        strict_dir_sync: env.below(2) == 0,
        ..DiskFaults::default()
    };
    if env.below(3) == 0 {
        f.fsync_error_ppm = 30_000;
        f.io_error_ppm = 5000;
    }
    if env.below(3) == 0 {
        f.short_io_ppm = 100_000;
    }
    if env.below(4) == 0 {
        f.slow_io_ppm = 20_000;
    }
    if env.below(3) == 0 {
        // The log wants four segments: the one it writes and three more.
        f.capacity = Some((4 + env.below(3)) * u64::from(SEGMENT));
    }
    if env.below(3) == 0 {
        f.crash_after_io = Some(env.sim_disk().io_count() + 1 + env.below(250));
    }
    if silent {
        match env.below(4) {
            0 => f.lost_write_ppm = 60_000,
            1 => f.misdirected_write_ppm = 60_000,
            2 => f.bit_rot_ppm = 300_000,
            _ => {}
        }
    }
    f
}

/// One round up to its end, which the caller makes a crash or a kill.
///
async fn round(world: Rc<World>, ops: u32, may_fail: bool) -> Result<End, String> {
    let env = &world.env;
    let wal = match world.open(may_fail).await? {
        Opened::Log(wal) => wal,
        Opened::NotNow => return Ok(End::Closed),
        Opened::Corrupt => return Ok(End::Corrupt),
    };
    let mut tasks = Vec::new();
    // Enough to fill a small disk.
    let small = env.sim.sim_disk().faults().capacity.is_some();
    let most = u64::from(if small { 4 * ops } else { ops });
    for _ in 0..3 {
        let ops = env.below(most + 1);
        tasks.push(env.spawn(appender(Rc::clone(&world), wal.clone(), ops)));
    }
    // Only when space is short, or also now and then.
    let pause = Duration::from_micros([0, 500, 3000][index(env.below(3))]);
    let checkpoints = env.spawn(checkpointer(Rc::clone(&world), wal.clone(), pause));
    match env.below(4) {
        // Cut off at any time.
        0 => {
            env.sleep(Duration::from_micros(env.below(20_000))).await;
            return Ok(End::Running);
        }
        1 => {
            env.sleep(Duration::from_micros(env.below(20_000))).await;
            wal.stop("write", "pages/0", SysError::Io);
        }
        _ => {}
    }
    for task in tasks {
        task.await?;
    }
    let closed = wal.close().await;
    checkpoints.await?;
    match closed {
        Ok(()) => {
            let m = &mut *world.model.borrow_mut();
            m.durable = m.groups.last().map_or(m.durable, |g| g.end).max(m.durable);
        }
        Err(WalError::Stopped { .. }) => {}
        Err(e) => return Err(format!("close failed: {e}")),
    }
    Ok(End::Closed)
}

/// Fills the disk, after checkpoints have reduced the log to what it needs.
///
/// # Returns
/// The oldest segment then in use.
async fn fill_the_disk(world: Rc<World>) -> Result<u64, String> {
    let Opened::Log(wal) = world.open(false).await? else {
        return Err("the log did not open".into());
    };
    for _ in 0..2 {
        let taken = checkpoint(&world, &wal).await?;
        taken.map_err(|e| format!("checkpoint failed: {e}"))?;
    }
    // The spare segments are created meanwhile.
    world.env.sleep(Duration::from_millis(100)).await;
    let names = world.env.disk().list("wal").await;
    let segments = names.map_err(|e| e.to_string())?.len();
    let disk = world.env.sim.sim_disk();
    disk.set_faults(DiskFaults {
        capacity: Some(segments as u64 * u64::from(SEGMENT)),
        torn_ppm: 300_000,
        ..DiskFaults::default()
    });
    let mut last = None;
    loop {
        match append(&world, &wal).await? {
            Ok(end) => last = end.or(last),
            Err(WalError::DiskFull) => break,
            Err(e) => return Err(format!("append failed: {e}")),
        }
    }
    if let Some(end) = last {
        let durable = acknowledged(&world, &wal, end).await?;
        durable.map_err(|e| format!("waiting failed: {e}"))?;
    }
    let keep = world.model.borrow().older.redo;
    Ok(world.log.geometry.locate(keep).0)
}

/// After many openings there must still be room for the checkpoints that free
/// space, and then for appending.
async fn free_the_disk(world: Rc<World>, oldest: u64) -> Result<(), String> {
    let Opened::Log(wal) = world.open(false).await? else {
        return Err("the log did not open".into());
    };
    for n in 1..=2 {
        let taken = checkpoint(&world, &wal).await?;
        taken.map_err(|e| format!("checkpoint {n} on the full disk failed: {e}"))?;
    }
    let keep = world.model.borrow().older.redo;
    if world.log.geometry.locate(keep).0 > oldest {
        let appended = append_retrying(&world, &wal).await?;
        appended.map_err(|e| format!("append failed: {e}"))?;
    }
    let closed = wal.close().await;
    closed.map_err(|e| format!("close failed: {e}"))
}

/// Up to 24 openings on a full disk, each cut off, between
/// [`fill_the_disk`] and [`free_the_disk`], which opens once more.
fn openings_when_full(sim: &SimEnv, world: &Rc<World>) -> Result<(), String> {
    let end = |sim: &SimEnv| {
        if sim.below(2) == 0 {
            sim.crash();
        } else {
            sim.kill();
        }
    };
    let failed = |e| format!("simulation error: {e}");
    let filled = sim.block_on(fill_the_disk(Rc::clone(world)));
    let oldest = filled.map_err(failed)??;
    end(sim);
    for _ in 0..sim.below(25) {
        let w = Rc::clone(world);
        let opened = sim.block_on(async move {
            let opened = w.open(false).await?;
            w.env.sleep(Duration::from_micros(w.env.below(500))).await;
            w.count(|c| c.openings_when_full += 1);
            Ok::<bool, String>(matches!(opened, Opened::Log(_)))
        });
        if !opened.map_err(failed)?? {
            return Err("the log did not open".into());
        }
        end(sim);
    }
    let freed = sim.block_on(free_the_disk(Rc::clone(world), oldest));
    freed.map_err(failed)??;
    end(sim);
    Ok(())
}

/// Runs the scenario for one seed.
///
/// # Errors
/// A [`Failure`] describing the first violated property.
pub fn run(p: &Params) -> Result<(), Failure> {
    run_counted(p).map(|_| ())
}

/// Like [`run`], and says what the run has reached.
///
/// # Errors
/// Like [`run`].
pub fn run_counted(p: &Params) -> Result<Coverage, Failure> {
    let fail = |message: String| Failure {
        scenario: SCENARIO,
        seed: p.seed,
        rounds: 0,
        message,
    };
    let sim = SimEnv::new(p.seed, SimConfig::default());
    let env = BugEnv {
        sim: sim.clone(),
        disk: BugDisk {
            sim: sim.clone(),
            bug: p.bug,
            fsyncs: Rc::default(),
            written: Rc::default(),
        },
    };
    let Some(geometry) = Geometry::new(SEGMENT) else {
        return Err(fail("invalid segment size".into()));
    };
    let log = LogId {
        cluster_id: [0x5A; 16],
        timeline: 1,
        geometry,
    };
    let start = geometry.segment_start(1).unwrap_or(Lsn::ZERO);
    let silent = p.bug == Bug::None && sim.below(3) == 0;
    let world = Rc::new(World {
        env: env.clone(),
        log,
        silent,
        model: RefCell::new(Model {
            groups: Vec::new(),
            durable: start,
            anchor: Anchor::new_log(start),
            older: Anchor::new_log(start),
            silent_loss: false,
        }),
        coverage: Cell::default(),
    });
    let made = sim.block_on(async move {
        // Not through the bug: the database's own directory is durable.
        env.sim.disk().create_dir("wal").await?;
        env.sim.disk().sync_dir("").await?;
        create(&env, &log, &MemoryBudget::root("wal", Limit::Unlimited))
            .await
            .map_err(|_| SysError::Io)
    });
    match made {
        Ok(Ok(())) => {}
        other => return Err(fail(format!("creation failed: {other:?}"))),
    }
    if p.bug != Bug::SkipSyncDir {
        sim.crash();
    }
    for number in 0..=p.rounds {
        let last = number == p.rounds;
        if last && !silent && sim.below(4) == 0 {
            sim.sim_disk().set_faults(DiskFaults::default());
            openings_when_full(&sim, &world)
                .map_err(|e| fail(format!("openings on a full disk: {e}")))?;
        }
        let faults = if last {
            DiskFaults::default()
        } else {
            round_faults(&sim, silent)
        };
        sim.sim_disk().set_faults(faults);
        let end = sim
            .block_on(round(Rc::clone(&world), p.ops, !last))
            .map_err(|e| fail(format!("round {number}: simulation error: {e}")))?;
        let end = end.map_err(|e| fail(format!("round {number}: {e}")))?;
        if end == End::Corrupt {
            break;
        }
        match sim.below(3) {
            0 => sim.crash(),
            1 => sim.kill(),
            // The same process opens the log again, unless it has died.
            _ if end == End::Closed && !sim.sim_disk().has_crashed() => {}
            _ => sim.kill(),
        }
        if number == p.rounds {
            // What the last crash left must hold all that was acknowledged.
            sim.sim_disk().set_faults(DiskFaults::default());
            let end = sim
                .block_on(round(Rc::clone(&world), 0, false))
                .map_err(|e| fail(format!("after the last round: simulation error: {e}")))?;
            end.map_err(|e| fail(format!("after the last round: {e}")))?;
            // A log left running holds the environment, and with it the disk.
            sim.kill();
        }
    }
    Ok(world.coverage.get())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_log_keeps_its_promises() {
        let mut sum = Coverage::default();
        for seed in 0..150 {
            let c = match run_counted(&Params::new(seed)) {
                Ok(c) => c,
                Err(f) => panic!("{f}"),
            };
            sum.opened += c.opened;
            sum.not_opened += c.not_opened;
            sum.acknowledged += c.acknowledged;
            sum.checkpoints += c.checkpoints;
            sum.refused += c.refused;
            sum.found_unacknowledged += c.found_unacknowledged;
            sum.lost += c.lost;
            sum.damaged += c.damaged;
            sum.corrupt += c.corrupt;
            sum.older_copy += c.older_copy;
            sum.openings_when_full += c.openings_when_full;
        }
        let reached = [
            sum.opened > 500,
            sum.not_opened > 5,
            sum.acknowledged > 3000,
            sum.checkpoints > 300,
            sum.refused > 10,
            sum.found_unacknowledged > 50,
            sum.lost > 50,
            sum.damaged > 10,
            sum.corrupt > 10,
            sum.older_copy > 50,
            sum.openings_when_full > 100,
        ];
        assert!(reached.iter().all(|&r| r), "{sum:?}");
    }

    /// About one seed in 250 loses the last durable batch and nothing that
    /// would show it.
    #[test]
    fn a_loss_that_cannot_be_noticed_happens() {
        let reached = (0..5000).any(|seed| match run_counted(&Params::new(seed)) {
            Ok(c) => c.lost_silently > 0,
            Err(f) => panic!("{f}"),
        });
        assert!(reached);
    }

    #[test]
    fn the_checker_catches_deliberate_bugs() {
        for (bug, least) in [
            (Bug::SkipFsync, 20),
            (Bug::SkipSyncDir, 20),
            (Bug::SkipRewrite, 1),
        ] {
            let caught = (0..300)
                .filter(|&seed| {
                    let p = Params {
                        bug,
                        ..Params::new(seed)
                    };
                    run(&p).is_err()
                })
                .count();
            assert!(caught >= least, "{bug:?}: caught {caught}");
        }
    }

    /// Damage right behind the sectors of a recorded fault was not
    /// caused by it.
    #[test]
    fn s4_a_fault_does_not_explain_its_neighbour() {
        let sim = SimEnv::new(1, SimConfig::default());
        let bug = Bug::None;
        let disk = BugDisk {
            sim: sim.clone(),
            bug,
            fsyncs: Rc::default(),
            written: Rc::default(),
        };
        let env = BugEnv {
            sim: sim.clone(),
            disk,
        };
        let geometry = Geometry::new(SEGMENT).unwrap();
        let start = geometry.segment_start(1).unwrap();
        let log = LogId {
            cluster_id: [0x5A; 16],
            timeline: 1,
            geometry,
        };
        let world = Rc::new(World {
            env: env.clone(),
            log,
            silent: true,
            model: RefCell::new(Model {
                groups: Vec::new(),
                durable: start,
                anchor: Anchor::new_log(start),
                older: Anchor::new_log(start),
                silent_loss: false,
            }),
            coverage: Cell::default(),
        });
        let w = Rc::clone(&world);
        sim.block_on(async move {
            env.sim.disk().create_dir("wal").await.unwrap();
            create(&env, &log, &MemoryBudget::root("wal", Limit::Unlimited))
                .await
                .unwrap();
            let path = format!("wal/{}", file_name(1));
            let file = env.disk().open(&path).await.unwrap();
            let lose = DiskFaults {
                lost_write_ppm: 1_000_000,
                ..DiskFaults::default()
            };
            env.sim.sim_disk().set_faults(lose);
            // Sectors 5 and 6 are hit, and nothing else.
            let buf = AlignedBuf::zeroed(2 * SECTOR);
            env.disk()
                .write_at(file, 5 * SECTOR as u64, buf)
                .await
                .0
                .unwrap();
            assert_eq!(env.sim.sim_disk().injected().len(), 1);
            assert!(w.explain(1, 4, 5).is_err(), "the sector before");
            assert!(w.explain(1, 5, 6).is_ok() && w.explain(1, 6, 7).is_ok());
            assert!(w.explain(1, 8, 9).is_err(), "two behind");
            assert!(w.explain(1, 7, 8).is_err(), "the sector behind");
        })
        .unwrap();
    }

    async fn seed_three_batches(world: Rc<World>, env: BugEnv, log: LogId) {
        env.sim.disk().create_dir("wal").await.unwrap();
        env.sim.disk().sync_dir("").await.unwrap();
        create(&env, &log, &MemoryBudget::root("wal", Limit::Unlimited))
            .await
            .unwrap();
        let Opened::Log(wal) = world.open(false).await.unwrap() else {
            panic!("expected open log");
        };
        let header = RecordHeader {
            rm: 9,
            kind: 1,
            ..RecordHeader::OPEN
        };
        // g1: durable without faults.
        let c1 = wal.credit(header.record_len(100).unwrap()).await.unwrap();
        let mut grp1 = wal.begin(c1).unwrap();
        grp1.append(&header, &[1; 100]).unwrap();
        let e1 = grp1.finish().end();
        wal.wait_durable(e1).await.unwrap();
        world.model.borrow_mut().groups.push(Group {
            end: e1,
            records: vec![(e1, 9, padded(vec![1; 100]))],
        });
        world.acknowledge(e1);

        // g2: acknowledged, but its write suffers a LostWrite (visible in OS
        // cache across `kill`, lost upon a later `crash`).
        env.sim.sim_disk().set_faults(DiskFaults {
            lost_write_ppm: 1_000_000,
            ..DiskFaults::default()
        });
        let c2 = wal.credit(header.record_len(100).unwrap()).await.unwrap();
        let mut grp2 = wal.begin(c2).unwrap();
        grp2.append(&header, &[2; 100]).unwrap();
        let e2 = grp2.finish().end();
        wal.wait_durable(e2).await.unwrap();
        world.model.borrow_mut().groups.push(Group {
            end: e2,
            records: vec![(e2, 9, padded(vec![2; 100]))],
        });
        world.acknowledge(e2);

        // g3: unacknowledged to `world.model`, 2 records of 4096 bytes each;
        // both claim `e2`! Durable on disk (`lost_write_ppm = 0`).
        env.sim.sim_disk().set_faults(DiskFaults::default());
        let body = vec![3; 4096 - 24];
        let c3 = wal
            .credit(2 * header.record_len(body.len()).unwrap())
            .await
            .unwrap();
        let mut grp3 = wal.begin(c3).unwrap();
        grp3.append(&header, &body).unwrap();
        grp3.append(&header, &body).unwrap();
        let e3 = grp3.finish().end();
        wal.wait_durable(e3).await.unwrap();
    }

    /// Adversarial test (Q12): checks two blind spots in `World::judge` and
    /// `World::explain`:
    /// 1. `World::explain` uses `<=` instead of `<` on half-open sector ranges,
    ///    falsely explaining damage in sector `s + 1` from a 1-sector fault on `s`.
    /// 2. `World::judge` only walks the latest `prev_crc`-linked chain in
    ///    `BugDisk::written`, missing intact look-ahead proof records left on
    ///    disk after an interrupted opening overwrote an earlier unsynced block.
    #[test]
    fn s4_checker_detects_stale_lookahead_proof_and_adjacent_sector_damage() {
        let sim = SimEnv::new(99, SimConfig::default());
        let env = BugEnv {
            sim: sim.clone(),
            disk: BugDisk {
                sim: sim.clone(),
                bug: Bug::None,
                fsyncs: Rc::default(),
                written: Rc::default(),
            },
        };
        let geometry = Geometry::new(SEGMENT).unwrap();
        let log = LogId {
            cluster_id: [0x5A; 16],
            timeline: 1,
            geometry,
        };
        let start = geometry.segment_start(1).unwrap();
        let world = Rc::new(World {
            env: env.clone(),
            log,
            silent: true,
            model: RefCell::new(Model {
                groups: Vec::new(),
                durable: start,
                anchor: Anchor::new_log(start),
                older: Anchor::new_log(start),
                silent_loss: false,
            }),
            coverage: Cell::default(),
        });

        sim.block_on(seed_three_batches(Rc::clone(&world), env.clone(), log))
            .unwrap();

        // Process is killed (OS cache keeps g2 at file offset 12288..16384, sector 3).
        // Tear the first block of g3 (file offset 16384..20480, sector 4), leaving
        // g3's second record `R_old` intact at file offset 20480..24576 (sector 5)
        // claiming `e2`.
        sim.kill();
        let seg1 = format!("wal/{}", file_name(1));
        assert!(sim.sim_disk().corrupt(&seg1, 16_384, 0));

        // Count segments so `crash_after_io` hits Step 7's `fsync` right after
        // Step 7's `write_at` overwrites `BugDisk::written` at file offset 16384:
        // 1=sync_dir, N*read_at, 1=rewrite write_at, N*rewrite fsync,
        // 1=open record write_at, 1=open record fsync (crash here = 2*N + 4).
        let n_segs = sim
            .block_on({
                let env = env.clone();
                async move { env.sim.disk().list("wal").await.unwrap().len() as u64 }
            })
            .unwrap();
        sim.sim_disk().set_faults(DiskFaults {
            lost_write_ppm: 1_000_000,
            crash_after_io: Some(sim.sim_disk().io_count() + 2 * n_segs + 4),
            ..DiskFaults::default()
        });
        sim.block_on({
            let env = env.clone();
            let anchor = world.model.borrow().anchor;
            async move {
                let cfg = Config {
                    log,
                    buffer_limit: 64 << 10,
                    budget: MemoryBudget::root("wal", Limit::Unlimited),
                };
                let res = Opening::start(env, cfg, anchor, anchor.redo, &mut |_| {}).await;
                assert!(matches!(res, Err(WalError::Stopped { .. })));
            }
        })
        .unwrap();

        // Power loss (`crash`): g2's LostWrite (sector 3 = file offset 12288..16384)
        // and the unsynced open record (sector 4 = 16384..20480) revert on disk,
        // while `R_old` at sector 5 (file offset 20480..24576) remains intact on disk
        // with `durable_claim == e2 > e1`, proving that g2 was durable!
        sim.sim_disk().set_faults(DiskFaults::default());
        sim.crash();

        // Confirm `Opening::start` itself detects the corruption via `look_ahead`.
        sim.block_on({
            let env = env.clone();
            let anchor = world.model.borrow().anchor;
            async move {
                let cfg = Config {
                    log,
                    buffer_limit: 64 << 10,
                    budget: MemoryBudget::root("wal", Limit::Unlimited),
                };
                let err = Opening::start(env, cfg, anchor, anchor.redo, &mut |_| {})
                    .await
                    .err();
                assert!(
                    matches!(
                        err,
                        Some(WalError::Corrupt(
                            columnite_wal::scan::LogError::Lost { .. }
                        ))
                    ),
                    "expected LogError::Lost from look-ahead, got {err:?}"
                );
            }
        })
        .unwrap();

        // Check 1: before the interrupted opening's LostWrite on sector 4, test
        // `World::explain` on sector 6 (`[6, 7)`), or here after faults on sectors 3
        // and 4 (`[3, 4)` and `[4, 5)`), `World::explain` must NOT explain damage in
        // adjacent sector 5 (`[5, 6)`), where no fault was ever injected!
        let adjacent_explained = world.explain(1, 5, 6).is_ok();

        // Check 2: `World::judge` must report `verdict.proof == true` so the
        // checker rejects any broken `look_ahead` that would open and lose g2.
        let verdict = sim
            .block_on(async move { world.judge().await })
            .unwrap()
            .unwrap();
        assert!(
            !adjacent_explained && verdict.proof,
            "checker blind spots: adjacent_explained={adjacent_explained} (expected false), verdict={verdict:?} (expected proof=true)"
        );
    }

    /// A new database with silent faults, without its files.
    fn silent_world(sim: &SimEnv) -> Rc<World> {
        let disk = BugDisk {
            sim: sim.clone(),
            bug: Bug::None,
            fsyncs: Rc::default(),
            written: Rc::default(),
        };
        let env = BugEnv {
            sim: sim.clone(),
            disk,
        };
        let geometry = Geometry::new(SEGMENT).unwrap();
        let start = geometry.segment_start(1).unwrap();
        Rc::new(World {
            env,
            log: LogId {
                cluster_id: [0x5A; 16],
                timeline: 1,
                geometry,
            },
            silent: true,
            model: RefCell::new(Model {
                groups: Vec::new(),
                durable: start,
                anchor: Anchor::new_log(start),
                older: Anchor::new_log(start),
                silent_loss: false,
            }),
            coverage: Cell::default(),
        })
    }

    /// The last durable batch is lost silently, and
    /// the next opening is cut off after each of its I/Os. The model gives up
    /// the batch only if that opening fsynced its segment or wrote over it
    /// (review 3B), and the log then opens in any case: a model that kept a
    /// batch it should have given up would refuse the next opening.
    #[test]
    fn s4_a_failed_opening_relaxes_the_model_only_after_a_write() {
        let mut kinds = [0; 2];
        for seed in 0..12 {
            for cut in 1.. {
                let sim = SimEnv::new(seed, SimConfig::default());
                let world = silent_world(&sim);
                let (env, log) = (world.env.clone(), world.log);
                let w = Rc::clone(&world);
                sim.block_on(async move {
                    env.sim.disk().create_dir("wal").await.unwrap();
                    env.sim.disk().sync_dir("").await.unwrap();
                    let budget = MemoryBudget::root("wal", Limit::Unlimited);
                    create(&env, &log, &budget).await.unwrap();
                    let Opened::Log(wal) = w.open(false).await.unwrap() else {
                        panic!("not open");
                    };
                    env.sleep(Duration::from_millis(50)).await;
                    for lost in [0, 1_000_000] {
                        env.sim.sim_disk().set_faults(DiskFaults {
                            lost_write_ppm: lost,
                            ..DiskFaults::default()
                        });
                        let end = loop {
                            if let Some(end) = append(&w, &wal).await.unwrap().unwrap() {
                                break end;
                            }
                        };
                        acknowledged(&w, &wal, end).await.unwrap().unwrap();
                    }
                })
                .unwrap();
                sim.sim_disk().set_faults(DiskFaults::default());
                sim.crash();
                let w = Rc::clone(&world);
                let verdict = sim
                    .block_on(async move { w.judge().await })
                    .unwrap()
                    .unwrap();
                if verdict.first.is_none() || verdict.header || verdict.proof {
                    break;
                }
                let durable = world.model.borrow().durable;
                let events = world.env.disk.written.borrow().events.len();
                sim.sim_disk().set_faults(DiskFaults {
                    crash_after_io: Some(sim.sim_disk().io_count() + cut),
                    ..DiskFaults::default()
                });
                let w = Rc::clone(&world);
                let opened = sim
                    .block_on(async move { w.open(true).await })
                    .unwrap()
                    .unwrap();
                if !matches!(opened, Opened::NotNow) {
                    break;
                }
                let wrote = verdict.first.is_some_and(|at| world.lost_by(at, events));
                if world.coverage.get().opened == 1 && world.coverage.get().not_opened == 1 {
                    let m = world.model.borrow();
                    assert_eq!(m.silent_loss, wrote, "seed {seed} cut {cut}");
                    assert_eq!(m.durable < durable, wrote, "seed {seed} cut {cut}");
                    kinds[usize::from(wrote)] += 1;
                }
                if cut % 2 == 0 {
                    sim.crash();
                } else {
                    sim.kill();
                }
                sim.sim_disk().set_faults(DiskFaults::default());
                let w = Rc::clone(&world);
                let opened = sim.block_on(async move { w.open(false).await }).unwrap();
                match opened {
                    Ok(Opened::Log(_)) => {}
                    Ok(_) => panic!("seed {seed} cut {cut}: did not open"),
                    Err(e) => panic!("seed {seed} cut {cut}: {e}"),
                }
            }
        }
        assert!(kinds.iter().all(|&n| n > 10), "{kinds:?}");
    }

    /// Adversarial test (Q12): verifies that the scenario checker does not
    /// silently accept an incomplete atomic group (`group_end == false`)
    /// emitted at the tail of both `Opening::start` (`first`) and
    /// `Opening::replay` (`second`).
    #[test]
    fn a_group_that_is_not_whole_is_refused() {
        let sim = SimEnv::new(777, SimConfig::default());
        let world = silent_world(&sim);
        let (env, log) = (world.env.clone(), world.log);
        let geometry = log.geometry;

        let leaked_incomplete_accepted = sim
            .block_on({
                let world = Rc::clone(&world);
                async move {
                    env.sim.disk().create_dir("wal").await.unwrap();
                    env.sim.disk().sync_dir("").await.unwrap();
                    create(&env, &log, &MemoryBudget::root("wal", Limit::Unlimited))
                        .await
                        .unwrap();
                    let Opened::Log(wal) = world.open(false).await.unwrap() else {
                        panic!("expected open log");
                    };
                    let header = RecordHeader {
                        rm: 9,
                        kind: 1,
                        ..RecordHeader::OPEN
                    };
                    let c1 = wal.credit(header.record_len(64).unwrap()).await.unwrap();
                    let mut grp1 = wal.begin(c1).unwrap();
                    grp1.append(&header, &[0xAB; 64]).unwrap();
                    let e1 = grp1.finish().end();
                    wal.wait_durable(e1).await.unwrap();
                    world.model.borrow_mut().groups.push(Group {
                        end: e1,
                        records: vec![(e1, 9, padded(vec![0xAB; 64]))],
                    });
                    world.acknowledge(e1);
                    wal.close().await.unwrap();

                    let anchor = world.model.borrow().anchor;
                    let cfg = Config {
                        log,
                        buffer_limit: 64 << 10,
                        budget: MemoryBudget::root("wal", Limit::Unlimited),
                    };
                    let mut first = Reader::default();
                    let opening = Opening::start(env, cfg, anchor, anchor.redo, &mut |r| {
                        first.record(geometry, r);
                    })
                    .await
                    .unwrap();
                    let mut second = Reader::default();
                    let mut replay = opening.replay().unwrap();
                    while let Some(groups) = replay.next().await.unwrap() {
                        for r in groups.records() {
                            second.record(geometry, &r);
                        }
                    }
                    drop(replay);

                    // Simulate a buggy scanner + replayer that both leaked a half-group record (`group_end = false`).
                    let mut raw_half = Vec::new();
                    RecordHeader {
                        rm: 9,
                        kind: 1,
                        group_end: false,
                        page_images: false,
                        space: 0,
                        txn: None,
                    }
                    .append_to(b"half_grp", &mut raw_half)
                    .unwrap();
                    let at = opening.end();
                    columnite_wal::record::stamp(Seed::new(&log), &mut raw_half, at, 0, at);
                    let half_rec = Record::decode(Seed::new(&log), &raw_half, at).unwrap();
                    first.record(geometry, &half_rec);
                    second.record(geometry, &half_rec);

                    let check_ok = world.check(&first, &opening, Verdict::default()).is_ok();
                    let eq_ok = second == first;
                    opening.close().await;
                    check_ok && eq_ok
                }
            })
            .unwrap();

        assert!(
            !leaked_incomplete_accepted,
            "checker accepted an incomplete tail group (`!first.open.is_empty()`) in both reads"
        );
    }

    /// Review Lens B adversarial test (Q12, Blocking Finding 2):
    /// When a durable, acknowledged group (`g2` at `e2`, sector 3) is temporarily
    /// hidden in the OS page cache (`SimDisk::current`) across `sim.kill()` by an
    /// unsynced misdirected write while `SimDisk::durable` still holds intact `g2`,
    /// and the next `World::open(true)` fails at Step 6's `write_at` (`crash_after_io`
    /// in `SimDisk::begin`, writing ZERO bytes to `SimDisk` and never reaching Step 7),
    /// a subsequent power failure (`sim.crash()`) restores intact `g2` on disk.
    /// Because the failed opening never overwrote `verdict.end` (in fact wrote 0 bytes
    /// to `SimDisk`), `World` must NOT drop its demand `model.durable >= e2` or set
    /// `model.silent_loss = true` (which disables false-corruption detection).
    #[test]
    #[allow(clippy::too_many_lines)] // one scenario, step by step
    fn a_failed_opening_that_did_not_reach_the_damage_keeps_the_model() {
        let mut reproduced = false;
        for seed in 0..300u64 {
            let sim = SimEnv::new(seed, SimConfig::default());
            let world = silent_world(&sim);
            let (env, log) = (world.env.clone(), world.log);
            let e2 = sim
                .block_on({
                    let world = Rc::clone(&world);
                    async move {
                        env.sim.disk().create_dir("wal").await.unwrap();
                        env.sim.disk().sync_dir("").await.unwrap();
                        create(&env, &log, &MemoryBudget::root("wal", Limit::Unlimited))
                            .await
                            .unwrap();
                        let Opened::Log(wal) = world.open(false).await.unwrap() else {
                            panic!("expected open log");
                        };
                        env.sleep(Duration::from_millis(50)).await;
                        let hdr = RecordHeader {
                            rm: 9,
                            kind: 1,
                            ..RecordHeader::OPEN
                        };
                        // g1 (sector 2, file offset 8192..12288) and g2 (sector 3, 12288..16384):
                        // both acknowledged and durable in `SimDisk::durable`.
                        let mut last_ack = Lsn::ZERO;
                        for tag in [1u8, 2u8] {
                            let c = wal.credit(hdr.record_len(100).unwrap()).await.unwrap();
                            let mut grp = wal.begin(c).unwrap();
                            grp.append(&hdr, &[tag; 100]).unwrap();
                            let end = grp.finish().end();
                            wal.wait_durable(end).await.unwrap();
                            world.model.borrow_mut().groups.push(Group {
                                end,
                                records: vec![(end, 9, padded(vec![tag; 100]))],
                            });
                            world.acknowledge(end);
                            last_ack = end;
                        }
                        // Unacknowledged g3: flusher's `write_at` is misdirected, and its `fsync`
                        // hits `crash_after_io` before completing.
                        let base_io = env.sim.sim_disk().io_count();
                        env.sim.sim_disk().set_faults(DiskFaults {
                            misdirected_write_ppm: 1_000_000,
                            crash_after_io: Some(base_io + 2),
                            ..DiskFaults::default()
                        });
                        let c3 = wal.credit(hdr.record_len(100).unwrap()).await.unwrap();
                        let mut grp3 = wal.begin(c3).unwrap();
                        grp3.append(&hdr, &[3u8; 100]).unwrap();
                        let _ = grp3.finish();
                        env.sleep(Duration::from_millis(10)).await;
                        last_ack
                    }
                })
                .unwrap();

            // Pick a seed where g3's unsynced write landed on sector 3 (g2's sector).
            let hit_g2 = sim
                .sim_disk()
                .injected()
                .iter()
                .any(|f| f.kind == FaultKind::MisdirectedWrite && f.landed == Some(3));
            if !hit_g2 {
                continue;
            }
            sim.kill();
            sim.sim_disk().set_faults(DiskFaults::default());

            let v_before = sim
                .block_on({
                    let w = Rc::clone(&world);
                    async move { w.judge().await }
                })
                .unwrap()
                .unwrap();
            assert!(v_before.first.is_some() && !v_before.header && !v_before.proof);

            // Cut off `World::open(true)` at Step 6's `write_at` (`SimDisk::begin` fails
            // with `SysError::Crashed`, so 0 bytes are written to `SimDisk`!).
            let n_segs = sim
                .block_on({
                    let env = world.env.clone();
                    async move { env.sim.disk().list("wal").await.unwrap().len() as u64 }
                })
                .unwrap();
            // In `Opening::start`: 1 (`list`) + 1 (`sync_dir`) + `n_segs` (`read_at`) + 1 (`rewrite` `write_at`).
            let cut_at_step6_write = sim.sim_disk().io_count() + 2 + n_segs + 1;
            sim.sim_disk().set_faults(DiskFaults {
                crash_after_io: Some(cut_at_step6_write),
                torn_ppm: 0,
                ..DiskFaults::default()
            });
            let res = sim
                .block_on({
                    let w = Rc::clone(&world);
                    async move { w.open(true).await }
                })
                .unwrap()
                .unwrap();
            assert!(matches!(res, Opened::NotNow));

            // Power failure (`torn_ppm = 0`): pick seed where `SimDisk::crash` restores
            // `SimDisk::durable[3]` (intact `g2`) rather than the unsynced pending sector.
            sim.crash();
            sim.sim_disk().set_faults(DiskFaults::default());

            let found_on_disk = sim
                .block_on({
                    let env = world.env.clone();
                    let anchor = world.model.borrow().anchor;
                    async move {
                        let cfg = Config {
                            log,
                            buffer_limit: 64 << 10,
                            budget: MemoryBudget::root("wal", Limit::Unlimited),
                        };
                        let mut reader = Reader::default();
                        let opening = Opening::start(env, cfg, anchor, anchor.redo, &mut |r| {
                            reader.record(log.geometry, r);
                        })
                        .await
                        .unwrap();
                        opening.close().await;
                        reader.groups.len()
                    }
                })
                .unwrap();
            if found_on_disk < 2 {
                continue;
            }

            // Both `g1` and `g2` survived intact on disk and the failed opening wrote 0 bytes!
            reproduced = true;
            let m = world.model.borrow();
            assert!(
                m.durable >= e2 && !m.silent_loss,
                "seed {seed}: failed opening wrote 0 bytes to SimDisk and g2 ({e2:?}) is intact on disk, yet checker dropped model.durable to {:?} and set silent_loss={}",
                m.durable,
                m.silent_loss
            );
            break;
        }
        assert!(
            reproduced,
            "no seed in 0..300 hit the misdirected-onto-sector-3 + durable-win path"
        );
    }
}
