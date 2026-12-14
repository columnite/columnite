// SPDX-License-Identifier: AGPL-3.0-only

//! "Write, fsync, crash, read" scenario: the Phase 0 exit-gate checker for
//! the simulated disk (decision D5).
//!
//! Several tasks each own one file and run a random sequence of sector
//! writes and fsyncs, plus directory syncs. Every write stamps each sector
//! with a unique write id, so after the crash the checker can tell exactly
//! which version every 512-byte unit holds. A crash point is armed at a
//! random I/O. After restart the checker verifies, per file:
//!
//! 1. every sector covered by a successful fsync and not written since reads
//!    back that exact version;
//! 2. every 512-byte unit holds the synced version or one written since
//!    (or zeros where nothing was synced), and nothing else;
//! 3. the length lies between the smaller and larger of the synced and
//!    current lengths (extended by data written since the sync);
//! 4. a file whose creation was followed by a successful `sync_dir` exists.
//!
//! After an fsync *error* each sector written since may or may not have
//! reached the disk, so its durable set grows by those versions; the length
//! keeps its lower bound. The next fsync succeeds (Linux errseq semantics):
//! it makes the length durable, as the simulated disk does, but the data
//! lost at the error stays lost, so those sectors keep their wider sets.

#![allow(clippy::many_single_char_names)]

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use columnite_sys::buf::AlignedBuf;
use columnite_sys::rng::Rng;
use columnite_sys::sim::{DiskFaults, SECTOR, SimConfig, SimEnv};
use columnite_sys::{Disk, Env, FileId, SysError};

use crate::Failure;

const SECTOR_U64: u64 = SECTOR as u64;
const UNIT: usize = 512;

/// Scenario parameters derived from the seed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Params {
    /// Seed of the environment.
    pub seed: u64,
    /// Operations per file task.
    pub ops: u32,
    /// Concurrent file tasks.
    pub files: u32,
    /// Sectors per file.
    pub sectors: u64,
    /// Deliberate bug, used to prove the checker catches violations.
    pub bug: Bug,
}

/// Deliberately wrong behaviours of the workload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bug {
    /// Correct workload.
    None,
    /// Records some fsyncs in the model without performing them, like an
    /// engine that acknowledges a commit before its WAL fsync.
    SkipFsync,
}

impl Params {
    /// Default parameters for `seed`.
    pub fn new(seed: u64) -> Self {
        Self {
            seed,
            ops: 24,
            files: 3,
            sectors: 6,
            bug: Bug::None,
        }
    }
}

#[derive(Default)]
struct Model {
    created: bool,
    name_synced: bool,
    /// Sector -> versions it may hold durably; a missing sector holds zeros.
    synced: BTreeMap<u64, BTreeSet<u64>>,
    synced_len: u64,
    /// Sector -> versions written since (completed or possibly in flight).
    written: BTreeMap<u64, BTreeSet<u64>>,
    cur_len: u64,
    max_end: u64,
    /// I/Os the task issued before the crash point.
    issued: u64,
}

/// Before an I/O: whether it is issued before the crash point, and so may
/// take effect. The I/O that reaches the point does nothing, and after it
/// no task issues one; a task may still run until it reaches the disk.
///
/// # Errors
/// [`SysError::Crashed`] once the point was reached.
fn issue(env: &SimEnv, model: &RefCell<Model>) -> Result<bool, SysError> {
    let disk = env.sim_disk();
    if disk.has_crashed() {
        return Err(SysError::Crashed);
    }
    let takes_effect = disk.faults().crash_after_io != Some(disk.io_count() + 1);
    model.borrow_mut().issued += u64::from(takes_effect);
    Ok(takes_effect)
}

fn stamp(version: u64) -> AlignedBuf {
    let mut b = AlignedBuf::zeroed(SECTOR);
    for c in b.as_chunks_mut::<8>().0 {
        *c = version.to_le_bytes();
    }
    b
}

