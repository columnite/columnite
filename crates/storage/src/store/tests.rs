// SPDX-License-Identifier: AGPL-3.0-only

//! Directed tests. The scenario `pages` of `testing/sim` covers recovery
//! after crashes.

use std::cell::{Cell, RefCell};
use std::future::Future;

use columnite_base::id::{Lsn, PageId, Ts};
use columnite_base::memory::Limit;
use columnite_buffer::change::{Change, TXN_LEN, change_len, item_len, run_need};
use columnite_buffer::page::{Owner, PAGE_SIZE, PageType};
use columnite_buffer::pool::ALLOCATION_PINS;
use columnite_sys::rng::Rng as _;
use columnite_sys::sim::{DiskFaults, SimConfig, SimEnv};
use columnite_txn::manager::{COMMIT_LEN, Txn};
use columnite_wal::scan::Anchor;
use columnite_wal::segment;
use columnite_wal::writer::UndoSpace;

use super::*;
use crate::create::create;

fn config() -> Config {
    Config {
        geometry: Geometry::new(128 << 10).unwrap(),
        log_buffer: 128 << 10,
        versions: 0,
        budget: MemoryBudget::root("test", Limit::Unlimited),
        max_frames: 8,
        grow_by: 1 << 16,
        apply: |_, _| false,
        check: |_| None,
        undo: |_| None,
        checkpoints: Checkpoints::DEFAULT,
        free_trees: true,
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
                StoreError::PageFile { .. } => 3,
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
        (
            StoreError::PageFile {
                operation: "open",
                cause: io,
            },
            "open of pages/main.db",
        ),
        (
            StoreError::PageFile {
                operation: "close",
                cause: SysError::Io,
            },
            "close of pages/main.db",
        ),
    ] {
        assert!(error.to_string().contains(text), "{error}");
        assert!(error.source().is_some() && error.hint().is_some());
        assert_ne!(error.sqlstate(), SqlState::INTERNAL_ERROR);
    }
}

fn cell_apply(
    change: columnite_buffer::change::Change<'_>,
    page: &mut columnite_buffer::access::PageMut<'_>,
) -> bool {
    match (change.rm, change.kind) {
        (9, 1) => {
            page.set_kind(PageType::HotRow, Owner::SYSTEM);
            true
        }
        (9, 2) if page.as_page().page_type() == Some(PageType::HotRow) => {
            let Some(bytes) = change.body.get(..8) else {
                return false;
            };
            let v = u64::from_le_bytes(bytes.try_into().unwrap());
            page.put_u64(32, v);
            true
        }
        // Of a transaction: the cell, the new value and the old one.
        (3, 2) if page.as_page().page_type() == Some(PageType::HotRow) => {
            let value = |at: usize| {
                let bytes = change.body.get(at..at + 8)?;
                Some(u64::from_le_bytes(bytes.try_into().unwrap()))
            };
            let (Some(cell @ 0..8), Some(new)) = (value(0), value(8)) else {
                return false;
            };
            page.put_u64(32 + 8 * usize::try_from(cell).unwrap(), new);
            true
        }
        _ => false,
    }
}

async fn write_cell(
    store: &Store<SimEnv>,
    id: u64,
    val: u64,
) -> Result<columnite_base::id::Lsn, StoreError> {
    let pool = store.pool();
    let permit = pool.permit(1).await?;
    let pin = permit.page(columnite_base::id::PageId::new(id)).await?;
    let credit = pool.credit(change_len(8).unwrap(), 1).await?;
    let body = val.to_le_bytes();
    let done = pool.with_write(&[&pin], credit, |w| {
        w.change(0, 9, 2, &body);
        Ok::<_, ()>(())
    })?;
    let ((), end) = done.unwrap();
    let end = end.unwrap();
    store.wal().wait_durable(end).await?;
    Ok(end)
}

