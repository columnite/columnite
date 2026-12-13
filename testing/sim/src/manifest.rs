// SPDX-License-Identifier: AGPL-3.0-only

//! The two files of the manifest under crashes, kills, I/O errors and silent
//! faults (P1-A18, Verification).
//!
//! Each seed is one database. Its creation is cut off up to three times; then it goes through several rounds. In a round it
//! is opened, checkpoints update the manifest and segments below
//! [`Manifests::keep`] are removed, until a crash point, the death of the
//! process or a clean end. Between two rounds the process is killed or the
//! power fails.
//!
//! Before each opening the checker reads the two files and the names of the
//! segments from the disk. An opening that succeeds must use the newest valid
//! copy there, unless the device could not read it, and
//!
//! 1. the segment with the redo LSN of that copy exists: none of the log it
//!    needs was removed;
//! 2. the anchor is the last acknowledged one or one begun later, unless a
//!    silent fault was injected or a file could not be read, also by an
//!    opening before this one that failed.
//!
//! An opening may fail only because of an error or a fault in this very
//! round. **A seed has one kind of trouble besides crashes:** failing fsyncs,
//! failing reads and writes, or a single silent fault at any write. Whatever
//! the crashes, the database must open in the end. One exception is out of
//! scope (P1-D12): a lost write that reads hide until the power fails,
//! followed by a torn one.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::rc::Rc;
use std::time::Duration;

use columnite_base::error::{SqlError, SqlState};
use columnite_base::id::Lsn;
use columnite_base::memory::{Limit, MemoryBudget};
use columnite_storage::create::CreateError;
use columnite_storage::manifest::Manifest;
use columnite_storage::manifests::{FILES, ManifestError, Manifests, Problem};
use columnite_sys::buf::AlignedBuf;
use columnite_sys::rng::Rng;
use columnite_sys::sim::{DiskFaults, SimConfig, SimEnv};
use columnite_sys::time::Instant;
use columnite_sys::{Disk, Env, FileId, JoinHandle, Result as SysResult, SysError};
use columnite_wal::error::WalError;
use columnite_wal::scan::Anchor;
use columnite_wal::segment::{DIRECTORY, Geometry, file_name, parse_file_name};

use crate::Failure;

const SCENARIO: &str = "manifest";
const SEGMENT: u32 = 128 << 10;

/// Scenario parameters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Params {
    /// Seed of the environment.
    pub seed: u64,
    /// Rounds before the last one, which has no faults.
    pub rounds: u32,
    /// Most updates in a round.
    pub ops: u32,
    /// Deliberate bug, used to prove the checker catches violations.
    pub bug: Bug,
    /// The trouble of every seed; `None`: a random one.
    pub trouble: Option<Trouble>,
}

impl Params {
    /// Default parameters for `seed`.
    pub fn new(seed: u64) -> Self {
        Self {
            seed,
            rounds: 10,
            ops: 5,
            bug: Bug::None,
            trouble: None,
        }
    }
}

/// Deliberately wrong behaviour between the manifest and the disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bug {
    /// None.
    None,
    /// Writes that change nothing are left out, as if an opening trusted
    /// the bytes it has read to be durable.
    SkipRewrite,
    /// An update does not fsync a copy that it had to write again.
    SkipRewriteFsync,
    /// Reading back finds whatever was written last.
    NoReadBack,
    /// An update writes to the file of the copy in use.
    OverwriteNewest,
    /// The log is removed up to the last checkpoint.
    KeepTooLittle,
}

/// The trouble of a seed besides crashes. All but the first three are silent
/// and happen once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trouble {
    /// None.
    None,
    /// Failing fsyncs.
    Fsync,
    /// Failing reads and writes.
    Io,
    /// A write is dropped, and reads show it.
    Dropped,
    /// A write is lost, and reads hide it until the power fails.
    Lost,
    /// A write lands in the other file.
    Misdirected,
    /// A bit flips in one of two good copies.
    Rot,
    /// The operator moves one of two good files away.
    Moved,
}

/// Which operation is running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Other,
    /// With the index of the file that holds the copy in use: the one that an
    /// update opens first.
    Update(Option<usize>),
}

/// Counts of what happened, to prove that the scenario reaches it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Coverage {
    /// Creations that were cut off.
    pub cut_off: u32,
    /// Successful openings.
    pub opened: u32,
    /// Openings that failed.
    pub not_opened: u32,
    /// Updates acknowledged.
    pub updated: u32,
    /// Copies that an opening replaced.
    pub repaired: u32,
    /// Openings that used an older copy because of an unreadable file.
    pub older: u32,
    /// Silent faults injected.
    pub silent: u32,
    /// Databases given up for the exception that is out of scope.
    pub excused: u32,
}

