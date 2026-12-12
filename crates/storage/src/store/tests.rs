// SPDX-License-Identifier: AGPL-3.0-only

//! Directed tests. The scenario `pages` of `testing/sim` covers recovery
//! after crashes.

use std::future::Future;

use columnite_base::memory::Limit;
use columnite_sys::sim::{DiskFaults, SimConfig, SimEnv};

use super::*;
use crate::create::create;

fn config() -> Config {
    Config {
        geometry: Geometry::new(128 << 10).unwrap(),
        log_buffer: 128 << 10,
        budget: MemoryBudget::root("test", Limit::Unlimited),
        max_frames: 8,
        apply: |_, _| false,
    }
}

fn run<F: Future<Output = ()> + 'static>(f: impl FnOnce(SimEnv) -> F) {
    let env = SimEnv::new(1, SimConfig::default());
    env.block_on(f(env.clone())).unwrap();
}

#[test]
fn opens_checkpoints_and_closes() {
    run(|e| async move {
        let c = config();
        let error = Store::open(e.clone(), c.clone()).await.err().unwrap();
        assert_eq!(error, StoreError::Manifest(ManifestError::NoDatabase));
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        for _ in 0..3 {
            let store = Store::open(e.clone(), c.clone()).await.unwrap();
            store.checkpoint().await.unwrap();
            store.checkpoint().await.unwrap();
            store.close().await.unwrap();
        }
        assert_eq!(c.budget.used(), 0);
    });
}

/// Whatever fails, everything is closed, and the next opening succeeds.
#[test]
fn errors_at_any_time() {
    let mut kinds = [0; 4];
    for seed in 0..400 {
        let env = SimEnv::new(seed, SimConfig::default());
        let failed = env.block_on({
            let e = env.clone();
            async move {
                let c = config();
                create(e.clone(), c.geometry, &c.budget).await.unwrap();
                e.sim_disk().set_faults(DiskFaults {
                    io_error_ppm: 40_000,
                    fsync_error_ppm: 40_000,
                    ..DiskFaults::default()
                });
                let error = match Store::open(e.clone(), c.clone()).await {
                    Err(error) => Some(error),
                    Ok(store) => {
                        let error = store.checkpoint().await.err();
                        let closed = store.close().await;
                        // The log's own tasks may fail after the checkpoint.
                        assert!(error.is_none() || closed.is_err());
                        error.or(closed.err())
                    }
                };
                e.sim_disk().set_faults(DiskFaults::default());
                assert_eq!(c.budget.used(), 0);
                let store = Store::open(e.clone(), c).await.unwrap();
                store.checkpoint().await.unwrap();
                store.close().await.unwrap();
                error
            }
        });
        if let Some(error) = failed.unwrap() {
            assert_eq!(error.sqlstate(), SqlState::IO_ERROR, "{error}");
            kinds[match error {
                StoreError::Manifest(_) => 0,
                StoreError::Log(_) => 1,
                StoreError::Pages(_) => 2,
                StoreError::Open(_) => 3,
            }] += 1;
        }
    }
    // There are no pages here, so only the fsync of their file can fail.
    assert!(kinds[..3].iter().all(|&n| n > 0), "{kinds:?}");
}

#[test]
fn errors_speak_for_their_source() {
    use std::error::Error as _;
    let io = SysError::Io;
    for (error, text) in [
        (StoreError::from(ManifestError::NoDatabase), "no database"),
        (WalError::DiskFull.into(), "no space"),
        (PoolError::TooManyPins(9).into(), "9 pages"),
        (StoreError::Open(io), "open of pages/main.db"),
    ] {
        assert!(error.to_string().contains(text), "{error}");
        assert!(error.source().is_some() && error.hint().is_some());
        assert_ne!(error.sqlstate(), SqlState::INTERNAL_ERROR);
    }
}