async fn read_cell(store: &Store<SimEnv>, id: u64) -> Result<Option<u64>, StoreError> {
    let permit = store.pool().permit(1).await?;
    match permit.page(columnite_base::id::PageId::new(id)).await {
        Ok(pin) => Ok(Some(pin.read(|p| p.u64_at(32))?)),
        Err(PoolError::Unmapped(_)) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Finding 1 (Q5): a format-1 WAL record whose full-page image carries a
/// corrupt header (`format = 2`) must be refused in redo with `XX001`, not
/// sealed into `pages/main.db` and later reported as `0A000`.
#[test]
fn redo_corrupt_page_image_header_must_be_xx001() {
    use columnite_buffer::change::IMAGE;
    use columnite_wal::record::RecordHeader;

    run(|e| async move {
        let c = Config {
            max_frames: 1,
            apply: cell_apply,
            check: |_| None,
            checkpoints: Checkpoints::OFF,
            free_trees: true,
            ..config()
        };
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        let manifests = Manifests::open(e.clone(), c.geometry).await.unwrap();
        let log_cfg = open::Config {
            log: manifests.log(),
            buffer_limit: c.log_buffer,
            budget: c.budget.clone(),
        };
        let opening = Opening::start(
            e.clone(),
            log_cfg,
            manifests.anchor(),
            manifests.keep(),
            &mut |_| {},
        )
        .await
        .unwrap();
        let wal = opening.into_wal();

        let append_one = |header: RecordHeader, body: Vec<u8>| {
            let wal = wal.clone();
            async move {
                let len = header.record_len(body.len()).unwrap();
                let credit = wal.credit(len).await.unwrap();
                let mut g = wal.begin(credit).unwrap();
                g.append(&header, &body).unwrap();
                let end = g.finish().end();
                wal.wait_durable(end).await.unwrap();
            }
        };

        // Record 1: Page 1 in Slot 3 with a full-page image whose page format is 3.
        let mut bad_body = Vec::with_capacity(16 + IMAGE + 8);
        bad_body.extend_from_slice(&1u64.to_le_bytes());
        bad_body.extend_from_slice(&3u32.to_le_bytes());
        bad_body.extend_from_slice(&0u32.to_le_bytes());
        let mut image = vec![0u8; IMAGE];
        image[4] = PageType::HotRow as u8;
        image[6..8].copy_from_slice(&3u16.to_le_bytes()); // corrupt format = 3
        image[16..24].copy_from_slice(&1u64.to_le_bytes());
        bad_body.extend_from_slice(&image);
        bad_body.extend_from_slice(&42u64.to_le_bytes());
        let with_image = RecordHeader {
            rm: 9,
            kind: 2,
            group_end: true,
            page_images: true,
            space: 0,
            txn: None,
        };
        append_one(with_image, bad_body).await;

        // Record 2: Page 2 in Slot 4 (`init`), evicting Page 1 from the 1-frame pool.
        let mut init_p2 = Vec::with_capacity(16);
        init_p2.extend_from_slice(&2u64.to_le_bytes());
        init_p2.extend_from_slice(&4u32.to_le_bytes());
        init_p2.extend_from_slice(&1u32.to_le_bytes());
        let no_image = RecordHeader {
            page_images: false,
            kind: 1,
            ..with_image
        };
        append_one(no_image, init_p2).await;

        // Record 3: Page 1 in Slot 3 without an image, forcing reload of Slot 3.
        let mut delta_p1 = Vec::with_capacity(24);
        delta_p1.extend_from_slice(&1u64.to_le_bytes());
        delta_p1.extend_from_slice(&3u32.to_le_bytes());
        delta_p1.extend_from_slice(&0u32.to_le_bytes());
        delta_p1.extend_from_slice(&99u64.to_le_bytes());
        append_one(
            RecordHeader {
                kind: 2,
                ..no_image
            },
            delta_p1,
        )
        .await;
        wal.close().await.unwrap();

        let err = Store::open(e.clone(), c)
            .await
            .err()
            .expect("corrupt format-2 image in a format-1 WAL must be refused");
        assert_eq!(
            err.sqlstate(),
            SqlState::DATA_CORRUPTED,
            "corrupt WAL image must report XX001, got {}: {err}",
            err.sqlstate()
        );
    });
}

/// Finding 2 (Q7): if the disk is full when the log has not grown (`position <= last_end`),
/// freeing disk space and writing past `wal_bytes`, `interval` and `idle` must still wake
/// the checkpointer.
#[test]
fn checkpointer_wakes_once_full_disk_at_open_clears() {
    use std::time::Duration;

    run(|e| async move {
        let c = Config {
            max_frames: 20,
            apply: cell_apply,
            check: |_| None,
            checkpoints: Checkpoints {
                wal_bytes: 16 << 10,
                interval: Duration::from_secs(2),
                idle: Duration::from_secs(1),
                enabled: true,
            },
            ..config()
        };
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        let used = e.sim_disk().used();
        e.sim_disk().set_faults(DiskFaults {
            capacity: Some(used + 4096),
            ..DiskFaults::default()
        });

        let store = Store::open(e.clone(), c).await.unwrap();
        // Let segment preallocation fail (`is_full() == true`), then finish one checkpoint
        // so the checkpointer enters `wait` while `is_full() && position <= last_end`.
        e.sleep(Duration::from_millis(10)).await;
        assert!(store.wal().is_full());
        store.checkpoint().await.unwrap();
        assert!(store.wal().is_full());

        // Free space on the device and write past `wal_bytes`, then wait past `idle` and `interval`.
        e.sim_disk().set_faults(DiskFaults::default());
        for _ in 0..6 {
            allocate(&store).await.unwrap();
        }
        assert!(!store.wal().is_full());
        e.sleep(Duration::from_secs(30)).await;
        let auto = store.automatic_checkpoints();
        store.close().await.unwrap();
        assert!(
            auto > 0,
            "checkpointer waited forever while wal_bytes, interval and idle triggers all held"
        );
    });
}

/// Finding 3a (Q7): an acknowledged `pool.with_write` placed after the checkpoint record in the
/// same 4 KiB WAL batch must still trigger `idle` and clean-shutdown (`Store::close`) checkpoints.
#[test]
fn clean_shutdown_and_idle_checkpoint_after_same_block_write() {
    use std::time::Duration;

    run(|e| async move {
        let c = Config {
            max_frames: 20,
            apply: cell_apply,
            check: |_| None,
            checkpoints: Checkpoints {
                wal_bytes: 0,
                interval: Duration::ZERO,
                idle: Duration::from_secs(1),
                enabled: true,
            },
            ..config()
        };
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        let store = Rc::new(Store::open(e.clone(), c.clone()).await.unwrap());
        allocate(&store).await.unwrap();
        write_cell(&store, 1, 111).await.unwrap();
        store.checkpoint().await.unwrap();

        // Dirty Page 1 before the checkpoint so `flush_before(redo)` has to write + fsync `main.db`.
        write_cell(&store, 1, 222).await.unwrap();

        // Slow `main.db` I/O (~20 ms) while starting the checkpoint so `begin_checkpoint()` raises
        // `image_from`, then touch Page 1 once (`333`, with image) and start a slow WAL batch so
        // the flusher stays busy when `Wal::checkpoint` places its 32-byte checkpoint record.
        e.sim_disk().set_faults(DiskFaults {
            slow_io_ppm: 1_000_000,
            ..DiskFaults::default()
        });
        let cp_store = Rc::clone(&store);
        let cp = e.spawn(async move { cp_store.checkpoint().await });
        e.sleep(Duration::from_micros(5)).await;
        e.sim_disk().set_faults(DiskFaults::default());

        // `begin_checkpoint` has run; this write logs Page 1's image so the next write needs none.
        write_cell(&store, 1, 333).await.unwrap();

        // Put a slow WAL batch in flight right before `flush_before` finishes.
        let permit = store.pool().permit(1).await.unwrap();
        let pin = permit
            .page(columnite_base::id::PageId::new(1))
            .await
            .unwrap();
        let c1 = store
            .pool()
            .credit(change_len(8).unwrap(), 1)
            .await
            .unwrap();
        let c2 = store
            .pool()
            .credit(change_len(600).unwrap(), 1)
            .await
            .unwrap();
        e.sim_disk().set_faults(DiskFaults {
            slow_io_ppm: 1_000_000,
            ..DiskFaults::default()
        });
        let _ = store
            .pool()
            .with_write(&[&pin], c1, |w| {
                w.change(0, 9, 2, &444u64.to_le_bytes());
                Ok::<_, ()>(())
            })
            .unwrap()
            .unwrap();
        e.sleep(Duration::from_micros(5)).await;
        e.sim_disk().set_faults(DiskFaults::default());

        // Wait until `flush_before` finishes and `Wal::checkpoint` places its 32-byte record.
        while store.wal().insert_position().get() % 4096 != 32 {
            e.sleep(Duration::from_micros(200)).await;
        }
        let cp_record_end = store.wal().insert_position();

        // Real `pool.with_write` of 640 bytes right after the checkpoint record in the same 4 KiB block.
        let mut body = vec![0u8; 600];
        body[..8].copy_from_slice(&777u64.to_le_bytes());
        let ((), g2_end) = store
            .pool()
            .with_write(&[&pin], c2, |w| {
                w.change(0, 9, 2, &body);
                Ok::<_, ()>(())
            })
            .unwrap()
            .unwrap();
        let g2_end = g2_end.unwrap();
        drop((pin, permit));

        cp.await.unwrap();
        store.wal().wait_durable(g2_end).await.unwrap();
        assert!(g2_end > cp_record_end);

        // Wait well past `idle` (1 s), then perform a clean shutdown.
        e.sleep(Duration::from_secs(10)).await;
        let idle_taken = store.automatic_checkpoints();
        let store = Rc::try_unwrap(store).ok().unwrap();
        store.close().await.unwrap();

        let manifests = Manifests::open(e.clone(), c.geometry).await.unwrap();
        let anchor = manifests.anchor();
        // Flip one bit in the second 512-byte sector of that last WAL block (inside `777`'s record,
        // after `anchor.end`): if `close` had checkpointed, `777` would be in `main.db` and covered by `M`.
        let (seg, off) = c.geometry.locate(cp_record_end);
        let wal_path = format!("wal/{}", columnite_wal::segment::file_name(seg));
        assert!(e.sim_disk().corrupt(&wal_path, (off + 520) as u64, 0));
        let reopened = Store::open(e.clone(), c).await.unwrap();
        let after_rot = read_cell(&reopened, 1).await.unwrap();
        reopened.close().await.unwrap();

        assert!(
            idle_taken > 0 && anchor.end > g2_end && after_rot == Some(777),
            "idle={idle_taken}, M={} vs g2_end={g2_end}, value after 1-bit WAL rot={after_rot:?} (expected Some(777))",
            anchor.end
        );
    });
}

/// Finding 3b (Q7): when a batch holding the checkpoint record ends < 24 bytes before a 4 KiB
/// boundary and pads across the next block, no checkpoint may run while the log stays still.
#[test]
fn no_checkpoint_while_log_stays_still_after_cross_block_padding() {
    use std::time::Duration;

    run(|e| async move {
        let c = Config {
            max_frames: 20,
            apply: cell_apply,
            check: |_| None,
            checkpoints: Checkpoints {
                wal_bytes: 0,
                interval: Duration::ZERO,
                idle: Duration::from_secs(1),
                enabled: true,
            },
            ..config()
        };
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        let store = Rc::new(Store::open(e.clone(), c.clone()).await.unwrap());
        allocate(&store).await.unwrap();
        write_cell(&store, 1, 10).await.unwrap();
        store.checkpoint().await.unwrap();

        // Dirty Page 1 so `flush_before` has slow `main.db` I/O while we prepare a 4048-byte group.
        write_cell(&store, 1, 20).await.unwrap();
        e.sim_disk().set_faults(DiskFaults {
            slow_io_ppm: 1_000_000,
            ..DiskFaults::default()
        });
        let cp_store = Rc::clone(&store);
        let cp = e.spawn(async move { cp_store.checkpoint().await });
        e.sleep(Duration::from_micros(5)).await;
        e.sim_disk().set_faults(DiskFaults::default());

        // Log Page 1's image after `begin_checkpoint` so the 4048-byte change below carries no image.
        write_cell(&store, 1, 30).await.unwrap();

        let permit = store.pool().permit(1).await.unwrap();
        let pin = permit
            .page(columnite_base::id::PageId::new(1))
            .await
            .unwrap();
        let c1 = store
            .pool()
            .credit(change_len(8).unwrap(), 1)
            .await
            .unwrap();
        // 24 header + 16 prefix + 4008 body = 4048 bytes; + 32-byte checkpoint record = 4080 bytes
        // (16 < 24 bytes left in the block, so `cut` pads by 4112 bytes).
        assert_eq!(change_len(4008), Some(4048));
        let c2 = store.pool().credit(4048, 1).await.unwrap();

        e.sim_disk().set_faults(DiskFaults {
            slow_io_ppm: 1_000_000,
            ..DiskFaults::default()
        });
        let _ = store
            .pool()
            .with_write(&[&pin], c1, |w| {
                w.change(0, 9, 2, &40u64.to_le_bytes());
                Ok::<_, ()>(())
            })
            .unwrap()
            .unwrap();
        e.sleep(Duration::from_micros(5)).await;
        e.sim_disk().set_faults(DiskFaults::default());

        let mut body = vec![0u8; 4008];
        body[..8].copy_from_slice(&50u64.to_le_bytes());
        let _ = store
            .pool()
            .with_write(&[&pin], c2, |w| {
                w.change(0, 9, 2, &body);
                Ok::<_, ()>(())
            })
            .unwrap()
            .unwrap();
        drop((pin, permit));
        assert_eq!(store.wal().insert_position().get() % 4096, 4048);

        cp.await.unwrap();
        let auto_after_cp = store.automatic_checkpoints();
        let pos_after_cp = store.wal().insert_position();

        // Zero writes happen from here on: the log stays completely still.
        e.sleep(Duration::from_secs(10)).await;
        let auto_still = store.automatic_checkpoints();
        let pos_still = store.wal().insert_position();
        let store = Rc::try_unwrap(store).ok().unwrap();
        store.close().await.unwrap();

        assert_eq!(
            (auto_still, pos_still),
            (auto_after_cp, pos_after_cp),
            "checkpointer took a spurious checkpoint while the log stayed completely still"
        );
    });
}

/// Review 6A, finding 4: a log that breaks the image rule while the file holds the page with
/// `R < page_lsn <= start`. Debug builds check the rule exactly. The others refuse it here since
/// the mapping does not know the slot (broad review A2 of Phase 1).
#[test]
fn a_broken_log_over_a_later_page_is_refused() {
    use columnite_base::id::{Lsn, PageId, Slot};
    use columnite_buffer::page::PageHeader;
    use columnite_sys::buf::AlignedBuf;
    use columnite_sys::io::write_all;
    use columnite_wal::record::RecordHeader;

    run(|e| async move {
        let c = Config {
            max_frames: 8,
            apply: cell_apply,
            check: |_| None,
            checkpoints: Checkpoints::OFF,
            free_trees: true,
            ..config()
        };
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        let manifests = Manifests::open(e.clone(), c.geometry).await.unwrap();
        let r = manifests.anchor().redo;

        // Write an intact, sealed Page 1 in Slot 3 with `page_lsn = R + 8` (as left by a prior run).
        let slot3 = Slot::new(3).unwrap();
        let mut page = vec![0u8; PAGE_SIZE];
        let mut h = PageHeader::new(PageType::HotRow, PageId::new(1), Owner::SYSTEM);
        h.page_lsn = Lsn::new(r.get() + 8);
        h.write_to(&mut page);
        PageCodec::new(manifests.log().cluster_id).seal(slot3, &mut page);
        let file = e.disk().open(PAGE_FILE).await.unwrap();
        let (res, _) = write_all(
            e.disk(),
            &|| Ok(file),
            &|err| err,
            3 * PAGE_SIZE as u64,
            AlignedBuf::from_slice(&page),
        )
        .await;
        res.unwrap();
        e.disk().fsync(file).await.unwrap();
        e.disk().close(file).await.unwrap();

        // Append an imageless (`Base::Page`) record for Page 1 after `R` directly with `WalGroup::append`.
        let log_cfg = open::Config {
            log: manifests.log(),
            buffer_limit: c.log_buffer,
            budget: c.budget.clone(),
        };
        let opening = Opening::start(
            e.clone(),
            log_cfg,
            manifests.anchor(),
            manifests.keep(),
            &mut |_| {},
        )
        .await
        .unwrap();
        let wal = opening.into_wal();
        let header = RecordHeader {
            rm: 9,
            kind: 2,
            group_end: true,
            page_images: false,
            space: 0,
            txn: None,
        };
        let mut body = Vec::with_capacity(24);
        body.extend_from_slice(&1u64.to_le_bytes());
        body.extend_from_slice(&3u32.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes()); // Base::Page (no image, no init)
        body.extend_from_slice(&55u64.to_le_bytes());
        let credit = wal
            .credit(header.record_len(body.len()).unwrap())
            .await
            .unwrap();
        let mut group = wal.begin(credit).unwrap();
        group.append(&header, &body).unwrap();
        let end = group.finish().end();
        wal.wait_durable(end).await.unwrap();
        wal.close().await.unwrap();

        let opened = Store::open(e.clone(), c).await;
        let err = opened.err().expect("refused");
        assert_eq!(err.sqlstate(), SqlState::DATA_CORRUPTED);
    });
}

/// Q1-Q4: deterministic crash and kill at every single I/O of a workload + two checkpoints,
/// plus failed `fsync` of `main.db` followed by `kill`, recovery, checkpoint and power-loss `crash`.
#[test]
#[allow(clippy::too_many_lines)] // one scenario, step by step
fn checkpoint_crash_and_kill_at_every_io_and_after_failed_fsync() {
    let base_cfg = Config {
        max_frames: 20,
        apply: cell_apply,
        check: |_| None,
        checkpoints: Checkpoints::OFF,
        free_trees: true,
        ..config()
    };

    // Measure total I/Os of the two-checkpoint sequence across a segment boundary.
    let setup = |e: SimEnv, c: Config| async move {
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        let s = Store::open(e.clone(), c).await.unwrap();
        // Push the log into segment 2 while both manifests still point at segment 1.
        for _ in 0..8 {
            allocate(&s).await.unwrap();
        }
        write_cell(&s, 1, 10).await.unwrap();
        write_cell(&s, 2, 20).await.unwrap();
        s
    };

    let total_ios = {
        let env = SimEnv::new(7, SimConfig::default());
        let (e, c) = (env.clone(), base_cfg.clone());
        env.block_on(async move {
            let s = setup(e.clone(), c).await;
            let before = e.sim_disk().io_count();
            write_cell(&s, 1, 100).await.unwrap();
            s.checkpoint().await.unwrap();
            write_cell(&s, 2, 200).await.unwrap();
            s.checkpoint().await.unwrap();
            let used = e.sim_disk().io_count() - before;
            s.close().await.unwrap();
            used
        })
        .unwrap()
    };
    assert!(total_ios >= 10, "{total_ios}");

    for step in 1..=total_ios {
        for mode in 0..3u64 {
            let env = SimEnv::new(100 + step * 3 + mode, SimConfig::default());
            let (e, c) = (env.clone(), base_cfg.clone());
            let (acked1, acked2) = env
                .block_on(async move {
                    let s = setup(e.clone(), c).await;
                    e.sim_disk().set_faults(DiskFaults {
                        crash_after_io: Some(e.sim_disk().io_count() + step),
                        torn_ppm: 1_000_000,
                        ..DiskFaults::default()
                    });
                    let a1 = write_cell(&s, 1, 100).await.is_ok();
                    let _ = s.checkpoint().await;
                    let a2 = a1 && write_cell(&s, 2, 200).await.is_ok();
                    let _ = s.checkpoint().await;
                    let _ = s.close().await;
                    (a1, a2)
                })
                .unwrap();
            match mode {
                0 => env.crash(),
                1 => env.kill(),
                _ => {
                    // Process death followed by power loss before the next opening runs.
                    env.kill();
                    env.crash();
                }
            }
            env.sim_disk().set_faults(DiskFaults::default());
            let (e, c) = (env.clone(), base_cfg.clone());
            env.block_on(async move {
                let s = Store::open(e.clone(), c).await.unwrap();
                let v1 = read_cell(&s, 1).await.unwrap();
                let v2 = read_cell(&s, 2).await.unwrap();
                let valid = match (v1, v2) {
                    (Some(10), Some(20)) => !acked1 && !acked2,
                    (Some(100), Some(20)) => !acked2,
                    (Some(100), Some(200)) => true,
                    _ => false,
                };
                assert!(
                    valid,
                    "step {step} mode={mode}: got ({v1:?}, {v2:?}) with acked=({acked1}, {acked2})"
                );
                s.checkpoint().await.unwrap();
                s.close().await.unwrap();
            })
            .unwrap();
        }
    }

    // Post-open image rule & redo eviction: after reopening (before any new checkpoint),
    // the first write to a page must carry an image (surviving a torn `main.db` flush),
    // and redo in a small pool must be able to evict and reload pages it wrote.
    {
        let env = SimEnv::new(4242, SimConfig::default());
        let small_cfg = Config {
            max_frames: 2,
            ..base_cfg.clone()
        };
        let (e, c) = (env.clone(), base_cfg.clone());
        env.block_on(async move {
            let s = setup(e.clone(), c).await;
            s.checkpoint().await.unwrap();
            // Log multiple records for Page 1 separated by other pages (eviction during redo).
            write_cell(&s, 1, 301).await.unwrap();
            for id in 2..=5 {
                write_cell(&s, id, 400 + id).await.unwrap();
            }
            write_cell(&s, 1, 302).await.unwrap();
            s.close().await.unwrap();
        })
        .unwrap();
        let (e, c) = (env.clone(), small_cfg);
        env.block_on(async move {
            let s = Store::open(e.clone(), c).await.unwrap();
            assert_eq!(read_cell(&s, 1).await.unwrap(), Some(302));
            // Modify Page 6 (untouched since the checkpoint) BEFORE any checkpoint in this run,
            // then crash mid-flush so its slot in `main.db` is torn.
            write_cell(&s, 6, 999).await.unwrap();
            e.sim_disk().set_faults(DiskFaults {
                torn_ppm: 1_000_000,
                ..DiskFaults::default()
            });
            let pos = s.wal().insert_position();
            // Do not fsync `main.db`: let `flush_before` write `main.db` into `pending` while failing fsync.
            e.sim_disk().set_faults(DiskFaults {
                torn_ppm: 1_000_000,
                crash_after_io: Some(e.sim_disk().io_count() + 2),
                ..DiskFaults::default()
            });
            let _ = s.pool().flush_before(pos).await;
        })
        .unwrap();
        env.crash();
        env.sim_disk().set_faults(DiskFaults::default());
        let (e, c) = (env.clone(), base_cfg.clone());
        env.block_on(async move {
            let s = Store::open(e.clone(), c).await.unwrap();
            assert_eq!(read_cell(&s, 6).await.unwrap(), Some(999));
            s.close().await.unwrap();
        })
        .unwrap();
    }

    // Q4: failed fsync of `main.db` -> kill (page cache still looks current!) -> reopen -> checkpoint -> crash.
    for seed in 0..25 {
        let env = SimEnv::new(5000 + seed, SimConfig::default());
        let (e, c) = (env.clone(), base_cfg.clone());
        env.block_on(async move {
            create(e.clone(), c.geometry, &c.budget).await.unwrap();
            let s = Store::open(e.clone(), c).await.unwrap();
            allocate(&s).await.unwrap();
            write_cell(&s, 1, 10).await.unwrap();
            s.checkpoint().await.unwrap();

            write_cell(&s, 1, 20).await.unwrap();
            e.sim_disk().set_faults(DiskFaults {
                fsync_error_ppm: 1_000_000,
                ..DiskFaults::default()
            });
            assert!(s.checkpoint().await.is_err());
        })
        .unwrap();
        env.kill();
        env.sim_disk().set_faults(DiskFaults::default());
        let (e, c) = (env.clone(), base_cfg.clone());
        env.block_on(async move {
            let s = Store::open(e.clone(), c).await.unwrap();
            assert_eq!(read_cell(&s, 1).await.unwrap(), Some(20));
            s.checkpoint().await.unwrap();
            s.close().await.unwrap();
        })
        .unwrap();
        env.crash();
        let (e, c) = (env.clone(), base_cfg.clone());
        env.block_on(async move {
            let s = Store::open(e.clone(), c).await.unwrap();
            assert_eq!(
                read_cell(&s, 1).await.unwrap(),
                Some(20),
                "seed {seed}: stale page survived after failed fsync of main.db"
            );
            s.close().await.unwrap();
        })
        .unwrap();
    }
}

/// Q7: filling a capacity-capped WAL without calling `Store::checkpoint` triggers automatic
/// space-freeing checkpoints (`Cause::Space`), removes old segments, and lets writes continue.
#[test]
fn full_log_frees_segments_and_resumes_writes_without_manual_checkpoint() {
    use std::time::Duration;

    run(|e| async move {
        let c = Config {
            log_buffer: 64 << 10,
            max_frames: 20,
            apply: cell_apply,
            check: |_| None,
            checkpoints: Checkpoints {
                wal_bytes: 0,
                interval: Duration::ZERO,
                idle: Duration::ZERO,
                enabled: true,
            },
            ..config()
        };
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        let store = Store::open(e.clone(), c).await.unwrap();
        allocate(&store).await.unwrap();
        store.checkpoint().await.unwrap();

        let used = e.sim_disk().used();
        // Room for at most 4 segments total (each 128 KiB), while 35 writes of ~12 KiB
        // consume > 420 KiB of log and require old segments to be freed.
        e.sim_disk().set_faults(DiskFaults {
            capacity: Some(used + 2 * (128 << 10)),
            ..DiskFaults::default()
        });

        let mut saw_full = 0u32;
        for i in 1..=35u64 {
            let mut tries = 0;
            loop {
                let step = async {
                    let pool = store.pool();
                    let permit = pool.permit(1).await?;
                    let pin = permit.page(columnite_base::id::PageId::new(1)).await?;
                    let mut body = vec![0u8; 12_000];
                    body[..8].copy_from_slice(&i.to_le_bytes());
                    let credit = pool.credit(change_len(body.len()).unwrap(), 1).await?;
                    let done = pool.with_write(&[&pin], credit, |w| {
                        w.change(0, 9, 2, &body);
                        Ok::<_, ()>(())
                    })?;
                    let ((), end) = done.unwrap();
                    store.wal().wait_durable(end.unwrap()).await?;
                    Ok::<_, StoreError>(())
                };
                match step.await {
                    Ok(()) => break,
                    Err(err) if err.sqlstate() == SqlState::DISK_FULL && tries < 40 => {
                        saw_full += 1;
                        tries += 1;
                        e.sleep(Duration::from_millis(5)).await;
                    }
                    Err(err) => panic!("write {i} did not recover after {tries} tries: {err}"),
                }
            }
        }
        assert!(saw_full > 0, "capacity limit was never hit");
        assert!(store.automatic_checkpoints() >= 2);
        assert_eq!(read_cell(&store, 1).await.unwrap(), Some(35));
        e.sim_disk().set_faults(DiskFaults::default());
        store.close().await.unwrap();
    });
}

fn test_apply(
    change: columnite_buffer::change::Change<'_>,
    page: &mut columnite_buffer::access::PageMut<'_>,
) -> bool {
    match (change.rm, change.kind) {
        (9, 1) => {
            page.set_kind(PageType::HotRow, Owner::SYSTEM);
            true
        }
        (9, 2) if page.as_page().page_type() == Some(PageType::HotRow) => {
            let Some(bytes) = change.body.get(..8) else {
                return false;
            };
            let v = u64::from_le_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ]);
            page.put_u64(32, v);
            true
        }
        _ => false,
    }
}