struct Shared {
    sim: SimEnv,
    bug: Bug,
    phase: Cell<Phase>,
    /// Open files of the manifest, by index in [`FILES`].
    open: RefCell<Vec<(FileId, usize)>>,
    /// What was last written to each.
    written: RefCell<[Vec<u8>; 2]>,
    /// Writes of the manifest until the drop or loss of one.
    fault_in: Cell<Option<(u32, Trouble)>>,
    /// Only writes of updates count for that.
    in_updates: Cell<bool>,
}

/// The simulator with a [`Bug`] and a silent fault at a chosen write.
#[derive(Clone)]
struct TestEnv(Rc<Shared>);

impl Rng for TestEnv {
    fn next_u64(&self) -> u64 {
        self.0.sim.next_u64()
    }
}

impl Env for TestEnv {
    type Disk = Self;
    type Net = <SimEnv as Env>::Net;

    fn disk(&self) -> &Self {
        self
    }
    fn net(&self) -> &Self::Net {
        self.0.sim.net()
    }
    fn now(&self) -> Instant {
        self.0.sim.now()
    }
    fn sleep(&self, d: Duration) -> impl Future<Output = ()> + 'static {
        self.0.sim.sleep(d)
    }
    fn spawn<F>(&self, fut: F) -> JoinHandle<F::Output>
    where
        F: Future + 'static,
        F::Output: 'static,
    {
        self.0.sim.spawn(fut)
    }
}

impl TestEnv {
    fn sim_disk(&self) -> &<SimEnv as Env>::Disk {
        self.0.sim.disk()
    }

    fn start(&self, phase: Phase) {
        self.0.phase.set(phase);
    }

    /// Index in [`FILES`] of an open file of the manifest.
    fn copy_of(&self, file: FileId) -> Option<usize> {
        let open = self.0.open.borrow();
        open.iter().find(|(f, _)| *f == file).map(|&(_, at)| at)
    }

    fn opened(&self, path: &str, file: FileId) {
        if let Some(at) = FILES.iter().position(|f| *f == path) {
            self.0.open.borrow_mut().push((file, at));
        }
    }

    /// `true` if this write of the manifest is the one to drop or lose.
    fn is_hit(&self) -> Option<Trouble> {
        let (left, kind) = self.0.fault_in.get()?;
        if self.0.in_updates.get() && self.0.phase.get() == Phase::Other {
            return None;
        }
        let next = left.checked_sub(1).map(|n| (n, kind));
        self.0.fault_in.set(next);
        next.is_none().then_some(kind)
    }
}

