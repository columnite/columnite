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
//! the tasks must get on after checkpoints have freed space.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::rc::Rc;
use std::time::Duration;

use columnite_base::id::Lsn;
use columnite_base::memory::{Limit, MemoryBudget};
use columnite_sys::buf::AlignedBuf;
use columnite_sys::rng::Rng;
use columnite_sys::sim::{DiskFaults, SimConfig, SimEnv};
use columnite_sys::time::Instant;
use columnite_sys::{Disk, Env, FileId, JoinHandle, Result as SysResult, SysError};
use columnite_wal::error::WalError;
use columnite_wal::open::{Config, Opening, create};
use columnite_wal::record::{MAX_CHECKPOINT, Record, RecordHeader};
use columnite_wal::scan::Anchor;
use columnite_wal::segment::{Geometry, LogId};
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

impl Disk for BugDisk {
    async fn create_dir(&self, path: &str) -> SysResult<()> {
        self.sim.disk().create_dir(path).await
    }
    async fn create(&self, path: &str) -> SysResult<FileId> {
        self.sim.disk().create(path).await
    }
    async fn open(&self, path: &str) -> SysResult<FileId> {
        self.sim.disk().open(path).await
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
        self.sim.disk().write_at(file, offset, buf).await
    }
    async fn fsync(&self, file: FileId) -> SysResult<()> {
        self.fsyncs.set(self.fsyncs.get() + 1);
        if self.bug == Bug::SkipFsync && self.fsyncs.get().is_multiple_of(8) {
            return Ok(());
        }
        self.sim.disk().fsync(file).await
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
        self.sim.disk().remove(path).await
    }
    async fn rename(&self, from: &str, to: &str) -> SysResult<()> {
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

/// An atomic group: where it ends, and its records' managers and bodies.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Group {
    end: Lsn,
    records: Vec<(u8, Vec<u8>)>,
}

/// Collects the groups of a read. Open records are the log's own.
#[derive(Default)]
struct Reader {
    groups: Vec<Group>,
    open: Vec<(u8, Vec<u8>)>,
}

impl Reader {
    fn record(&mut self, geometry: Geometry, r: &Record<'_>) {
        if r.is_open() {
            return;
        }
        let header = r.header();
        self.open.push((header.rm, r.body().to_vec()));
        if header.group_end {
            self.groups.push(Group {
                end: geometry.normalize(r.end()),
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
    /// Redo LSN of the older manifest copy.
    keep: Lsn,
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
}

struct World {
    env: BugEnv,
    log: LogId,
    model: RefCell<Model>,
    coverage: Cell<Coverage>,
}

impl World {
    fn count(&self, f: impl FnOnce(&mut Coverage)) {
        let mut c = self.coverage.get();
        f(&mut c);
        self.coverage.set(c);
    }

    /// Opens the log and checks what is in it.
    ///
    /// # Returns
    /// `None` if it could not be opened for an allowed reason.
    async fn open(&self, may_fail: bool) -> Result<Option<Wal<BugEnv>>, String> {
        let geometry = self.log.geometry;
        let (anchor, keep) = {
            let m = self.model.borrow();
            (m.anchor, m.keep)
        };
        let config = Config {
            log: self.log,
            buffer_limit: 64 << 10,
            budget: MemoryBudget::root("wal", Limit::Unlimited),
        };
        let mut first = Reader::default();
        let mut visit = |r: &Record<'_>| first.record(geometry, r);
        let opened = Opening::start(self.env.clone(), config, anchor, keep, &mut visit).await;
        let opening = match opened {
            Ok(opening) => opening,
            Err(WalError::Stopped { .. } | WalError::DiskFull) if may_fail => {
                self.count(|c| c.not_opened += 1);
                return Ok(None);
            }
            Err(e) => return Err(format!("the log does not open: {e}")),
        };
        self.check(&first.groups, &opening)?;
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
            Ok(()) if second.groups == first.groups => {}
            Ok(()) => return Err("the second read differs from the first".into()),
            Err(WalError::Stopped { .. }) if may_fail => {
                opening.close().await;
                return Ok(None);
            }
            Err(e) => return Err(format!("the second read failed: {e}")),
        }
        self.count(|c| c.opened += 1);
        Ok(Some(opening.into_wal()))
    }

    /// Compares the groups found with the model, which then continues from
    /// them: what was found once must be found again.
    fn check(&self, found: &[Group], opening: &Opening<BugEnv>) -> Result<(), String> {
        let m = &mut *self.model.borrow_mut();
        m.groups.retain(|g| g.end > m.anchor.redo);
        if let Some(i) = (0..found.len()).find(|&i| m.groups.get(i) != Some(&found[i])) {
            let want = m.groups.get(i).map(|g| g.end);
            return Err(format!(
                "group {i} found, ending at {:?}, is not the one appended, ending at {want:?}",
                found[i].end
            ));
        }
        let must = m.groups.partition_point(|g| g.end <= m.durable);
        if found.len() < must {
            return Err(format!(
                "{} groups found, but {must} were durable",
                found.len()
            ));
        }
        let end = found.last().map_or(m.anchor.redo, |g| g.end);
        if opening.end() < end || opening.durable() <= opening.end() {
            return Err(format!("impossible end of the log {:?}", opening.end()));
        }
        let lost = m.groups.len() - found.len();
        m.groups.truncate(found.len());
        m.durable = opening.durable();
        self.count(|c| {
            c.found_unacknowledged += u32::try_from(found.len() - must).unwrap_or(0);
            c.lost += u32::try_from(lost).unwrap_or(0);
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

/// Appends groups until `ops` are done or the log ends.
async fn appender(world: Rc<World>, wal: Wal<BugEnv>, ops: u64) -> Result<(), String> {
    let env = &world.env;
    let header = RecordHeader {
        rm: 9,
        kind: 1,
        ..RecordHeader::OPEN
    };
    let mut refusals = 0;
    for _ in 0..ops {
        let bodies = random_group(env);
        let lens = bodies.iter().map(|b| header.record_len(b.len()));
        let Some(bytes) = lens.sum::<Option<usize>>() else {
            return Err("the scenario made a record that is too long".into());
        };
        let credit = loop {
            match wal.credit(bytes).await {
                Ok(credit) => break credit,
                Err(WalError::DiskFull) if refusals < MAX_REFUSALS => {
                    refusals += 1;
                    world.count(|c| c.refused += 1);
                    env.sleep(Duration::from_micros(200)).await;
                }
                Err(WalError::DiskFull) => return Err("the full disk was never freed".into()),
                Err(WalError::Stopped { .. } | WalError::Closed) => return Ok(()),
                Err(e) => return Err(format!("credit failed: {e}")),
            }
        };
        if env.below(16) == 0 {
            continue; // the operation is given up
        }
        let Ok(mut group) = wal.begin(credit) else {
            return Ok(());
        };
        for body in &bodies {
            let appended = group.append(&header, body);
            appended.map_err(|e| format!("append failed: {e}"))?;
        }
        let end = group.finish().last();
        world.model.borrow_mut().groups.push(Group {
            end,
            records: bodies.into_iter().map(|b| (9, padded(b))).collect(),
        });
        if env.below(4) > 0 {
            match wal.wait_durable(end).await {
                Ok(()) => world.acknowledge(end),
                Err(WalError::Stopped { .. } | WalError::Closed) => return Ok(()),
                Err(e) => return Err(format!("waiting failed: {e}")),
            }
        }
    }
    Ok(())
}

/// Takes checkpoints: now and then, and whenever space is short.
async fn checkpointer(world: Rc<World>, wal: Wal<BugEnv>, pause: Duration) -> Result<(), String> {
    let env = &world.env;
    loop {
        if pause.is_zero() {
            if wal.space_short().await.is_err() {
                return Ok(());
            }
        } else {
            env.sleep(pause).await;
        }
        let redo = wal.insert_position();
        let mut body = vec![0; index(env.below(MAX_CHECKPOINT as u64 + 1))];
        env.fill(&mut body);
        let record = body.clone();
        let placed = Rc::clone(&world);
        let at = wal.clone();
        // The record is placed right after this call, so nothing can come
        // between: its group takes the next place in the model.
        let slot = Rc::new(Cell::new(usize::MAX));
        let slot_of_record = Rc::clone(&slot);
        let taken = wal.checkpoint(move || {
            let m = &mut *placed.model.borrow_mut();
            slot_of_record.set(m.groups.len());
            let len = RecordHeader::CHECKPOINT.record_len(record.len());
            m.groups.push(Group {
                end: end_of(placed.log.geometry, at.insert_position(), len.unwrap_or(0)),
                records: vec![(0, padded(record.clone()))],
            });
            record
        });
        let end = match taken.await {
            Ok(end) => end,
            Err(WalError::DiskFull) => {
                world.count(|c| c.refused += 1);
                env.sleep(Duration::from_micros(200)).await;
                continue;
            }
            Err(WalError::Stopped { .. } | WalError::Closed) => return Ok(()),
            Err(e) => return Err(format!("checkpoint failed: {e}")),
        };
        let keep = {
            let m = &mut *world.model.borrow_mut();
            if m.groups.get(slot.get()).map(|g| g.end) != Some(end.end) {
                return Err(format!("checkpoint reported at {:?}, not there", end.end));
            }
            m.keep = m.anchor.redo;
            m.anchor = Anchor {
                redo,
                end: end.end,
                crc: end.crc,
            };
            m.keep
        };
        world.acknowledge(end.end);
        world.count(|c| c.checkpoints += 1);
        if wal.remove_below(keep).await.is_err() {
            return Ok(());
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
fn round_faults(env: &SimEnv) -> DiskFaults {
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
    f
}

/// One round up to its end, which the caller makes a crash or a kill.
///
/// # Returns
/// `true` if the log was closed or never opened, so that it may be opened
/// again in the same process.
async fn round(world: Rc<World>, ops: u32, may_fail: bool) -> Result<bool, String> {
    let env = &world.env;
    let Some(wal) = world.open(may_fail).await? else {
        return Ok(true);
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
            return Ok(false);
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
    Ok(true)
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
        ops: p.ops,
        message,
    };
    let sim = SimEnv::new(p.seed, SimConfig::default());
    let env = BugEnv {
        sim: sim.clone(),
        disk: BugDisk {
            sim: sim.clone(),
            bug: p.bug,
            fsyncs: Rc::default(),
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
    let world = Rc::new(World {
        env: env.clone(),
        log,
        model: RefCell::new(Model {
            groups: Vec::new(),
            durable: start,
            anchor: Anchor::new_log(start),
            keep: start,
        }),
        coverage: Cell::default(),
    });
    let made = sim.block_on(async move {
        // Not through the bug: the database's own directory is durable.
        env.sim.disk().create_dir("wal").await?;
        env.sim.disk().sync_dir("").await?;
        create(&env, &log).await.map_err(|_| SysError::Io)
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
        let faults = if last {
            DiskFaults::default()
        } else {
            round_faults(&sim)
        };
        sim.sim_disk().set_faults(faults);
        let end = sim
            .block_on(round(Rc::clone(&world), p.ops, !last))
            .map_err(|e| fail(format!("round {number}: simulation error: {e}")))?;
        let closed = end.map_err(|e| fail(format!("round {number}: {e}")))?;
        match sim.below(3) {
            0 => sim.crash(),
            1 => sim.kill(),
            // The same process opens the log again, unless it has died.
            _ if closed && !sim.sim_disk().has_crashed() => {}
            _ => sim.kill(),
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
        }
        let reached = [
            sum.opened > 500,
            sum.not_opened > 5,
            sum.acknowledged > 3000,
            sum.checkpoints > 300,
            sum.refused > 10,
            sum.found_unacknowledged > 50,
            sum.lost > 50,
        ];
        assert!(reached.iter().all(|&r| r), "{sum:?}");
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
}