fn raw_page_body(id: u64, slot: u32, flags: u32, image: Option<&[u8]>, change: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&id.to_le_bytes());
    out.extend_from_slice(&slot.to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    if let Some(img) = image {
        out.extend_from_slice(img);
    }
    out.extend_from_slice(change);
    out
}

/// Question 5: A corrupt page image header (unknown page format 2 inside a
/// format-1 WAL, or impossible format 0) must be refused by redo with `XX001`.
#[test]
fn corrupt_image_header_in_redo_returns_xx001() {
    run(|e| async move {
        let c = Config {
            max_frames: 1,
            apply: test_apply,
            check: |_| None,
            checkpoints: Checkpoints::OFF,
            free_trees: true,
            ..config()
        };
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        let store = Store::open(e.clone(), c.clone()).await.unwrap();

        let mut bad_image = vec![0u8; columnite_buffer::change::IMAGE];
        bad_image[4] = PageType::HotRow as u8;
        bad_image[6..8].copy_from_slice(&3u16.to_le_bytes()); // a format of no release yet
        bad_image[16..24].copy_from_slice(&1u64.to_le_bytes()); // page_id = 1

        let b1 = raw_page_body(1, 3, 0, Some(&bad_image), &77u64.to_le_bytes());
        let b2 = raw_page_body(2, 4, 1, None, &[]);
        let b3 = raw_page_body(1, 3, 0, None, &88u64.to_le_bytes());

        let h_img = columnite_wal::record::RecordHeader {
            rm: 9,
            kind: 2,
            group_end: false,
            page_images: true,
            space: 0,
            txn: None,
        };
        let h_init = columnite_wal::record::RecordHeader {
            kind: 1,
            page_images: false,
            ..h_img
        };
        let h_chg = columnite_wal::record::RecordHeader {
            kind: 2,
            page_images: false,
            ..h_img
        };
        let max_bytes = h_img.record_len(b1.len()).unwrap()
            + h_init.record_len(b2.len()).unwrap()
            + h_chg.record_len(b3.len()).unwrap();
        let credit = store.wal().credit(max_bytes).await.unwrap();
        let mut group = store.wal().begin(credit).unwrap();
        group.append(&h_img, &b1).unwrap();
        group.append(&h_init, &b2).unwrap();
        group.append(&h_chg, &b3).unwrap();
        let end = group.finish().end();
        store.wal().wait_durable(end).await.unwrap();
        store.close().await.unwrap();

        let err = Store::open(e, c)
            .await
            .err()
            .expect("corrupt image accepted");
        assert_eq!(
            err.sqlstate(),
            SqlState::DATA_CORRUPTED,
            "expected XX001 on corrupt WAL image, got {}: {err}",
            err.sqlstate()
        );
    });
}