impl Disk for TestEnv {
    async fn create_dir(&self, path: &str) -> SysResult<()> {
        self.sim_disk().create_dir(path).await
    }
    async fn create(&self, path: &str) -> SysResult<FileId> {
        let file = self.sim_disk().create(path).await?;
        self.opened(path, file);
        Ok(file)
    }
    async fn open(&self, path: &str) -> SysResult<FileId> {
        let mut path = path;
        match self.0.phase.get() {
            Phase::Update(None) => {
                let own = FILES.iter().position(|f| *f == path);
                self.0.phase.set(Phase::Update(own));
            }
            Phase::Update(Some(own)) if self.0.bug == Bug::OverwriteNewest => path = FILES[own],
            _ => {}
        }
        let file = self.sim_disk().open(path).await?;
        self.opened(path, file);
        Ok(file)
    }
    async fn close(&self, file: FileId) -> SysResult<()> {
        self.0.open.borrow_mut().retain(|(f, _)| *f != file);
        self.sim_disk().close(file).await
    }
    async fn read_at(
        &self,
        file: FileId,
        offset: u64,
        buf: AlignedBuf,
    ) -> (SysResult<usize>, AlignedBuf) {
        let (result, mut buf) = self.sim_disk().read_at(file, offset, buf).await;
        let update = matches!(self.0.phase.get(), Phase::Update(_));
        if self.0.bug == Bug::NoReadBack
            && update
            && result == Ok(4096)
            && let Some(at) = self.copy_of(file)
        {
            let written = &self.0.written.borrow()[at];
            if !written.is_empty() {
                buf[..4096].copy_from_slice(written);
            }
        }
        (result, buf)
    }
    async fn write_at(
        &self,
        file: FileId,
        offset: u64,
        buf: AlignedBuf,
    ) -> (SysResult<usize>, AlignedBuf) {
        let Some(at) = self.copy_of(file) else {
            return self.sim_disk().write_at(file, offset, buf).await;
        };
        if self.0.bug == Bug::SkipRewrite {
            let there = AlignedBuf::zeroed(buf.len());
            let (read, there) = self.sim_disk().read_at(file, offset, there).await;
            if read == Ok(buf.len()) && *there == *buf {
                return (read, buf);
            }
        }
        self.0.written.borrow_mut()[at] = buf.to_vec();
        let before = self.sim_disk().faults();
        match self.is_hit() {
            Some(Trouble::Dropped) => self.sim_disk().set_faults(DiskFaults {
                dropped_write_ppm: 1_000_000,
                ..before.clone()
            }),
            Some(Trouble::Lost) => self.sim_disk().set_faults(DiskFaults {
                lost_write_ppm: 1_000_000,
                ..before.clone()
            }),
            _ => {}
        }
        let result = self.sim_disk().write_at(file, offset, buf).await;
        self.sim_disk().set_faults(before);
        result
    }
    async fn fsync(&self, file: FileId) -> SysResult<()> {
        if let Some(at) = self.copy_of(file) {
            let skip = match self.0.bug {
                Bug::SkipRewriteFsync => self.0.phase.get() == Phase::Update(Some(at)),
                _ => false,
            };
            if skip {
                return Ok(());
            }
        }
        self.sim_disk().fsync(file).await
    }
    async fn set_len(&self, file: FileId, len: u64) -> SysResult<()> {
        self.sim_disk().set_len(file, len).await
    }
    async fn allocate(&self, file: FileId, offset: u64, len: u64) -> SysResult<()> {
        self.sim_disk().allocate(file, offset, len).await
    }
    async fn len(&self, file: FileId) -> SysResult<u64> {
        self.sim_disk().len(file).await
    }
    async fn remove(&self, path: &str) -> SysResult<()> {
        self.sim_disk().remove(path).await
    }
    async fn rename(&self, from: &str, to: &str) -> SysResult<()> {
        self.sim_disk().rename(from, to).await
    }
    async fn list(&self, dir: &str) -> SysResult<Vec<String>> {
        self.sim_disk().list(dir).await
    }
    async fn sync_dir(&self, dir: &str) -> SysResult<()> {
        self.sim_disk().sync_dir(dir).await
    }
}

/// What must be true of the manifest.
struct World {
    env: TestEnv,
    geometry: Geometry,
    /// The last acknowledged anchor.
    acked: Cell<Anchor>,
    /// The highest segment that was created.
    segments: Cell<u64>,
    trouble: Trouble,
    /// The round may crash.
    crashes: Cell<bool>,
    /// The silent fault was set up.
    armed: Cell<bool>,
    /// A copy was damaged or moved between two rounds.
    damaged: Cell<bool>,
    /// An opening failed while files could not be read. Its repair may have
    /// given the newer copy up.
    gave_up: Cell<bool>,
    /// The database is lost to the exception that is out of scope.
    excused: Cell<bool>,
    /// The end of each acknowledged anchor, with the faults injected by then.
    acks: RefCell<Vec<(Lsn, usize)>>,
    coverage: Cell<Coverage>,
}

/// What the disk holds before an opening.
#[derive(Debug)]
struct Truth {
    copies: [Option<Manifest>; 2],
    segments: Vec<u64>,
}

fn segment_path(number: u64) -> String {
    format!("{DIRECTORY}/{}", file_name(number))
}

impl World {
    fn count(&self, f: impl FnOnce(&mut Coverage)) {
        let mut c = self.coverage.get();
        f(&mut c);
        self.coverage.set(c);
    }

    /// Creates the database, cut off a few times by a crash or a kill.
    async fn create(&self, faults: DiskFaults) -> Result<bool, String> {
        let env = &self.env;
        let calm = faults == DiskFaults::default();
        env.sim_disk().set_faults(faults);
        let budget = MemoryBudget::root("sim", Limit::Unlimited);
        let created = columnite_storage::create::create(env.clone(), self.geometry, &budget);
        match created.await {
            Ok(_) => Ok(true),
            // An attempt before was cut off after the rename, which may not
            // be durable yet: that is the duty of the opening.
            Err(CreateError::Exists) => {
                let opened = Manifests::open(env.clone(), self.geometry).await;
                match opened {
                    Ok(_) => Ok(true),
                    Err(e) if calm || e.sqlstate() != SqlState::IO_ERROR => {
                        Err(format!("created, but did not open: {e}"))
                    }
                    Err(_) => Ok(false),
                }
            }
            Err(e) if calm => Err(format!("not created: {e}")),
            Err(
                CreateError::Files(ManifestError::Io { .. })
                | CreateError::Log(WalError::Stopped { .. }),
            ) => Ok(false),
            Err(CreateError::Incomplete(e)) if e.sqlstate() == SqlState::IO_ERROR => Ok(false),
            Err(e) => Err(format!("creation: {e}")),
        }
    }