async fn file_task(
    env: SimEnv,
    idx: u32,
    p: Params,
    model: Rc<RefCell<Model>>,
) -> Result<(), SysError> {
    let d = env.disk();
    let path = format!("db/f{idx}");
    issue(&env, &model)?;
    let f: FileId = d.create(&path).await?;
    model.borrow_mut().created = true;
    for op in 0..p.ops {
        let r = env.below(10);
        if r < 6 {
            let s = env.below(p.sectors);
            let version = (u64::from(idx) << 48) | (u64::from(op) << 16) | (p.seed & 0xFFFF) | 1;
            if issue(&env, &model)? {
                let mut m = model.borrow_mut();
                m.written.entry(s).or_default().insert(version);
                m.max_end = m.max_end.max((s + 1) * SECTOR_U64);
            }
            let (res, _) = d.write_at(f, s * SECTOR_U64, stamp(version)).await;
            res?;
            let mut m = model.borrow_mut();
            m.cur_len = m.cur_len.max((s + 1) * SECTOR_U64);
        } else if r < 9 {
            if p.bug == Bug::SkipFsync && env.below(2) == 0 {
                commit_sync(&mut model.borrow_mut());
                continue;
            }
            issue(&env, &model)?;
            match d.fsync(f).await {
                Ok(()) => commit_sync(&mut model.borrow_mut()),
                Err(SysError::Io) => fail_sync(&mut model.borrow_mut()),
                Err(e) => return Err(e),
            }
        } else {
            issue(&env, &model)?;
            d.sync_dir("db").await?;
            model.borrow_mut().name_synced = true;
        }
    }
    Ok(())
}

fn commit_sync(m: &mut Model) {
    let written = std::mem::take(&mut m.written);
    for (s, versions) in written {
        // Writes are sequential per file, so the newest completed one wins:
        // the largest op index, which is encoded in the version.
        if let Some(&v) = versions.iter().max() {
            m.synced.insert(s, BTreeSet::from([v]));
        }
    }
    m.synced_len = m.cur_len;
    m.max_end = m.cur_len;
}

/// A failed fsync: every sector written since may hold any of its versions
/// or its durable content, and the length keeps its lower bound.
fn fail_sync(m: &mut Model) {
    let written = std::mem::take(&mut m.written);
    for (s, versions) in written {
        let durable = m.synced.entry(s).or_insert_with(|| BTreeSet::from([0]));
        durable.extend(versions);
    }
}

/// Runs the scenario for one seed.
///
/// # Errors
/// A [`Failure`] describing the first violated property.
pub fn run(p: &Params) -> Result<(), Failure> {
    let fail = |msg: String| Failure {
        scenario: "crash-durability",
        seed: p.seed,
        rounds: 0,
        message: msg,
    };
    let faults = DiskFaults {
        crash_after_io: None,
        fsync_error_ppm: 20_000,
        io_error_ppm: 0,
        short_io_ppm: 0,
        torn_ppm: 100_000,
        // Phase 0 checker: the Phase 1 faults need the classified oracle.
        ..DiskFaults::default()
    };
    let env = SimEnv::new(
        p.seed,
        SimConfig {
            disk_faults: faults.clone(),
            ..SimConfig::default()
        },
    );
    // Arm the crash somewhere in the expected I/O range (setup uses 2 I/Os).
    let total_io = u64::from(p.ops * p.files) + 2;
    let crash_at = 3 + env.below(total_io);
    env.sim_disk().set_faults(DiskFaults {
        crash_after_io: Some(crash_at),
        ..faults
    });

    let models: Vec<Rc<RefCell<Model>>> = (0..p.files).map(|_| Rc::default()).collect();
    let e = env.clone();
    let ms = models.clone();
    let p2 = p.clone();
    let setup = env.block_on(async move {
        let d = e.disk();
        d.create_dir("db").await?;
        d.sync_dir("").await?;
        let handles: Vec<_> = (0..p2.files)
            .map(|i| {
                e.spawn(file_task(
                    e.clone(),
                    i,
                    p2.clone(),
                    Rc::clone(&ms[i as usize]),
                ))
            })
            .collect();
        for h in handles {
            let _ = h.await;
        }
        Ok::<(), SysError>(())
    });
    let db_durable = match setup {
        Ok(Ok(())) => true,
        Ok(Err(SysError::Crashed)) => false,
        Ok(Err(e)) => return Err(fail(format!("setup failed: {e}"))),
        Err(e) => return Err(fail(format!("simulation error before crash: {e}"))),
    };
    env.crash();
    env.sim_disk().set_faults(DiskFaults::default());

    // The crash killed every workload task, so the models are final.
    let models: Vec<Model> = models.iter().map(|m| m.take()).collect();
    let e = env.clone();
    let p2 = p.clone();
    let verdict = env.block_on(async move { check(&e, &models, &p2, db_durable).await });
    match verdict {
        Ok(Ok(())) => Ok(()),
        Ok(Err(msg)) => Err(fail(msg)),
        Err(e) => Err(fail(format!("simulation error during check: {e}"))),
    }
}