/// Question 2 & 5 (`wal.md`, Page records): The first record of a page at or
/// after the manifest's redo LSN must carry an image or `init`. If it carries
/// neither, opening must refuse it as corruption (`XX001`), even when `main.db`
/// already holds a page with `page_lsn > R`.
#[test]
fn unimaged_first_record_in_redo_when_disk_page_lsn_exceeds_r_is_refused() {
    let env = SimEnv::new(7, SimConfig::default());
    let c = Config {
        max_frames: 20,
        apply: test_apply,
        check: |_| None,
        checkpoints: Checkpoints::OFF,
        free_trees: true,
        ..config()
    };
    let (e, cfg) = (env.clone(), c.clone());
    env.block_on(async move {
        create(e.clone(), cfg.geometry, &cfg.budget).await.unwrap();
        let store = Store::open(e.clone(), cfg).await.unwrap();
        // Let background spare-segment preallocation finish before injecting a
        // lost write on the last WAL batch (`wal.md`, What is detected).
        e.sleep(std::time::Duration::from_millis(50)).await;
        e.sim_disk().set_faults(DiskFaults {
            lost_write_ppm: 1_000_000,
            ..DiskFaults::default()
        });
        allocate(&store).await.unwrap();
        e.sim_disk().set_faults(DiskFaults::default());
        let upto = store.wal().insert_position();
        store.pool().flush_before(upto).await.unwrap();
    })
    .unwrap();
    env.crash();

    // Reopen: the WAL from `R` now has only open records (no record for page 1),
    // while `pages/main.db` slot 3 holds page 1 with `R < page_lsn < insert_position`.
    // Append a record for page 1 without an image or `init`.
    let (e, cfg) = (env.clone(), c.clone());
    env.block_on(async move {
        let store = Store::open(e.clone(), cfg.clone()).await.unwrap();
        let body = raw_page_body(1, 3, 0, None, &99u64.to_le_bytes());
        let header = columnite_wal::record::RecordHeader {
            rm: 9,
            kind: 2,
            group_end: false,
            page_images: false,
            space: 0,
            txn: None,
        };
        let max_bytes = header.record_len(body.len()).unwrap();
        let credit = store.wal().credit(max_bytes).await.unwrap();
        let mut group = store.wal().begin(credit).unwrap();
        group.append(&header, &body).unwrap();
        let end = group.finish().end();
        store.wal().wait_durable(end).await.unwrap();
        store.close().await.unwrap();

        let reopened = Store::open(e, cfg).await;
        let err = reopened
            .err()
            .expect("redo accepted an unimaged first record for a page it never wrote");
        assert_eq!(err.sqlstate(), SqlState::DATA_CORRUPTED, "{err}");
    })
    .unwrap();
}

/// Question 7 (`P1-A26`): While the log stays completely still after an
/// explicit checkpoint, no automatic checkpoint may run, even when the
/// checkpoint record ended fewer than 24 bytes before a 4 KiB block boundary.
#[test]
fn still_log_after_sub_header_block_padding_takes_no_extra_checkpoint() {
    use std::time::Duration;
    run(|e| async move {
        let c = Config {
            apply: test_apply,
            check: |_| None,
            checkpoints: Checkpoints {
                wal_bytes: 0,
                interval: Duration::ZERO,
                idle: Duration::from_secs(5),
                enabled: true,
            },
            ..config()
        };
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        let store = Store::open(e.clone(), c.clone()).await.unwrap();
        // Let background spare-segment preallocation finish first.
        e.sleep(Duration::from_millis(50)).await;
        let header = columnite_wal::record::RecordHeader {
            rm: 9,
            kind: 1,
            group_end: false,
            page_images: false,
            space: 0,
            txn: None,
        };

        // Make batch 1's WAL write slow (100x latency = >= 2 ms) so it stays
        // in flight while `flush_before` completes at normal latency (<= 200 us),
        // ensuring the 4048B group and the 32B checkpoint record share batch 2.
        e.sim_disk().set_faults(DiskFaults {
            slow_io_ppm: 1_000_000,
            ..DiskFaults::default()
        });
        let first_body = raw_page_body(1, 3, 1, None, &[]);
        let first_len = header.record_len(first_body.len()).unwrap();
        let c1 = store.wal().credit(first_len).await.unwrap();
        let mut g1 = store.wal().begin(c1).unwrap();
        g1.append(&header, &first_body).unwrap();
        let _ = g1.finish();
        e.sleep(Duration::from_micros(50)).await;
        e.sim_disk().set_faults(DiskFaults::default());
        assert_eq!(store.wal().insert_position().get() % 4096, 0);

        let need = 4048usize;
        let pad_body = raw_page_body(2, 4, 1, None, &vec![0u8; need - 24 - 16]);
        let c2 = store.wal().credit(need).await.unwrap();
        let mut g2 = store.wal().begin(c2).unwrap();
        g2.append(&header, &pad_body).unwrap();
        let _ = g2.finish();
        assert_eq!(store.wal().insert_position().get() % 4096, 4048);

        store.checkpoint().await.unwrap();
        assert_eq!(store.automatic_checkpoints(), 0);
        let pos_after_checkpoint = store.wal().insert_position();

        // Zero writes happen from here on: the log stays completely still.
        e.sleep(Duration::from_secs(10)).await;
        assert_eq!(
            store.automatic_checkpoints(),
            0,
            "checkpointer took an automatic checkpoint while the log stayed still \
             (insert_position moved from {pos_after_checkpoint:?} to {:?})",
            store.wal().insert_position()
        );
        store.close().await.unwrap();
    });
}