    /// Reads the disk without faults.
    async fn truth(&self) -> SysResult<Truth> {
        let disk = self.env.sim_disk();
        let mut copies = [None; 2];
        for (copy, name) in copies.iter_mut().zip(FILES) {
            let file = match disk.open(name).await {
                Ok(file) => file,
                Err(SysError::NotFound) => continue,
                Err(e) => return Err(e),
            };
            let len = usize::try_from(disk.len(file).await?).unwrap_or(0);
            let (n, buf) = disk.read_at(file, 0, AlignedBuf::zeroed(8192)).await;
            disk.close(file).await?;
            *copy = Manifest::decode(&buf[..n?.min(len)]).ok();
        }
        let names = disk.list(DIRECTORY).await?;
        let segments = names.iter().filter_map(|n| parse_file_name(n)).collect();
        Ok(Truth { copies, segments })
    }

    fn has_log(&self, truth: &Truth, m: &Manifest) -> bool {
        let first = self.geometry.locate(m.anchor.redo).0;
        truth.segments.contains(&first)
    }

    /// Opens the manifest and checks what it found.
    ///
    /// # Returns
    /// `None` if it did not open, for a reason that is allowed.
    async fn open(&self, faults: DiskFaults) -> Result<Option<Manifests<TestEnv>>, String> {
        let truth = self.truth().await.map_err(|e| e.to_string())?;
        let may_fail = faults.crash_after_io.is_some()
            || faults.io_error_ppm > 0
            || faults.fsync_error_ppm > 0;
        self.env.sim_disk().set_faults(faults);
        let silent = self.env.sim_disk().injected().len();
        let opened = Manifests::open(self.env.clone(), self.geometry).await;
        let silent = self.env.sim_disk().injected().len() > silent;
        let m = match opened {
            Ok(m) => m,
            Err(e) => {
                self.count(|c| c.not_opened += 1);
                self.gave_up.set(self.trouble == Trouble::Io);
                return self.explain(&e, &truth, silent, may_fail).map(|()| None);
            }
        };
        let problem = m.repaired().map(|(_, p)| p.clone());
        let unreadable = problem == Some(Problem::Unreadable);
        let newest = truth.copies.iter().flatten().max_by_key(|c| c.sequence);
        let newest = newest.ok_or("opened without a valid copy")?;
        let used = m.anchor();
        self.count(|c| {
            c.opened += 1;
            c.repaired += u32::from(!matches!(problem, None | Some(Problem::Gap(_))));
            c.older += u32::from(used != newest.anchor);
        });
        if used != newest.anchor && !unreadable {
            return Err(format!("{used:?} is used although the disk has {newest:?}"));
        }
        let (first, _) = self.geometry.locate(used.redo);
        if !truth.segments.contains(&first) {
            return Err(format!("{used:?} is used, but its log was removed"));
        }
        let acked = self.acked.get();
        let gave_up = self.gave_up.replace(false);
        if used.end < acked.end && !unreadable && !gave_up && !self.hit_since(used) {
            return Err(format!("{acked:?} was acknowledged, {used:?} is found"));
        }
        self.ack(used);
        Ok(Some(m))
    }

    /// Checks that an opening was allowed to fail.
    ///
    /// # Arguments
    /// * `may_fail` - the faults of the opening could make an I/O fail.
    fn explain(
        &self,
        e: &ManifestError,
        truth: &Truth,
        silent: bool,
        may_fail: bool,
    ) -> Result<(), String> {
        if self.out_of_scope(truth) {
            self.excused.set(true);
            return Ok(());
        }
        let allowed = match e {
            ManifestError::Io { .. } => may_fail,
            ManifestError::NoCopy(problems) => problems.contains(&Problem::Unreadable),
            // Every copy keeps its log (`keep`), also while the other one
            // cannot be read: a missing segment is a bug.
            ManifestError::NotWritten(_) => silent,
            _ => false,
        };
        if allowed {
            Ok(())
        } else {
            Err(format!("did not open: {e}; on the disk: {truth:?}"))
        }
    }

