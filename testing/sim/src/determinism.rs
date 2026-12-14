// SPDX-License-Identifier: AGPL-3.0-only

//! Determinism checks: the same seed must produce the same trace.
//!
//! [`trace`] runs a fixed mixed workload (tasks, timers, disk I/O with
//! faults, a crash and recovery, network) and returns the trace hash.
//! [`in_process`] compares two runs inside one process; the CLI's
//! `determinism --cross-process` additionally compares against a child
//! process, which catches nondeterminism from per-process state such as
//! `RandomState` seeds or memory addresses (decision D4).

use std::time::Duration;

use columnite_sys::buf::AlignedBuf;
use columnite_sys::rng::Rng;
use columnite_sys::sim::{DiskFaults, SECTOR, SimConfig, SimEnv};
use columnite_sys::{Disk, Env, Listener, Net, Stream};

use crate::Failure;

/// Runs the reference workload for `seed`.
///
/// # Returns
/// `(trace hash, number of events)`.
pub fn trace(seed: u64) -> (u64, u64) {
    let faults = DiskFaults {
        crash_after_io: None,
        fsync_error_ppm: 50_000,
        io_error_ppm: 20_000,
        short_io_ppm: 100_000,
        torn_ppm: 200_000,
        // Phase 1 faults: the same seed must inject them identically too.
        lost_write_ppm: 20_000,
        dropped_write_ppm: 20_000,
        misdirected_write_ppm: 5_000,
        stray_write_ppm: 20_000,
        stray_into: "d/1",
        bit_rot_ppm: 100_000,
        bit_rot_in: "",
        // Four files of six sectors do not fit: some writes are refused.
        capacity: Some(20 * SECTOR as u64),
        max_file_len: None,
        slow_io_ppm: 50_000,
        strict_dir_sync: true,
    };
    let env = SimEnv::new(
        seed,
        SimConfig {
            disk_faults: faults,
            ..SimConfig::default()
        },
    );
    env.sim_disk().set_faults(DiskFaults {
        crash_after_io: Some(5 + env.below(30)),
        ..env.sim_disk().faults()
    });
    #[allow(clippy::cast_possible_truncation)] // below(4) < 4
    env.sim_disk()
        .misdirect_write("d/0", "d/1", env.below(4) as u32);
    let e = env.clone();
    let _ = env.block_on(async move {
        let d = e.disk();
        let _ = d.create_dir("d").await;
        let mut tasks = Vec::new();
        for i in 0..4u64 {
            let e2 = e.clone();
            tasks.push(e.spawn(async move {
                let Ok(f) = e2.disk().create(&format!("d/{i}")).await else {
                    return;
                };
                for j in 0..6 {
                    e2.sleep(Duration::from_micros(e2.below(50))).await;
                    let _ = e2
                        .disk()
                        .write_at(f, j * SECTOR as u64, AlignedBuf::zeroed(SECTOR))
                        .await;
                    if e2.below(3) == 0 {
                        let _ = e2.disk().fsync(f).await;
                    }
                }
            }));
        }
        let l = e.net().listen("127.0.0.1:0").await.ok();
        if let Some(l) = l {
            let addr = l.local_addr();
            e.spawn(async move {
                if let Ok(s) = l.accept().await {
                    let _ = s.read(vec![0; 64]).await;
                }
            });
            if let Ok(c) = e.net().connect(&addr).await {
                let _ = c.write_all(b"ping").await;
            }
        }
        for t in tasks {
            t.await;
        }
    });
    // The process dies, a new one writes again, then the machine crashes.
    env.kill();
    let e = env.clone();
    let _ = env.block_on(async move {
        if let Ok(f) = e.disk().open("d/2").await {
            let _ = e.disk().write_at(f, 0, AlignedBuf::zeroed(SECTOR)).await;
        }
    });
    env.crash();
    let e = env.clone();
    let _ = env.block_on(async move { e.disk().list("d").await });
    (env.trace_hash(), env.trace_len())
}

/// Runs [`trace`] twice for `seed` and compares.
///
/// # Errors
/// A [`Failure`] if the two runs differ.
pub fn in_process(seed: u64) -> Result<(), Failure> {
    let a = trace(seed);
    let b = trace(seed);
    if a == b {
        Ok(())
    } else {
        Err(Failure {
            scenario: "determinism",
            seed,
            rounds: 0,
            message: format!("trace differs between runs: {a:?} vs {b:?}"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_seed_same_trace() {
        for seed in 0..50 {
            in_process(seed).unwrap();
        }
    }

    #[test]
    fn different_seeds_differ() {
        let hashes: std::collections::BTreeSet<u64> = (0..50).map(|s| trace(s).0).collect();
        assert_eq!(hashes.len(), 50);
    }

    #[test]
    fn golden_trace_is_stable_across_platforms() {
        // Pinned value: a change means simulation behaviour changed, which
        // invalidates recorded seeds. Update it together with RNG_VERSION
        // or the regression list, never silently.
        assert_eq!(trace(1), GOLDEN_SEED_1);
    }

    // Updated when the workload gained the Phase 1 faults, and again after
    // review 1A: a full disk, a misdirection and a kill joined the workload,
    // and the device changed (tears on a failed fsync, strays, rot only of
    // named files), and after broad review A2, when the stray write joined
    // the workload. The regression list replays by rounds and still passes.
    const GOLDEN_SEED_1: (u64, u64) = (12_928_720_947_535_619_695, 184);

    /// Seeds 0..1000 folded into one value. Every CI runner (x86-64 and
    /// aarch64 Linux) and every developer machine checks it, which turns
    /// the cross-architecture requirement of D4 into a per-machine test.
    #[test]
    fn golden_digest_of_a_thousand_seeds() {
        let digest = (0..1000u64).fold(0u64, |acc, seed| {
            let (hash, events) = trace(seed);
            (acc ^ hash ^ events).wrapping_mul(0x0000_0100_0000_01b3)
        });
        assert_eq!(digest, GOLDEN_DIGEST_1000);
    }

    // Updated when a crash began to decide the fate of name changes in
    // flight, with the dropped write, after review 1A (see above), and after
    // review 4A, when a crash under strict syncs began to keep any closed set
    // of name changes instead of a prefix (seed 1 has no pending one), and
    // after broad review A2 (the stray write).
    const GOLDEN_DIGEST_1000: u64 = 16_702_147_889_330_687_019;
}