/// Question 7 (`P1-A26` item 3): An idle database has no timer, so the
/// simulator still reports `SimError::Deadlock` instead of hitting its step
/// limit, even if an earlier spare-segment preallocation saw a full disk.
#[test]
fn idle_after_disk_full_stops_polling_and_reports_deadlock() {
    use columnite_sys::sim::SimError;
    let env = SimEnv::new(
        11,
        SimConfig {
            max_steps: 2_000,
            ..SimConfig::default()
        },
    );
    let c = Config {
        geometry: Geometry::new(512 << 10).unwrap(),
        log_buffer: 64 << 10,
        apply: test_apply,
        check: |_| None,
        checkpoints: Checkpoints::DEFAULT,
        free_trees: true,
        ..config()
    };
    let (e, cfg) = (env.clone(), c.clone());
    let store = env
        .block_on(async move {
            create(e.clone(), cfg.geometry, &cfg.budget).await.unwrap();
            // Cap disk right after segment 1 exists so spare segment 2 fails
            // with `NoSpace` (`wal.is_full() == true`), while segment 1 itself
            // still has > 208 KiB of headroom (`is_space_short() == false`).
            let cap = e.sim_disk().used() + (64 << 10);
            e.sim_disk().set_faults(DiskFaults {
                capacity: Some(cap),
                ..DiskFaults::default()
            });
            let store = Store::open(e.clone(), cfg).await.unwrap();
            let header = columnite_wal::record::RecordHeader {
                rm: 9,
                kind: 1,
                group_end: false,
                page_images: false,
                space: 0,
                txn: None,
            };
            let body = raw_page_body(1, 3, 1, None, &[]);
            let len = header.record_len(body.len()).unwrap();
            let credit = store.wal().credit(len).await.unwrap();
            let mut group = store.wal().begin(credit).unwrap();
            group.append(&header, &body).unwrap();
            let end = group.finish().end();
            store.wal().wait_durable(end).await.unwrap();
            e.sleep(std::time::Duration::from_millis(50)).await;
            assert!(store.wal().is_full());
            assert!(!store.wal().is_space_short());
            // Operator frees disk space; database then sits idle and a task deadlocks.
            e.sim_disk().set_faults(DiskFaults::default());
            store
        })
        .unwrap();

    let outcome = env.block_on(std::future::pending::<()>());
    drop(store);
    assert_eq!(
        outcome,
        Err(SimError::Deadlock),
        "idle database polled into StepLimit instead of Deadlock"
    );
}

/// Question 7 & brief idea 5: Fill the log under a tight disk capacity without
/// taking any checkpoint by hand; automatic space-short checkpoints must free
/// old segments so writes continue succeeding.
#[test]
fn full_disk_frees_old_segments_automatically_and_writes_continue() {
    run(|e| async move {
        let c = Config {
            log_buffer: 64 << 10,
            apply: test_apply,
            check: |_| None,
            checkpoints: Checkpoints {
                // Turn off periodic/idle triggers so ONLY `is_space_short` can
                // free space automatically.
                wal_bytes: 0,
                interval: std::time::Duration::ZERO,
                idle: std::time::Duration::ZERO,
                enabled: true,
            },
            ..config()
        };
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        // Allow ~6 segments of 128 KiB plus main.db and manifests, then write
        // > 1.5 MiB of WAL (> 12 segments) with zero manual checkpoints.
        e.sim_disk().set_faults(DiskFaults {
            capacity: Some(950 << 10),
            ..DiskFaults::default()
        });
        let store = Store::open(e.clone(), c).await.unwrap();
        allocate(&store).await.unwrap();

        let permit = store.pool().permit(1).await.unwrap();
        let pin = permit
            .page(columnite_base::id::PageId::new(1))
            .await
            .unwrap();
        for i in 1u64..=220 {
            let bytes = change_len(8).unwrap();
            let mut attempts = 0;
            let credit = loop {
                match store.pool().credit(bytes, 1).await {
                    Ok(credit) => break credit,
                    Err(PoolError::Log(WalError::DiskFull)) => {
                        attempts += 1;
                        assert!(attempts < 60, "writes stayed blocked on full disk at {i}");
                        e.sleep(std::time::Duration::from_millis(50)).await;
                    }
                    Err(other) => panic!("unexpected credit error: {other}"),
                }
            };
            let done = store
                .pool()
                .with_write(&[&pin], credit, |w| {
                    w.change(0, 9, 2, &i.to_le_bytes());
                    Ok::<_, ()>(())
                })
                .unwrap()
                .unwrap();
            store.wal().wait_durable(done.1.unwrap()).await.unwrap();
        }
        assert!(
            store.automatic_checkpoints() >= 2,
            "expected automatic space-short checkpoints, got {}",
            store.automatic_checkpoints()
        );
        let val = pin.read(|p| p.u64_at(32)).unwrap();
        assert_eq!(val, 220);
        drop((pin, permit));
        store.close().await.unwrap();
    });
}

/// Question 1, 2, 3 & brief ideas 1-2: A fixed multi-page workload interrupted
/// by a crash (with torn writes) and by a kill after EVERY single I/O of a
/// segment-removing checkpoint, comparing every page against the model.
#[test]
#[expect(clippy::too_many_lines, reason = "the reviewer's test, kept whole")]
fn checkpoint_survives_crash_and_kill_at_every_single_io() {
    let base_cfg = Config {
        log_buffer: 128 << 10,
        max_frames: 16,
        apply: test_apply,
        check: |_| None,
        checkpoints: Checkpoints::OFF,
        free_trees: true,
        ..config()
    };

    // Measure exact I/O count of the second checkpoint (which flushes dirty
    // pages, appends checkpoint record, updates manifest, and removes old WAL
    // segments).
    let probe_ios = {
        let env = SimEnv::new(42, SimConfig::default());
        let (e, c) = (env.clone(), base_cfg.clone());
        env.block_on(async move {
            create(e.clone(), c.geometry, &c.budget).await.unwrap();
            let store = Store::open(e.clone(), c).await.unwrap();
            for _ in 0..5 {
                allocate(&store).await.unwrap();
            }
            // Push the log into segment 2 and checkpoint once so `keep` advances
            // on the next checkpoint. Page 5 is touched only before checkpoint 1.
            let permit = store.pool().permit(5).await.unwrap();
            let mut pins = Vec::new();
            for id in 1..=5 {
                pins.push(
                    permit
                        .page(columnite_base::id::PageId::new(id))
                        .await
                        .unwrap(),
                );
            }
            for step in 1u64..=12 {
                let refs: Vec<_> = pins.iter().collect();
                let credit = store
                    .pool()
                    .credit(5 * change_len(8).unwrap(), 5)
                    .await
                    .unwrap();
                let ((), end) = store
                    .pool()
                    .with_write(&refs, credit, |w| {
                        for idx in 0..5 {
                            w.change(idx, 9, 2, &(step * 100 + idx as u64).to_le_bytes());
                        }
                        Ok::<_, ()>(())
                    })
                    .unwrap()
                    .unwrap();
                store.wal().wait_durable(end.unwrap()).await.unwrap();
            }
            store.checkpoint().await.unwrap();
            for step in 13u64..=20 {
                let refs: Vec<_> = pins[..4].iter().collect();
                let credit = store
                    .pool()
                    .credit(4 * change_len(8).unwrap(), 4)
                    .await
                    .unwrap();
                let ((), end) = store
                    .pool()
                    .with_write(&refs, credit, |w| {
                        for idx in 0..4 {
                            w.change(idx, 9, 2, &(step * 100 + idx as u64).to_le_bytes());
                        }
                        Ok::<_, ()>(())
                    })
                    .unwrap()
                    .unwrap();
                store.wal().wait_durable(end.unwrap()).await.unwrap();
            }
            drop((pins, permit));
            let before = e.sim_disk().io_count();
            store.checkpoint().await.unwrap();
            let after = e.sim_disk().io_count();
            store.close().await.unwrap();
            after - before
        })
        .unwrap()
    };
    assert!(
        probe_ios >= 5,
        "expected multi-I/O checkpoint, got {probe_ios}"
    );

    for kill_mode in [false, true] {
        for cut in 1..=probe_ios + 1 {
            let env = SimEnv::new(1000 + cut, SimConfig::default());
            let (e, c) = (env.clone(), base_cfg.clone());
            env.block_on(async move {
                create(e.clone(), c.geometry, &c.budget).await.unwrap();
                let store = Store::open(e.clone(), c).await.unwrap();
                for _ in 0..5 {
                    allocate(&store).await.unwrap();
                }
                let permit = store.pool().permit(5).await.unwrap();
                let mut pins = Vec::new();
                for id in 1..=5 {
                    pins.push(
                        permit
                            .page(columnite_base::id::PageId::new(id))
                            .await
                            .unwrap(),
                    );
                }
                for step in 1u64..=12 {
                    let refs: Vec<_> = pins.iter().collect();
                    let credit = store
                        .pool()
                        .credit(5 * change_len(8).unwrap(), 5)
                        .await
                        .unwrap();
                    let ((), end) = store
                        .pool()
                        .with_write(&refs, credit, |w| {
                            for idx in 0..5 {
                                w.change(idx, 9, 2, &(step * 100 + idx as u64).to_le_bytes());
                            }
                            Ok::<_, ()>(())
                        })
                        .unwrap()
                        .unwrap();
                    store.wal().wait_durable(end.unwrap()).await.unwrap();
                }
                store.checkpoint().await.unwrap();
                for step in 13u64..=20 {
                    let refs: Vec<_> = pins[..4].iter().collect();
                    let credit = store
                        .pool()
                        .credit(4 * change_len(8).unwrap(), 4)
                        .await
                        .unwrap();
                    let ((), end) = store
                        .pool()
                        .with_write(&refs, credit, |w| {
                            for idx in 0..4 {
                                w.change(idx, 9, 2, &(step * 100 + idx as u64).to_le_bytes());
                            }
                            Ok::<_, ()>(())
                        })
                        .unwrap()
                        .unwrap();
                    store.wal().wait_durable(end.unwrap()).await.unwrap();
                }
                drop((pins, permit));
                e.sim_disk().set_faults(DiskFaults {
                    crash_after_io: Some(e.sim_disk().io_count() + cut),
                    torn_ppm: 1_000_000,
                    ..DiskFaults::default()
                });
                let _ = store.checkpoint().await;
            })
            .unwrap();

            if kill_mode {
                env.kill();
            } else {
                env.crash();
            }
            env.sim_disk().set_faults(DiskFaults::default());

            let (e, c) = (env.clone(), base_cfg.clone());
            env.block_on(async move {
                let store = Store::open(e.clone(), c).await.unwrap();
                let permit = store.pool().permit(1).await.unwrap();
                for idx in 0u64..5 {
                    let pin = permit
                        .page(columnite_base::id::PageId::new(idx + 1))
                        .await
                        .unwrap();
                    let got = pin.read(|p| p.u64_at(32)).unwrap();
                    let expected = if idx < 4 {
                        20 * 100 + idx
                    } else {
                        12 * 100 + 4
                    };
                    assert_eq!(
                        got, expected,
                        "mismatch after kill={kill_mode} at checkpoint I/O {cut}"
                    );
                }
                // Page 5 was untouched since checkpoint 1 (`page_lsn <= anchor.redo < opening.end()`).
                // Modify page 5 and tear its write to ensure `Store::open` set
                // `image_from` to `anchor.redo` rather than `opening.end()`.
                let pin = permit
                    .page(columnite_base::id::PageId::new(5))
                    .await
                    .unwrap();
                let credit = store
                    .pool()
                    .credit(change_len(8).unwrap(), 1)
                    .await
                    .unwrap();
                let ((), end) = store
                    .pool()
                    .with_write(&[&pin], credit, |w| {
                        w.change(0, 9, 2, &9999u64.to_le_bytes());
                        Ok::<_, ()>(())
                    })
                    .unwrap()
                    .unwrap();
                store.wal().wait_durable(end.unwrap()).await.unwrap();
                drop((pin, permit));
                e.sim_disk().set_faults(DiskFaults {
                    crash_after_io: Some(e.sim_disk().io_count() + 2),
                    torn_ppm: 1_000_000,
                    ..DiskFaults::default()
                });
                let _ = store
                    .pool()
                    .flush_before(store.wal().insert_position())
                    .await;
            })
            .unwrap();
            env.crash();
            env.sim_disk().set_faults(DiskFaults::default());

            let (e, c) = (env.clone(), base_cfg.clone());
            env.block_on(async move {
                let store = Store::open(e, c).await.unwrap();
                let permit = store.pool().permit(1).await.unwrap();
                let pin = permit
                    .page(columnite_base::id::PageId::new(5))
                    .await
                    .unwrap();
                assert_eq!(pin.read(|p| p.u64_at(32)).unwrap(), 9999);
                drop((pin, permit));
                store.close().await.unwrap();
            })
            .unwrap();
        }
    }
}