    /// A lost write that reads hid, followed by a torn one, left no copy that
    /// can be used.
    fn out_of_scope(&self, truth: &Truth) -> bool {
        self.trouble == Trouble::Lost
            && self.was_hit()
            && !truth
                .copies
                .iter()
                .flatten()
                .any(|m| self.has_log(truth, m))
    }

    /// Notes an acknowledged anchor.
    fn ack(&self, anchor: Anchor) {
        self.acked.set(anchor);
        self.acks
            .borrow_mut()
            .push((anchor.end, self.faults_so_far()));
    }

    /// Faults so far, a damaged copy included.
    fn faults_so_far(&self) -> usize {
        self.env.sim_disk().injected().len() + usize::from(self.damaged.get())
    }

    /// A fault came after `used` was acknowledged: only such a fault can
    /// lose what was acknowledged after it (P1-D12).
    fn hit_since(&self, used: Anchor) -> bool {
        let acks = self.acks.borrow();
        let then = acks.iter().rev().find(|(end, _)| *end <= used.end);
        self.faults_so_far() > then.map_or(0, |&(_, faults)| faults)
    }

    /// The silent fault has happened.
    fn was_hit(&self) -> bool {
        self.damaged.get() || !self.env.sim_disk().injected().is_empty()
    }

    /// Moves the checkpoint on and removes the log that is not needed.
    ///
    /// # Returns
    /// `false` if an error stopped it.
    async fn checkpoint(&self, m: &mut Manifests<TestEnv>) -> bool {
        self.try_checkpoint(m).await.is_some()
    }

    async fn try_checkpoint(&self, m: &mut Manifests<TestEnv>) -> Option<()> {
        let env = &self.env;
        let last = m.anchor();
        // Often in the same segment, sometimes several further on.
        let skip = [0, 0, 1, 1, 3][pick(env, 5)];
        let target = self.geometry.locate(last.end).0 + skip;
        for n in self.segments.get() + 1..=target {
            // The log writes the records before anything points to them.
            let path = segment_path(n);
            let file = match env.create(&path).await {
                Err(SysError::AlreadyExists) => env.open(&path).await.ok()?,
                file => file.ok()?,
            };
            env.close(file).await.ok()?;
            env.sync_dir(DIRECTORY).await.ok()?;
            self.segments.set(n);
        }
        let redo = if skip == 0 {
            last.end
        } else {
            self.geometry.segment_start(target)?
        };
        let next = Anchor {
            redo,
            end: self.geometry.normalize(Lsn::new(redo.get() + 64)),
            crc: u32::try_from(env.next_u64() >> 32).ok()?,
        };
        let faults = env.sim_disk().faults();
        if self.crashes.get() && env.below(if self.was_hit() { 2 } else { 5 }) == 0 {
            // Most crash points of a round lie outside the few I/Os of an
            // update, and the one after a silent fault is the critical one.
            env.sim_disk().set_faults(DiskFaults {
                crash_after_io: Some(env.sim_disk().io_count() + 1 + env.below(6)),
                ..faults
            });
        }
        env.start(Phase::Update(None));
        let updated = m.update(next).await;
        env.start(Phase::Other);
        updated.ok()?;
        self.ack(next);
        self.count(|c| c.updated += 1);
        let keep = if env.0.bug == Bug::KeepTooLittle {
            next.redo
        } else {
            m.keep()
        };
        self.remove_log(keep).await
    }

    /// Removes the segments wholly below `keep`, as the log does.
    async fn remove_log(&self, keep: Lsn) -> Option<()> {
        let env = &self.env;
        let (keep, _) = self.geometry.locate(keep);
        let names = env.list(DIRECTORY).await.ok()?;
        for n in names.iter().filter_map(|n| parse_file_name(n)) {
            if n < keep {
                env.remove(&segment_path(n)).await.ok()?;
            }
        }
        env.sync_dir(DIRECTORY).await.ok()
    }

