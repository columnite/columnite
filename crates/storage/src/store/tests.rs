// SPDX-License-Identifier: AGPL-3.0-only

//! Directed tests. The scenario `pages` of `testing/sim` covers recovery
//! after crashes.

use std::future::Future;

use columnite_base::memory::Limit;
use columnite_buffer::change::change_len;
use columnite_buffer::page::{Owner, PAGE_SIZE, PageType};
use columnite_buffer::pool::ALLOCATION_PINS;
use columnite_sys::sim::{DiskFaults, SimConfig, SimEnv};

use super::*;
use crate::create::create;

fn config() -> Config {
    Config {
        geometry: Geometry::new(128 << 10).unwrap(),
        log_buffer: 128 << 10,
        budget: MemoryBudget::root("test", Limit::Unlimited),
        max_frames: 8,
        grow_by: 1 << 16,
        apply: |_, _| false,
        checkpoints: Checkpoints::DEFAULT,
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

/// Allocates a page and waits until it is durable.
async fn allocate(store: &Store<SimEnv>) -> Result<(), StoreError> {
    let pool = store.pool();
    let permit = pool.permit(1 + ALLOCATION_PINS).await?;
    let new = permit.allocate(1).await?;
    let bytes = change_len(0).unwrap();
    let credit = pool.credit_new(bytes, 0, &new).await?;
    let done = pool.with_new(&[], new, credit, |w| {
        w.init(0, 9, 1, &[]);
        Ok::<_, ()>(())
    })?;
    let ((), end) = done.unwrap();
    store.wal().wait_durable(end.unwrap()).await?;
    Ok(())
}

/// A process is killed at each I/O while the page file grows. The next one
/// finds it long, but must not trust that: after a power loss it would be
/// shorter than the log says.
#[test]
fn a_length_that_is_not_durable_is_not_trusted() {
    let mut long = 0;
    for seed in 0..240 {
        // The simulator picks the length that is left after a power loss, so
        // every point is tried with many seeds.
        let crash = 1 + seed % 12;
        let env = SimEnv::new(seed, SimConfig::default());
        let config = Config {
            max_frames: 20,
            apply: |_, page| {
                page.set_kind(PageType::HotRow, Owner::SYSTEM);
                true
            },
            ..config()
        };
        let (e, c) = (env.clone(), config.clone());
        env.block_on(async move {
            create(e.clone(), c.geometry, &c.budget).await.unwrap();
            let store = Store::open(e.clone(), c).await.unwrap();
            e.sim_disk().set_faults(DiskFaults {
                crash_after_io: Some(e.sim_disk().io_count() + crash),
                ..DiskFaults::default()
            });
            let _ = allocate(&store).await;
            let _ = store.close().await;
        })
        .unwrap();
        env.kill();
        env.sim_disk().set_faults(DiskFaults::default());
        let (e, c) = (env.clone(), config.clone());
        let len = env.block_on(async move {
            let file = e.disk().open(PAGE_FILE).await.unwrap();
            let len = e.disk().len(file).await.unwrap();
            e.disk().close(file).await.unwrap();
            let store = Store::open(e.clone(), c).await.unwrap();
            allocate(&store).await.unwrap();
            len
        });
        long += u32::from(len.unwrap() > 3 * PAGE_SIZE as u64);
        env.crash();
        let e = env.clone();
        let len = env.block_on(async move {
            let file = e.disk().open(PAGE_FILE).await.unwrap();
            e.disk().len(file).await.unwrap()
        });
        // Three of the creation, a leaf and its parent, and a page.
        assert!(len.unwrap() >= 6 * PAGE_SIZE as u64, "{seed}");
    }
    assert!(long > 40, "{long}");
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