/// Makes a change of a transaction on page 1.
async fn change_in(store: &Store<SimEnv>, txn: &Open, val: u64) -> Result<Lsn, PoolError> {
    change_cell(store, txn, 0, val).await
}

/// A transaction with its log space.
type Open = (Txn, UndoSpace<SimEnv>);

/// Changes one of the cells of page 1.
async fn change_cell(
    store: &Store<SimEnv>,
    (txn, space): &Open,
    cell: u64,
    val: u64,
) -> Result<Lsn, PoolError> {
    let pool = store.pool();
    let permit = pool.permit(1).await.unwrap();
    let pin = permit.page(PageId::new(1)).await.unwrap();
    let len = change_len(24).unwrap();
    let credit = pool.credit_in(space, len + TXN_LEN, 1, run_need(item_len(len)));
    let credit = credit.await?;
    let done = pool.with_transaction(&[&pin], credit, |w| {
        let old = w.page(0).u64_at(32 + 8 * usize::try_from(cell).unwrap());
        let body = [cell, val, old].map(u64::to_le_bytes).concat();
        let change = Change {
            rm: 3,
            kind: 2,
            body: &body,
        };
        Ok::<_, ()>(w.change_in(0, change, txn.forward().unwrap()))
    });
    let (record, placed) = done.unwrap().unwrap();
    let placed = placed.unwrap();
    txn.logged(placed.start(), placed.start_of(record));
    Ok(placed.start())
}

fn begin(store: &Store<SimEnv>) -> Open {
    (store.transactions().begin(), store.wal().undo_space(None))
}

/// Reverses the last change of a transaction, of the first cell and from 0,
/// whose `prev` was this.
async fn undo_in(store: &Store<SimEnv>, txn: &Open, prev: Lsn) {
    undo_cell(store, txn, prev, 0, 0).await;
}

/// Gives a cell its old value back.
async fn undo_cell(store: &Store<SimEnv>, (txn, space): &Open, prev: Lsn, cell: u64, old: u64) {
    let pool = store.pool();
    let permit = pool.permit(1).await.unwrap();
    let pin = permit.page(PageId::new(1)).await.unwrap();
    let credit = pool
        .credit_undo(space, item_len(change_len(24).unwrap()))
        .await;
    let done = pool.with_transaction(&[&pin], credit.unwrap(), |w| {
        let change = Change {
            rm: 3,
            kind: 2,
            body: &[cell, old].map(u64::to_le_bytes).concat(),
        };
        w.change_in(0, change, txn.compensation(prev).unwrap());
        Ok::<_, ()>(())
    });
    done.unwrap().unwrap();
    txn.compensated(prev);
}

async fn commit(store: &Store<SimEnv>, (txn, space): Open) -> Ts {
    let credit = space.commit(COMMIT_LEN).await.unwrap();
    let done = txn.commit(store.wal(), Some(credit)).unwrap();
    drop(space);
    store.wal().wait_durable(done.end).await.unwrap();
    done.ts.unwrap()
}

fn transaction_config() -> Config {
    Config {
        max_frames: 20,
        apply: cell_apply,
        undo: |change| {
            let (cell, old) = (change.body.get(..8)?, change.body.get(16..24)?);
            Some((2, [cell, old].concat()))
        },
        ..config()
    }
}

/// Commits are in the log that the next opening reads, and the counter goes
/// on above them.
#[test]
fn an_opening_reads_past_commits() {
    let env = SimEnv::new(1, SimConfig::default());
    let e = env.clone();
    let before = env.block_on(async move {
        let c = transaction_config();
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        let store = Store::open(e, c).await.unwrap();
        allocate(&store).await.unwrap();
        let mut last = Ts::ZERO;
        for n in 1..=3 {
            let txn = begin(&store);
            change_in(&store, &txn, n).await.unwrap();
            last = commit(&store, txn).await;
        }
        last
    });
    env.crash();
    let e = env.clone();
    env.block_on(async move {
        let store = Store::open(e, transaction_config()).await.unwrap();
        assert_eq!(store.transactions().last(), before.unwrap());
        assert_eq!(read_cell(&store, 1).await.unwrap(), Some(3));
        store.close().await.unwrap();
    })
    .unwrap();
}

/// The log from the first change of an open transaction on is kept, however
/// many checkpoints follow, and no longer than that.
#[test]
fn a_checkpoint_keeps_the_log_of_open_transactions() {
    /// Others commit, with enough page images to fill some segments. Then
    /// the store is closed.
    async fn others(e: &SimEnv, store: Store<SimEnv>) -> (Anchor, bool) {
        for n in 0..24 {
            let txn = begin(&store);
            change_in(&store, &txn, n).await.unwrap();
            commit(&store, txn).await;
            store.checkpoint().await.unwrap();
        }
        store.close().await.unwrap();
        let geometry = transaction_config().geometry;
        let manifests = Manifests::open(e.clone(), geometry).await.unwrap();
        let files = e.disk().list(segment::DIRECTORY).await.unwrap();
        let first = files.contains(&segment::file_name(1));
        (manifests.anchor(), first)
    }
    for ends in [false, true] {
        run(move |e| async move {
            let c = transaction_config();
            create(e.clone(), c.geometry, &c.budget).await.unwrap();
            let store = Store::open(e.clone(), c).await.unwrap();
            allocate(&store).await.unwrap();
            let old = begin(&store);
            let first = change_in(&store, &old, 1).await.unwrap();
            if ends {
                commit(&store, old).await;
            }
            let (anchor, kept) = others(&e, store).await;
            assert!(anchor.redo > first);
            let undo_from = if ends { anchor.redo } else { first };
            assert_eq!((anchor.undo_from, kept), (undo_from, !ends));
        });
    }
}

/// The counter in a checkpoint is that of its record's place, not that of
/// its beginning: the next opening would find it too low.
#[test]
fn transactions_go_on_during_a_checkpoint() {
    let mut during = 0;
    for seed in 0..20 {
        let env = SimEnv::new(seed, SimConfig::default());
        let e = env.clone();
        let drawn = env.block_on(async move {
            let c = transaction_config();
            create(e.clone(), c.geometry, &c.budget).await.unwrap();
            let store = Rc::new(Store::open(e.clone(), c).await.unwrap());
            allocate(&store).await.unwrap();
            let other = Rc::clone(&store);
            let task = e.spawn(async move {
                for n in 0..10 {
                    let txn = begin(&other);
                    change_in(&other, &txn, n).await.unwrap();
                    commit(&other, txn).await;
                }
            });
            let before = store.transactions().last();
            store.checkpoint().await.unwrap();
            let after = store.transactions().last();
            task.await;
            after.get() - before.get()
        });
        during += drawn.unwrap();
        env.crash();
        let e = env.clone();
        env.block_on(async move {
            let store = Store::open(e, transaction_config()).await.unwrap();
            assert_eq!(store.transactions().last(), Ts::new(20));
            store.close().await.unwrap();
        })
        .unwrap();
    }
    assert!(during > 20, "{during}");
}