    /// Sets up the silent fault of this seed, in some round.
    ///
    /// # Arguments
    /// * `power_failed` - everything that can be read is durable. Only then
    ///   can one damaged copy be survived.
    async fn arm(&self, power_failed: bool) -> SysResult<()> {
        let (env, disk) = (&self.env, self.env.sim_disk());
        if self.armed.get() || env.below(3) != 0 {
            return Ok(());
        }
        let at = pick(env, 2);
        match self.trouble {
            Trouble::None | Trouble::Fsync | Trouble::Io => return Ok(()),
            Trouble::Dropped | Trouble::Lost => {
                let skip = u32::try_from(env.below(5)).unwrap_or(0);
                env.0.fault_in.set(Some((skip, self.trouble)));
                env.0.in_updates.set(env.below(2) == 0);
            }
            Trouble::Misdirected => {
                let skip = u32::try_from(env.below(3)).unwrap_or(0);
                disk.misdirect_write(FILES[at], FILES[1 - at], skip);
            }
            Trouble::Rot | Trouble::Moved => {
                let truth = self.truth().await?;
                let good = |c: &Option<Manifest>| c.is_some_and(|m| self.has_log(&truth, &m));
                if !power_failed || !truth.copies.iter().all(good) {
                    return Ok(());
                }
                if self.trouble == Trouble::Rot {
                    disk.corrupt(FILES[at], env.below(4096), 3);
                } else {
                    disk.remove(FILES[at]).await?;
                    disk.sync_dir("").await?;
                }
                self.damaged.set(true);
            }
        }
        self.armed.set(true);
        Ok(())
    }

    /// The faults of one round.
    fn faults(&self) -> DiskFaults {
        let env = &self.env;
        let ppm = |trouble, ppm| if self.trouble == trouble { ppm } else { 0 };
        let crash = (env.below(4) != 0).then(|| {
            env.sim_disk().io_count() + 1 + env.below(if env.below(2) == 0 { 12 } else { 40 })
        });
        DiskFaults {
            crash_after_io: crash,
            torn_ppm: 700_000,
            fsync_error_ppm: ppm(Trouble::Fsync, 80_000),
            io_error_ppm: ppm(Trouble::Io, 150_000),
            strict_dir_sync: true,
            ..DiskFaults::default()
        }
    }

    /// One round with faults.
    async fn round(&self, ops: u32, power_failed: bool) -> Result<(), String> {
        self.arm(power_failed).await.map_err(|e| e.to_string())?;
        let opened = self.open(self.faults()).await?;
        let Some(mut m) = opened else { return Ok(()) };
        if self.remove_log(m.keep()).await.is_none() {
            return Ok(());
        }
        for _ in 0..self.env.below(u64::from(ops) + 1) {
            if !self.checkpoint(&mut m).await {
                break;
            }
        }
        Ok(())
    }

    /// Ends the process, and the power with it or not.
    fn end_round(&self, power_fails: bool) {
        let sim = &self.env.0.sim;
        self.env.0.open.borrow_mut().clear();
        self.env.start(Phase::Other);
        if power_fails {
            sim.crash();
        } else {
            sim.kill();
        }
        sim.sim_disk().set_faults(DiskFaults::default());
    }

    /// The last round: no new faults, so everything has to work.
    async fn last_round(&self) -> Result<(), String> {
        self.env.0.fault_in.set(None);
        self.crashes.set(false);
        for _ in 0..3 {
            // The first may still meet a misdirection that was set up.
            let mut opened = self.open(DiskFaults::default()).await?;
            if opened.is_none() && !self.excused.get() {
                opened = self.open(DiskFaults::default()).await?;
            }
            if self.excused.get() {
                return Ok(());
            }
            let mut m = opened.ok_or("did not open without faults")?;
            if !self.checkpoint(&mut m).await {
                return Err("an update failed without faults".into());
            }
        }
        Ok(())
    }
}

/// A random index below `n`.
fn pick(env: &TestEnv, n: u64) -> usize {
    usize::try_from(env.below(n)).unwrap_or(0)
}

/// Runs the scenario for one seed.
///
/// # Errors
/// The violation found.
pub fn run(p: &Params) -> Result<(), Failure> {
    run_counted(p).map(|_| ())
}