async fn check(env: &SimEnv, models: &[Model], p: &Params, db_durable: bool) -> Result<(), String> {
    let d = env.disk();
    let names = match d.list("db").await {
        Ok(n) => n,
        Err(SysError::NotFound) if !db_durable => return Ok(()),
        Err(e) => return Err(format!("listing db failed: {e}")),
    };
    for (i, m) in models.iter().enumerate() {
        let name = format!("f{i}");
        if !names.contains(&name) {
            if m.name_synced {
                return Err(format!(
                    "{name}: created and synced with sync_dir, but missing after crash"
                ));
            }
            continue;
        }
        let f = d
            .open(&format!("db/{name}"))
            .await
            .map_err(|e| e.to_string())?;
        let len = d.len(f).await.map_err(|e| e.to_string())?;
        let lo = m.synced_len.min(m.cur_len);
        let hi = m.synced_len.max(m.cur_len).max(m.max_end);
        // Every write covers whole sectors, and nothing sets the length.
        if !(lo..=hi).contains(&len) || !len.is_multiple_of(SECTOR_U64) {
            return Err(format!("{name}: length {len} outside [{lo}, {hi}]"));
        }
        for s in 0..p.sectors {
            let off = s * SECTOR_U64;
            if off >= len {
                break;
            }
            let (r, buf) = d.read_at(f, off, AlignedBuf::zeroed(SECTOR)).await;
            let n = r.map_err(|e| e.to_string())?;
            if n != SECTOR {
                return Err(format!("{name}: sector {s} read {n} bytes"));
            }
            let mut allowed: BTreeSet<u64> = m.written.get(&s).cloned().unwrap_or_default();
            match m.synced.get(&s) {
                Some(durable) => allowed.extend(durable),
                None => _ = allowed.insert(0),
            }
            for (u, unit) in buf[..n].chunks(UNIT).enumerate() {
                let (words, _) = unit.as_chunks::<8>();
                let v = u64::from_le_bytes(words[0]);
                if words.iter().any(|w| u64::from_le_bytes(*w) != v) {
                    return Err(format!(
                        "{name}: sector {s} unit {u} is not a single version"
                    ));
                }
                if !allowed.contains(&v) {
                    return Err(format!(
                        "{name}: sector {s} unit {u} holds version {v:#x}, allowed {allowed:x?}"
                    ));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn correct_workload_passes() {
        for seed in 0..300 {
            if let Err(f) = run(&Params::new(seed)) {
                panic!("{f}");
            }
        }
    }

    #[test]
    fn checker_catches_acknowledged_but_unsynced_data() {
        let caught = (0..300)
            .filter(|&seed| {
                run(&Params {
                    bug: Bug::SkipFsync,
                    ..Params::new(seed)
                })
                .is_err()
            })
            .count();
        assert!(
            caught > 10,
            "the checker must detect lost acknowledged writes (caught {caught})"
        );
    }

    #[test]
    fn stamps_fill_every_word() {
        let b = stamp(0xABCD);
        assert!(
            b.as_chunks::<8>()
                .0
                .iter()
                .all(|w| u64::from_le_bytes(*w) == 0xABCD)
        );
    }

    #[test]
    fn a_failed_fsync_widens_only_what_was_written() {
        let mut m = Model::default();
        m.written.entry(0).or_default().insert(5);
        commit_sync(&mut m);
        m.written.entry(1).or_default().insert(6);
        fail_sync(&mut m);
        assert_eq!(m.synced[&0], BTreeSet::from([5]));
        assert_eq!(m.synced[&1], BTreeSet::from([0, 6]));
        // A rewrite synced after the error is the only version left.
        m.written.entry(1).or_default().insert(7);
        commit_sync(&mut m);
        assert_eq!(m.synced[&1], BTreeSet::from([7]));
    }

    /// After a failed fsync the checker still refuses what D5 forbids: a
    /// length outside the bounds, a synced sector that reads as zeros, and a
    /// version that a later successful fsync replaced.
    #[test]
    fn a_failed_fsync_still_bounds_what_is_allowed() {
        let p = Params {
            files: 1,
            sectors: 4,
            ..Params::new(7)
        };
        let (v1, v2, v3) = (0x1111_0001_u64, 0x2222_0001_u64, 0x3333_0001_u64);
        let model = || {
            let mut m = Model {
                created: true,
                name_synced: true,
                cur_len: 2 * SECTOR_U64,
                ..Model::default()
            };
            m.written.entry(0).or_default().insert(v1);
            commit_sync(&mut m);
            m.written.entry(1).or_default().insert(v2);
            m.cur_len = 2 * SECTOR_U64;
            m.max_end = 2 * SECTOR_U64;
            fail_sync(&mut m);
            m
        };
        let outcome = |seed, sectors: Vec<u64>, len: u64, m: Model| {
            let env = SimEnv::new(seed, SimConfig::default());
            let (e, p) = (env.clone(), p.clone());
            env.block_on(async move {
                let d = e.disk();
                d.create_dir("db").await.unwrap();
                let f = d.create("db/f0").await.unwrap();
                for (s, v) in sectors.into_iter().enumerate() {
                    let at = s as u64 * SECTOR_U64;
                    let buf = if v == 0 {
                        AlignedBuf::zeroed(SECTOR)
                    } else {
                        stamp(v)
                    };
                    d.write_at(f, at, buf).await.0.unwrap();
                }
                d.set_len(f, len).await.unwrap();
                check(&e, &[m], &p, true).await
            })
            .unwrap()
        };
        assert_eq!(outcome(1, vec![v1, v2], 2 * SECTOR_U64, model()), Ok(()));
        assert_eq!(outcome(2, vec![v1, 0], 2 * SECTOR_U64, model()), Ok(()));
        assert!(outcome(3, vec![v1, v2], 10 * SECTOR_U64, model()).is_err());
        assert!(outcome(4, vec![0, v2], 2 * SECTOR_U64, model()).is_err());
        let mut m = model();
        m.written.entry(1).or_default().insert(v3);
        commit_sync(&mut m);
        assert!(outcome(5, vec![v1, v2], 2 * SECTOR_U64, m).is_err());
    }

    /// Runs two tasks into a crash point and returns how many I/Os they
    /// recorded against how many were issued before the point.
    fn recorded_and_issued(seed: u64) -> (u64, u64) {
        let p = Params {
            seed,
            ops: 6,
            files: 2,
            sectors: 6,
            bug: Bug::None,
        };
        let crash_at = 3 + seed % 12;
        let env = SimEnv::new(
            seed,
            SimConfig {
                disk_faults: DiskFaults {
                    crash_after_io: Some(crash_at),
                    ..DiskFaults::default()
                },
                ..SimConfig::default()
            },
        );
        let models: Vec<Rc<RefCell<Model>>> = (0..2).map(|_| Rc::default()).collect();
        let (e, ms) = (env.clone(), models.clone());
        env.block_on(async move {
            let d = e.disk();
            d.create_dir("db").await.unwrap();
            d.sync_dir("").await.unwrap();
            let tasks: Vec<_> = (0..2)
                .map(|i| {
                    e.spawn(file_task(
                        e.clone(),
                        i,
                        p.clone(),
                        Rc::clone(&ms[i as usize]),
                    ))
                })
                .collect();
            for t in tasks {
                let _ = t.await;
            }
        })
        .unwrap();
        let recorded = models.iter().map(|m| m.borrow().issued).sum::<u64>() + 2;
        let issued = if env.sim_disk().has_crashed() {
            crash_at - 1
        } else {
            env.sim_disk().io_count()
        };
        (recorded, issued)
    }

    #[test]
    fn writes_after_the_crash_and_odd_lengths() {
        let p = Params {
            files: 1,
            sectors: 4,
            ..Params::new(11)
        };
        let (v1, v2) = (0x1111_0001_u64, 0x2222_0001_u64);
        let mut m = Model {
            created: true,
            name_synced: true,
            cur_len: SECTOR_U64,
            ..Model::default()
        };
        m.written.entry(0).or_default().insert(v1);
        commit_sync(&mut m);
        m.written.entry(1).or_default().insert(v2);
        m.cur_len = 2 * SECTOR_U64;
        m.max_end = 2 * SECTOR_U64;

        let env = SimEnv::new(1, SimConfig::default());
        let (e, p_tail) = (env.clone(), p);
        let tail_res = env
            .block_on(async move {
                let d = e.disk();
                d.create_dir("db").await.unwrap();
                let f = d.create("db/f0").await.unwrap();
                d.write_at(f, 0, stamp(v1)).await.0.unwrap();
                let mut corrupted = AlignedBuf::zeroed(SECTOR);
                corrupted[8] = 0xFF;
                d.write_at(f, SECTOR_U64, corrupted).await.0.unwrap();
                d.set_len(f, SECTOR_U64 + 9).await.unwrap();
                check(&e, &[m], &p_tail, true).await
            })
            .unwrap();

        assert!(tail_res.is_err(), "{tail_res:?}");
        // The model holds what was issued before the crash point, no more.
        for seed in 0..60 {
            let (recorded, issued) = recorded_and_issued(seed);
            assert_eq!(recorded, issued, "seed {seed}");
        }
    }
}