/// An open transaction holds the log of a full disk. Checkpoints that would
/// free nothing are not taken again and again; it can commit, or undo all it
/// has done, and then the others go on.
#[test]
fn a_transaction_ends_on_a_full_disk() {
    for commits in [false, true] {
        run(move |e| async move {
            let c = Config {
                log_buffer: 64 << 10,
                checkpoints: Checkpoints {
                    wal_bytes: 0,
                    interval: std::time::Duration::ZERO,
                    idle: std::time::Duration::ZERO,
                    enabled: true,
                },
                ..transaction_config()
            };
            create(e.clone(), c.geometry, &c.budget).await.unwrap();
            e.sim_disk().set_faults(DiskFaults {
                capacity: Some(1500 << 10),
                ..DiskFaults::default()
            });
            let store = Store::open(e.clone(), c).await.unwrap();
            allocate(&store).await.unwrap();
            let old = begin(&store);
            // The start of each change is the `prev` of the next one.
            let mut prevs = vec![Lsn::ZERO];
            let error = loop {
                match change_in(&store, &old, 7).await {
                    Ok(_) => prevs.push(old.0.undo_position()),
                    Err(e) => break e,
                }
            };
            prevs.pop();
            assert_eq!(error, PoolError::Log(WalError::DiskFull));
            assert!(prevs.len() > 10, "{}", prevs.len());
            let other = begin(&store);
            let refused = change_in(&store, &other, 9).await;
            assert_eq!(refused, Err(PoolError::Log(WalError::DiskFull)));
            let before = store.automatic_checkpoints();
            e.sleep(std::time::Duration::from_secs(60)).await;
            let taken = store.automatic_checkpoints() - before;
            assert!(taken <= 2, "{taken} checkpoints for nothing");
            // Those that are asked for do not take what undo needs.
            for _ in 0..50 {
                let _ = store.checkpoint().await;
            }
            if commits {
                commit(&store, old).await;
            } else {
                while let Some(prev) = prevs.pop() {
                    undo_in(&store, &old, prev).await;
                }
                assert_eq!(old.1.reserved(), 0);
                old.0.end();
                drop(old.1);
            }
            let mut attempts = 0;
            while let Err(error) = change_in(&store, &other, 9).await {
                assert_eq!(error, PoolError::Log(WalError::DiskFull));
                attempts += 1;
                assert!(attempts < 60, "the disk stays full");
                e.sleep(std::time::Duration::from_millis(50)).await;
            }
            commit(&store, other).await;
            store.close().await.unwrap();
        });
    }
}

/// Checkpoints that free nothing must leave the reserve alone. Else, when the
/// transaction that holds the oldest log ends, none could free space any
/// more, and the others would wait for the next one, which may stay open.
#[test]
fn the_reserve_outlasts_checkpoints_that_free_nothing() {
    run(|e| async move {
        let c = Config {
            log_buffer: 64 << 10,
            ..transaction_config()
        };
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        e.sim_disk().set_faults(DiskFaults {
            capacity: Some(1500 << 10),
            ..DiskFaults::default()
        });
        let store = Store::open(e.clone(), c).await.unwrap();
        allocate(&store).await.unwrap();
        let full = Err(PoolError::Log(WalError::DiskFull));
        let first = begin(&store);
        change_in(&store, &first, 1).await.unwrap();
        // Others fill the log. One of them, halfway, stays open too.
        let (mut second, mut n) = (None, 0);
        loop {
            store.checkpoint().await.unwrap();
            let txn = begin(&store);
            match change_in(&store, &txn, 5).await {
                Ok(at) if second.is_none() && at.get() > 400 << 10 => second = Some(txn),
                Ok(_) => {
                    commit(&store, txn).await;
                }
                refused => {
                    assert_eq!(refused, full);
                    break;
                }
            }
            n += 1;
            assert!(n < 1000, "the disk is never full");
        }
        let second = second.unwrap();
        let mut refused = 0;
        for _ in 0..60 {
            refused += u32::from(store.checkpoint().await.is_err());
        }
        // Before that some 90 KB beside the reserve are used up, 4 KiB at a
        // time, and the last 32 KiB of a segment, which count for nothing.
        assert!(refused >= 30, "{refused}");
        undo_in(&store, &first, Lsn::ZERO).await;
        first.0.end();
        drop(first.1);
        let third = begin(&store);
        let mut attempts = 0;
        while let Err(error) = change_in(&store, &third, 9).await {
            assert_eq!(error, PoolError::Log(WalError::DiskFull));
            attempts += 1;
            assert!(attempts < 60, "the disk stays full");
            e.sleep(std::time::Duration::from_millis(50)).await;
        }
        commit(&store, third).await;
        commit(&store, second).await;
        store.close().await.unwrap();
    });
}

async fn cells(store: &Store<SimEnv>) -> Result<[u64; 4], PoolError> {
    let permit = store.pool().permit(1).await?;
    let pin = permit.page(PageId::new(1)).await?;
    let cells =
        |page: columnite_buffer::access::Page<'_>| [32, 40, 48, 56].map(|at| page.u64_at(at));
    pin.read(cells)
}

/// Of each change of a transaction its `prev` and the old value.
type Steps = Vec<(Lsn, u64)>;

/// Four transactions at a time change a cell each, commit, go back to
/// savepoints and to their start, with checkpoints between. Then the process
/// or the machine dies, and up to four openings die too, at any I/O. In the
/// end the cells have what was committed.
#[test]
fn an_opening_undoes_what_was_not_committed() {
    let (mut undone, mut cut) = (0, 0);
    for seed in 0..150_u64 {
        let env = SimEnv::new(seed, SimConfig::default());
        let e = env.clone();
        let (expected, open) = env
            .block_on(async move {
                let c = transaction_config();
                create(e.clone(), c.geometry, &c.budget).await.unwrap();
                let store = Store::open(e.clone(), c).await.unwrap();
                allocate(&store).await.unwrap();
                let mut committed = [0; 4];
                let mut open: [Option<(Open, Steps)>; 4] = [const { None }; 4];
                for n in 1..60 {
                    let what = e.next_u64();
                    let cell = usize::try_from(what % 4).unwrap();
                    let now = cells(&store).await.unwrap();
                    match what >> 8 & 15 {
                        0..=7 => {
                            let (txn, steps) =
                                open[cell].get_or_insert_with(|| (begin(&store), Vec::new()));
                            steps.push((txn.0.undo_position(), now[cell]));
                            change_cell(&store, txn, cell as u64, n).await.unwrap();
                        }
                        8..=11 => {
                            let Some((txn, steps)) = &mut open[cell] else {
                                continue;
                            };
                            for _ in 0..=what >> 16 & 1 {
                                let Some((prev, old)) = steps.pop() else {
                                    break;
                                };
                                undo_cell(&store, txn, prev, cell as u64, old).await;
                            }
                        }
                        12 | 13 => match open[cell].take() {
                            Some((txn, steps)) if !steps.is_empty() => {
                                commit(&store, txn).await;
                                committed[cell] = now[cell];
                            }
                            other => open[cell] = other,
                        },
                        _ => store.checkpoint().await.unwrap(),
                    }
                }
                store
                    .wal()
                    .wait_durable(store.wal().last_group_end())
                    .await
                    .unwrap();
                let left = open.iter().flatten().filter(|(_, steps)| !steps.is_empty());
                (committed, left.count())
            })
            .unwrap();
        undone += open;
        for round in 0..=seed % 5 {
            if (seed + round) % 2 == 0 {
                env.crash();
            } else {
                env.kill();
            }
            let e = env.clone();
            let last = round == seed % 5;
            let crash = (!last).then(|| e.sim_disk().io_count() + 1 + e.next_u64() % 60);
            e.sim_disk().set_faults(DiskFaults {
                crash_after_io: crash,
                ..DiskFaults::default()
            });
            let found = env.block_on(async move {
                let c = transaction_config();
                let store = match Store::open(e, c.clone()).await {
                    Ok(store) => store,
                    Err(error) => {
                        assert!(!last, "{error}");
                        assert_eq!(c.budget.used(), 0, "all is given back");
                        return None;
                    }
                };
                let redo = Lsn::new(u64::MAX);
                assert_eq!(store.transactions().undo_from(redo), redo);
                assert_eq!(store.wal().undo_from(redo), redo);
                let found = cells(&store).await;
                // The process may also die right after the opening.
                assert!(found.is_ok() || !last, "{found:?}");
                if last {
                    store.close().await.unwrap();
                } else {
                    let _ = store.close().await;
                }
                found.ok()
            });
            match found.unwrap() {
                Some(found) => assert_eq!(found, expected, "seed {seed}, opening {round}"),
                None => cut += 1,
            }
        }
    }
    assert!(undone > 150 && cut > 60, "{undone} undone, {cut} cut off");
}