/// Like [`run`], and tells what happened.
///
/// # Errors
/// The violation found.
pub fn run_counted(p: &Params) -> Result<Coverage, Failure> {
    let sim = SimEnv::new(p.seed, SimConfig::default());
    let fail = |message: String| Failure {
        scenario: SCENARIO,
        seed: p.seed,
        ops: p.ops,
        message,
    };
    let geometry = Geometry::new(SEGMENT).ok_or_else(|| fail("bad segment size".into()))?;
    let start = geometry.segment_start(1).unwrap_or(Lsn::new(0));
    let env = TestEnv(Rc::new(Shared {
        sim: sim.clone(),
        bug: p.bug,
        phase: Cell::new(Phase::Other),
        open: RefCell::default(),
        written: RefCell::default(),
        fault_in: Cell::new(None),
        in_updates: Cell::new(false),
    }));
    let random = [
        Trouble::None,
        Trouble::Fsync,
        Trouble::Io,
        Trouble::Dropped,
        Trouble::Lost,
        Trouble::Misdirected,
        Trouble::Rot,
        Trouble::Moved,
    ][pick(&env, 8)];
    let trouble = p.trouble.unwrap_or(random);
    let world = Rc::new(World {
        env,
        geometry,
        acked: Cell::new(Anchor::new_log(start)),
        segments: Cell::new(1),
        trouble,
        crashes: Cell::new(true),
        armed: Cell::new(false),
        damaged: Cell::new(false),
        gave_up: Cell::new(false),
        excused: Cell::new(false),
        acks: RefCell::default(),
        coverage: Cell::default(),
    });
    let stuck = |e| fail(format!("the simulator stopped: {e:?}"));
    for attempt in 0..4 {
        let w = Rc::clone(&world);
        let faults = if attempt == 3 {
            DiskFaults::default()
        } else {
            w.faults()
        };
        let created = sim.block_on(async move { w.create(faults).await });
        let created = created.map_err(stuck)?.map_err(&fail)?;
        world.count(|c| c.cut_off += u32::from(!created));
        world.end_round(sim.below(2) == 0);
        if created {
            break;
        }
    }
    let mut power_failed = true;
    for _ in 0..p.rounds {
        let (w, ops) = (Rc::clone(&world), p.ops);
        let round = sim.block_on(async move { w.round(ops, power_failed).await });
        round.map_err(stuck)?.map_err(&fail)?;
        power_failed = sim.below(5) < 3;
        world.end_round(power_failed);
        if world.excused.get() {
            break;
        }
    }
    if !world.excused.get() {
        let w = Rc::clone(&world);
        let last = sim.block_on(async move { w.last_round().await });
        last.map_err(stuck)?.map_err(&fail)?;
    }
    world.count(|c| {
        c.silent += u32::from(world.was_hit());
        c.excused += u32::from(world.excused.get());
    });
    Ok(world.coverage.get())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_manifest_survives_and_every_case_is_reached() {
        let mut sum = Coverage::default();
        for seed in 0..1500 {
            let c = run_counted(&Params::new(seed)).unwrap_or_else(|f| panic!("{f}"));
            sum.cut_off += c.cut_off;
            sum.opened += c.opened;
            sum.not_opened += c.not_opened;
            sum.updated += c.updated;
            sum.repaired += c.repaired;
            sum.older += c.older;
            sum.silent += c.silent;
            sum.excused += c.excused;
        }
        assert!(sum.opened > 10_000 && sum.updated > 8000, "{sum:?}");
        assert!(sum.not_opened > 1000 && sum.repaired > 250, "{sum:?}");
        assert!(sum.silent > 400 && sum.older > 3, "{sum:?}");
        assert!(sum.cut_off > 300, "{sum:?}");
        // The exception must stay rare.
        assert!(sum.excused < 10, "{sum:?}");
    }

    /// An opening without its first fsync is not here: it takes a kill, a
    /// misdirected write and a power failure in three certain places, which
    /// random seeds hardly ever meet. A directed test of `manifests` has it.
    #[test]
    fn deliberate_bugs_are_noticed() {
        let (none, dropped) = (Trouble::None, Trouble::Dropped);
        for (bug, trouble, seeds, least) in [
            (Bug::SkipRewrite, Trouble::Fsync, 1000, 5),
            (Bug::SkipRewriteFsync, dropped, 5000, 2),
            (Bug::NoReadBack, dropped, 5000, 2),
            (Bug::OverwriteNewest, none, 1000, 5),
            (Bug::KeepTooLittle, dropped, 1000, 5),
        ] {
            let noticed = (0..seeds)
                .filter(|&seed| {
                    let p = Params {
                        bug,
                        trouble: Some(trouble),
                        ..Params::new(seed)
                    };
                    run(&p).is_err()
                })
                .count();
            assert!(noticed >= least, "{bug:?} was noticed {noticed} times");
        }
    }

    #[test]
    fn a_later_rollback_is_not_excused_by_an_earlier_fault() {
        let sim = SimEnv::new(11, SimConfig::default());
        let geometry = Geometry::new(SEGMENT).unwrap();
        let start = geometry.segment_start(1).unwrap();
        let env = TestEnv(Rc::new(Shared {
            sim: sim.clone(),
            bug: Bug::None,
            phase: Cell::new(Phase::Other),
            open: RefCell::default(),
            written: RefCell::default(),
            fault_in: Cell::new(None),
            in_updates: Cell::new(false),
        }));
        let world = Rc::new(World {
            env,
            geometry,
            acked: Cell::new(Anchor::new_log(start)),
            segments: Cell::new(1),
            trouble: Trouble::Rot,
            crashes: Cell::new(false),
            armed: Cell::new(true),
            damaged: Cell::new(false),
            gave_up: Cell::new(false),
            excused: Cell::new(false),
            acks: RefCell::default(),
            coverage: Cell::default(),
        });
        let w = Rc::clone(&world);
        let res = sim
            .block_on(async move {
                assert!(w.create(DiskFaults::default()).await.unwrap());
                // Survive one single bit-rot fault in round 1.
                assert!(w.env.sim_disk().corrupt(FILES[0], 0, 0));
                w.damaged.set(true);
                let mut m = w.open(DiskFaults::default()).await.unwrap().unwrap();
                assert!(w.checkpoint(&mut m).await);
                let older_bytes = {
                    let f = w.env.sim_disk().open(FILES[0]).await.unwrap();
                    let (_, b) = w
                        .env
                        .sim_disk()
                        .read_at(f, 0, AlignedBuf::zeroed(4096))
                        .await;
                    w.env.sim_disk().close(f).await.unwrap();
                    b
                };
                // Acknowledge a new checkpoint in a fault-free round.
                assert!(w.checkpoint(&mut m).await);
                let acked_after_fault = w.acked.get();
                assert!(acked_after_fault.end > start);
                // Simulate an engine bug that rolls both files back to the older copy
                // with zero new faults.
                for name in FILES {
                    let f = w.env.sim_disk().open(name).await.unwrap();
                    let buf = AlignedBuf::from_slice(&older_bytes);
                    w.env.sim_disk().write_at(f, 0, buf).await.0.unwrap();
                    w.env.sim_disk().fsync(f).await.unwrap();
                    w.env.sim_disk().close(f).await.unwrap();
                }
                w.open(DiskFaults::default()).await
            })
            .unwrap();
        assert!(
            res.is_err(),
            "World::open accepted a lost acknowledged checkpoint after an earlier fault"
        );
    }

    #[test]
    fn a_missing_segment_is_never_excused() {
        let sim = SimEnv::new(12, SimConfig::default());
        let geometry = Geometry::new(SEGMENT).unwrap();
        let start = geometry.segment_start(1).unwrap();
        let env = TestEnv(Rc::new(Shared {
            sim: sim.clone(),
            bug: Bug::KeepTooLittle,
            phase: Cell::new(Phase::Other),
            open: RefCell::default(),
            written: RefCell::default(),
            fault_in: Cell::new(None),
            in_updates: Cell::new(false),
        }));
        let world = Rc::new(World {
            env,
            geometry,
            acked: Cell::new(Anchor::new_log(start)),
            segments: Cell::new(1),
            trouble: Trouble::Io,
            crashes: Cell::new(false),
            armed: Cell::new(false),
            damaged: Cell::new(false),
            gave_up: Cell::new(false),
            excused: Cell::new(false),
            acks: RefCell::default(),
            coverage: Cell::default(),
        });
        let w = Rc::clone(&world);
        let truth = sim
            .block_on(async move {
                assert!(w.create(DiskFaults::default()).await.unwrap());
                let mut m = w.open(DiskFaults::default()).await.unwrap().unwrap();
                let next_seg = geometry.segment_start(2).unwrap();
                let f = w.env.create("wal/0000000000000002.wal").await.unwrap();
                w.env.close(f).await.unwrap();
                m.update(Anchor {
                    redo: next_seg,
                    end: Lsn::new(next_seg.get() + 64),
                    crc: 9,
                })
                .await
                .unwrap();
                // Bug::KeepTooLittle deletes segment 1 while fallback copy 1 still needs it.
                w.remove_log(next_seg).await.unwrap();
                w.truth().await.unwrap()
            })
            .unwrap();
        // Now the newer copy hits transient read errors (`Unreadable`), so
        // `Manifests::open` returns `SegmentMissing` on copy 1 with `other: Some(Unreadable)`.
        let err = ManifestError::SegmentMissing {
            file: FILES[0],
            sequence: 1,
            segment: 1,
            other: Some(Problem::Unreadable),
        };
        assert!(
            world.explain(&err, &truth, false, true).is_err(),
            "World::explain excused a keep() violation (SegmentMissing) under Trouble::Io"
        );
    }
}