/// The disk is full with the changes of a transaction, and the process dies
/// again and again while it is undone. What undo needs was reserved.
#[test]
fn undo_after_a_crash_needs_no_new_space() {
    let env = SimEnv::new(5, SimConfig::default());
    let config = || Config {
        log_buffer: 64 << 10,
        ..transaction_config()
    };
    let e = env.clone();
    env.block_on(async move {
        let c = config();
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        e.sim_disk().set_faults(DiskFaults {
            capacity: Some(1500 << 10),
            ..DiskFaults::default()
        });
        let store = Store::open(e.clone(), c).await.unwrap();
        allocate(&store).await.unwrap();
        let txn = begin(&store);
        change_in(&store, &txn, 8).await.unwrap();
        commit(&store, txn).await;
        let txn = begin(&store);
        while change_in(&store, &txn, 7).await.is_ok() {}
        // Those that free nothing were not allowed to take from the reserve.
        for _ in 0..50 {
            let _ = store.checkpoint().await;
        }
        store
            .wal()
            .wait_durable(store.wal().last_group_end())
            .await
            .unwrap();
    })
    .unwrap();
    let mut cut = 0;
    for round in 0..=25 {
        if round % 2 == 0 {
            env.crash();
        } else {
            env.kill();
        }
        let e = env.clone();
        let last = round == 25;
        // An opening takes about forty operations.
        let crash = (!last).then(|| e.sim_disk().io_count() + 12 + round);
        e.sim_disk().set_faults(DiskFaults {
            capacity: Some(1500 << 10),
            crash_after_io: crash,
            ..DiskFaults::default()
        });
        cut += env
            .block_on(async move {
                let store = match Store::open(e.clone(), config()).await {
                    Ok(store) => store,
                    Err(error) => {
                        assert!(!last && error.sqlstate() != SqlState::DISK_FULL, "{error}");
                        return 1;
                    }
                };
                assert_eq!(read_cell(&store, 1).await.unwrap(), Some(8));
                if last {
                    store.close().await.unwrap();
                } else {
                    let _ = store.close().await;
                }
                0
            })
            .unwrap();
    }
    assert!(cut == 25, "{cut} openings were cut off");
}

/// A record that cannot be reversed is told with its position. Everything is
/// closed, and nothing is lost: a server that can, opens the database.
#[test]
fn undo_that_fails_closes_everything() {
    run(|e| async move {
        let c = transaction_config();
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        let store = Store::open(e.clone(), c).await.unwrap();
        allocate(&store).await.unwrap();
        let txn = begin(&store);
        change_in(&store, &txn, 7).await.unwrap();
        let at = txn.0.undo_position();
        // Held over the closing, whose checkpoint keeps its log.
        store.close().await.unwrap();
        drop(txn);
        let damaged = StoreError::Pages(PoolError::Redo(at, Some(PageId::new(1))));
        let rules: [columnite_buffer::change::Undo; 3] = [
            |_| None,
            // It does not fit to the page, and is longer than a record.
            |_| Some((9, vec![])),
            |_| Some((2, vec![0; 40_000])),
        ];
        for undo in rules {
            let c = Config {
                undo,
                ..transaction_config()
            };
            let error = Store::open(e.clone(), c.clone()).await.err().unwrap();
            assert_eq!(error, damaged);
            assert_eq!(c.budget.used(), 0);
        }
        let store = Store::open(e.clone(), transaction_config()).await.unwrap();
        assert_eq!(read_cell(&store, 1).await.unwrap(), Some(0));
        store.close().await.unwrap();
    });
}

/// The records of undo are growth of the log: the closing takes a checkpoint
/// after them, or every later opening would read all of it again.
#[test]
fn a_checkpoint_follows_undo() {
    let env = SimEnv::new(1, SimConfig::default());
    let e = env.clone();
    env.block_on(async move {
        let c = transaction_config();
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        let store = Store::open(e, c).await.unwrap();
        allocate(&store).await.unwrap();
        let txn = begin(&store);
        let end = change_in(&store, &txn, 7).await.unwrap();
        store.checkpoint().await.unwrap();
        assert!(store.wal().durable() > end);
    })
    .unwrap();
    env.crash();
    let e = env.clone();
    env.block_on(async move {
        let geometry = transaction_config().geometry;
        let open = |e: SimEnv| async move { Manifests::open(e, geometry).await.unwrap().anchor() };
        let before = open(e.clone()).await;
        assert!(before.undo_from < before.redo);
        for undone in [true, false] {
            let from = open(e.clone()).await;
            let store = Store::open(e.clone(), transaction_config()).await.unwrap();
            store.close().await.unwrap();
            let after = open(e.clone()).await;
            assert_eq!(after.redo > from.redo, undone, "and none without growth");
            assert_eq!(after.undo_from, after.redo);
        }
    })
    .unwrap();
}

/// What undo needs is reserved until it has ended (P2-A13).
#[test]
fn undo_keeps_its_memory() {
    thread_local! {
        static BUDGET: RefCell<Option<MemoryBudget>> = const { RefCell::new(None) };
        /// What was used when a change was read that has to be reversed.
        static USED: Cell<usize> = const { Cell::new(0) };
    }
    let env = SimEnv::new(1, SimConfig::default());
    let e = env.clone();
    env.block_on(async move {
        let c = transaction_config();
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        let store = Store::open(e, c).await.unwrap();
        allocate(&store).await.unwrap();
        let open = begin(&store);
        change_cell(&store, &open, 0, 1).await.unwrap();
        let wal = store.wal();
        wal.wait_durable(wal.last_group_end()).await.unwrap();
        std::mem::forget((open, store));
    })
    .unwrap();
    env.crash();
    let e = env.clone();
    env.block_on(async move {
        let mut c = transaction_config();
        c.undo = |change| {
            BUDGET.with_borrow(|budget| USED.set(budget.as_ref().map_or(0, MemoryBudget::used)));
            (transaction_config().undo)(change)
        };
        BUDGET.set(Some(c.budget.clone()));
        let store = Store::open(e, c.clone()).await.unwrap();
        assert_eq!(store.undone_runs(), 1);
        let needed = undo::BUFFERS + analysis::UNFINISHED;
        let (then, now) = (USED.get(), c.budget.used());
        assert!(then >= now + needed, "{then} {now} {needed}");
        store.close().await.unwrap();
    })
    .unwrap();
}

/// Question 11: the log has a compensation whose `prev` leads into the body
/// of another record, where something lies that has the checksum of a record
/// at this place and whose own `prev` is itself. No scan has seen it. The
/// opening has to refuse it, not to undo it for ever.
#[test]
fn review_b1_undo_must_go_backwards() {
    use columnite_wal::record::{RecordHeader, Seed, TxnFields, stamp};

    let env = SimEnv::new(1, SimConfig::default());
    let c = || Config {
        checkpoints: Checkpoints::OFF,
        ..transaction_config()
    };
    let e = env.clone();
    env.block_on(async move {
        create(e.clone(), c().geometry, &c().budget).await.unwrap();
        let store = Store::open(e, c()).await.unwrap();
        allocate(&store).await.unwrap();
        let txn = begin(&store);
        change_in(&store, &txn, 1).await.unwrap();

        // A change without a transaction, with the false record in its body.
        let fields = txn.0.forward().unwrap();
        let pool = store.pool();
        let permit = pool.permit(1).await.unwrap();
        let pin = permit.page(PageId::new(1)).await.unwrap();
        let credit = pool.credit(1024, 1).await.unwrap();
        let start = store.wal().insert_position();
        // Header and page prefix, then cell, new and old value.
        let at = Lsn::new(start.get() + 24 + 16 + 24);
        let header = RecordHeader {
            rm: 3,
            kind: 2,
            group_end: true,
            page_images: false,
            space: 0,
            txn: Some(TxnFields { prev: at, ..fields }),
        };
        let change = [0_u64, 1, 0].map(u64::to_le_bytes).concat();
        let mut record = Vec::new();
        let body = raw_page_body(1, 3, 0, None, &change);
        header.append_to(&body, &mut record).unwrap();
        stamp(Seed::new(&store.log()), &mut record, at, 0, at);
        let body = [[5_u64, 0, 0].map(u64::to_le_bytes).concat(), record].concat();
        let done = pool.with_write(&[&pin], credit, |w| {
            w.change(0, 3, 2, &body);
            Ok::<_, ()>(())
        });
        done.unwrap().unwrap();
        drop((pin, permit));

        let second = change_in(&store, &txn, 2).await.unwrap();
        assert!(second > at);
        change_in(&store, &txn, 3).await.unwrap();
        undo_cell(&store, &txn, second, 0, 2).await;
        undo_cell(&store, &txn, at, 0, 1).await;
        let end = store.wal().last_group_end();
        store.wal().wait_durable(end).await.unwrap();
    })
    .unwrap();
    env.crash();
    // An opening of this log needs some 100.
    let limit = 20_000;
    env.sim_disk().set_faults(DiskFaults {
        crash_after_io: Some(env.sim_disk().io_count() + limit),
        ..DiskFaults::default()
    });
    let e = env.clone();
    let error = env.block_on(async move { Store::open(e, c()).await.err().map(|e| e.sqlstate()) });
    assert_eq!(
        error,
        Ok(Some(SqlState::DATA_CORRUPTED)),
        "after {} operations of the disk",
        env.sim_disk().io_count()
    );
}

/// Follow-up review B1F (Q11): the second of two compensations goes back to
/// before the first change of its transaction, not to 0. The number of changes
/// fits then. The opening has to refuse that, not to panic.
#[test]
fn review_b1f_undo_before_the_first_change() {
    let env = SimEnv::new(1, SimConfig::default());
    let c = || Config {
        checkpoints: Checkpoints::OFF,
        ..transaction_config()
    };
    let e = env.clone();
    env.block_on(async move {
        create(e.clone(), c().geometry, &c().budget).await.unwrap();
        let store = Store::open(e, c()).await.unwrap();
        allocate(&store).await.unwrap();
        let other = begin(&store);
        let before = change_in(&store, &other, 1).await.unwrap();
        commit(&store, other).await;
        let txn = begin(&store);
        change_in(&store, &txn, 2).await.unwrap();
        let second = change_in(&store, &txn, 3).await.unwrap();
        change_in(&store, &txn, 4).await.unwrap();
        undo_cell(&store, &txn, second, 0, 3).await;
        undo_cell(&store, &txn, before, 0, 2).await;
        let end = store.wal().last_group_end();
        store.wal().wait_durable(end).await.unwrap();
    })
    .unwrap();
    env.crash();
    let e = env.clone();
    let error = env.block_on(async move { Store::open(e, c()).await.err().map(|e| e.sqlstate()) });
    assert_eq!(error, Ok(Some(SqlState::DATA_CORRUPTED)));
}
