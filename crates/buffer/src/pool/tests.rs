// SPDX-License-Identifier: AGPL-3.0-only

//! Directed tests. The scenario `pages` of `testing/sim` covers crashes,
//! recovery and concurrent operations.

use std::future::Future;
use std::time::Duration;

use columnite_base::error::{SqlError, SqlState};
use columnite_base::memory::Limit;
use columnite_sys::SysError;
use columnite_sys::sim::{DiskFaults, SimConfig, SimEnv};
use columnite_wal::error::WalError;
use columnite_wal::open::{self, Opening};
use columnite_wal::scan::Anchor;
use columnite_wal::segment::{Geometry, LogId};

use super::*;
use crate::change::item_len;
use crate::change::{TXN_LEN, change_len};
use crate::page::{Owner, PageError, PageType};

const FILE: &str = "main.db";

fn apply(change: Change<'_>, page: &mut PageMut<'_>) -> bool {
    match change.kind {
        1 => page.set_kind(PageType::HotRow, Owner::SYSTEM),
        2 => page.put(32, change.body),
        3 => {}
        _ => return false,
    }
    true
}

fn run<F: Future<Output = ()> + 'static>(seed: u64, f: impl FnOnce(SimEnv) -> F) {
    let env = SimEnv::new(seed, SimConfig::default());
    env.block_on(f(env.clone())).unwrap();
}

async fn start(e: &SimEnv, max_frames: usize, budget: MemoryBudget) -> (Pool<SimEnv>, Wal<SimEnv>) {
    start_at(e, max_frames, budget, 1).await
}

/// A pool whose mapping gives out the IDs from `first` on.
async fn start_at(
    e: &SimEnv,
    max_frames: usize,
    budget: MemoryBudget,
    first: u64,
) -> (Pool<SimEnv>, Wal<SimEnv>) {
    let geometry = Geometry::new(128 << 10).unwrap();
    let log = LogId {
        cluster_id: [3; 16],
        timeline: 1,
        geometry,
    };
    let root = MemoryBudget::root("log", Limit::Unlimited);
    e.disk().create_dir("wal").await.unwrap();
    open::create(e, &log, &root).await.unwrap();
    let anchor = Anchor::new_log(geometry.segment_start(1).unwrap());
    let config = open::Config {
        log,
        buffer_limit: 256 << 10,
        budget: root,
    };
    let mut visit = |_: &Record<'_>| {};
    let opening = Opening::start(e.clone(), config, anchor, anchor.redo, &mut visit);
    let opening = opening.await.unwrap();
    let file = e.disk().create(FILE).await.unwrap();
    let pages = crate::mapping::initial(&PageCodec::new([3; 16]), first);
    let buf = AlignedBuf::from_slice(&pages);
    let written = write_all(e.disk(), &|| Ok(file), &|e| e, PAGE_SIZE as u64, buf).await;
    written.0.unwrap();
    let config = Config {
        file,
        codec: PageCodec::new([3; 16]),
        budget,
        max_frames,
        grow_by: 4 * PAGE_SIZE as u64,
        apply,
        check: |_| None,
    };
    let pool = Pool::start(e, config, anchor.redo, opening.end(), geometry);
    let wal = opening.into_wal();
    pool.attach(wal.clone());
    (pool, wal)
}

fn unlimited() -> MemoryBudget {
    MemoryBudget::root("pool", Limit::Unlimited)
}

const fn page(n: u64) -> (PageId, Slot) {
    (PageId::new(n), Slot::new(n).unwrap())
}

/// Creates page `n` with `n` in its body.
async fn make(pool: &Pool<SimEnv>, n: u64) {
    let permit = pool.permit(1).await.unwrap();
    let pin = permit.create(page(n).0, page(n).1).await.unwrap();
    let credit = pool.credit(2 * change_len(8).unwrap(), 0).await.unwrap();
    pool.with_write(&[&pin], credit, |w| {
        w.init(0, 9, 1, &[]);
        w.change(0, 9, 2, &n.to_le_bytes());
        Ok::<_, ()>(())
    })
    .unwrap()
    .unwrap();
}

async fn value(pool: &Pool<SimEnv>, n: u64) -> Result<u64, PoolError> {
    let permit = pool.permit(1).await?;
    let pin = permit.load(page(n).0, page(n).1).await?;
    pin.read(|p| p.u64_at(32))
}

async fn close(pool: Pool<SimEnv>, wal: Wal<SimEnv>) {
    pool.close().await.unwrap();
    wal.close().await.unwrap();
}

#[test]
fn more_pages_than_frames() {
    run(1, |e| async move {
        let (pool, wal) = start(&e, 3, unlimited()).await;
        for n in 1..=20 {
            make(&pool, n).await;
        }
        for n in 1..=20 {
            assert_eq!(value(&pool, n).await, Ok(n));
        }
        assert_eq!(pool.0.state.borrow().frames.len(), 3);
        close(pool, wal).await;
    });
}

/// A move changes two pages. Undo finds each record by its place, and the
/// credit covers the images and the fields exactly.
#[test]
fn changes_of_a_transaction_are_told_apart() {
    run(1, |e| async move {
        let (pool, wal) = start(&e, 8, unlimited()).await;
        make(&pool, 1).await;
        make(&pool, 2).await;
        pool.begin_checkpoint();
        let permit = pool.permit(2).await.unwrap();
        let one = permit.load(page(1).0, page(1).1).await.unwrap();
        let two = permit.load(page(2).0, page(2).1).await.unwrap();
        let bytes = 2 * (change_len(8).unwrap() + TXN_LEN) + change_len(0).unwrap();
        let credit = pool.credit(bytes, 2).await.unwrap();
        let txn = TxnFields {
            txn: 5,
            prev: Lsn::ZERO,
            compensation: false,
        };
        let start = wal.insert_position();
        let done = pool.with_transaction(&[&one, &two], credit, |w| {
            w.change(0, 3, 3, &[]);
            let mut change = |at, kind, body| w.change_in(at, Change { rm: 3, kind, body }, txn);
            Ok::<_, ()>([change(0, 2, &[7; 8]), change(1, 2, &[8; 8])])
        });
        let (records, placed) = done.unwrap().unwrap();
        let placed = placed.unwrap();
        assert_eq!((records, placed.start()), ([1, 2], start));
        let starts = records.map(|record| placed.start_of(record));
        let image = (change_len(0).unwrap() + IMAGE) as u64;
        assert_eq!(starts[0], Lsn::new(start.get() + image));
        assert!(starts[0] < starts[1] && starts[1] < placed.end());
        for (pin, record) in [(&one, 1), (&two, 2)] {
            assert_eq!(pin.read(|p| p.page_lsn()).unwrap(), placed.end_of(record));
        }
        // Nothing changed, nothing logged.
        let credit = pool.credit(0, 0).await.unwrap();
        let done = pool.with_transaction(&[&one], credit, |_| Ok::<_, ()>(()));
        assert!(done.unwrap().unwrap().1.is_none());
        drop((one, two, permit));
        close(pool, wal).await;
    });
}

/// The records of the mapping come first. Undo finds that of the transaction
/// behind them, and the credit covers all of it exactly.
#[test]
fn a_transaction_with_new_pages() {
    run(1, |e| async move {
        let (pool, wal) = start(&e, 20, unlimited()).await;
        let old = grow(&pool, 1).await.unwrap();
        // All pages that exist need images.
        pool.begin_checkpoint();
        let space = wal.undo_space(None);
        let txn = TxnFields {
            txn: 5,
            prev: Lsn::ZERO,
            compensation: false,
        };
        let len = change_len(8).unwrap();
        for ends in ["dropped", "refused", "done"] {
            let permit = pool.permit(3 + ALLOCATION_PINS).await.unwrap();
            let pin = permit.page(PageId::new(old)).await.unwrap();
            let new = permit.allocate(2).await.unwrap();
            // The pages of those that ended before are free again.
            assert_eq!(new.id(0).get(), old + 1, "{ends}");
            let bytes = 2 * change_len(0).unwrap() + len + TXN_LEN;
            let credit = pool.credit_new_in(&space, bytes, 1, &new, run_need(item_len(len)));
            let credit = credit.await.unwrap();
            let start = wal.insert_position();
            if ends == "dropped" {
                drop((credit, new));
                assert_eq!(wal.insert_position(), start);
                continue;
            }
            let done = pool.with_new_in(&[&pin], new, credit, |w| {
                if ends == "refused" {
                    return Err(ends);
                }
                w.init(1, 9, 1, &[]);
                w.init(2, 9, 1, &[]);
                let change = Change {
                    rm: 9,
                    kind: 2,
                    body: &[7; 8],
                };
                Ok(w.change_in(0, change, txn))
            });
            if ends == "refused" {
                assert!(matches!(done, Ok(Err("refused"))));
                assert_eq!(wal.insert_position(), start);
                continue;
            }
            let (record, placed) = done.unwrap().unwrap();
            let placed = placed.unwrap();
            assert_eq!(placed.start(), start);
            let lsn = pin.read(|page| page.page_lsn()).unwrap();
            assert_eq!(lsn, placed.end_of(record));
            // It is the last one, behind the images, the mapping and the
            // new pages.
            assert_eq!(lsn, placed.end());
            assert!(placed.start_of(record) > start);
        }
        assert_eq!(grow(&pool, 1).await.unwrap(), old + 3);
        drop(space);
        close(pool, wal).await;
    });
}

/// A page that its creator gave up leaves no trace, not even while others
/// look for it.
#[test]
fn a_creation_that_is_given_up() {
    run(1, |e| async move {
        let (pool, wal) = start(&e, 4, unlimited()).await;
        let permit = pool.permit(2).await.unwrap();
        let (id, slot) = page(5);
        let pin = permit.create(id, slot).await.unwrap();
        assert!(permit.try_pin(id).is_none());
        assert!(matches!(permit.load(id, slot).await, Err(PoolError::InUse(i)) if i == id));
        assert!(matches!(
            permit.create(id, slot).await,
            Err(PoolError::InUse(_))
        ));
        let credit = pool.credit(100, 0).await.unwrap();
        let end = wal.insert_position();
        let done = pool.with_write(&[&pin], credit, |_| Err::<(), _>("again"));
        assert_eq!(done, Ok(Err("again")));
        // Nothing to log is no error either.
        let credit = pool.credit(100, 0).await.unwrap();
        let done = pool.with_write(&[&pin], credit, |_| Ok::<_, ()>(7));
        assert_eq!(done, Ok(Ok((7, None))));
        assert_eq!(wal.insert_position(), end);
        drop(pin);
        assert!(permit.try_pin(id).is_none());
        // The file has no such page.
        assert!(permit.load(id, slot).await.is_err());
        drop(permit);
        make(&pool, 5).await;
        assert_eq!(value(&pool, 5).await, Ok(5));
        close(pool, wal).await;
    });
}

#[test]
fn permits_are_given_in_order_and_never_exceed_the_frames() {
    run(1, |e| async move {
        let (pool, wal) = start(&e, 4, unlimited()).await;
        assert_eq!(pool.permit(5).await.err(), Some(PoolError::TooManyPins(5)));
        let first = pool.permit(3).await.unwrap();
        let order = Rc::new(RefCell::new(Vec::new()));
        let mut tasks = Vec::new();
        for pins in [2, 1, 4] {
            let (p, o) = (pool.clone(), Rc::clone(&order));
            tasks.push(e.spawn(async move {
                let permit = p.permit(pins).await.unwrap();
                o.borrow_mut().push(pins);
                drop(permit);
            }));
            e.sleep(Duration::from_millis(1)).await;
        }
        // One would fit, but it is not its turn.
        assert!(order.borrow().is_empty());
        {
            // A request that is given up makes room for the next.
            let mut gone = Box::pin(pool.permit(1));
            let waits = poll_fn(|cx| Poll::Ready(gone.as_mut().poll(cx).is_pending()));
            assert!(waits.await);
        }
        drop(first);
        for task in tasks {
            task.await;
        }
        assert_eq!(*order.borrow(), [2, 1, 4]);
        assert_eq!(pool.0.state.borrow().permitted, 0);
        close(pool, wal).await;
    });
}

/// A permit counts from when it is granted until its last pin is gone, and
/// later ones do not matter.
#[test]
fn permits_pass() {
    run(1, |e| async move {
        let (pool, wal) = start(&e, 8, unlimited()).await;
        make(&pool, 1).await;
        pool.passed(pool.newest_permit()).await.unwrap();
        let old = pool.permit(1).await.unwrap();
        let pin = old.page(PageId::new(1)).await.unwrap();
        let second = pool.permit(1).await.unwrap();
        let mut waits = Box::pin(pool.passed(pool.newest_permit()));
        let mut look = async || poll_fn(|cx| Poll::Ready(waits.as_mut().poll(cx))).await;
        assert!(look().await.is_pending());
        let later = pool.permit(1).await.unwrap();
        // Not in the order in which they were granted.
        drop(second);
        assert!(look().await.is_pending());
        drop(old);
        assert!(look().await.is_pending(), "a pin is left");
        drop(pin);
        assert_eq!(look().await, Poll::Ready(Ok(())));
        // It is woken, also if the pool stops.
        let (p, number) = (pool.clone(), pool.newest_permit());
        let task = e.spawn(async move { p.passed(number).await });
        e.sleep(Duration::from_millis(1)).await;
        drop(later);
        assert_eq!(task.await, Ok(()));
        let held = pool.permit(1).await.unwrap();
        let (p, number) = (pool.clone(), pool.newest_permit());
        let task = e.spawn(async move { p.passed(number).await });
        e.sleep(Duration::from_millis(1)).await;
        pool.stop(PoolError::Closed);
        assert_eq!(task.await, Err(PoolError::Closed));
        drop(held);
        let _ = pool.close().await;
        let _ = wal.close().await;
    });
}

#[test]
fn memory_is_reserved_before_it_is_used() {
    run(1, |e| async move {
        let budget = MemoryBudget::root("pool", Limit::Bytes(CHUNK * PAGE_SIZE));
        let (pool, wal) = start(&e, 1000, budget.clone()).await;
        assert_eq!(budget.used(), 0);
        let error = pool.permit(CHUNK + 1).await.err().unwrap();
        assert!(matches!(error, PoolError::OutOfMemory(_)));
        let all = pool.permit(CHUNK).await.unwrap();
        assert_eq!(budget.used(), CHUNK * PAGE_SIZE);
        drop(all);
        // The budget is at its end: pages have to go.
        for n in 1..=200 {
            make(&pool, n).await;
        }
        assert_eq!(value(&pool, 1).await, Ok(1));
        close(pool, wal).await;
    });
}

/// Many wait for one read. Those who leave do not disturb it.
#[test]
fn a_page_is_read_once() {
    run(1, |e| async move {
        let (pool, wal) = start(&e, 2, unlimited()).await;
        for n in 1..=3 {
            make(&pool, n).await;
        }
        pool.flush_before(pool.begin_checkpoint()).await.unwrap();
        let before = e.sim_disk().io_count();
        let gone = {
            let permit = pool.permit(1).await.unwrap();
            let n = (1..=3).find(|&n| permit.try_pin(page(n).0).is_none());
            let n = n.unwrap();
            let mut gone = Box::pin(permit.load(page(n).0, page(n).1));
            let waits = poll_fn(|cx| Poll::Ready(gone.as_mut().poll(cx).is_pending()));
            assert!(waits.await);
            n
        };
        let tasks: Vec<_> = (0..2)
            .map(|_| {
                let pool = pool.clone();
                e.spawn(async move { value(&pool, gone).await })
            })
            .collect();
        for task in tasks {
            assert_eq!(task.await, Ok(gone));
        }
        assert_eq!(e.sim_disk().io_count() - before, 1);
        close(pool, wal).await;
    });
}

#[test]
fn damaged_pages_are_reported_and_not_kept() {
    run(1, |e| async move {
        let (pool, wal) = start(&e, 1, unlimited()).await;
        make(&pool, 1).await;
        make(&pool, 2).await;
        pool.flush_before(pool.begin_checkpoint()).await.unwrap();
        // Page 1 is not in memory.
        assert!(e.sim_disk().corrupt(FILE, PAGE_SIZE as u64 + 99, 1));
        for _ in 0..2 {
            let error = value(&pool, 1).await.unwrap_err();
            assert!(matches!(
                &error,
                PoolError::Page {
                    error: PageError::Checksum { .. },
                    ..
                }
            ));
            assert!(error.to_string().starts_with("page 1 in slot 1 of"));
        }
        assert_eq!(value(&pool, 2).await, Ok(2));
        assert!(e.sim_disk().corrupt(FILE, PAGE_SIZE as u64 + 99, 1));
        assert_eq!(value(&pool, 1).await, Ok(1));
        close(pool, wal).await;
    });
}

/// After a failed write or fsync nothing is read any more, and the log has
/// stopped.
#[test]
fn an_error_stops_everything() {
    for fsync in [false, true] {
        run(1, move |e| async move {
            let (pool, wal) = start(&e, 4, unlimited()).await;
            make(&pool, 1).await;
            wal.wait_durable(wal.insert_position()).await.unwrap();
            e.sim_disk().set_faults(DiskFaults {
                io_error_ppm: if fsync { 0 } else { 1_000_000 },
                fsync_error_ppm: 1_000_000,
                ..DiskFaults::default()
            });
            let permit = pool.permit(1).await.unwrap();
            let pin = permit.try_pin(page(1).0).unwrap();
            let credit = pool.credit(1000, 1).await.unwrap();
            let error = pool.flush_before(Lsn::new(u64::MAX)).await.unwrap_err();
            let operation = if fsync { "fsync" } else { "write" };
            let cause = SysError::Io;
            assert_eq!(error, PoolError::Io { operation, cause });
            assert_eq!(pin.read(|_| ()), Err(error.clone()));
            let write = pool.with_write(&[&pin], credit, |_| Ok::<_, ()>(()));
            assert_eq!(write, Err(error.clone()));
            assert_eq!(pool.permit(1).await.err(), Some(error.clone()));
            assert_eq!(value(&pool, 1).await, Err(error.clone()));
            assert!(matches!(wal.check(), Err(WalError::Stopped { .. })));
            drop((pin, permit));
            assert_eq!(pool.close().await, Err(error));
            assert!(wal.close().await.is_err());
        });
    }
}

/// Closing wakes everybody who waits.
#[test]
fn closing_with_waiters() {
    run(1, |e| async move {
        let (pool, wal) = start(&e, 1, unlimited()).await;
        make(&pool, 1).await;
        let permit = pool.permit(1).await.unwrap();
        let p = pool.clone();
        let waiting = e.spawn(async move { p.permit(1).await.err() });
        e.sleep(Duration::from_millis(1)).await;
        pool.close().await.unwrap();
        assert_eq!(waiting.await, Some(PoolError::Closed));
        drop(permit);
        assert_eq!(value(&pool, 1).await, Err(PoolError::Closed));
        wal.close().await.unwrap();
    });
}

/// A flush that was given up does not stand in the way of the next.
#[test]
fn a_flush_that_is_given_up() {
    run(1, |e| async move {
        let (pool, wal) = start(&e, 4, unlimited()).await;
        for n in 1..=3 {
            make(&pool, n).await;
            let mut gone = Box::pin(pool.flush_before(pool.begin_checkpoint()));
            let waits = poll_fn(|cx| Poll::Ready(gone.as_mut().poll(cx).is_pending()));
            assert!(waits.await);
            e.sleep(Duration::from_micros(40 * n)).await;
        }
        pool.flush_before(pool.begin_checkpoint()).await.unwrap();
        assert!(pool.0.state.borrow().dirty.is_empty());
        close(pool, wal).await;
    });
}

/// Allocates pages, each with its ID in its body.
async fn grow(pool: &Pool<SimEnv>, count: usize) -> Result<u64, PoolError> {
    let permit = pool.permit(count + ALLOCATION_PINS).await?;
    let new = permit.allocate(count).await?;
    let first = new.id(0).get();
    let ids = new.ids().to_vec();
    let bytes = count * 2 * change_len(8).unwrap();
    let credit = pool.credit_new(bytes, 0, &new).await?;
    let done = pool.with_new(&[], new, credit, |w| {
        for (i, id) in ids.iter().enumerate() {
            w.init(i, 9, 1, &[]);
            w.change(i, 9, 2, &id.get().to_le_bytes());
        }
        Ok::<_, ()>(())
    })?;
    done.unwrap();
    Ok(first)
}

async fn mapped(pool: &Pool<SimEnv>, id: u64) -> Result<u64, PoolError> {
    let permit = pool.permit(1).await?;
    permit.page(PageId::new(id)).await?.read(|p| p.u64_at(32))
}

/// The tree grows at the edges of leaves and inner pages. One pin is enough
/// to find a page, also when nothing is in memory.
#[test]
fn pages_are_mapped_on_all_levels() {
    use crate::mapping::{END, FANOUT};
    let square = FANOUT * FANOUT;
    for first in [1, FANOUT - 2, square - 2, 5 * square + 3 * FANOUT - 1] {
        run(first, move |e| async move {
            let (pool, wal) = start_at(&e, 11, unlimited(), first).await;
            for n in 0..40 {
                assert_eq!(grow(&pool, 5).await, Ok(first + 5 * n));
            }
            let all = pool.permit(11).await.unwrap();
            drop(all);
            for id in (first..first + 200).rev() {
                assert_eq!(mapped(&pool, id).await, Ok(id));
            }
            for id in [
                0,
                first - 1,
                first + 200,
                first + FANOUT,
                END - 1,
                END,
                1 << 63,
            ] {
                let error = PoolError::Unmapped(PageId::new(id));
                assert_eq!(mapped(&pool, id).await, Err(error));
            }
            close(pool, wal).await;
        });
    }
}

#[test]
fn the_last_page_ids() {
    let end = crate::mapping::END;
    run(1, move |e| async move {
        let (pool, wal) = start_at(&e, 20, unlimited(), end - 3).await;
        assert_eq!(grow(&pool, 4).await, Err(PoolError::NoMorePages));
        assert_eq!(grow(&pool, 2).await, Ok(end - 3));
        assert_eq!(grow(&pool, 2).await, Err(PoolError::NoMorePages));
        assert_eq!(grow(&pool, 1).await, Ok(end - 1));
        assert_eq!(grow(&pool, 1).await, Err(PoolError::NoMorePages));
        assert_eq!(mapped(&pool, end - 1).await, Ok(end - 1));
        close(pool, wal).await;
    });
}

/// A full disk is noticed before anything is logged, and stops nothing.
#[test]
fn growing_on_a_full_disk() {
    run(1, |e| async move {
        let (pool, wal) = start(&e, 20, unlimited()).await;
        assert_eq!(grow(&pool, 1).await, Ok(1));
        // The log creates its spare segment meanwhile.
        e.sleep(Duration::from_millis(100)).await;
        let segments = e.disk().list("wal").await.unwrap().len() as u64;
        let full = DiskFaults {
            capacity: Some((segments * 128 + 64) << 10),
            ..DiskFaults::default()
        };
        e.sim_disk().set_faults(full);
        let end = wal.insert_position();
        for _ in 0..2 {
            assert_eq!(grow(&pool, 9).await, Err(PoolError::Full));
        }
        assert_eq!(wal.insert_position(), end);
        e.sim_disk().set_faults(DiskFaults::default());
        assert_eq!(grow(&pool, 9).await, Ok(2));
        close(pool, wal).await;
    });
}

/// A page file that the file system will not let grow is a limit (53100),
/// not an I/O error that stops the pool (review 7B).
#[test]
fn growing_beyond_the_largest_file() {
    run(1, |e| async move {
        let (pool, wal) = start(&e, 20, unlimited()).await;
        assert_eq!(grow(&pool, 1).await, Ok(1));
        // The log creates its spare segment meanwhile; its segments fit.
        e.sleep(Duration::from_millis(100)).await;
        let len = e.disk().len(pool.0.config.file).await.unwrap();
        e.sim_disk().set_faults(DiskFaults {
            max_file_len: Some(len.max(128 << 10)),
            ..DiskFaults::default()
        });
        let mut next = 2;
        let refused = loop {
            let end = wal.insert_position();
            match grow(&pool, 9).await {
                Ok(first) => {
                    assert_eq!(first, next);
                    next += 9;
                }
                Err(refused) => {
                    assert_eq!(wal.insert_position(), end);
                    break refused;
                }
            }
        };
        assert_eq!(refused, PoolError::NoMorePages);
        assert_eq!(refused.sqlstate(), SqlState::DISK_FULL);
        assert_eq!(mapped(&pool, 1).await, Ok(1));
        e.sim_disk().set_faults(DiskFaults::default());
        assert_eq!(grow(&pool, 9).await, Ok(next));
        close(pool, wal).await;
    });
}

/// Allocations take turns. One that is given up at any point leaves nothing.
#[test]
fn allocations_that_are_given_up() {
    run(1, |e| async move {
        let (pool, wal) = start(&e, 30, unlimited()).await;
        for n in 0..60 {
            let p = pool.clone();
            let next = {
                let mut gone = Box::pin(grow(&pool, 2));
                let waits = poll_fn(|cx| Poll::Ready(gone.as_mut().poll(cx).is_pending()));
                let waits = waits.await;
                let next = e.spawn(async move { grow(&p, 1).await });
                e.sleep(Duration::from_micros(5 * n)).await;
                drop(gone);
                assert!(waits || n > 0);
                next
            };
            next.await.unwrap();
        }
        // The IDs that were given out have no gaps.
        let last = grow(&pool, 1).await.unwrap();
        for id in 1..=last {
            assert_eq!(mapped(&pool, id).await, Ok(id));
        }
        assert!(pool.with(|state| !state.allocating && state.permitted == 0));
        close(pool, wal).await;
    });
}

/// Damage inside the mapping that a checksum does not show.
#[test]
fn a_mapping_that_contradicts_itself() {
    use crate::mapping::{SPACE, node};
    run(1, |e| async move {
        let (pool, wal) = start(&e, 30, unlimited()).await;
        grow(&pool, 1).await.unwrap();
        let permit = pool.permit(1).await.unwrap();
        let spoil = |id, at: usize, value| {
            let pin = permit.pin_cached(id).unwrap();
            pool.with(|state| {
                let page = state.frames[pin.frame].buf.as_mut().unwrap();
                std::mem::replace(&mut page[at], value)
            })
        };
        // The entry of ID 2 is in use.
        let entry = 32 + 2 * 16;
        spoil(node(1, 0), entry + 6, 1);
        spoil(node(1, 0), entry, 77);
        let damaged = PoolError::Mapping(node(1, 0));
        assert_eq!(grow(&pool, 1).await, Err(damaged.clone()));
        // Reserved bits.
        spoil(node(1, 0), entry + 4, 1);
        assert_eq!(mapped(&pool, 2).await, Err(damaged));
        spoil(SPACE, 32, 0);
        assert_eq!(grow(&pool, 1).await, Err(PoolError::Mapping(SPACE)));
        drop(permit);
        close(pool, wal).await;
    });
}

#[test]
#[should_panic(expected = "a new page was not initialised")]
fn a_new_page_that_is_forgotten() {
    run(1, |e| async move {
        let (pool, _wal) = start(&e, 20, unlimited()).await;
        let permit = pool.permit(10).await.unwrap();
        let new = permit.allocate(2).await.unwrap();
        let credit = pool.credit_new(1000, 0, &new).await.unwrap();
        std::mem::forget(permit);
        let _ = pool.with_new(&[], new, credit, |w| {
            w.init(0, 9, 1, &[]);
            Ok::<_, ()>(())
        });
    });
}

fn misuse(f: impl FnOnce(&mut Writer<SimEnv>) -> Result<(), ()> + 'static) {
    run(1, |e| async move {
        let (pool, _wal) = start(&e, 4, unlimited()).await;
        make(&pool, 1).await;
        let permit = pool.permit(2).await.unwrap();
        let old = permit.try_pin(page(1).0).unwrap();
        let new = permit.create(page(2).0, page(2).1).await.unwrap();
        let credit = pool.credit(1000, 1).await.unwrap();
        // Unwinding cannot return the pages, which no release build does.
        std::mem::forget((old.share.0.clone(), permit));
        let pins = std::mem::ManuallyDrop::new([old, new]);
        let _ = pool.with_write(&[&pins[0], &pins[1]], credit, f);
    });
}

#[test]
#[should_panic(expected = "an error after a change")]
fn an_error_after_a_change() {
    misuse(|w| {
        w.change(0, 9, 3, &[]);
        Err(())
    });
}

#[test]
#[should_panic(expected = "not initialised")]
fn a_change_before_init() {
    misuse(|w| {
        w.change(1, 9, 3, &[]);
        Ok(())
    });
}

#[test]
#[should_panic(expected = "initialised twice")]
fn init_of_an_existing_page() {
    misuse(|w| {
        w.init(0, 9, 1, &[]);
        Ok(())
    });
}

#[test]
#[should_panic(expected = "without a type")]
fn init_without_a_type() {
    misuse(|w| {
        w.init(1, 9, 3, &[]);
        Ok(())
    });
}

#[test]
#[should_panic(expected = "does not fit")]
fn a_change_that_cannot_be_applied() {
    misuse(|w| {
        w.change(0, 9, 77, &[]);
        Ok(())
    });
}

#[test]
#[expect(clippy::too_many_lines, reason = "one row per error")]
fn texts_states_and_hints() {
    use std::error::Error as _;
    let (id, slot) = page(7);
    let budget = MemoryBudget::root("x", Limit::Bytes(1));
    let memory = budget.try_reserve(2).unwrap_err();
    let io = PoolError::Io {
        operation: "read",
        cause: SysError::Io,
    };
    let lsn = Lsn::new(9);
    for (error, text, state, source, hint) in [
        (io, "read of pages/main.db", SqlState::IO_ERROR, true, true),
        (
            PoolError::Page {
                id,
                slot,
                error: PageError::NeverWritten,
            },
            "page 7 in slot 7",
            SqlState::DATA_CORRUPTED,
            true,
            true,
        ),
        (
            PoolError::AheadOfLog { id, slot, lsn },
            "changed at 9, after the end",
            SqlState::DATA_CORRUPTED,
            false,
            true,
        ),
        (
            PoolError::OutOfMemory(memory),
            "x",
            SqlState::OUT_OF_MEMORY,
            true,
            true,
        ),
        (
            PoolError::TooManyPins(3),
            "needs 3 pages",
            SqlState::OUT_OF_MEMORY,
            false,
            true,
        ),
        (
            PoolError::Unmapped(id),
            "page 7 does not exist",
            SqlState::DATA_CORRUPTED,
            false,
            true,
        ),
        (
            PoolError::Mapping(crate::mapping::node(1, 2)),
            "damaged at page 0x8100000000000002",
            SqlState::DATA_CORRUPTED,
            false,
            true,
        ),
        (
            PoolError::Full,
            "no space for new pages",
            SqlState::DISK_FULL,
            false,
            true,
        ),
        (
            PoolError::NoMorePages,
            "the most pages",
            SqlState::DISK_FULL,
            false,
            true,
        ),
        (
            PoolError::InUse(id),
            "page 7 is being created",
            SqlState::INTERNAL_ERROR,
            false,
            false,
        ),
        (
            PoolError::Redo(lsn, Some(id)),
            "record at 9 cannot be applied to page 7",
            SqlState::DATA_CORRUPTED,
            false,
            true,
        ),
        // A full copy-on-write file system (broad review B1).
        (
            PoolError::Io {
                operation: "write",
                cause: SysError::NoSpace,
            },
            "write of pages/main.db",
            SqlState::DISK_FULL,
            true,
            true,
        ),
        (
            PoolError::Log(WalError::DiskFull),
            "space",
            SqlState::DISK_FULL,
            true,
            true,
        ),
        (
            PoolError::Closed,
            "closed",
            SqlState::ADMIN_SHUTDOWN,
            false,
            false,
        ),
    ] {
        assert!(error.to_string().contains(text), "{error}");
        assert_eq!(error.sqlstate(), state, "{error}");
        assert_eq!(error.source().is_some(), source, "{error}");
        assert_eq!(error.hint().is_some(), hint, "{error}");
    }
    // A link or mount below the directory says what to do (review 6B).
    let foreign = PoolError::Io {
        operation: "write",
        cause: SysError::Foreign,
    };
    assert_eq!(foreign.hint(), SysError::Foreign.hint());
}

/// A record without an image for a page that this redo has not written is
/// corruption (wal.md), even when the page in the file is intact; the same
/// record applies to a page that this redo has written.
#[test]
fn redo_refuses_a_page_without_an_image() {
    use columnite_wal::record::{Record, Seed, stamp};
    run(1, |e| async move {
        let (pool, wal) = start(&e, 8, unlimited()).await;
        // A page that an allocation mapped: redo creates a page only at its
        // slot (broad review B1).
        let id = PageId::new(grow(&pool, 1).await.unwrap());
        let (slot, image) = {
            let permit = pool.permit(1).await.unwrap();
            let slot = permit.mapped(id).await.unwrap().unwrap();
            let pin = permit.page(id).await.unwrap();
            (slot, pin.read(|p| p.bytes()[..IMAGE].to_vec()).unwrap())
        };
        let redo = pool.begin_checkpoint();
        pool.flush_before(redo).await.unwrap();
        close(pool, wal).await;
        let log = LogId {
            cluster_id: [3; 16],
            timeline: 1,
            geometry: Geometry::new(128 << 10).unwrap(),
        };
        let seed = Seed::new(&log);
        let record = |base: Base<'_>, start: Lsn| {
            let body = encode(id, slot, base, &7_u64.to_le_bytes());
            let mut bytes = Vec::new();
            header(9, 2, false).append_to(&body, &mut bytes).unwrap();
            stamp(seed, &mut bytes, start, 0, start);
            bytes
        };
        for image_first in [false, true] {
            let file = e.disk().open(FILE).await.unwrap();
            let config = Config {
                file,
                codec: PageCodec::new([3; 16]),
                budget: unlimited(),
                max_frames: 4,
                grow_by: 4 * PAGE_SIZE as u64,
                apply,
                check: |_| None,
            };
            let end = Lsn::new(redo.get() + (1 << 20));
            let pool = Pool::start(&e, config, redo, end, Geometry::new(128 << 10).unwrap());
            let permit = pool.permit(1).await.unwrap();
            let mut at = redo;
            if image_first {
                // Starts from an image, as the first change after a
                // checkpoint does.
                let mut bytes = Vec::new();
                let body = encode(id, slot, Base::Image(&image), &[]);
                header(9, 3, true).append_to(&body, &mut bytes).unwrap();
                stamp(seed, &mut bytes, at, 0, at);
                let first = Record::decode(seed, &bytes, at).unwrap();
                pool.redo(&permit, &first).await.unwrap();
                at = first.end();
            }
            let bytes = record(Base::Page, at);
            let second = Record::decode(seed, &bytes, at).unwrap();
            let done = pool.redo(&permit, &second).await;
            assert_eq!(done.is_ok(), image_first, "{done:?}");
            drop(permit);
            let _ = pool.close().await;
            e.disk().close(file).await.unwrap();
        }
    });
}

/// Q4: A background page-file write failure during recovery before `attach`
/// must stop the attached WAL as well.
#[test]
fn a_failed_write_before_attach_stops_the_log() {
    let mut hit = false;
    for seed_num in 1..=30 {
        let env = SimEnv::new(seed_num, SimConfig::default());
        let e = env.clone();
        let triggered = env
            .block_on(async move {
                // Pages that an allocation mapped, in the log only: redo
                // creates them, at the slots of the mapping (broad review B1).
                let (first, wal) = start(&e, 16, unlimited()).await;
                grow(&first, 3).await.unwrap();
                drop(first);
                wal.close().await.unwrap();
                let geometry = Geometry::new(128 << 10).unwrap();
                let log = LogId {
                    cluster_id: [3; 16],
                    timeline: 1,
                    geometry,
                };
                let anchor = Anchor::new_log(geometry.segment_start(1).unwrap());
                let wal_cfg = open::Config {
                    log,
                    buffer_limit: 256 << 10,
                    budget: MemoryBudget::root("log", Limit::Unlimited),
                };
                let opening = Opening::start(e.clone(), wal_cfg, anchor, anchor.redo, &mut |_| {})
                    .await
                    .unwrap();
                let file = e.disk().open(FILE).await.unwrap();
                let config = Config {
                    file,
                    codec: PageCodec::new([3; 16]),
                    budget: unlimited(),
                    max_frames: 2,
                    grow_by: 4 * PAGE_SIZE as u64,
                    apply,
                    check: |_| None,
                };
                let pool = Pool::start(&e, config, anchor.redo, opening.end(), geometry);
                e.sim_disk().set_faults(DiskFaults {
                    short_io_ppm: 1_000_000,
                    ..DiskFaults::default()
                });
                let permit = pool.permit(1).await.unwrap();
                let mut replay = opening.replay().unwrap();
                while let Some(groups) = replay.next().await.unwrap() {
                    for rec in groups.records() {
                        if rec.header().rm != columnite_wal::record::RM_LOG {
                            pool.redo(&permit, &rec).await.unwrap();
                        }
                    }
                }
                drop(replay);
                drop(permit);
                let writing = pool.with(|s| s.frames.iter().any(|f| f.writing));
                if !writing {
                    let _ = pool.close().await;
                    opening.close().await;
                    let _ = e.disk().close(file).await;
                    return false;
                }
                e.sim_disk().set_faults(DiskFaults {
                    short_io_ppm: 1_000_000,
                    io_error_ppm: 1_000_000,
                    ..DiskFaults::default()
                });
                e.sleep(Duration::from_millis(5)).await;
                e.sim_disk().set_faults(DiskFaults::default());

                let wal = opening.into_wal();
                pool.attach(wal.clone());

                let expected = PoolError::Io {
                    operation: "write",
                    cause: SysError::Io,
                };
                assert_eq!(pool.permit(1).await.err(), Some(expected));
                assert!(
                    matches!(wal.check(), Err(WalError::Stopped { .. })),
                    "WAL was not stopped after recovery write error: {:?}",
                    wal.check()
                );
                assert!(wal.checkpoint(Vec::new).await.is_err());
                let _ = pool.close().await;
                let _ = wal.close().await;
                let _ = e.disk().close(file).await;
                true
            })
            .unwrap();
        if triggered {
            hit = true;
            break;
        }
    }
    assert!(hit, "no seed caught an in-flight second writer");
}

/// Q4: If a WAL fsync fails while `flush_before` is in progress, the pool must
/// not complete `flush_before` with `Ok(())`.
#[test]
fn a_failed_wal_fsync_during_flush_before_is_not_reported_done() {
    run(1, |e| async move {
        let (pool, wal) = start(&e, 4, unlimited()).await;
        make(&pool, 1).await;
        wal.wait_durable(wal.insert_position()).await.unwrap();

        let redo = pool.begin_checkpoint();
        // Multi-sector page writes split under `short_io_ppm`, whereas a 1-block
        // WAL write reaches `fsync` after a single `write_at` and fails first.
        e.sim_disk().set_faults(DiskFaults {
            short_io_ppm: 1_000_000,
            fsync_error_ppm: 1_000_000,
            ..DiskFaults::default()
        });
        let mut flush = Box::pin(pool.flush_before(redo));
        assert!(poll_fn(|cx| Poll::Ready(flush.as_mut().poll(cx).is_pending())).await);

        make(&pool, 2).await;
        while wal.check().is_ok() {
            e.sleep(Duration::from_micros(10)).await;
        }
        assert!(matches!(wal.check(), Err(WalError::Stopped { .. })));
        e.sim_disk().set_faults(DiskFaults::default());
        // Let the pool writer finish its post-failure page write and fsync.
        e.sleep(Duration::from_millis(5)).await;

        let outcome = flush.await;
        assert!(
            matches!(outcome, Err(PoolError::Log(WalError::Stopped { .. }))),
            "flush_before reported Ok after WAL fsync failed: {outcome:?}"
        );
        let _ = pool.close().await;
        let _ = wal.close().await;
    });
}

/// Q8 & Q6: `Pool::close` must wait for in-flight writer I/O even if an earlier
/// `close` future was dropped at `Pending` (or called concurrently).
#[test]
fn close_waits_for_writers_after_a_dropped_close() {
    run(1, |e| async move {
        let (pool, wal) = start(&e, 4, unlimited()).await;
        make(&pool, 1).await;
        wal.wait_durable(wal.insert_position()).await.unwrap();

        e.sim_disk().set_faults(DiskFaults {
            short_io_ppm: 1_000_000,
            slow_io_ppm: 1_000_000,
            ..DiskFaults::default()
        });
        {
            let mut flush = Box::pin(pool.flush_before(pool.begin_checkpoint()));
            assert!(poll_fn(|cx| Poll::Ready(flush.as_mut().poll(cx).is_pending())).await);
            while !pool.with(|s| s.frames.iter().any(|f| f.writing)) {
                e.sleep(Duration::from_micros(5)).await;
            }
        }
        {
            let mut dropped_close = Box::pin(pool.close());
            assert!(poll_fn(|cx| Poll::Ready(dropped_close.as_mut().poll(cx).is_pending())).await);
        }
        pool.close().await.unwrap();
        let io_at_close = e.sim_disk().io_count();
        e.sleep(Duration::from_millis(50)).await;
        assert_eq!(
            e.sim_disk().io_count(),
            io_at_close,
            "writer I/O continued after Pool::close returned"
        );
        wal.close().await.unwrap();
    });
}

/// Q6 & Q8: A dropped second `close` future while a `read` task is running
/// must not steal the waker and deadlock the awaiting `close`.
#[test]
fn close_does_not_hang_when_a_second_close_is_dropped_during_read() {
    let env = SimEnv::new(1, SimConfig::default());
    let e = env.clone();
    env.block_on(async move {
        let (pool, wal) = start(&e, 1, unlimited()).await;
        make(&pool, 1).await;
        make(&pool, 2).await;
        pool.flush_before(pool.begin_checkpoint()).await.unwrap();

        e.sim_disk().set_faults(DiskFaults {
            slow_io_ppm: 1_000_000,
            ..DiskFaults::default()
        });
        {
            let permit = pool.permit(1).await.unwrap();
            let mut load = Box::pin(permit.load(page(1).0, page(1).1));
            assert!(poll_fn(|cx| Poll::Ready(load.as_mut().poll(cx).is_pending())).await);
        }
        assert_eq!(pool.with(|s| s.reads), 1);

        let p = pool.clone();
        let closer = e.spawn(async move { p.close().await });
        while pool.with(|s| s.closers.is_empty()) {
            e.sleep(Duration::from_micros(10)).await;
        }
        let (p2, e2) = (pool.clone(), e.clone());
        e.spawn(async move {
            let mut second = Box::pin(p2.close());
            assert!(poll_fn(|cx| Poll::Ready(second.as_mut().poll(cx).is_pending())).await);
            // Let `closer` process the `wake_all` from `second`'s entry, then
            // poll `second` once more (as in a `select!`) before dropping it.
            e2.sleep(Duration::from_micros(20)).await;
            assert!(poll_fn(|cx| Poll::Ready(second.as_mut().poll(cx).is_pending())).await);
        })
        .await;
        closer.await.unwrap();
        wal.close().await.unwrap();
    })
    .expect("awaiting close deadlocked after a dropped second close");
}

/// Q5: `Pool::redo` must normalize `page_lsn` near the end of a segment so it
/// agrees with `GroupEnds` and `Pool::with_write`.
#[test]
fn redo_normalizes_page_lsn_at_segment_end() {
    use columnite_wal::record::RM_LOG;
    run(1, |e| async move {
        let geometry = Geometry::new(128 << 10).unwrap();
        let seg2 = geometry.segment_start(2).unwrap();
        let (pool, wal) = start(&e, 8, unlimited()).await;
        // The mapping's pages exist after a first allocation, so that the
        // next one logs the counters, an entry and the new page's `init`,
        // in this order (broad review B1).
        grow(&pool, 1).await.unwrap();
        let group = change_len(16).unwrap() + change_len(8).unwrap() + change_len(0).unwrap();

        // Advance the log to 8 bytes and that group before `seg2`, so the
        // group leaves 8 unused bytes in segment 1 and normalizes to `seg2`.
        let target = seg2.get() - 8 - group as u64;
        let pad_hdr = header(9, 3, false);
        while wal.insert_position().get() < target {
            let rem = usize::try_from(target - wal.insert_position().get()).unwrap();
            let rec_len = if rem > 8192 {
                4096
            } else if rem > 48 && rem - 24 < 24 {
                24
            } else {
                rem
            };
            let credit = wal.credit(rec_len).await.unwrap();
            let mut group = wal.begin(credit).unwrap();
            group.append(&pad_hdr, &vec![0; rec_len - 24]).unwrap();
            let _ = group.finish();
        }
        assert_eq!(wal.insert_position().get(), target);

        let permit = pool.permit(1 + ALLOCATION_PINS).await.unwrap();
        let new = permit.allocate(1).await.unwrap();
        let id = new.id(0);
        let credit = pool
            .credit_new(change_len(0).unwrap(), 0, &new)
            .await
            .unwrap();
        let ((), end) = pool
            .with_new(&[], new, credit, |w| {
                w.init(0, 9, 1, &[]);
                Ok::<_, ()>(())
            })
            .unwrap()
            .unwrap();
        assert_eq!(end, Some(seg2));
        let pin = permit.page(id).await.unwrap();
        assert_eq!(pin.read(|p| p.page_lsn()).unwrap(), seg2);
        drop((pin, permit));
        pool.flush_before(pool.begin_checkpoint()).await.unwrap();
        close(pool, wal).await;

        let log = LogId {
            cluster_id: [3; 16],
            timeline: 1,
            geometry,
        };
        let anchor = Anchor::new_log(geometry.segment_start(1).unwrap());
        let wal_cfg = open::Config {
            log,
            buffer_limit: 256 << 10,
            budget: MemoryBudget::root("log2", Limit::Unlimited),
        };
        let opening = Opening::start(e.clone(), wal_cfg, anchor, anchor.redo, &mut |_| {})
            .await
            .unwrap();
        let file = e.disk().open(FILE).await.unwrap();
        let config = Config {
            file,
            codec: PageCodec::new([3; 16]),
            budget: unlimited(),
            max_frames: 4,
            grow_by: 4 * PAGE_SIZE as u64,
            apply,
            check: |_| None,
        };
        let recovered = Pool::start(&e, config, anchor.redo, opening.end(), geometry);
        let permit = recovered.permit(1).await.unwrap();
        let mut replay = opening.replay().unwrap();
        while let Some(groups) = replay.next().await.unwrap() {
            for rec in groups.records() {
                // Not the padding records of resource manager 9.
                let padding = rec.header().rm == 9 && rec.header().kind == 3;
                if rec.header().rm != RM_LOG && !padding {
                    recovered.redo(&permit, &rec).await.unwrap();
                }
            }
        }
        drop(replay);
        let pin = permit.try_pin(id).unwrap();
        let lsn = pin.read(|p| p.page_lsn()).unwrap();
        drop((pin, permit));
        let _ = recovered.close().await;
        opening.close().await;
        e.disk().close(file).await.unwrap();

        assert_eq!(geometry.normalize(lsn), lsn, "non-normal page_lsn {lsn:?}");
        assert_eq!(lsn, seg2);
    });
}

/// Q12: Passing a `Pin` from one `Pool` to another `Pool::with_write` must
/// panic (rule C4) rather than corrupting the second pool's frame at the same
/// index.
#[test]
#[should_panic(expected = "a pin of another pool")]
fn foreign_pin_in_with_write_panics() {
    run(1, |e| async move {
        let (pool_a, wal_a) = start(&e, 4, unlimited()).await;
        make(&pool_a, 1).await;
        let permit_a = pool_a.permit(1).await.unwrap();
        let pin_a = permit_a.try_pin(page(1).0).unwrap();

        let file_b = e.disk().create("other.db").await.unwrap();
        let config_b = Config {
            file: file_b,
            codec: PageCodec::new([3; 16]),
            budget: unlimited(),
            max_frames: 4,
            grow_by: 4 * PAGE_SIZE as u64,
            apply,
            check: |_| None,
        };
        let pool_b = Pool::start(
            &e,
            config_b,
            Lsn::new(1),
            wal_a.insert_position(),
            Geometry::new(128 << 10).unwrap(),
        );
        pool_b.attach(wal_a.clone());
        make(&pool_b, 2).await;

        let credit = pool_b.credit(1000, 1).await.unwrap();
        std::mem::forget((pin_a.share.0.clone(), permit_a, pool_a, wal_a));
        let pin_a = std::mem::ManuallyDrop::new(pin_a);
        let _ = pool_b.with_write(&[&pin_a], credit, |w| {
            w.change(0, 9, 2, &99_u64.to_le_bytes());
            Ok::<_, ()>(())
        });
    });
}

/// Q2 & Q3: A change between a writer's copy and the end of its write survives
/// a crash right after `flush_before` returns, and a change at the exact
/// `page_lsn == image_from` boundary logs one full pre-image.
#[test]
#[allow(clippy::too_many_lines)] // one scenario, step by step
fn change_during_write_and_image_boundary_survive_crash() {
    use columnite_wal::scan::LogScanner;
    let env = SimEnv::new(7, SimConfig::default());
    let e = env.clone();
    let r_boundary = env
        .block_on(async move {
            let (pool, wal) = start(&e, 4, unlimited()).await;
            make(&pool, 1).await;
            wal.wait_durable(wal.insert_position()).await.unwrap();

            e.sim_disk().set_faults(DiskFaults {
                short_io_ppm: 1_000_000,
                slow_io_ppm: 1_000_000,
                ..DiskFaults::default()
            });
            // Start writing version 1 (value = 1), and mutate to version 2
            // (value = 22) while `frame.writing` is true.
            let r1 = pool.begin_checkpoint();
            let mut first_flush = Box::pin(pool.flush_before(r1));
            assert!(poll_fn(|cx| Poll::Ready(first_flush.as_mut().poll(cx).is_pending())).await);
            while !pool.with(|s| s.frames.iter().any(|f| f.writing)) {
                e.sleep(Duration::from_micros(5)).await;
            }
            let permit = pool.permit(1).await.unwrap();
            let pin = permit.try_pin(page(1).0).unwrap();
            let credit = pool.credit(change_len(8).unwrap(), 1).await.unwrap();
            pool.with_write(&[&pin], credit, |w| {
                w.change(0, 9, 2, &22_u64.to_le_bytes());
                Ok::<_, ()>(())
            })
            .unwrap()
            .unwrap();
            assert!(pool.with(|s| s.frames[pin.frame].later.is_some()));
            first_flush.await.unwrap();

            // Flush version 2 of page 1 (`dirty == later < r_v2`); page 1 is
            // never touched again before the crash, so losing `later` leaves
            // version 1 on disk after `env.crash()`.
            let r_v2 = pool.begin_checkpoint();
            e.sim_disk().set_faults(DiskFaults::default());
            pool.flush_before(r_v2).await.unwrap();
            drop((pin, permit));

            // On page 2, take `begin_checkpoint` synchronously after a change
            // so `r_boundary == v3_end` (`page_lsn == image_from`), then apply
            // two changes in one closure.
            make(&pool, 2).await;
            let permit2 = pool.permit(1).await.unwrap();
            let pin2 = permit2.try_pin(page(2).0).unwrap();
            let credit = pool.credit(change_len(8).unwrap(), 1).await.unwrap();
            let ((), v3_end) = pool
                .with_write(&[&pin2], credit, |w| {
                    w.change(0, 9, 2, &25_u64.to_le_bytes());
                    Ok::<_, ()>(())
                })
                .unwrap()
                .unwrap();
            let r_boundary = pool.begin_checkpoint();
            assert_eq!(Some(r_boundary), v3_end);
            pool.flush_before(r_boundary).await.unwrap();

            let credit = pool.credit(2 * change_len(8).unwrap(), 1).await.unwrap();
            let ((), v4_end) = pool
                .with_write(&[&pin2], credit, |w| {
                    w.change(0, 9, 2, &33_u64.to_le_bytes());
                    w.change(0, 9, 2, &44_u64.to_le_bytes());
                    Ok::<_, ()>(())
                })
                .unwrap()
                .unwrap();
            wal.wait_durable(v4_end.unwrap()).await.unwrap();
            drop((pin2, permit2));
            (r_v2, r_boundary)
        })
        .unwrap();

    // Crash immediately after `flush_before` returns.
    env.crash();

    let (_r_v2, r_boundary) = r_boundary;
    let e = env.clone();
    env.block_on(async move {
        let codec = PageCodec::new([3; 16]);
        let f = e.disk().open(FILE).await.unwrap();
        let (res, buf1) = e
            .disk()
            .read_at(f, PAGE_SIZE as u64, AlignedBuf::zeroed(PAGE_SIZE))
            .await;
        assert_eq!(res.unwrap(), PAGE_SIZE);
        codec
            .verify(Slot::new(1).unwrap(), &buf1, PageId::new(1))
            .unwrap();
        assert_eq!(Page::new(&buf1).u64_at(32), 22);
        e.disk().close(f).await.unwrap();

        // Check the WAL records at `r_boundary`: first has image of 25, second has none.
        let geometry = Geometry::new(128 << 10).unwrap();
        let log = LogId {
            cluster_id: [3; 16],
            timeline: 1,
            geometry,
        };
        let seg = e.disk().open("wal/0000000000000001.wal").await.unwrap();
        let mut io = AlignedBuf::zeroed(16 << 10);
        let mut raw = Vec::new();
        read_all(e.disk(), seg, 0, 128 << 10, &mut io, &mut raw)
            .await
            .unwrap();
        e.disk().close(seg).await.unwrap();
        // Read records from `r_boundary`, skipping any batch-padding filler.
        let seed = columnite_wal::record::Seed::new(&log);
        let (_, mut off) = geometry.locate(r_boundary);
        let mut at = r_boundary;
        let first = loop {
            let rec = Record::decode(seed, &raw[off..], at).unwrap();
            if !rec.is_filler() {
                break rec;
            }
            off += rec.bytes().len();
            at = rec.end();
        };
        assert!(
            first.header().page_images,
            "missing image at lsn == image_from"
        );
        let (_, _, base1, _) = decode(true, first.body()).unwrap();
        let Base::Image(img) = base1 else {
            panic!("expected Base::Image");
        };
        assert_eq!(u64::from_le_bytes(img[32..40].try_into().unwrap()), 25);
        let second_off = off + first.bytes().len();
        let second = Record::decode(seed, &raw[second_off..], first.end()).unwrap();
        assert!(
            !second.header().page_images,
            "second change in closure had image"
        );
        let _ = LogScanner::new(log, Anchor::new_log(geometry.segment_start(1).unwrap())).unwrap();
    })
    .unwrap();
}

/// Q1: Across crashes during concurrent writes and evictions, no page slot in
/// `main.db` ever has a `page_lsn` above the durable end of the WAL.
#[test]
fn page_is_never_written_ahead_of_durable_wal() {
    use columnite_wal::scan::LogScanner;
    let mut checked_pages = 0usize;
    for crash_io in (18..=58).step_by(2) {
        let env = SimEnv::new(crash_io, SimConfig::default());
        let e = env.clone();
        let _ = env.block_on(async move {
            let (pool, _wal) = start(&e, 2, unlimited()).await;
            e.sim_disk().set_faults(DiskFaults {
                crash_after_io: Some(e.sim_disk().io_count() + crash_io),
                slow_io_ppm: 400_000,
                ..DiskFaults::default()
            });
            let mut tasks = Vec::new();
            for t in 1..=4_u64 {
                let p = pool.clone();
                tasks.push(e.spawn(async move {
                    let Ok(permit) = p.permit(1).await else {
                        return;
                    };
                    let (id, slot) = page(10 + t);
                    let Ok(pin) = permit.create(id, slot).await else {
                        return;
                    };
                    let Ok(credit) = p.credit(2 * change_len(8).unwrap(), 0).await else {
                        return;
                    };
                    let _ = p.with_write(&[&pin], credit, |w| {
                        w.init(0, 9, 1, &[]);
                        w.change(0, 9, 2, &(t * 100).to_le_bytes());
                        Ok::<_, ()>(())
                    });
                }));
            }
            for task in tasks {
                task.await;
            }
            let _ = pool.flush_before(pool.begin_checkpoint()).await;
        });
        env.crash();
        env.sim_disk().set_faults(DiskFaults::default());

        let e = env.clone();
        checked_pages += env
            .block_on(async move {
                let geometry = Geometry::new(128 << 10).unwrap();
                let log = LogId {
                    cluster_id: [3; 16],
                    timeline: 1,
                    geometry,
                };
                let mut scanner =
                    LogScanner::new(log, Anchor::new_log(geometry.segment_start(1).unwrap()))
                        .unwrap();
                let mut io = AlignedBuf::zeroed(16 << 10);
                let mut seg_bytes = Vec::new();
                for name in e.disk().list("wal").await.unwrap() {
                    if let Some(num) = columnite_wal::segment::parse_file_name(&name) {
                        let f = e.disk().open(&format!("wal/{name}")).await.unwrap();
                        read_all(e.disk(), f, 0, 128 << 10, &mut io, &mut seg_bytes)
                            .await
                            .unwrap();
                        e.disk().close(f).await.unwrap();
                        scanner.segment(num, &seg_bytes, &mut |_| {}).unwrap();
                    }
                }
                let wal_end = scanner.finish().unwrap().end;

                let codec = PageCodec::new([3; 16]);
                let f = e.disk().open(FILE).await.unwrap();
                let len = e.disk().len(f).await.unwrap();
                let mut seen = 0usize;
                for n in 11..=14_u64 {
                    let off = n * PAGE_SIZE as u64;
                    if off + PAGE_SIZE as u64 > len {
                        continue;
                    }
                    let (r, buf) = e
                        .disk()
                        .read_at(f, off, AlignedBuf::zeroed(PAGE_SIZE))
                        .await;
                    assert_eq!(r.unwrap(), PAGE_SIZE);
                    if let Ok(hdr) = codec.verify(Slot::new(n).unwrap(), &buf, PageId::new(n)) {
                        assert!(
                            hdr.page_lsn <= wal_end,
                            "page {n} on disk at {:?} ahead of durable WAL {:?}",
                            hdr.page_lsn,
                            wal_end
                        );
                        seen += 1;
                    }
                }
                e.disk().close(f).await.unwrap();
                seen
            })
            .unwrap();
    }
    assert!(
        checked_pages > 0,
        "no flushed pages were checked across crashes"
    );
}

/// Q6, Q7 & Q4: Contention when `max_frames` equals one permit, dropped async
/// futures at first `Pending`, failed fsync with concurrent growth + flush, and
/// uncached multi-waiter `AheadOfLog` reads under short I/O.
#[test]
#[allow(clippy::too_many_lines)] // one scenario, step by step
fn tight_pool_dropped_futures_and_uncached_ahead_of_log_reads() {
    run(3, |e| async move {
        // 1. Pool with `max_frames == 3` == one full permit, 5 tasks pinning and
        // dirtying every frame in turn.
        let (pool, wal) = start(&e, 3, unlimited()).await;
        for n in 10..=15 {
            make(&pool, n).await;
        }
        pool.flush_before(pool.begin_checkpoint()).await.unwrap();

        let mut tasks = Vec::new();
        for t in 0..5_u64 {
            let p = pool.clone();
            tasks.push(e.spawn(async move {
                let permit = p.permit(3).await.unwrap();
                let mut pins = Vec::new();
                for k in 0..3 {
                    let (id, slot) = page(10 + ((t + k) % 6));
                    let pin = match permit.try_pin(id) {
                        Some(pin) => pin,
                        None => permit.load(id, slot).await.unwrap(),
                    };
                    pins.push(pin);
                }
                let credit = p.credit(3 * change_len(8).unwrap(), 3).await.unwrap();
                let refs: Vec<&Pin<SimEnv>> = pins.iter().collect();
                p.with_write(&refs, credit, |w| {
                    for i in 0..3 {
                        w.change(i, 9, 2, &(100 + t).to_le_bytes());
                    }
                    Ok::<_, ()>(())
                })
                .unwrap()
                .unwrap();
            }));
        }
        for task in tasks {
            task.await;
        }

        // 2. Drop `permit`, `load` (waiting for frame AND waiting for disk read),
        // and `flush_before` at their first `Pending`.
        let held = pool.permit(3).await.unwrap();
        let p0 = held.load(page(10).0, page(10).1).await.unwrap();
        let p1 = held.load(page(11).0, page(11).1).await.unwrap();
        let p2 = held.load(page(12).0, page(12).1).await.unwrap();
        let credit = pool.credit(3 * change_len(8).unwrap(), 3).await.unwrap();
        pool.with_write(&[&p0, &p1, &p2], credit, |w| {
            for i in 0..3 {
                w.change(i, 9, 2, &7_u64.to_le_bytes());
            }
            Ok::<_, ()>(())
        })
        .unwrap()
        .unwrap();
        {
            let mut drop_permit = Box::pin(pool.permit(1));
            assert!(poll_fn(|cx| Poll::Ready(drop_permit.as_mut().poll(cx).is_pending())).await);
        }
        drop((p0, p1, p2));
        {
            // All 3 frames are dirty, so `load` of evicted page 15 hits `frames_wanted`.
            let mut drop_frame_wait = Box::pin(held.load(page(15).0, page(15).1));
            assert!(
                poll_fn(|cx| Poll::Ready(drop_frame_wait.as_mut().poll(cx).is_pending())).await
            );
        }
        pool.flush_before(pool.begin_checkpoint()).await.unwrap();
        {
            // Clean frames exist, so `load` of evicted page 15 reaches `Contents::Loading`.
            let mut drop_read_wait = Box::pin(held.load(page(15).0, page(15).1));
            assert!(poll_fn(|cx| Poll::Ready(drop_read_wait.as_mut().poll(cx).is_pending())).await);
        }
        drop(held);
        make(&pool, 16).await;
        {
            let mut drop_flush = Box::pin(pool.flush_before(pool.begin_checkpoint()));
            assert!(poll_fn(|cx| Poll::Ready(drop_flush.as_mut().poll(cx).is_pending())).await);
        }
        e.sleep(Duration::from_millis(5)).await;
        pool.with(|s| {
            assert_eq!(s.permitted, 0);
            assert!(s.permits.waiting.is_empty());
            assert!(s.frames_wanted.waiting.is_empty());
            assert_eq!(s.reads, 0);
            assert!(s.flush.is_none());
            assert!(s.frames.iter().all(|f| f.buf.is_some()));
        });

        // 3. Multi-waiter `AheadOfLog` under short reads is never cached and can retry.
        let ahead_lsn = Lsn::new(wal.insert_position().get() + 64);
        let (bad_id, bad_slot) = page(20);
        let mut raw_page = AlignedBuf::zeroed(PAGE_SIZE);
        let mut hdr = crate::page::PageHeader::new(PageType::HotRow, bad_id, Owner::SYSTEM);
        hdr.page_lsn = ahead_lsn;
        hdr.write_to(&mut raw_page);
        PageCodec::new([3; 16]).seal(bad_slot, &mut raw_page);
        let f = pool.0.config.file;
        write_all(e.disk(), &|| Ok(f), &|e| e, slot_offset(bad_slot), raw_page)
            .await
            .0
            .unwrap();

        e.sim_disk().set_faults(DiskFaults {
            short_io_ppm: 1_000_000,
            ..DiskFaults::default()
        });
        let waiters: Vec<_> = (0..3)
            .map(|_| {
                let p = pool.clone();
                e.spawn(async move { value(&p, 20).await })
            })
            .collect();
        for w in waiters {
            assert_eq!(
                w.await,
                Err(PoolError::AheadOfLog {
                    id: bad_id,
                    slot: bad_slot,
                    lsn: ahead_lsn,
                })
            );
        }
        e.sim_disk().set_faults(DiskFaults::default());
        let check_permit = pool.permit(1).await.unwrap();
        assert!(check_permit.try_pin(bad_id).is_none());
        drop(check_permit);
        assert!(pool.with(|s| s.frames.iter().all(|fr| fr.buf.is_some())));

        // Fix the page on disk; a later `load` must try again and succeed.
        let mut good_page = AlignedBuf::zeroed(PAGE_SIZE);
        hdr.page_lsn = wal.insert_position();
        hdr.write_to(&mut good_page);
        good_page[32..40].copy_from_slice(&2020_u64.to_le_bytes());
        PageCodec::new([3; 16]).seal(bad_slot, &mut good_page);
        write_all(
            e.disk(),
            &|| Ok(f),
            &|e| e,
            slot_offset(bad_slot),
            good_page,
        )
        .await
        .0
        .unwrap();
        assert_eq!(value(&pool, 20).await, Ok(2020));
        close(pool, wal).await;
    });
}

/// Q3 & Q4: When `fsync` fails while both a file growth (`allocate`) and
/// `flush_before` wait for their fsyncs, neither returns success and the log
/// stops.
#[test]
fn failed_fsync_during_concurrent_growth_and_flush() {
    run(4, |e| async move {
        let (pool, wal) = start(&e, 20, unlimited()).await;
        // Let the log finish creating its initial spare segments first.
        e.sleep(Duration::from_millis(100)).await;
        make(&pool, 50).await;
        wal.wait_durable(wal.insert_position()).await.unwrap();
        e.sim_disk().set_faults(DiskFaults {
            fsync_error_ppm: 1_000_000,
            ..DiskFaults::default()
        });
        let p1 = pool.clone();
        let growing = e.spawn(async move { grow(&p1, 9).await });
        let flushing = pool.flush_before(pool.begin_checkpoint()).await;
        let grown = growing.await;
        let expected = PoolError::Io {
            operation: "fsync",
            cause: SysError::Io,
        };
        assert_eq!(flushing, Err(expected.clone()));
        assert_eq!(grown, Err(expected));
        assert!(matches!(wal.check(), Err(WalError::Stopped { .. })));
        let _ = pool.close().await;
        let _ = wal.close().await;
    });
}

/// Redo must refuse mapping records that `allocate` cannot produce: `INIT`
/// carrying a non-empty `Base::Image`, and `INIT` (`Base::Empty`) wiping an
/// already-populated mapping page in memory so a subsequent `SET` changes an
/// entry's slot.
#[test]
fn mapping_redo_refuses_reinit_and_forged_image_and_overwrite_entry() {
    use crate::mapping::{INIT, RM_MAPPING, SET, node, set_body};
    use columnite_wal::record::{Record, Seed, stamp};
    run(1, |e| async move {
        let (pool, wal) = start(&e, 16, unlimited()).await;
        assert_eq!(grow(&pool, 1).await, Ok(1));
        let redo = pool.begin_checkpoint();
        pool.flush_before(redo).await.unwrap();
        close(pool, wal).await;

        let log = LogId {
            cluster_id: [3; 16],
            timeline: 1,
            geometry: Geometry::new(128 << 10).unwrap(),
        };
        let seed = Seed::new(&log);
        let file = e.disk().open(FILE).await.unwrap();
        let make_rec = |id, slot, base: Base<'_>, kind, change_body: &[u8], at: Lsn| {
            let images = matches!(base, Base::Image(_));
            let body = encode(id, slot, base, change_body);
            let mut bytes = Vec::new();
            header(RM_MAPPING, kind, images)
                .append_to(&body, &mut bytes)
                .unwrap();
            stamp(seed, &mut bytes, at, 0, at);
            Record::decode(seed, &bytes, at).unwrap().bytes().to_vec()
        };
        let leaf1 = node(1, 1);
        let slot10 = Slot::new(10).unwrap();
        let mut accepted = Vec::new();
        // Each case gets a pool of its own: a refused record stops it.
        for case in 0..2 {
            let config = Config {
                file,
                codec: PageCodec::new([3; 16]),
                budget: unlimited(),
                max_frames: 16,
                grow_by: 4 * PAGE_SIZE as u64,
                apply,
                check: |_| None,
            };
            let geometry = Geometry::new(128 << 10).unwrap();
            let end = Lsn::new(redo.get() + (1 << 20));
            let pool = Pool::start(&e, config, redo, end, geometry);
            let permit = pool.permit(2).await.unwrap();
            let mut at = redo;
            let redo_one = async |raw: Vec<u8>, at: &mut Lsn| {
                let rec = Record::decode(seed, &raw, *at).unwrap();
                *at = rec.end();
                pool.redo(&permit, &rec).await.is_ok()
            };
            if case == 0 {
                // An INIT with an image whose type byte is 0 but whose body
                // holds an entry mapping PageId(1018) to slot 3 (PageId 1's).
                let mut forged = vec![0_u8; IMAGE];
                forged[6..8].copy_from_slice(&1_u16.to_le_bytes());
                forged[16..24].copy_from_slice(&leaf1.get().to_le_bytes());
                forged[32..40].copy_from_slice(&(0x03_u64 | 0x01_u64 << 48).to_le_bytes());
                let raw = make_rec(leaf1, slot10, Base::Image(&forged), INIT, &[], at);
                if redo_one(raw, &mut at).await {
                    accepted.push("INIT with Base::Image carrying forged duplicate-slot entry");
                }
            } else {
                // A leaf made and filled as an allocation does, then made
                // again from empty, and its entry given another slot.
                // Since broad review B1 the first `INIT` is refused already:
                // no allocation in its group gave slot 10 out.
                let raw = make_rec(leaf1, slot10, Base::Empty, INIT, &[], at);
                let made = redo_one(raw, &mut at).await;
                let raw = make_rec(leaf1, slot10, Base::Page, SET, &set_body(0, 1, 3), at);
                let made = made && redo_one(raw, &mut at).await;
                let raw = make_rec(leaf1, slot10, Base::Empty, INIT, &[], at);
                if made && redo_one(raw, &mut at).await {
                    let raw = make_rec(leaf1, slot10, Base::Page, SET, &set_body(0, 1, 11), at);
                    if redo_one(raw, &mut at).await {
                        accepted.push(
                            "INIT (Base::Empty) wiped existing mapping page and SET overwrote entry slot 3 -> 11",
                        );
                    }
                }
            }
            drop(permit);
            let _ = pool.close().await;
        }
        e.disk().close(file).await.unwrap();
        assert!(
            accepted.is_empty(),
            "redo accepted invalid mapping records: {accepted:?}"
        );
    });
}

/// Exhaustion of IDs or slots must fail with `53100` (P1-D3, P1-A14, P1-A16),
/// and a missing space page or root at open/read must fail with `XX001` (Q8, Q9).
#[test]
fn mapping_exhaustion_and_missing_root_sqlstates() {
    use crate::mapping::{END, END_SLOT, SPACE};
    let actual: Rc<RefCell<Vec<SqlState>>> = Rc::default();

    let out = Rc::clone(&actual);
    run(1, move |e| async move {
        let (pool, wal) = start_at(&e, 20, unlimited(), END - 1).await;
        assert_eq!(grow(&pool, 1).await, Ok(END - 1));
        let id_err = grow(&pool, 1).await.unwrap_err();
        assert_eq!(mapped(&pool, END - 1).await, Ok(END - 1));
        out.borrow_mut().push(id_err.sqlstate());
        close(pool, wal).await;
    });

    let out = Rc::clone(&actual);
    run(2, move |e| async move {
        let (pool, wal) = start_at(&e, 20, unlimited(), 1).await;
        {
            // Only an allocation logs counters, so the test sets them in
            // memory; nothing here is recovered.
            let permit = pool.permit(1).await.unwrap();
            let space = permit
                .load(SPACE, crate::mapping::space_slot())
                .await
                .unwrap();
            pool.with(|s| {
                let buf = s.frames[space.frame].buf.as_mut().unwrap();
                PageMut::new(buf).put_u64(40, END_SLOT);
            });
        }
        let slot_err = grow(&pool, 1).await.unwrap_err();
        out.borrow_mut().push(slot_err.sqlstate());
        close(pool, wal).await;
    });

    let out = Rc::clone(&actual);
    run(3, move |e| async move {
        let (pool, wal) = start_at(&e, 20, unlimited(), 1).await;
        // Truncate main.db to 1 slot (slot 0 only: space page in slot 1 and root in slot 2 missing).
        e.disk()
            .set_len(pool.0.config.file, PAGE_SIZE as u64)
            .await
            .unwrap();
        let missing_space = grow(&pool, 1).await.unwrap_err();
        let missing_root = mapped(&pool, 1).await.unwrap_err();
        out.borrow_mut().push(missing_space.sqlstate());
        out.borrow_mut().push(missing_root.sqlstate());
        close(pool, wal).await;
    });

    assert_eq!(
        *actual.borrow(),
        vec![
            SqlState::DISK_FULL,
            SqlState::DISK_FULL,
            SqlState::DATA_CORRUPTED,
            SqlState::DATA_CORRUPTED,
        ]
    );
}

/// Allocates `MAX_NEW` pages across leaf, level-2, last-ID and last-slot
/// boundaries under an exact pin budget (`MAX_NEW + ALLOCATION_PINS`) and
/// checks credit with forced full-page images on all existing mapping pages.
#[test]
fn mapping_boundaries_max_new_pins_and_credit() {
    use crate::mapping::{END, END_SLOT, FANOUT, SPACE};
    let max = MAX_NEW as u64;
    let exact_pins = MAX_NEW + ALLOCATION_PINS;
    for first in [FANOUT - 1, FANOUT * FANOUT - 1, END - max] {
        run(first, move |e| async move {
            let (pool, wal) = start_at(&e, exact_pins, unlimited(), first).await;
            let permit = pool.permit(exact_pins).await.unwrap();
            let new = permit.allocate(MAX_NEW).await.unwrap();
            if first == FANOUT * FANOUT - 1 {
                // Worst case: space + root + 2 level-2 nodes + 2 leaves = 6 mapping pins.
                assert_eq!(new.mapped.pins.len(), ALLOCATION_PINS);
            }
            // Force images on every existing page (space + root).
            let _ = pool.begin_checkpoint();
            let user_bytes = MAX_NEW * (change_len(0).unwrap() + change_len(8).unwrap());
            let credit = pool.credit_new(user_bytes, 0, &new).await.unwrap();
            pool.with_new(&[], new, credit, |w| {
                for i in 0..MAX_NEW {
                    w.init(i, 9, 1, &[]);
                    w.change(i, 9, 2, &(first + i as u64).to_le_bytes());
                }
                Ok::<_, ()>(())
            })
            .unwrap()
            .unwrap();
            drop(permit);
            for i in 0..max {
                assert_eq!(mapped(&pool, first + i).await, Ok(first + i));
            }
            close(pool, wal).await;
        });
    }
    // Last slot 2^32 - 1 (`Slot::MAX`): allocate MAX_NEW pages ending right at END_SLOT.
    run(99, move |e| async move {
        let (pool, wal) = start_at(&e, exact_pins, unlimited(), 1).await;
        // Start next_slot so MAX_NEW data pages + 2 fresh mapping nodes (L2_0, L1_0) reach END_SLOT.
        let first_slot = END_SLOT - max - 2;
        {
            // Only an allocation logs counters, so the test sets them in
            // memory; nothing here is recovered.
            let permit = pool.permit(1).await.unwrap();
            let space = permit
                .load(SPACE, crate::mapping::space_slot())
                .await
                .unwrap();
            pool.with(|s| {
                let buf = s.frames[space.frame].buf.as_mut().unwrap();
                PageMut::new(buf).put_u64(40, first_slot);
            });
        }
        assert_eq!(grow(&pool, MAX_NEW).await, Ok(1));
        assert_eq!(grow(&pool, 1).await, Err(PoolError::NoMorePages));
        assert_eq!(mapped(&pool, max).await, Ok(max));
        close(pool, wal).await;
    });
}

/// Checks `Allocation` field drop order (a synchronous waiter woken by `_turn`
/// must find fresh frames already vanished), `with_new` returning `Ok` or `Err`
/// without a change, and `with_new` failing before the closure runs.
#[test]
fn mapping_turn_drop_order_and_aborted_with_new() {
    use std::sync::Arc;
    use std::task::{Wake, Waker};

    thread_local! {
        static ON_WAKE: RefCell<Option<Box<dyn FnMut()>>> = const { RefCell::new(None) };
    }
    struct InlineWaker;
    impl Wake for InlineWaker {
        fn wake(self: Arc<Self>) {
            let cb = ON_WAKE.with(|cell| cell.borrow_mut().take());
            if let Some(mut f) = cb {
                f();
            }
        }
    }

    run(1, |e| async move {
        let (pool, wal) = start(&e, 30, unlimited()).await;
        let permit1 = pool.permit(2 + ALLOCATION_PINS).await.unwrap();
        let permit2 = pool.permit(2 + ALLOCATION_PINS).await.unwrap();

        // 1. Prime durable file growth and cached SPACE + root, then drop Allocation
        // while a second `allocate(2)` polls synchronously inside `_turn`'s wake.
        let alloc1 = permit1.allocate(2).await.unwrap();
        let mut fut2 = Box::pin(async move { permit2.allocate(2).await.map(|a| a.id(0).get()) });
        let waker = Waker::from(Arc::new(InlineWaker));
        assert!(
            fut2.as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
        let woke_result: Rc<RefCell<Option<Result<u64, PoolError>>>> = Rc::default();
        let woke_slot = Rc::clone(&woke_result);
        ON_WAKE.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move || {
                let noop = Waker::noop();
                if let Poll::Ready(r) = fut2.as_mut().poll(&mut Context::from_waker(noop)) {
                    *woke_slot.borrow_mut() = Some(r);
                }
            }));
        });
        drop(alloc1);
        assert_eq!(*woke_result.borrow(), Some(Ok(1)));

        // 2. Closure returns Ok without a change, and Err without a change.
        let before = wal.insert_position();
        let alloc_ok = permit1.allocate(2).await.unwrap();
        let credit = pool.credit_new(100, 0, &alloc_ok).await.unwrap();
        assert_eq!(
            pool.with_new(&[], alloc_ok, credit, |_| Ok::<_, ()>(7)),
            Ok(Ok((7, None)))
        );
        let alloc_err = permit1.allocate(2).await.unwrap();
        let credit = pool.credit_new(100, 0, &alloc_err).await.unwrap();
        assert_eq!(
            pool.with_new(&[], alloc_err, credit, |_| Err::<(), _>("no")),
            Ok(Err("no"))
        );
        assert_eq!(wal.insert_position(), before);
        assert_eq!(grow(&pool, 1).await, Ok(1));

        // 3. `with_new` fails before the closure runs because the log stopped.
        let alloc_stop = permit1.allocate(2).await.unwrap();
        let credit = pool.credit_new(100, 0, &alloc_stop).await.unwrap();
        wal.stop("write", "wal", SysError::Io);
        let mut ran = false;
        let res = pool.with_new(&[], alloc_stop, credit, |_| {
            ran = true;
            Ok::<_, ()>(())
        });
        assert!(res.is_err() && !ran);
        assert!(pool.with(|s| !s.allocating && !s.table.contains_key(&PageId::new(2))));
        drop(permit1);
        let _ = pool.close().await;
        let _ = wal.close().await;
    });
}

async fn reopen_with_redo(e: &SimEnv, log: LogId) -> (Pool<SimEnv>, Wal<SimEnv>, u64) {
    let file = e.disk().open(FILE).await.unwrap();
    let pre_len = e.disk().len(file).await.unwrap();
    let anchor = Anchor::new_log(log.geometry.segment_start(1).unwrap());
    let cfg = open::Config {
        log,
        buffer_limit: 256 << 10,
        budget: unlimited(),
    };
    let opening = Opening::start(e.clone(), cfg, anchor, anchor.redo, &mut |_| {})
        .await
        .unwrap();
    let pool = Pool::start(
        e,
        Config {
            file,
            codec: PageCodec::new([3; 16]),
            budget: unlimited(),
            max_frames: 20,
            grow_by: 8 * PAGE_SIZE as u64,
            apply,
            check: |_| None,
        },
        anchor.redo,
        opening.end(),
        log.geometry,
    );
    let permit = pool.permit(1).await.unwrap();
    let mut replay = opening.replay().unwrap();
    while let Some(groups) = replay.next().await.unwrap() {
        for rec in groups.records() {
            if rec.header().rm != 0 {
                pool.redo(&permit, &rec).await.unwrap();
            }
        }
    }
    drop(permit);
    let wal = opening.into_wal();
    pool.attach(wal.clone());
    (pool, wal, pre_len)
}

/// Kill the process between `allocate` and `fsync` of a growth, allocate in
/// the next opening, and crash: every slot mentioned in the WAL must lie
/// inside the durable length of the page file.
#[test]
fn mapping_kill_during_growth_and_crash_keeps_slots_in_file() {
    let mut caught_unfsynced_growth = 0;
    for crash_io in 1..=16 {
        for seed in 0..10 {
            let env = SimEnv::new(seed * 100 + crash_io, SimConfig::default());
            let geometry = Geometry::new(128 << 10).unwrap();
            let log = LogId {
                cluster_id: [3; 16],
                timeline: 1,
                geometry,
            };
            let e = env.clone();
            env.block_on(async move {
                e.disk().create_dir("wal").await.unwrap();
                open::create(&e, &log, &unlimited()).await.unwrap();
                let file = e.disk().create(FILE).await.unwrap();
                let mut bytes = vec![0_u8; PAGE_SIZE];
                bytes.extend(crate::mapping::initial(&PageCodec::new([3; 16]), 1));
                let buf = AlignedBuf::from_slice(&bytes);
                write_all(e.disk(), &|| Ok(file), &|e| e, 0, buf)
                    .await
                    .0
                    .unwrap();
                e.disk().fsync(file).await.unwrap();
                e.disk().close(file).await.unwrap();
                e.disk().sync_dir("").await.unwrap();
                let (pool, wal, _) = reopen_with_redo(&e, log).await;
                e.sim_disk().set_faults(DiskFaults {
                    crash_after_io: Some(e.sim_disk().io_count() + crash_io),
                    ..DiskFaults::default()
                });
                let _ = grow(&pool, 2).await;
                let _ = pool.close().await;
                let _ = wal.close().await;
            })
            .unwrap();
            env.kill();
            env.sim_disk().set_faults(DiskFaults::default());

            let e = env.clone();
            let pre_len = env
                .block_on(async move {
                    let (pool, wal, pre_len) = reopen_with_redo(&e, log).await;
                    grow(&pool, 2).await.unwrap();
                    wal.wait_durable(wal.insert_position()).await.unwrap();
                    pre_len
                })
                .unwrap();
            caught_unfsynced_growth += u32::from(pre_len > 3 * PAGE_SIZE as u64);

            env.crash();
            let e = env.clone();
            env.block_on(async move {
                let file = e.disk().open(FILE).await.unwrap();
                let durable_len = e.disk().len(file).await.unwrap();
                e.disk().close(file).await.unwrap();
                let anchor = Anchor::new_log(geometry.segment_start(1).unwrap());
                let cfg = open::Config {
                    log,
                    buffer_limit: 256 << 10,
                    budget: unlimited(),
                };
                let mut max_slot_end = 0_u64;
                let opening = Opening::start(e.clone(), cfg, anchor, anchor.redo, &mut |rec| {
                    if rec.header().rm != 0 {
                        let (_, slot, _, _) = decode(rec.header().page_images, rec.body()).unwrap();
                        max_slot_end = max_slot_end.max((slot.get() + 1) * PAGE_SIZE as u64);
                    }
                })
                .await
                .unwrap();
                opening.close().await;
                assert!(
                    max_slot_end > 3 * PAGE_SIZE as u64 && max_slot_end <= durable_len,
                    "max_slot_end={max_slot_end} > durable_len={durable_len} (crash_io={crash_io}, seed={seed})"
                );
            })
            .unwrap();
        }
    }
    assert!(caught_unfsynced_growth > 10, "{caught_unfsynced_growth}");
}

#[test]
fn second_close_does_not_return_while_writes_are_in_flight() {
    run(1, |e| async move {
        let (pool, wal) = start(&e, 4, unlimited()).await;
        make(&pool, 5).await;
        wal.wait_durable(wal.insert_position()).await.unwrap();
        e.sim_disk().set_faults(DiskFaults {
            slow_io_ppm: 1_000_000,
            ..DiskFaults::default()
        });
        let flushing = {
            let p = pool.clone();
            e.spawn(async move { p.flush_before(Lsn::new(u64::MAX)).await })
        };
        e.sleep(Duration::from_micros(1)).await;
        assert!(pool.with(|s| s.frames.iter().any(|f| f.id == page(5).0 && f.writing)));

        let first_done = Rc::new(Cell::new(false));
        let first_close = {
            let (p, done) = (pool.clone(), Rc::clone(&first_done));
            e.spawn(async move {
                let r = p.close().await;
                done.set(true);
                r
            })
        };
        e.sleep(Duration::from_micros(1)).await;

        // A second caller awaits `close()` to completion: all pool I/O must be
        // over before `close()` returns.
        pool.close().await.unwrap();
        // Every writer task has ended, with its I/O. Whether the first call
        // has run since is up to the scheduler.
        assert!(
            pool.with(|s| s.writing == 0 && s.frames.iter().all(|f| !f.writing)),
            "second Pool::close() returned while writer I/O was still in flight"
        );
        let _ = first_done.get();
        let _ = (first_close.await, flushing.await);
        wal.close().await.unwrap();
    });
}

#[test]
fn concurrent_close_during_read_wakes_every_closer() {
    run(1, |e| async move {
        let (pool, wal) = start(&e, 2, unlimited()).await;
        make(&pool, 5).await;
        make(&pool, 6).await;
        make(&pool, 7).await;
        pool.flush_before(pool.begin_checkpoint()).await.unwrap();
        let evicted = (5..=7)
            .find(|&n| !pool.with(|s| s.table.contains_key(&page(n).0)))
            .unwrap();
        e.sim_disk().set_faults(DiskFaults {
            slow_io_ppm: 1_000_000,
            ..DiskFaults::default()
        });
        let permit = pool.permit(1).await.unwrap();
        let mut load = Box::pin(permit.load(page(evicted).0, page(evicted).1));
        assert!(poll_fn(|cx| Poll::Ready(load.as_mut().poll(cx).is_pending())).await);
        assert_eq!(pool.with(|s| s.reads), 1);

        let c1 = {
            let p = pool.clone();
            e.spawn(async move { p.close().await })
        };
        e.sleep(Duration::from_micros(1)).await;
        let c2 = {
            let p = pool.clone();
            e.spawn(async move { p.close().await })
        };
        assert_eq!(c2.await, Ok(()));
        assert_eq!(c1.await, Ok(()));
        drop(load);
        drop(permit);
        wal.close().await.unwrap();
    });
}

#[test]
fn redo_rejects_corrupt_image_header_and_uncaches_failed_page() {
    use crate::page::{PAGE_FORMAT, PageHeader};
    use columnite_wal::record::{Record, Seed, stamp};
    run(1, |e| async move {
        let (pool, wal) = start(&e, 4, unlimited()).await;
        let redo = pool.begin_checkpoint();
        close(pool, wal).await;

        let log = LogId {
            cluster_id: [3; 16],
            timeline: 1,
            geometry: Geometry::new(128 << 10).unwrap(),
        };
        let seed = Seed::new(&log);
        let (id, slot) = page(5);
        let mut raw_img = vec![0u8; IMAGE];
        PageHeader::new(PageType::HotRow, id, Owner::SYSTEM).write_to(&mut raw_img);
        // Corrupt the header in the image: invalid owner 0x8000_0000 (index 0)
        // and invalid format 0.
        raw_img[6..8].copy_from_slice(&0u16.to_le_bytes());
        raw_img[24..28].copy_from_slice(&0x8000_0000_u32.to_le_bytes());
        assert_ne!(PAGE_FORMAT, 0);

        let body = encode(id, slot, Base::Image(&raw_img), &42_u64.to_le_bytes());
        let mut bytes = Vec::new();
        header(9, 2, true).append_to(&body, &mut bytes).unwrap();
        stamp(seed, &mut bytes, redo, 0, redo);
        let rec = Record::decode(seed, &bytes, redo).unwrap();

        let file = e.disk().open(FILE).await.unwrap();
        let config = Config {
            file,
            codec: PageCodec::new([3; 16]),
            budget: unlimited(),
            max_frames: 4,
            grow_by: 4 * PAGE_SIZE as u64,
            apply,
            check: |_| None,
        };
        let pool = Pool::start(
            &e,
            config,
            redo,
            Lsn::new(redo.get() + (1 << 20)),
            Geometry::new(128 << 10).unwrap(),
        );
        let permit = pool.permit(1).await.unwrap();
        let res = pool.redo(&permit, &rec).await;
        assert!(
            res.is_err(),
            "Pool::redo accepted and cached a corrupt page image header: {res:?}"
        );
        assert!(permit.try_pin(id).is_none());
        drop(permit);
        let _ = pool.close().await;
        e.disk().close(file).await.unwrap();
    });
}

#[test]
#[expect(
    clippy::should_panic_without_expect,
    reason = "any panic rejecting a foreign pin satisfies the contract"
)]
#[should_panic]
fn pin_from_another_pool_panics() {
    let e_a = SimEnv::new(1, SimConfig::default());
    let (_pool_a, _wal_a, _permit_a, pin_a) = e_a
        .block_on({
            let e = e_a.clone();
            async move {
                let (pool, wal) = start(&e, 4, unlimited()).await;
                make(&pool, 1).await;
                let permit = pool.permit(1).await.unwrap();
                let pin = permit.try_pin(page(1).0).unwrap();
                (pool, wal, permit, pin)
            }
        })
        .unwrap();

    let e_b = SimEnv::new(2, SimConfig::default());
    e_b.block_on({
        let e = e_b.clone();
        async move {
            let (pool_b, _wal_b) = start(&e, 4, unlimited()).await;
            make(&pool_b, 1).await;
            let credit_b = pool_b.credit(change_len(8).unwrap(), 1).await.unwrap();
            let _ = pool_b.with_write(&[&pin_a], credit_b, |w| {
                w.change(0, 9, 2, &999_u64.to_le_bytes());
                Ok::<_, ()>(())
            });
        }
    })
    .unwrap();
}

#[test]
#[should_panic(expected = "redo after recovery")]
fn redo_after_attach_always_panics() {
    use columnite_wal::record::{Record, Seed, stamp};
    run(1, |e| async move {
        let (pool, _wal) = start(&e, 4, unlimited()).await;
        let log = LogId {
            cluster_id: [3; 16],
            timeline: 1,
            geometry: Geometry::new(128 << 10).unwrap(),
        };
        let seed = Seed::new(&log);
        let at = Lsn::new(128 << 10);
        let body = encode(page(9).0, page(9).1, Base::Page, &7_u64.to_le_bytes());
        let mut bytes = Vec::new();
        header(9, 2, false).append_to(&body, &mut bytes).unwrap();
        stamp(seed, &mut bytes, at, 0, at);
        let rec = Record::decode(seed, &bytes, at).unwrap();
        let permit = pool.permit(1).await.unwrap();
        std::mem::forget(permit.0.clone());
        let _ = pool.redo(&permit, &rec).await;
    });
}

#[test]
#[expect(clippy::too_many_lines, reason = "end-to-end checkpoint and WAL scan")]
fn checkpoint_flushes_concurrent_change_and_logs_boundary_image() {
    use columnite_wal::scan::LogScanner;
    run(1, |e| async move {
        let (pool, wal) = start(&e, 2, unlimited()).await;
        make(&pool, 5).await;
        make(&pool, 6).await;
        wal.wait_durable(wal.insert_position()).await.unwrap();

        // Force page 5 to start writing its old value (5) slowly, then modify
        // it to 20 while `frame.writing` is true, before `begin_checkpoint`.
        e.sim_disk().set_faults(DiskFaults {
            slow_io_ppm: 1_000_000,
            ..DiskFaults::default()
        });
        let waiter_task = {
            let p = pool.clone();
            e.spawn(async move { make(&p, 7).await })
        };
        e.sleep(Duration::from_micros(1)).await;
        let target = pool
            .with(|s| s.frames.iter().find(|f| f.writing).map(|f| (f.id, f.slot)))
            .unwrap();
        {
            let permit = pool.permit(1).await.unwrap();
            let pin = permit.try_pin(target.0).unwrap();
            let credit = pool.credit(change_len(8).unwrap(), 1).await.unwrap();
            pool.with_write(&[&pin], credit, |w| {
                w.change(0, 9, 2, &20_u64.to_le_bytes());
                Ok::<_, ()>(())
            })
            .unwrap()
            .unwrap();
        }
        e.sim_disk().set_faults(DiskFaults::default());
        waiter_task.await;

        let redo = pool.begin_checkpoint();
        pool.flush_before(redo).await.unwrap();

        // Read `target` directly from disk: `flush_before` must have written 20.
        let check_file = e.disk().open(FILE).await.unwrap();
        let (r, raw) = e
            .disk()
            .read_at(
                check_file,
                slot_offset(target.1),
                AlignedBuf::zeroed(PAGE_SIZE),
            )
            .await;
        assert_eq!(r.unwrap(), PAGE_SIZE);
        e.disk().close(check_file).await.unwrap();
        PageCodec::new([3; 16])
            .verify(target.1, &raw, target.0)
            .unwrap();
        assert_eq!(Page::from_bytes(&raw).unwrap().u64_at(32), 20);

        // Now place a change on page 6 so its `page_lsn` equals `boundary_redo`
        // (`page_lsn == image_from`), then change pages 5 and 6 together.
        {
            let permit = pool.permit(2).await.unwrap();
            let p5 = permit.load(page(5).0, page(5).1).await.unwrap();
            let p6 = permit.load(page(6).0, page(6).1).await.unwrap();
            let credit = pool.credit(change_len(8).unwrap(), 1).await.unwrap();
            pool.with_write(&[&p6], credit, |w| {
                w.change(0, 9, 2, &61_u64.to_le_bytes());
                Ok::<_, ()>(())
            })
            .unwrap()
            .unwrap();
            let boundary_redo = pool.begin_checkpoint();
            assert_eq!(p6.read(|p| p.page_lsn()).unwrap(), boundary_redo);

            let credit = pool.credit(3 * change_len(8).unwrap(), 2).await.unwrap();
            let ((), group_end) = pool
                .with_write(&[&p5, &p6], credit, |w| {
                    w.change(0, 9, 2, &55_u64.to_le_bytes());
                    w.change(1, 9, 2, &62_u64.to_le_bytes());
                    w.change(1, 9, 2, &63_u64.to_le_bytes());
                    Ok::<_, ()>(())
                })
                .unwrap()
                .unwrap();
            let group_end = group_end.unwrap();
            let lsn5 = p5.read(|p| p.page_lsn()).unwrap();
            let lsn6 = p6.read(|p| p.page_lsn()).unwrap();
            assert!(lsn5 > boundary_redo && lsn5 < lsn6);
            assert_eq!(lsn6, group_end);

            let ckpt = wal.checkpoint(Vec::new).await.unwrap();
            let geometry = Geometry::new(128 << 10).unwrap();
            let log = LogId {
                cluster_id: [3; 16],
                timeline: 1,
                geometry,
            };
            let anchor = Anchor {
                undo_from: boundary_redo,
                redo: boundary_redo,
                end: ckpt.end,
                crc: ckpt.crc,
            };
            let mut scanner = LogScanner::new(log, anchor).unwrap();
            let seg_file = e.disk().open("wal/0000000000000001.wal").await.unwrap();
            let (sr, seg_bytes) = e
                .disk()
                .read_at(seg_file, 0, AlignedBuf::zeroed(128 << 10))
                .await;
            assert_eq!(sr.unwrap(), 128 << 10);
            e.disk().close(seg_file).await.unwrap();
            let mut records = Vec::new();
            scanner
                .segment(1, &seg_bytes, &mut |r| {
                    if r.header().rm == 9 {
                        records.push((r.header().page_images, r.end()));
                    }
                })
                .unwrap();
            assert_eq!(records.len(), 3);
            assert_eq!(records[0], (true, lsn5));
            assert!(records[1].0, "page at page_lsn == image_from lacked image");
            assert_eq!(records[2], (false, lsn6));
        }
        close(pool, wal).await;
    });
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end liveness, drop and error phases"
)]
fn tight_pool_dropped_futures_ahead_of_log_and_inflight_read_on_error() {
    use crate::page::PageHeader;
    run(1, |e| async move {
        let budget = MemoryBudget::root("tight", Limit::Bytes(3 * PAGE_SIZE));
        let (pool, wal) = start(&e, 3, budget).await;

        // 1. Tight pool (cannot grow past 3 frames) under short I/O and 4 tasks.
        for n in 3..=8 {
            make(&pool, n).await;
        }
        pool.flush_before(pool.begin_checkpoint()).await.unwrap();
        e.sim_disk().set_faults(DiskFaults {
            short_io_ppm: 1_000_000,
            ..DiskFaults::default()
        });
        let mut workers = Vec::new();
        for t in 0..4_u64 {
            let p = pool.clone();
            workers.push(e.spawn(async move {
                for step in 0..4_u64 {
                    let n = 3 + ((t * 2 + step) % 6);
                    let permit = p.permit(if step % 2 == 0 { 3 } else { 1 }).await.unwrap();
                    let pin = match permit.try_pin(page(n).0) {
                        Some(pin) => pin,
                        None => permit.load(page(n).0, page(n).1).await.unwrap(),
                    };
                    let credit = p.credit(change_len(8).unwrap(), 1).await.unwrap();
                    let v = 100 + t * 10 + step;
                    p.with_write(&[&pin], credit, |w| {
                        w.change(0, 9, 2, &v.to_le_bytes());
                        Ok::<_, ()>(())
                    })
                    .unwrap()
                    .unwrap();
                }
            }));
        }
        for w in workers {
            w.await;
        }
        pool.flush_before(pool.begin_checkpoint()).await.unwrap();
        assert!(pool.with(|s| s.frames.iter().all(|f| f.buf.is_some())));

        // 2. Drop permit, frame-wait load, in-flight I/O load, and flush_before at first Pending.
        e.sim_disk().set_faults(DiskFaults {
            slow_io_ppm: 1_000_000,
            ..DiskFaults::default()
        });
        {
            let hold = pool.permit(3).await.unwrap();
            let mut dropped_permit = Box::pin(pool.permit(1));
            assert!(poll_fn(|cx| Poll::Ready(dropped_permit.as_mut().poll(cx).is_pending())).await);
            drop(dropped_permit);

            // Dirty all 3 frames and hold pins on 3 frames so a 4th load waits in `frames_wanted`.
            let p1 = hold.load(page(3).0, page(3).1).await.unwrap();
            let p2 = hold.load(page(4).0, page(4).1).await.unwrap();
            let p3 = hold.load(page(5).0, page(5).1).await.unwrap();
            drop((p1, p2, p3, hold));
        }
        {
            let permit = pool.permit(1).await.unwrap();
            let evicted = (3..=8)
                .find(|&n| permit.try_pin(page(n).0).is_none())
                .unwrap();
            let mut dropped_load = Box::pin(permit.load(page(evicted).0, page(evicted).1));
            assert!(poll_fn(|cx| Poll::Ready(dropped_load.as_mut().poll(cx).is_pending())).await);
            drop(dropped_load);
            drop(permit);
        }
        {
            make(&pool, 9).await;
            let mut dropped_flush = Box::pin(pool.flush_before(pool.begin_checkpoint()));
            assert!(poll_fn(|cx| Poll::Ready(dropped_flush.as_mut().poll(cx).is_pending())).await);
            drop(dropped_flush);
        }
        e.sim_disk().set_faults(DiskFaults::default());
        e.sleep(Duration::from_millis(50)).await;
        pool.with(|s| {
            assert_eq!(s.permitted, 0);
            assert!(s.permits.waiting.is_empty());
            assert!(s.frames_wanted.waiting.is_empty());
            assert!(s.flush.is_none());
            assert_eq!(s.reads, 0);
            assert!(s.frames.iter().all(|f| f.buf.is_some()));
        });
        pool.flush_before(pool.begin_checkpoint()).await.unwrap();

        // 3. AheadOfLog page with two concurrent waiters is never cached and can be retried.
        let (ahead_id, ahead_slot) = page(12);
        let ahead_lsn = Lsn::new(wal.insert_position().get() + 8192);
        let write_slot = |lsn: Lsn, val: u64| {
            let mut raw = vec![0u8; PAGE_SIZE];
            let mut h = PageHeader::new(PageType::HotRow, ahead_id, Owner::SYSTEM);
            h.page_lsn = lsn;
            h.write_to(&mut raw);
            raw[32..40].copy_from_slice(&val.to_le_bytes());
            PageCodec::new([3; 16]).seal(ahead_slot, &mut raw);
            AlignedBuf::from_slice(&raw)
        };
        let f = e.disk().open(FILE).await.unwrap();
        write_all(
            e.disk(),
            &|| Ok(f),
            &|err| err,
            slot_offset(ahead_slot),
            write_slot(ahead_lsn, 123),
        )
        .await
        .0
        .unwrap();

        e.sim_disk().set_faults(DiskFaults {
            slow_io_ppm: 1_000_000,
            ..DiskFaults::default()
        });
        let w1 = {
            let p = pool.clone();
            e.spawn(async move { value(&p, 12).await })
        };
        let w2 = {
            let p = pool.clone();
            e.spawn(async move { value(&p, 12).await })
        };
        let expected_ahead = Err(PoolError::AheadOfLog {
            id: ahead_id,
            slot: ahead_slot,
            lsn: ahead_lsn,
        });
        assert_eq!(w1.await, expected_ahead);
        assert_eq!(w2.await, expected_ahead);
        assert!(pool.with(|s| !s.table.contains_key(&ahead_id)));

        e.sim_disk().set_faults(DiskFaults::default());
        write_all(
            e.disk(),
            &|| Ok(f),
            &|err| err,
            slot_offset(ahead_slot),
            write_slot(Lsn::ZERO, 777),
        )
        .await
        .0
        .unwrap();
        e.disk().close(f).await.unwrap();
        assert_eq!(value(&pool, 12).await, Ok(777));

        // 4. An in-flight read completing after an fsync error must also fail and not cache.
        let evicted = (3..=9)
            .find(|&n| !pool.with(|s| s.table.contains_key(&page(n).0)))
            .unwrap();
        e.sim_disk().set_faults(DiskFaults {
            slow_io_ppm: 1_000_000,
            ..DiskFaults::default()
        });
        let permit_r = pool.permit(1).await.unwrap();
        let mut inflight_load = Box::pin(permit_r.load(page(evicted).0, page(evicted).1));
        assert!(poll_fn(|cx| Poll::Ready(inflight_load.as_mut().poll(cx).is_pending())).await);
        e.sleep(Duration::from_micros(1)).await;
        assert_eq!(pool.with(|s| s.reads), 1);

        e.sim_disk().set_faults(DiskFaults {
            fsync_error_ppm: 1_000_000,
            ..DiskFaults::default()
        });
        let fsync_err = PoolError::Io {
            operation: "fsync",
            cause: SysError::Io,
        };
        assert_eq!(
            pool.flush_before(pool.begin_checkpoint()).await,
            Err(fsync_err.clone())
        );
        assert_eq!(pool.with(|s| s.reads), 1);
        assert_eq!(inflight_load.await.map(|_| ()), Err(fsync_err.clone()));
        drop(permit_r);
        assert!(pool.with(|s| !s.table.contains_key(&page(evicted).0)));
        assert!(matches!(wal.check(), Err(WalError::Stopped { .. })));
        assert_eq!(pool.close().await, Err(fsync_err));
        assert!(wal.close().await.is_err());
    });
}

#[test]
#[should_panic(expected = "a credit of another log")]
fn a_credit_of_another_log_panics() {
    let e_a = SimEnv::new(1, SimConfig::default());
    let (_pool_a, _wal_a, credit_a) = e_a
        .block_on({
            let e = e_a.clone();
            async move {
                let (pool, wal) = start(&e, 4, unlimited()).await;
                let credit = pool.credit(change_len(8).unwrap(), 1).await.unwrap();
                (pool, wal, credit)
            }
        })
        .unwrap();
    let e_b = SimEnv::new(2, SimConfig::default());
    e_b.block_on({
        let e = e_b.clone();
        async move {
            let (_pool_b, wal_b) = start(&e, 4, unlimited()).await;
            let _ = wal_b.begin(credit_a);
        }
    })
    .unwrap();
}

#[test]
#[should_panic(expected = "attached twice")]
fn attaching_twice_panics() {
    run(1, |e| async move {
        let (pool, wal) = start(&e, 4, unlimited()).await;
        pool.attach(wal);
    });
}

/// A task that polls a load again and again waits once (review 5B).
#[test]
fn a_load_polled_often_waits_once() {
    run(1, |e| async move {
        let (pool, wal) = start(&e, 2, unlimited()).await;
        for n in 5..=7 {
            make(&pool, n).await;
        }
        pool.flush_before(pool.begin_checkpoint()).await.unwrap();
        let evicted = (5..=7)
            .find(|&n| !pool.with(|s| s.table.contains_key(&page(n).0)))
            .unwrap();
        e.sim_disk().set_faults(DiskFaults {
            slow_io_ppm: 1_000_000,
            ..DiskFaults::default()
        });
        let (first, second) = (pool.permit(1).await.unwrap(), pool.permit(1).await.unwrap());
        let mut loading = Box::pin(first.load(page(evicted).0, page(evicted).1));
        assert!(poll_fn(|cx| Poll::Ready(loading.as_mut().poll(cx).is_pending())).await);
        let mut waiting = Box::pin(second.load(page(evicted).0, page(evicted).1));
        for _ in 0..5 {
            assert!(poll_fn(|cx| Poll::Ready(waiting.as_mut().poll(cx).is_pending())).await);
        }
        let waiters = pool.with(|s| s.frames.iter().map(|f| f.waiting.len()).max());
        assert_eq!(waiters, Some(1));
        e.sim_disk().set_faults(DiskFaults::default());
        drop(loading.await.unwrap());
        drop(waiting.await.unwrap());
        drop((first, second));
        close(pool, wal).await;
    });
}

/// Across leaf, level-2 and end-of-range boundaries, `MAX_NEW` pages fit in
/// `MAX_NEW + ALLOCATION_PINS` pins and `Allocation::cost` covers every
/// mapping record and full-page image.
#[test]
fn mapping_boundaries_max_new_pins_and_credit_b() {
    use crate::mapping::{END, FANOUT, SPACE, node};
    let max_pins = MAX_NEW + ALLOCATION_PINS;
    for first in [FANOUT - 1, FANOUT * FANOUT - 1, END - MAX_NEW as u64] {
        for warm in [false, true] {
            if warm && first + MAX_NEW as u64 == END {
                continue;
            }
            let start_id = if warm { first - 1 } else { first };
            run(first ^ u64::from(warm), move |e| async move {
                let (pool, wal) = start_at(&e, max_pins, unlimited(), start_id).await;
                if warm {
                    assert_eq!(grow(&pool, 1).await, Ok(start_id));
                    pool.flush_before(pool.begin_checkpoint()).await.unwrap();
                }
                let _ = pool.begin_checkpoint();
                let permit = pool.permit(max_pins).await.unwrap();
                let new = permit.allocate(MAX_NEW).await.unwrap();
                assert_eq!((new.id(0).get(), new.len()), (first, MAX_NEW));
                let user_bytes = MAX_NEW * 2 * change_len(8).unwrap();
                let credit = pool.credit_new(user_bytes, 0, &new).await.unwrap();
                let done = pool
                    .with_new(&[], new, credit, |w| {
                        for i in 0..MAX_NEW {
                            w.init(i, 9, 1, &[]);
                            w.change(i, 9, 2, &(first + i as u64).to_le_bytes());
                        }
                        Ok::<_, ()>(())
                    })
                    .unwrap();
                assert!(done.unwrap().1.is_some());
                drop(permit);

                pool.flush_before(pool.begin_checkpoint()).await.unwrap();
                let evict = pool.permit(max_pins).await.unwrap();
                drop(evict);
                for id in first..first + MAX_NEW as u64 {
                    assert_eq!(mapped(&pool, id).await, Ok(id));
                }
                for unmapped in [0, start_id - 1, END, SPACE.get(), node(1, 0).get()] {
                    assert_eq!(
                        mapped(&pool, unmapped).await,
                        Err(PoolError::Unmapped(PageId::new(unmapped)))
                    );
                }
                close(pool, wal).await;
            });
        }
    }
}

/// Dropping `allocate` at any poll step, dropping a completed `Allocation`, or
/// leaving `with_new` without a change releases every fresh frame before the
/// turn ends and reuses the exact same first ID.
#[test]
fn allocations_that_drop_or_abort_at_every_step() {
    use crate::mapping::FANOUT;
    let first = FANOUT * FANOUT - 1;
    run(7, move |e| async move {
        let (pool, wal) = start_at(&e, 20, unlimited(), first).await;
        for max_polls in 1..=16 {
            let permit = pool.permit(4 + ALLOCATION_PINS).await.unwrap();
            {
                let mut fut = Box::pin(permit.allocate(4));
                let mut done = None;
                for _ in 0..max_polls {
                    let step = poll_fn(|cx| match fut.as_mut().poll(cx) {
                        Poll::Ready(res) => Poll::Ready(Some(res)),
                        Poll::Pending => Poll::Ready(None),
                    })
                    .await;
                    if let Some(res) = step {
                        done = Some(res.unwrap());
                        break;
                    }
                    e.sleep(Duration::from_micros(5)).await;
                }
                if let Some(alloc) = done {
                    assert_eq!(alloc.id(0).get(), first);
                }
            }
            drop(permit);
            pool.with(|state| {
                assert!(!state.allocating, "turn leaked after {max_polls} polls");
                assert!(
                    state.frames.iter().all(|f| f.contents != Contents::Fresh),
                    "fresh frame leaked after {max_polls} polls"
                );
            });
        }

        // Completed `Allocation` passed to `with_new` that returns `Ok` or `Err`
        // without changing any page must log nothing and free the IDs.
        let before = wal.insert_position();
        for abort in [false, true] {
            let permit = pool.permit(2 + ALLOCATION_PINS).await.unwrap();
            let new = permit.allocate(2).await.unwrap();
            assert_eq!(new.id(0).get(), first);
            let credit = pool.credit_new(200, 0, &new).await.unwrap();
            let res = pool
                .with_new(&[], new, credit, |_| {
                    if abort { Err("restart") } else { Ok(42) }
                })
                .unwrap();
            if abort {
                assert_eq!(res, Err("restart"));
            } else {
                assert_eq!(res, Ok((42, None)));
            }
            assert_eq!(wal.insert_position(), before);
        }

        assert_eq!(grow(&pool, 4).await, Ok(first));
        for id in first..first + 4 {
            assert_eq!(mapped(&pool, id).await, Ok(id));
        }
        close(pool, wal).await;
    });
}

/// Redo must refuse mapping records that `allocate` can never produce with
/// `XX001`: `INIT` carrying an image with pre-populated entries, `INIT` on the
/// level-3 root, and `SET` of page ID 0.
#[test]
#[expect(clippy::too_many_lines, reason = "the reviewer's test, kept whole")]
fn mapping_redo_refuses_root_init_image_init_and_page_zero() {
    use crate::mapping::{INIT, RM_MAPPING, ROOT_LEVEL, SET, node, root_slot, set_body};
    use columnite_wal::record::{Record, Seed, stamp};
    // Adapted: a refused record stops the pool, so each case has its own.
    for case in 0..3 {
        run(11 + case, move |e| async move {
            let geometry = Geometry::new(128 << 10).unwrap();
            let log = LogId {
                cluster_id: [3; 16],
                timeline: 1,
                geometry,
            };
            let seed = Seed::new(&log);
            let mut at = geometry.segment_start(1).unwrap();
            let end = Lsn::new(at.get() + (1 << 20));
            let file = e.disk().create(FILE).await.unwrap();
            let pages = crate::mapping::initial(&PageCodec::new([3; 16]), 1);
            let buf = AlignedBuf::from_slice(&pages);
            write_all(e.disk(), &|| Ok(file), &|e| e, PAGE_SIZE as u64, buf)
                .await
                .0
                .unwrap();
            let config = Config {
                file,
                codec: PageCodec::new([3; 16]),
                budget: unlimited(),
                max_frames: 8,
                grow_by: 4 * PAGE_SIZE as u64,
                apply,
                check: |_| None,
            };
            let pool = Pool::start(&e, config, at, end, geometry);
            let permit = pool.permit(2).await.unwrap();

            let make_record =
                |id: PageId, slot: Slot, base: Base<'_>, kind: u8, body: &[u8], lsn: Lsn| {
                    let images = matches!(base, Base::Image(_));
                    let encoded = encode(id, slot, base, body);
                    let mut bytes = Vec::new();
                    header(RM_MAPPING, kind, images)
                        .append_to(&encoded, &mut bytes)
                        .unwrap();
                    stamp(seed, &mut bytes, lsn, 0, lsn);
                    bytes
                };

            let mut accepted = Vec::new();

            if case == 0 {
                // 1. `INIT` with a full-page image (`image[4] == 0`) smuggling a
                // pre-allocated entry into `node(1, 0)`.
                let mut forged = vec![0u8; IMAGE];
                forged[6..8].copy_from_slice(&1u16.to_le_bytes());
                forged[16..24].copy_from_slice(&node(1, 0).get().to_le_bytes());
                forged[32..40].copy_from_slice(&(0x63u64 | 1 << 48).to_le_bytes());
                let raw = make_record(
                    node(1, 0),
                    Slot::new(5).unwrap(),
                    Base::Image(&forged),
                    INIT,
                    &[],
                    at,
                );
                let record = Record::decode(seed, &raw, at).unwrap();
                at = record.end();
                if !pool
                    .redo(&permit, &record)
                    .await
                    .is_err_and(|err| err.sqlstate() == SqlState::DATA_CORRUPTED)
                {
                    accepted.push("forged image INIT");
                }
            }

            if case == 1 {
                // 2. `INIT` on the level-3 root in slot 2 (`allocate` never creates it).
                let raw = make_record(node(ROOT_LEVEL, 0), root_slot(), Base::Empty, INIT, &[], at);
                let record = Record::decode(seed, &raw, at).unwrap();
                at = record.end();
                if !pool
                    .redo(&permit, &record)
                    .await
                    .is_err_and(|err| err.sqlstate() == SqlState::DATA_CORRUPTED)
                {
                    accepted.push("level-3 root INIT");
                }
            }

            if case == 2 {
                // 3. `SET` mapping entry 0 of leaf 0 (page ID 0).
                let raw = make_record(
                    node(1, 0),
                    Slot::new(5).unwrap(),
                    Base::Empty,
                    INIT,
                    &[],
                    at,
                );
                let init_leaf = Record::decode(seed, &raw, at).unwrap();
                at = init_leaf.end();
                // Refused since broad review B1: no allocation gave slot 5.
                let made = pool.redo(&permit, &init_leaf).await.is_ok();
                let raw = make_record(
                    node(1, 0),
                    Slot::new(5).unwrap(),
                    Base::Page,
                    SET,
                    &set_body(0, 1, 7),
                    at,
                );
                let set_zero = Record::decode(seed, &raw, at).unwrap();
                if made
                    && !pool
                        .redo(&permit, &set_zero)
                        .await
                        .is_err_and(|err| err.sqlstate() == SqlState::DATA_CORRUPTED)
                {
                    accepted.push("SET of page ID 0");
                }
            }

            drop(permit);
            let _ = pool.close().await;
            e.disk().close(file).await.unwrap();
            assert!(accepted.is_empty(), "redo accepted: {accepted:?}");
        });
    }
}

/// Exhausting either the 1,018^3 page IDs or the 2^32 slots leaves existing
/// pages readable, logs nothing, and reports SQLSTATE `53100` (P1-D3, P1-A14,
/// P1-A16).
#[test]
fn mapping_exhaustion_sqlstate_is_53100_at_id_and_slot_limits() {
    use crate::mapping::{END, END_SLOT, SPACE};
    run(13, |e| async move {
        let (pool, wal) = start_at(&e, 20, unlimited(), 1).await;
        assert_eq!(grow(&pool, 1).await, Ok(1));

        // Advance `next_slot` to `END_SLOT - 1` (`Slot::MAX`) while leaf 0 exists.
        // Only an allocation logs counters, so the test sets them in memory
        // (adapted: try_pin no longer returns a mapping page).
        let permit = pool.permit(1).await.unwrap();
        let space = permit
            .load(SPACE, crate::mapping::space_slot())
            .await
            .unwrap();
        pool.with(|state| {
            let buf = state.frames[space.frame].buf.as_mut().unwrap();
            buf[40..48].copy_from_slice(&(END_SLOT - 1).to_le_bytes());
        });
        drop((space, permit));

        let before = wal.insert_position();
        let too_many = grow(&pool, 2).await.unwrap_err();
        assert_eq!(wal.insert_position(), before);
        assert_eq!(mapped(&pool, 1).await, Ok(1));

        // The very last valid slot (`2^32 - 1`) can still be allocated and read.
        assert_eq!(grow(&pool, 1).await, Ok(2));
        pool.flush_before(pool.begin_checkpoint()).await.unwrap();
        let evict = pool.permit(20).await.unwrap();
        drop(evict);
        assert_eq!(mapped(&pool, 2).await, Ok(2));

        let before = wal.insert_position();
        let slot_exhausted = grow(&pool, 1).await.unwrap_err();
        assert_eq!(wal.insert_position(), before);
        assert_eq!(mapped(&pool, 1).await, Ok(1));
        assert_eq!(mapped(&pool, 2).await, Ok(2));
        close(pool, wal).await;

        assert_eq!(too_many.sqlstate(), SqlState::DISK_FULL, "{too_many}");
        assert_eq!(
            slot_exhausted.sqlstate(),
            SqlState::DISK_FULL,
            "{slot_exhausted}"
        );
    });
    run(14, |e| async move {
        let (pool, wal) = start_at(&e, 20, unlimited(), END).await;
        let id_exhausted = grow(&pool, 1).await.unwrap_err();
        close(pool, wal).await;
        assert_eq!(
            id_exhausted.sqlstate(),
            SqlState::DISK_FULL,
            "{id_exhausted}"
        );
    });
}

/// A second allocation on a permit whose first one lives would wait for
/// itself, so it panics (review 7B); after the first is dropped, it works.
#[test]
fn a_second_allocation_on_one_permit_panics() {
    run(15, |e| async move {
        let (pool, wal) = start_at(&e, 20, unlimited(), 1).await;
        let permit = pool.permit(2 + 2 * ALLOCATION_PINS).await.unwrap();
        drop(permit.allocate(1).await.unwrap());
        let first = permit.allocate(1).await.unwrap();
        let second = std::panic::AssertUnwindSafe(permit.allocate(1));
        let caught = std::panic::catch_unwind(|| {
            let mut second = Box::pin(second);
            let waker = std::task::Waker::noop();
            let _ = second
                .as_mut()
                .poll(&mut std::task::Context::from_waker(waker));
        });
        assert!(caught.is_err());
        drop((first, permit));
        assert_eq!(grow(&pool, 1).await, Ok(1));
        close(pool, wal).await;
    });
}

/// Redo gives no slot to two pages: an image at a slot that another page
/// took in this redo is corruption (broad review B1).
#[test]
fn redo_gives_no_slot_to_two_pages() {
    use columnite_wal::record::{Record, Seed, stamp};
    run(1, |e| async move {
        let (pool, wal) = start(&e, 8, unlimited()).await;
        let first = grow(&pool, 2).await.unwrap();
        let (one, two) = (PageId::new(first), PageId::new(first + 1));
        let (slot, image) = {
            let permit = pool.permit(1).await.unwrap();
            let slot = permit.mapped(one).await.unwrap().unwrap();
            let pin = permit.page(one).await.unwrap();
            (slot, pin.read(|p| p.bytes()[..IMAGE].to_vec()).unwrap())
        };
        let redo = pool.begin_checkpoint();
        pool.flush_before(redo).await.unwrap();
        close(pool, wal).await;

        let log = LogId {
            cluster_id: [3; 16],
            timeline: 1,
            geometry: Geometry::new(128 << 10).unwrap(),
        };
        let seed = Seed::new(&log);
        let file = e.disk().open(FILE).await.unwrap();
        let config = Config {
            file,
            codec: PageCodec::new([3; 16]),
            budget: unlimited(),
            max_frames: 4,
            grow_by: 4 * PAGE_SIZE as u64,
            apply,
            check: |_| None,
        };
        let end = Lsn::new(redo.get() + (1 << 20));
        let pool = Pool::start(&e, config, redo, end, Geometry::new(128 << 10).unwrap());
        let permit = pool.permit(1).await.unwrap();
        let mut at = redo;
        let mut results = Vec::new();
        for id in [one, two] {
            // The image of page one, claimed for both: the second ID is
            // refused, though slot one in the file holds page one intact.
            let mut forged = image.clone();
            forged[16..24].copy_from_slice(&id.get().to_le_bytes());
            let body = encode(id, slot, Base::Image(&forged), &[]);
            let mut bytes = Vec::new();
            header(9, 3, true).append_to(&body, &mut bytes).unwrap();
            stamp(seed, &mut bytes, at, 0, at);
            let record = Record::decode(seed, &bytes, at).unwrap();
            at = record.end();
            results.push(pool.redo(&permit, &record).await.map_err(|e| e.sqlstate()));
        }
        assert_eq!(results, [Ok(()), Err(SqlState::DATA_CORRUPTED)]);
        drop(permit);
        let _ = pool.close().await;
        e.disk().close(file).await.unwrap();
    });
}

/// An allocation whose operation changes nothing logs nothing and leaves
/// the mapping as it was, though its records were made first (broad review
/// B1).
#[test]
fn an_allocation_that_changes_nothing_leaves_the_mapping() {
    run(1, |e| async move {
        let (pool, wal) = start(&e, 16, unlimited()).await;
        grow(&pool, 1).await.unwrap();
        let permit = pool.permit(1 + ALLOCATION_PINS).await.unwrap();
        let before = permit.counters().await.unwrap();
        let position = wal.insert_position();
        let new = permit.allocate(1).await.unwrap();
        let first = new.id(0);
        let credit = pool
            .credit_new(change_len(0).unwrap(), 0, &new)
            .await
            .unwrap();
        let done = pool.with_new(&[], new, credit, |_| Err::<(), _>(()));
        assert_eq!(done.unwrap(), Err(()));
        assert_eq!(permit.counters().await.unwrap(), before);
        assert_eq!(wal.insert_position(), position);
        let again = permit.allocate(1).await.unwrap();
        assert_eq!(again.id(0), first);
        drop((again, permit));
        close(pool, wal).await;
    });
}

/// A page that fails the format check is refused as it is read, as damage
/// (broad review B1).
#[test]
fn a_page_that_fails_the_check_is_refused_as_it_is_read() {
    run(1, |e| async move {
        let (pool, wal) = start(&e, 8, unlimited()).await;
        make(&pool, 7).await;
        make(&pool, 8).await;
        let redo = pool.begin_checkpoint();
        pool.flush_before(redo).await.unwrap();
        close(pool, wal).await;

        let file = e.disk().open(FILE).await.unwrap();
        let config = Config {
            file,
            codec: PageCodec::new([3; 16]),
            budget: unlimited(),
            max_frames: 4,
            grow_by: 4 * PAGE_SIZE as u64,
            apply,
            check: |page| (page.u64_at(32) == 7).then_some("seven"),
        };
        let geometry = Geometry::new(128 << 10).unwrap();
        let end = Lsn::new(redo.get() + (1 << 20));
        let pool = Pool::start(&e, config, redo, end, geometry);
        assert_eq!(value(&pool, 8).await, Ok(8));
        let refused = value(&pool, 7).await.unwrap_err();
        assert_eq!(refused.sqlstate(), SqlState::DATA_CORRUPTED);
        assert!(refused.to_string().contains("seven"), "{refused}");
        let _ = pool.close().await;
        e.disk().close(file).await.unwrap();
    });
}

/// A space page that passes its checksum but gives out a slot in use is
/// refused before anything is allocated (broad review B1).
#[test]
fn an_allocation_refuses_a_slot_in_use() {
    use crate::mapping::SPACE;
    run(1, |e| async move {
        let (pool, wal) = start(&e, 16, unlimited()).await;
        grow(&pool, 3).await.unwrap();
        let permit = pool.permit(1).await.unwrap();
        let (_, next_slot) = permit.counters().await.unwrap();
        let space = permit.pin_cached(SPACE).unwrap();
        for slot in [3, next_slot - 1, next_slot] {
            pool.with(|s| {
                let buf = s.frames[space.frame].buf.as_mut().unwrap();
                PageMut::new(buf).put_u64(40, slot);
            });
            let grown = grow(&pool, 1).await;
            if slot == next_slot {
                assert!(grown.is_ok(), "{grown:?}");
            } else {
                assert_eq!(grown, Err(PoolError::Mapping(SPACE)), "slot {slot}");
            }
        }
        drop((space, permit));
        close(pool, wal).await;
    });
}

/// One crafted page record for [`replay_forged`]: page, slot, image (`None`
/// for empty), resource manager, kind and body.
type Forged = (PageId, Slot, Option<Vec<u8>>, u8, u8, Vec<u8>);

/// What [`replay_forged`] tells the forger: the two pages, the first one's
/// slot and image, and a slot inside the file that no page has.
struct Made {
    one: PageId,
    two: PageId,
    slot: Slot,
    image: Vec<u8>,
    free: Slot,
}

/// Makes a database with two pages and a checkpoint, then replays forged
/// records after its redo LSN, each in a recovery of its own, and ends the
/// recovery with [`Pool::check_slots`].
///
/// # Returns
/// Per record, how its recovery ended; and the two pages with the slot and
/// image of the first.
fn replay_forged(
    forge: impl FnOnce(Made) -> Vec<Forged> + 'static,
    check: Check,
) -> Vec<Result<(), SqlState>> {
    replay_forged_after(forge, check, |_| {})
}

/// [`replay_forged`], with something done to each pool before the record.
fn replay_forged_after(
    forge: impl FnOnce(Made) -> Vec<Forged> + 'static,
    check: Check,
    prepare: fn(&Pool<SimEnv>),
) -> Vec<Result<(), SqlState>> {
    use columnite_wal::record::{Record, Seed, stamp};
    let found = Rc::new(RefCell::new(Vec::new()));
    let out = Rc::clone(&found);
    run(1, |e| async move {
        let (pool, wal) = start(&e, 8, unlimited()).await;
        let first = grow(&pool, 2).await.unwrap();
        let (one, two) = (PageId::new(first), PageId::new(first + 1));
        let (slot, image, next_slot) = {
            let permit = pool.permit(1).await.unwrap();
            let slot = permit.mapped(one).await.unwrap().unwrap();
            let (_, next_slot) = permit.counters().await.unwrap();
            let pin = permit.page(one).await.unwrap();
            (
                slot,
                pin.read(|p| p.bytes()[..IMAGE].to_vec()).unwrap(),
                next_slot,
            )
        };
        let redo = pool.begin_checkpoint();
        pool.flush_before(redo).await.unwrap();
        close(pool, wal).await;
        let file = e.disk().open(FILE).await.unwrap();
        let slots = e.disk().len(file).await.unwrap() / PAGE_SIZE as u64;
        e.disk().close(file).await.unwrap();
        assert!(next_slot < slots, "the file has room beyond the pages");
        let free = Slot::new(next_slot).unwrap();

        let log = LogId {
            cluster_id: [3; 16],
            timeline: 1,
            geometry: Geometry::new(128 << 10).unwrap(),
        };
        let seed = Seed::new(&log);
        let made = Made {
            one,
            two,
            slot,
            image,
            free,
        };
        for (id, at, image, rm, kind, body) in forge(made) {
            let file = e.disk().open(FILE).await.unwrap();
            let config = Config {
                file,
                codec: PageCodec::new([3; 16]),
                budget: unlimited(),
                max_frames: 8,
                grow_by: 4 * PAGE_SIZE as u64,
                apply,
                check,
            };
            let end = Lsn::new(redo.get() + (1 << 20));
            let pool = Pool::start(&e, config, redo, end, Geometry::new(128 << 10).unwrap());
            prepare(&pool);
            let permit = pool.permit(1).await.unwrap();
            let base = image.as_deref().map_or(Base::Empty, Base::Image);
            let body = encode(id, at, base, &body);
            let mut bytes = Vec::new();
            header(rm, kind, image.is_some())
                .append_to(&body, &mut bytes)
                .unwrap();
            stamp(seed, &mut bytes, redo, 0, redo);
            let record = Record::decode(seed, &bytes, redo).unwrap();
            let done = match pool.redo(&permit, &record).await {
                Ok(()) => pool.check_slots(&permit).await,
                refused => refused,
            };
            out.borrow_mut().push(done.map_err(|e| e.sqlstate()));
            drop(permit);
            let _ = pool.close().await;
            e.disk().close(file).await.unwrap();
        }
    });
    found.take()
}

/// Redo keeps the space page and the mapping's pages to the mapping's
/// records, each at its own slot, and a type to the IDs it belongs to
/// (broad review A2).
#[test]
fn redo_keeps_pages_in_their_domain() {
    use crate::mapping::{SPACE, node, space_slot};
    let stamped = |image: &[u8], id: PageId| {
        let mut image = image.to_vec();
        image[16..24].copy_from_slice(&id.get().to_le_bytes());
        image
    };
    let root = node(ROOT_LEVEL, 0);
    let found = replay_forged(
        move |Made {
                  one,
                  two,
                  slot,
                  image,
                  ..
              }| {
            let mut mapping_type = image.clone();
            mapping_type[4] = PageType::Mapping as u8;
            let root_image = stamped(&mapping_type, root);
            vec![
                // The page as it is: accepted.
                (one, slot, Some(image.clone()), 9, 3, vec![]),
                // Another RM on the space page and on the mapping's root.
                (
                    SPACE,
                    space_slot(),
                    Some(stamped(&image, SPACE)),
                    9,
                    3,
                    vec![],
                ),
                (
                    root,
                    Slot::new(2).unwrap(),
                    Some(stamped(&image, root)),
                    9,
                    3,
                    vec![],
                ),
                // Another RM on the root, with the mapping's type.
                (root, Slot::new(2).unwrap(), Some(root_image), 9, 3, vec![]),
                // A page of rows at the slot of the space page or the root.
                (two, space_slot(), Some(stamped(&image, two)), 9, 3, vec![]),
                (
                    two,
                    Slot::new(2).unwrap(),
                    Some(stamped(&image, two)),
                    9,
                    3,
                    vec![],
                ),
                // The mapping's records on a page of rows.
                (
                    one,
                    slot,
                    Some(image.clone()),
                    RM_MAPPING,
                    crate::mapping::INIT,
                    vec![],
                ),
                // The mapping's type on a page of rows.
                (one, slot, Some(mapping_type), 9, 3, vec![]),
                // ID 0, and an ID beyond the mapping.
                (
                    PageId::new(0),
                    slot,
                    Some(stamped(&image, PageId::new(0))),
                    9,
                    3,
                    vec![],
                ),
            ]
        },
        |_| None,
    );
    let refused = Err(SqlState::DATA_CORRUPTED);
    assert_eq!(found[0], Ok(()));
    for (i, done) in found.iter().enumerate().skip(1) {
        assert_eq!(*done, refused, "record {i}");
    }
}

/// A page that redo put at a slot the mapping does not give it is refused
/// when redo ends (broad review A2).
#[test]
fn redo_checks_the_slots_at_its_end() {
    let found = replay_forged(
        |Made {
             one,
             two,
             slot,
             image,
             free,
         }| {
            let mut other = image.clone();
            other[16..24].copy_from_slice(&two.get().to_le_bytes());
            vec![
                (one, slot, Some(image), 9, 3, vec![]),
                // Page two at a free slot: the record passes, the end not.
                (two, free, Some(other), 9, 3, vec![]),
            ]
        },
        |_| None,
    );
    assert_eq!(found, [Ok(()), Err(SqlState::DATA_CORRUPTED)]);
}

/// A record that gives a page its type is checked as a read is: here the
/// `init` of an allocation, before its page gets a value (broad review A2).
#[test]
fn redo_checks_a_page_that_gets_its_type() {
    use columnite_wal::record::RM_LOG;
    let found = Rc::new(RefCell::new(Vec::new()));
    let out = Rc::clone(&found);
    run(1, |e| async move {
        let (pool, wal) = start(&e, 8, unlimited()).await;
        grow(&pool, 2).await.unwrap();
        close(pool, wal).await;
        let geometry = Geometry::new(128 << 10).unwrap();
        let checks: [Check; 2] = [
            |_| None,
            |page| {
                (page.page_type() == Some(PageType::HotRow) && page.u64_at(32) == 0)
                    .then_some("no value yet")
            },
        ];
        for check in checks {
            let log = LogId {
                cluster_id: [3; 16],
                timeline: 1,
                geometry,
            };
            let anchor = Anchor::new_log(geometry.segment_start(1).unwrap());
            let wal_cfg = open::Config {
                log,
                buffer_limit: 256 << 10,
                budget: MemoryBudget::root("log2", Limit::Unlimited),
            };
            let opening = Opening::start(e.clone(), wal_cfg, anchor, anchor.redo, &mut |_| {})
                .await
                .unwrap();
            let file = e.disk().open(FILE).await.unwrap();
            let config = Config {
                file,
                codec: PageCodec::new([3; 16]),
                budget: unlimited(),
                max_frames: 8,
                grow_by: 4 * PAGE_SIZE as u64,
                apply,
                check,
            };
            let recovered = Pool::start(&e, config, anchor.redo, opening.end(), geometry);
            let permit = recovered.permit(1).await.unwrap();
            let mut replay = opening.replay().unwrap();
            let mut done = Ok(());
            while let Some(groups) = replay.next().await.unwrap() {
                for rec in groups.records() {
                    if rec.header().rm != RM_LOG && done.is_ok() {
                        done = recovered.redo(&permit, &rec).await;
                    }
                }
            }
            if done.is_ok() {
                done = recovered.check_slots(&permit).await;
            }
            out.borrow_mut().push(done.map_err(|e| e.sqlstate()));
            drop((replay, permit));
            let _ = recovered.close().await;
            opening.close().await;
            e.disk().close(file).await.unwrap();
        }
    });
    assert_eq!(*found.borrow(), [Ok(()), Err(SqlState::DATA_CORRUPTED)]);
}

/// After `close`, the pages' memory goes back to the budget once no permit
/// is left: at once without one, else when the last goes (broad review B2).
#[test]
fn close_gives_the_memory_back_once_no_permit_is_left() {
    run(1, |e| async move {
        let budget = MemoryBudget::root("pool", Limit::Bytes(64 << 20));
        let (pool, wal) = start(&e, 16, budget.clone()).await;
        make(&pool, 7).await;
        assert!(budget.used() > 0);
        let permit = pool.permit(1).await.unwrap();
        let pin = permit.page(PageId::new(7)).await.unwrap();
        assert!(pool.close().await.is_ok());
        assert!(budget.used() > 0, "a pin is held");
        assert_eq!(pin.read(|p| p.u64_at(32)), Err(PoolError::Closed));
        drop(pin);
        assert!(budget.used() > 0, "its permit is still held");
        assert!(permit.try_pin(PageId::new(7)).is_none());
        drop(permit);
        assert_eq!(budget.used(), 0);
        let _ = wal.close().await;
    });
}

/// Gives pages back.
async fn give_back(pool: &Pool<SimEnv>, ids: &[u64]) {
    let ids: Vec<_> = ids.iter().map(|&id| PageId::new(id)).collect();
    let permit = pool.permit(RELEASE_PINS).await.unwrap();
    let release = permit.give_back(&ids).await.unwrap();
    let credit = pool.credit_release(0, 0, &release).await.unwrap();
    let done = pool.with_release(&[], release, credit, |_| Ok::<_, ()>(()));
    assert!(done.unwrap().unwrap().1.is_some(), "nothing was logged");
}

async fn free_pages(pool: &Pool<SimEnv>) -> Vec<u64> {
    let permit = pool.permit(1).await.unwrap();
    let ids = permit.free_pages().await.unwrap();
    ids.iter().map(|id| id.get()).collect()
}

/// Pages come from the end of the list, over two list pages, and those that
/// it lacks from the end of the file. The credit is exact, with images.
#[test]
fn free_pages_are_used_first() {
    run(1, |e| async move {
        let (pool, wal) = start(&e, 20, unlimited()).await;
        pool.limit_list(4);
        assert_eq!(grow(&pool, 10).await, Ok(1));
        give_back(&pool, &[2]).await;
        assert_eq!(free_pages(&pool).await, [2]);
        // Fills the first list page and begins another one.
        give_back(&pool, &[3, 4, 5]).await;
        give_back(&pool, &[6, 7, 8]).await;
        assert_eq!(free_pages(&pool).await, [7, 8, 2, 3, 4, 5, 6]);
        let before = pool.permit(1).await.unwrap().counters().await.unwrap();

        pool.begin_checkpoint();
        for (count, ids) in [(1, vec![8]), (3, vec![7, 5, 6]), (4, vec![3, 4, 2, 11])] {
            let permit = pool.permit(count + ALLOCATION_PINS).await.unwrap();
            let new = permit.allocate(count).await.unwrap();
            let got: Vec<_> = new.ids().iter().map(|id| id.get()).collect();
            assert_eq!(got, ids);
            let bytes = count * 2 * change_len(8).unwrap();
            let credit = pool.credit_new(bytes, 0, &new).await.unwrap();
            let done = pool.with_new(&[], new, credit, |w| {
                for (i, id) in ids.iter().enumerate() {
                    w.init(i, 9, 1, &[]);
                    // Nothing is left of what the page was.
                    assert!(w.page(i).bytes()[32..].iter().all(|&b| b == 0));
                    w.change(i, 9, 2, &id.to_le_bytes());
                }
                Ok::<_, ()>(())
            });
            done.unwrap().unwrap();
        }
        assert_eq!(free_pages(&pool).await, [0; 0]);
        let after = pool.permit(1).await.unwrap().counters().await.unwrap();
        assert_eq!(after, (before.0 + 1, before.1 + 1));
        for id in 1..=11 {
            assert_eq!(mapped(&pool, id).await, Ok(id));
        }
        close(pool, wal).await;
    });
}

/// An allocation that uses up the first list page, and a release that begins
/// one, leave everything as it is if they are dropped or their group changes
/// nothing.
#[test]
fn the_list_stays_if_nothing_happens() {
    run(1, |e| async move {
        let (pool, wal) = start(&e, 20, unlimited()).await;
        pool.limit_list(4);
        grow(&pool, 12).await.unwrap();
        give_back(&pool, &[2, 3, 4, 5]).await;
        give_back(&pool, &[6, 7, 8]).await;
        let free = free_pages(&pool).await;
        let start = wal.insert_position();
        for refused in [false, true] {
            let permit = pool.permit(3 + ALLOCATION_PINS).await.unwrap();
            let new = permit.allocate(3).await.unwrap();
            assert_eq!(new.id(1).get(), free[0], "the list page itself");
            if refused {
                let credit = pool.credit_new(0, 0, &new).await.unwrap();
                let done = pool.with_new(&[], new, credit, |_| Err::<(), _>("again"));
                assert_eq!(done.unwrap(), Err("again"));
            } else {
                drop(new);
            }
            drop(permit);
            assert_eq!(free_pages(&pool).await, free);

            let permit = pool.permit(RELEASE_PINS).await.unwrap();
            let ids = [9, 10, 11, 12].map(PageId::new);
            let release = permit.give_back(&ids).await.unwrap();
            if refused {
                let credit = pool.credit_release(0, 0, &release).await.unwrap();
                let done = pool.with_release(&[], release, credit, |_| Err::<(), _>("again"));
                assert_eq!(done.unwrap(), Err("again"));
            } else {
                drop(release);
            }
            drop(permit);
            assert_eq!(free_pages(&pool).await, free);
            assert_eq!(mapped(&pool, 10).await, Ok(10));
        }
        assert_eq!(wal.insert_position(), start);
        close(pool, wal).await;
    });
}

/// On a full disk, also right after an opening, when the pool does not know
/// yet how long the file is.
#[test]
fn free_pages_need_no_space() {
    run(1, |e| async move {
        let (pool, wal) = start(&e, 20, unlimited()).await;
        grow(&pool, 5).await.unwrap();
        give_back(&pool, &[2, 3, 4]).await;
        pool.with(|state| state.growth.durable = 0);
        e.sim_disk().set_faults(DiskFaults {
            capacity: Some(0),
            ..DiskFaults::default()
        });
        let permit = pool.permit(6 + ALLOCATION_PINS).await.unwrap();
        assert_eq!(permit.allocate(3).await.unwrap().len(), 3);
        assert_eq!(pool.with(|state| state.growth.durable), 0, "nobody asked");
        // Three more do not fit into the file as it is.
        assert!(matches!(permit.allocate(6).await, Err(PoolError::Full)));
        e.sim_disk().set_faults(DiskFaults::default());
        drop(permit);
        assert_eq!(free_pages(&pool).await.len(), 3);
        close(pool, wal).await;
    });
}

/// A page is freed and used again while somebody who has given up had asked
/// for it. The read ends in its frame, well or not.
#[test]
fn a_free_page_that_is_still_being_read() {
    for damaged in [false, true] {
        run(1, move |e| async move {
            let (pool, wal) = start(&e, 9, unlimited()).await;
            grow(&pool, 3).await.unwrap();
            pool.flush_before(pool.begin_checkpoint()).await.unwrap();
            give_back(&pool, &[2, 3]).await;
            let slot = {
                let permit = pool.permit(1).await.unwrap();
                permit.mapped(PageId::new(3)).await.unwrap().unwrap()
            };
            // Out of memory, as if others had needed the frame.
            pool.with(|state| {
                let at = state.table.remove(&PageId::new(3)).unwrap();
                state.evictable -= 1;
                state.release(at);
            });
            if damaged {
                let file = e.disk().open(FILE).await.unwrap();
                let buf = AlignedBuf::from_slice(&vec![7; PAGE_SIZE]);
                let (done, _) = e.disk().write_at(file, slot_offset(slot), buf).await;
                done.unwrap();
            }
            let permit = pool.permit(1).await.unwrap();
            let mut read = Box::pin(permit.load(PageId::new(3), slot));
            let waits = poll_fn(|cx| Poll::Ready(read.as_mut().poll(cx).is_pending()));
            assert!(waits.await);
            drop(read);
            drop(permit);
            assert!(pool.with(|state| state.reads == 1), "it is still read");
            let permit = pool.permit(1 + ALLOCATION_PINS).await.unwrap();
            let new = permit.allocate(1).await.unwrap();
            let id = if damaged { 4 } else { 3 };
            assert_eq!(new.id(0), PageId::new(id));
            drop((new, permit));
            assert_eq!(grow(&pool, 1).await, Ok(id));
            assert_eq!(mapped(&pool, id).await, Ok(id));
            close(pool, wal).await;
        });
    }
}

/// Neither the system root nor a page that does not exist is given back, and
/// a list that names pages in a wrong way is not used.
#[test]
fn a_wrong_list_is_refused() {
    run(1, |e| async move {
        let (pool, wal) = start(&e, 20, unlimited()).await;
        pool.limit_list(3);
        grow(&pool, 9).await.unwrap();
        for id in [0, 1, 10, SPACE.get()].map(PageId::new) {
            let permit = pool.permit(RELEASE_PINS).await.unwrap();
            let refused = permit.give_back(&[id]).await;
            assert!(matches!(refused, Err(PoolError::Unmapped(found)) if found == id));
        }
        give_back(&pool, &[2, 3, 4]).await;
        // Free already: the list page itself, and one on it.
        for id in [2, 3].map(PageId::new) {
            let permit = pool.permit(RELEASE_PINS).await.unwrap();
            let refused = permit.give_back(&[id]).await;
            assert!(matches!(refused, Err(PoolError::Mapping(found)) if found.get() == 2));
        }
        give_back(&pool, &[5, 6, 7]).await;
        // Page 6 is the first list page, with 7 on it; 2 is the second one.
        assert_eq!(free_pages(&pool).await, [6, 7, 2, 3, 4, 5]);
        let set = |id: u64, at: usize, value: u64| {
            pool.with(|state| {
                let frame = state.table[&PageId::new(id)];
                let buf = state.frames[frame].buf.as_mut().unwrap();
                let old = Page::new(buf).u64_at(at);
                PageMut::new(buf).put_u64(at, value);
                old
            })
        };
        for (id, at, value, damaged) in [
            // An ID that was not given out, the root, the list page itself.
            (6, 48, 10, 6),
            (6, 48, 1, 6),
            (6, 48, 6, 6),
            // The next one has another type, or none.
            (6, 32, 8, 8),
            (6, 32, 0, 6),
            // The same ID on both.
            (2, 64, 7, 2),
        ] {
            let old = set(id, at, value);
            let permit = pool.permit(3 + ALLOCATION_PINS).await.unwrap();
            let refused = permit.allocate(3).await.err();
            assert_eq!(
                refused,
                Some(PoolError::Mapping(PageId::new(damaged))),
                "{id} {at}"
            );
            set(id, at, old);
        }
        let permit = pool.permit(3 + ALLOCATION_PINS).await.unwrap();
        assert!(permit.allocate(3).await.is_ok());
        drop(permit);
        close(pool, wal).await;
    });
}

/// In redo a page that exists starts from empty only if its group has taken
/// it from the list or made it a list page, and only at its own slot
/// (P2-A10).
#[test]
fn redo_starts_pages_again_only_if_they_were_free() {
    use crate::mapping::{LIST, numbers};
    let forge = |Made { two, slot, .. }: Made| {
        let own = Slot::new(slot.get() + 1).unwrap();
        let list = |slot, body: [u64; 2]| (two, slot, None, RM_MAPPING, LIST, numbers(body));
        vec![
            list(own, [0, 0]),
            (two, own, None, 9, 1, vec![]),
            // The slot of another page.
            list(slot, [0, 0]),
            (two, slot, None, 9, 1, vec![]),
            // Its next one, but nothing behind it.
            list(own, [5, 0]),
        ]
    };
    let refused = Err(SqlState::DATA_CORRUPTED);
    assert_eq!(replay_forged(forge, |_| None), vec![refused; 5]);
    let found = replay_forged_after(
        forge,
        |_| None,
        |pool| {
            pool.with(|state| state.released.push(PageId::new(2)));
        },
    );
    assert_eq!(found[..2], [Ok(()), Ok(())]);
    assert_eq!(found[2..], [refused; 3]);
}

/// What lets a page start from empty holds once, for its group, and for the
/// page's own slot; redo itself says so, not only its end.
#[test]
fn redo_lets_a_free_page_start_again_once() {
    use crate::mapping::{LIST, PUSH, numbers, space_slot};
    use columnite_wal::record::{Record, Seed, stamp};
    run(1, |e| async move {
        let (pool, wal) = start(&e, 8, unlimited()).await;
        grow(&pool, 2).await.unwrap();
        let (own, other, space) = {
            let permit = pool.permit(1).await.unwrap();
            let own = permit.mapped(PageId::new(2)).await.unwrap().unwrap();
            let other = permit.mapped(PageId::new(1)).await.unwrap().unwrap();
            let pin = permit.pin_cached(SPACE).unwrap();
            let space = pin.read(|page| page.bytes()[..IMAGE].to_vec()).unwrap();
            (own, other, space)
        };
        let redo = pool.begin_checkpoint();
        pool.flush_before(redo).await.unwrap();
        close(pool, wal).await;
        let geometry = Geometry::new(128 << 10).unwrap();
        let log = LogId {
            cluster_id: [3; 16],
            timeline: 1,
            geometry,
        };
        let seed = Seed::new(&log);
        let list = |slot| (PageId::new(2), slot, LIST, numbers([0, 0]));
        // Whether the group ends with the first record, the records after it,
        // and how many of them redo accepts.
        for (ends, records, accepted) in [
            (false, vec![list(own)], 1),
            (false, vec![list(own), list(own)], 1),
            (false, vec![list(other)], 0),
            (true, vec![list(own)], 0),
        ] {
            let file = e.disk().open(FILE).await.unwrap();
            let config = Config {
                file,
                codec: PageCodec::new([3; 16]),
                budget: unlimited(),
                max_frames: 8,
                grow_by: 4 * PAGE_SIZE as u64,
                apply,
                check: |_| None,
            };
            let end = Lsn::new(redo.get() + (1 << 20));
            let pool = Pool::start(&e, config, redo, end, geometry);
            let permit = pool.permit(1).await.unwrap();
            let push = (SPACE, space_slot(), PUSH, numbers([2]));
            let (mut at, mut done) = (redo, 0);
            let total = records.len();
            for (n, (id, slot, kind, body)) in std::iter::once(push).chain(records).enumerate() {
                let base = if n == 0 {
                    Base::Image(&space)
                } else {
                    Base::Empty
                };
                let body = encode(id, slot, base, &body);
                let mut bytes = Vec::new();
                let mut header = header(RM_MAPPING, kind, n == 0);
                header.group_end = n == total || n == 0 && ends;
                header.append_to(&body, &mut bytes).unwrap();
                stamp(seed, &mut bytes, at, 0, redo);
                let record = Record::decode(seed, &bytes, at).unwrap();
                match pool.redo(&permit, &record).await {
                    Ok(()) => done += 1,
                    Err(e) => {
                        assert!(matches!(e, PoolError::Redo(..)), "{e}");
                        break;
                    }
                }
                at = record.end();
            }
            assert_eq!(done, 1 + accepted, "{ends} {total}");
            drop(permit);
            let _ = pool.close().await;
            e.disk().close(file).await.unwrap();
        }
    });
}

/// The real limits: as many pages as a list page holds, over a full one, and
/// the most that an allocation takes, over two list pages, with no pin and no
/// byte of the log to spare.
#[test]
fn the_most_pages_at_once() {
    use crate::mapping::LIST_IDS;
    run(1, |e| async move {
        let pins = MAX_NEW + ALLOCATION_PINS;
        let (pool, wal) = start(&e, pins, unlimited()).await;
        while pool.permit(1).await.unwrap().counters().await.unwrap().0 < 4100 {
            grow(&pool, MAX_NEW).await.unwrap();
        }
        let ids = |from: u64, count: usize| (from..).take(count).collect::<Vec<_>>();
        give_back(&pool, &ids(2, 1980)).await;
        pool.begin_checkpoint();
        give_back(&pool, &ids(2000, LIST_IDS)).await;
        assert_eq!(free_pages(&pool).await.len(), 1980 + LIST_IDS);
        // Of the second list page, 1,979 IDs are left; then the first is full.
        for _ in 0..(1979 / MAX_NEW) {
            grow(&pool, MAX_NEW).await.unwrap();
        }
        let before = free_pages(&pool).await.len();
        pool.begin_checkpoint();
        grow(&pool, MAX_NEW).await.unwrap();
        assert_eq!(free_pages(&pool).await.len(), before - MAX_NEW);
        assert_eq!(pool.with(|state| state.frames.len()), pins);
        close(pool, wal).await;
    });
}

/// Changes page `n`, which exists.
async fn touch(pool: &Pool<SimEnv>, n: u64) {
    let permit = pool.permit(1).await.unwrap();
    let pin = permit.load(page(n).0, page(n).1).await.unwrap();
    let credit = pool.credit(change_len(8).unwrap(), 1).await.unwrap();
    pool.with_write(&[&pin], credit, |w| {
        w.change(0, 9, 2, &n.to_le_bytes());
        Ok::<_, ()>(())
    })
    .unwrap()
    .unwrap();
}

/// The counters are what a count of the frames gives.
fn recount(state: &State<SimEnv>) {
    let count = |f: fn(&Frame) -> bool| state.frames.iter().filter(|frame| f(frame)).count();
    let counted = (count(Frame::evictable), count(Frame::spare));
    assert_eq!((state.evictable, state.spare), counted);
}

/// Pages that everybody uses stay in memory while many others change
/// (P2-A12).
#[test]
fn pages_in_use_are_not_evicted_for_dirty_ones() {
    run(1, |e| async move {
        // More than the reserve of 8 frames, which they must not fill.
        const HOT: u64 = 20;
        let (pool, wal) = start(&e, 64, unlimited()).await;
        for n in 1..=400 {
            make(&pool, n).await;
        }
        let (mut hot, before) = (0, pool.writes());
        for step in 0..4000 {
            for n in 1..=HOT {
                let misses = pool.misses();
                assert_eq!(value(&pool, n).await, Ok(n));
                hot += pool.misses() - misses;
            }
            touch(&pool, HOT + 1 + (step * 151) % (400 - HOT)).await;
        }
        assert!(hot < 200, "{hot} of 80000 looks have missed");
        let (all, early) = (pool.writes().0 - before.0, pool.writes().1 - before.1);
        assert!(early * 10 > all * 9, "{early} of {all} writes were early");
        close(pool, wal).await;
    });
}

/// Without evictions nothing is written before a checkpoint, however many
/// pages are dirty: neither while the pool can grow, nor when all fit.
#[test]
fn nothing_is_written_early_without_evictions() {
    run(1, |e| async move {
        const ALL: u64 = 2 * CHUNK as u64;
        let (pool, wal) = start(&e, 2 * CHUNK, unlimited()).await;
        for (from, to) in [(1, ALL / 2), (ALL / 2 + 1, ALL)] {
            for n in from..=to {
                make(&pool, n).await;
            }
            wal.wait_durable(wal.insert_position()).await.unwrap();
            // Every frame there is has a page that could be written.
            pool.with(|state| {
                assert_eq!(state.frames.len() as u64, to);
                assert_eq!(state.dirty.len() as u64, to);
                state.wake.append(&mut state.writers);
            });
            e.sleep(Duration::from_secs(1)).await;
            assert_eq!(pool.writes(), (0, 0));
        }
        pool.with(|state| recount(state));
        close(pool, wal).await;
    });
}

/// Each eviction allows two writes, but not more than the reserve.
#[test]
fn evictions_allow_early_writes() {
    run(1, |e| async move {
        let (pool, wal) = start(&e, 64, unlimited()).await;
        for n in 1..=64 {
            make(&pool, n).await;
        }
        pool.flush_before(wal.insert_position()).await.unwrap();
        pool.with(|state| {
            recount(state);
            for allowed in [2, 4, 6, 8, 8, 8] {
                let at = state.grab(&pool.0.config).unwrap();
                state.free.push(at);
                assert_eq!(state.early, allowed);
                // The next one has to evict again.
                let _ = state.free.pop();
            }
            recount(state);
            // As they were taken without a use for them.
            let taken = (0..64).filter(|&at| state.frames[at].contents == Contents::Free);
            state.free = taken.collect();
        });
        close(pool, wal).await;
    });
}

/// What a writer chooses: early only pages whose log is durable, and those of
/// a flush before them.
#[test]
fn the_choice_of_a_writer() {
    run(1, |e| async move {
        let (pool, wal) = start(&e, 64, unlimited()).await;
        for n in 1..=40 {
            make(&pool, n).await;
        }
        let end = wal.insert_position();
        wal.wait_durable(end).await.unwrap();
        // Page 1 has the oldest change and one that is not durable.
        touch(&pool, 1).await;
        {
            let mut state = pool.0.state.borrow_mut();
            let at = |state: &State<SimEnv>, n| state.table[&page(n).0];
            let (first, second) = (at(&state, 1), at(&state, 2));
            assert!(state.page(first).page_lsn() > wal.durable());
            // As if there were no frame left.
            let free = std::mem::take(&mut state.free);
            assert!(state.work().is_none(), "no eviction has allowed it");
            state.early = 2;
            assert!(matches!(state.work(), Some(Work::Write(at)) if at == second));
            assert_eq!((state.early, state.writes), (1, (1, 1)));
            assert!(!state.frames[second].used);
            // A flush of page 1 only.
            let below = Lsn::new(state.frames[first].dirty.unwrap().get() + 1);
            state.flush = Some(Flush {
                id: 0,
                below,
                syncing: false,
                done: false,
                waiting: None,
            });
            assert!(matches!(state.work(), Some(Work::Write(at)) if at == first));
            assert_eq!((state.early, state.writes), (1, (2, 1)));
            // If none is durable, none is written early.
            state.flush = None;
            for at in [first, second] {
                state.edit(at, |frame| frame.writing = false);
            }
            let ahead: Vec<_> = state.dirty.iter().map(|d| d.1).collect();
            for at in ahead {
                if let Some(buf) = &mut state.frames[at].buf {
                    let later = Lsn::new(wal.durable().get() + 8);
                    PageMut::new(buf).set_lsn(later);
                }
            }
            assert!(state.is_short());
            assert!(state.work().is_none(), "it would wait for the log");
            state.early = 0;
            state.free = free;
            recount(&state);
        }
        close(pool, wal).await;
    });
}

/// Puts a number on a page in memory, past all checks.
fn poke(pool: &Pool<SimEnv>, id: u64, at: usize, value: u64) {
    pool.with(|state| {
        let frame = state.table[&PageId::new(id)];
        let buf = state.frames[frame].buf.as_mut().unwrap();
        PageMut::new(buf).put_u64(at, value);
    });
}

/// Puts a page out of memory, as if others had needed the frame.
fn forget(pool: &Pool<SimEnv>, id: u64) {
    pool.with(|state| {
        let at = state.table.remove(&PageId::new(id)).unwrap();
        state.evictable -= 1;
        state.release(at);
    });
}

/// P2-A14: a page on the list whose owner is in use, or that is a list page, is
/// left alone, in memory or not. All pages come from the end then, and the
/// list stays. One that cannot be read may be free.
#[test]
fn a_listed_page_in_use_is_left_alone() {
    let used = Owner::table(columnite_base::id::TableId::new(7)).unwrap();
    for in_memory in [true, false] {
        run(1, move |e| async move {
            let (pool, wal) = start(&e, 20, unlimited()).await;
            pool.limit_list(3);
            grow(&pool, 8).await.unwrap();
            pool.with(|state| {
                let frame = state.table[&PageId::new(4)];
                let buf = state.frames[frame].buf.as_mut().unwrap();
                PageMut::new(buf).set_kind(PageType::HotRow, used);
            });
            {
                // So that the file has it.
                let permit = pool.permit(1).await.unwrap();
                let pin = permit.page(PageId::new(4)).await.unwrap();
                let credit = pool.credit(change_len(8).unwrap(), 1).await.unwrap();
                let done = pool.with_write(&[&pin], credit, |w| {
                    w.change(0, 9, 2, &4_u64.to_le_bytes());
                    Ok::<_, ()>(())
                });
                done.unwrap().unwrap();
            }
            give_back(&pool, &[2, 3, 4]).await;
            pool.flush_before(pool.begin_checkpoint()).await.unwrap();
            pool.begin_owners([used]);
            if !in_memory {
                forget(&pool, 4);
            }
            assert_eq!(grow(&pool, 2).await, Ok(9));
            assert_eq!(pool.distrusted(), 1);
            assert_eq!(free_pages(&pool).await, [2, 3, 4]);
            assert_eq!(mapped(&pool, 4).await, Ok(4));
            // Pages that come later lie before it.
            give_back(&pool, &[5]).await;
            assert_eq!(grow(&pool, 1).await, Ok(5));
            pool.end_owners([used, Owner::SYSTEM]);
            assert!(pool.owners().is_empty());
            assert_eq!(grow(&pool, 1).await, Ok(4));
            assert_eq!(pool.distrusted(), 1);
            // The list page itself, named by another one.
            give_back(&pool, &[6, 7]).await;
            give_back(&pool, &[8]).await;
            let list = free_pages(&pool).await[0];
            assert_eq!(list, 8);
            give_back(&pool, &[9]).await;
            poke(&pool, 8, 48, 2);
            assert_eq!(grow(&pool, 1).await, Ok(11));
            assert_eq!(pool.distrusted(), 2);
            close(pool, wal).await;
        });
    }
}

/// P2-A14: a page with an I/O error is left alone for the moment, and a torn one
/// for good, but the server goes on. Neither one that is torn nor one in use
/// becomes a list page.
#[test]
fn an_unreadable_page_blocks_nothing() {
    run(1, |e| async move {
        let (pool, wal) = start(&e, 20, unlimited()).await;
        grow(&pool, 4).await.unwrap();
        give_back(&pool, &[2, 3]).await;
        pool.flush_before(pool.begin_checkpoint()).await.unwrap();
        forget(&pool, 3);
        e.sim_disk().set_faults(DiskFaults {
            io_error_ppm: 1_000_000,
            ..DiskFaults::default()
        });
        {
            let permit = pool.permit(1 + ALLOCATION_PINS).await.unwrap();
            // The file is long enough, so nothing else is asked of the disk.
            assert_eq!(permit.allocate(1).await.unwrap().id(0), PageId::new(5));
        }
        assert_eq!((pool.distrusted(), pool.unread()), (0, 1));
        e.sim_disk().set_faults(DiskFaults::default());
        let slot = {
            let permit = pool.permit(1).await.unwrap();
            permit.mapped(PageId::new(3)).await.unwrap().unwrap()
        };
        let file = e.disk().open(FILE).await.unwrap();
        let buf = AlignedBuf::from_slice(&vec![7; PAGE_SIZE]);
        let (done, _) = e.disk().write_at(file, slot_offset(slot), buf).await;
        done.unwrap();
        assert_eq!(grow(&pool, 2).await, Ok(5));
        assert_eq!((pool.distrusted(), pool.unread()), (1, 1));
        assert_eq!(free_pages(&pool).await, [2, 3]);
        // One that is given back later is used all the same.
        give_back(&pool, &[6]).await;
        assert_eq!(grow(&pool, 1).await, Ok(6));
        assert_eq!(pool.distrusted(), 1);
        // Now pages that a dropped tree names, and that would be a list page.
        pool.limit_list(2);
        pool.flush_before(pool.begin_checkpoint()).await.unwrap();
        forget(&pool, 5);
        let slot = {
            let permit = pool.permit(1).await.unwrap();
            permit.mapped(PageId::new(5)).await.unwrap().unwrap()
        };
        let buf = AlignedBuf::from_slice(&vec![7; PAGE_SIZE]);
        let (done, _) = e.disk().write_at(file, slot_offset(slot), buf).await;
        done.unwrap();
        let permit = pool.permit(RELEASE_PINS).await.unwrap();
        let refused = permit.give_back(&[4, 5].map(PageId::new)).await.err();
        assert_eq!(refused, Some(PoolError::Mapping(PageId::new(5))));
        pool.begin_owners([Owner::SYSTEM]);
        let refused = permit.give_back(&[6, 4].map(PageId::new)).await.err();
        assert_eq!(refused, Some(PoolError::Mapping(PageId::new(4))));
        drop(permit);
        close(pool, wal).await;
    });
}

/// Broad review B1: a list that names a page of the same operation. The group
/// itself refuses it, also if nobody has said whose pages are in use.
#[test]
fn a_page_is_not_twice_in_a_group() {
    run(1, |e| async move {
        let (pool, wal) = start(&e, 20, unlimited()).await;
        grow(&pool, 4).await.unwrap();
        give_back(&pool, &[2, 3]).await;
        poke(&pool, 2, 48, 4);
        let permit = pool.permit(2 + ALLOCATION_PINS).await.unwrap();
        let pin = permit.page(PageId::new(4)).await.unwrap();
        let new = permit.allocate(1).await.unwrap();
        assert_eq!(new.id(0), PageId::new(4));
        let credit = pool.credit_new(100, 1, &new).await.unwrap();
        let done = pool.with_new(&[&pin], new, credit, |_| Ok::<_, ()>(()));
        assert_eq!(done.err(), Some(PoolError::Mapping(PageId::new(4))));
        drop((pin, permit));
        close(pool, wal).await;
    });
}

/// Second follow-up of P2-A14, lens B1 (Q11): the mapping gives two free pages
/// one slot, and that slot is torn. Asks for them `at_once` or one by one.
async fn two_free_pages_in_one_slot(e: SimEnv, at_once: bool) {
    let (pool, wal) = start(&e, 20, unlimited()).await;
    grow(&pool, 5).await.unwrap();
    give_back(&pool, &[2, 3, 4]).await;
    pool.flush_before(pool.begin_checkpoint()).await.unwrap();
    forget(&pool, 3);
    forget(&pool, 4);
    let leaf = PageId::new(1 << 63 | 1 << 56);
    let slot = {
        let permit = pool.permit(1).await.unwrap();
        permit.mapped(PageId::new(3)).await.unwrap().unwrap()
    };
    let entry = pool.with(|state| state.page(state.table[&leaf]).u64_at(32 + 16 * 3));
    poke(&pool, leaf.get(), 32 + 16 * 4, entry);
    let file = e.disk().open(FILE).await.unwrap();
    let buf = AlignedBuf::from_slice(&vec![7; PAGE_SIZE]);
    let (done, _) = e.disk().write_at(file, slot_offset(slot), buf).await;
    done.unwrap();
    if at_once {
        grow(&pool, 2).await.unwrap();
    } else {
        grow(&pool, 1).await.unwrap();
        grow(&pool, 1).await.unwrap();
    }
    let twice = pool.with(|state| {
        let frames = state.table.values().map(|&at| &state.frames[at]);
        frames.filter(|f| f.slot == slot).count()
    });
    assert!(
        twice <= 1,
        "{twice} pages in memory that belong to one slot"
    );
    assert_eq!(pool.distrusted(), if at_once { 1 } else { 2 });
    close(pool, wal).await;
}

#[test]
fn review_slots_two_free_pages_at_once() {
    run(1, |e| two_free_pages_in_one_slot(e, true));
}

#[test]
fn review_slots_two_free_pages_one_by_one() {
    run(1, |e| two_free_pages_in_one_slot(e, false));
}

/// An I/O error while a page becomes a list page is handed to the freeing of
/// trees, which treats it as damage of the tree.
#[test]
fn review_slots_an_io_error_ends_a_release() {
    run(1, |e| async move {
        let (pool, wal) = start(&e, 20, unlimited()).await;
        grow(&pool, 4).await.unwrap();
        pool.flush_before(pool.begin_checkpoint()).await.unwrap();
        forget(&pool, 3);
        e.sim_disk().set_faults(DiskFaults {
            io_error_ppm: 1_000_000,
            ..DiskFaults::default()
        });
        let permit = pool.permit(RELEASE_PINS).await.unwrap();
        let refused = permit.give_back(&[PageId::new(3)]).await.err();
        e.sim_disk().set_faults(DiskFaults::default());
        assert!(matches!(refused, Some(PoolError::Io { .. })), "{refused:?}");
        assert!(permit.give_back(&[PageId::new(3)]).await.is_ok());
        drop(permit);
        close(pool, wal).await;
    });
}

/// Third follow-up of P2-A14, lens B1 (Q11): the mapping gives a free page the
/// slot of a page in use, which is torn in the file. That page is written and
/// leaves memory while an allocation reads the slot. Returns what a reader of it
/// gets, and how many allocations did not trust the list.
async fn a_slot_written_while_it_is_read(e: SimEnv) -> (Result<u64, PoolError>, u64) {
    let (pool, wal) = start(&e, 20, unlimited()).await;
    grow(&pool, 5).await.unwrap();
    give_back(&pool, &[2, 3]).await;
    pool.flush_before(pool.begin_checkpoint()).await.unwrap();
    forget(&pool, 3);
    let leaf = PageId::new(1 << 63 | 1 << 56);
    let slot = {
        let permit = pool.permit(1).await.unwrap();
        permit.mapped(PageId::new(4)).await.unwrap().unwrap()
    };
    let entry = pool.with(|state| state.page(state.table[&leaf]).u64_at(32 + 16 * 4));
    poke(&pool, leaf.get(), 32 + 16 * 3, entry);
    let file = e.disk().open(FILE).await.unwrap();
    let buf = AlignedBuf::from_slice(&vec![7; PAGE_SIZE]);
    let (done, _) = e.disk().write_at(file, slot_offset(slot), buf).await;
    done.unwrap();
    // Page 4 is in use, and changed in memory.
    {
        let permit = pool.permit(1).await.unwrap();
        let pin = permit.page(PageId::new(4)).await.unwrap();
        let credit = pool.credit(change_len(8).unwrap(), 1).await.unwrap();
        let change = |w: &mut Writer<SimEnv>| {
            w.change(0, 9, 2, &4_u64.to_le_bytes());
            Ok::<_, ()>(())
        };
        pool.with_write(&[&pin], credit, change).unwrap().unwrap();
    }
    let end = wal.insert_position();
    wal.wait_durable(end).await.unwrap();
    // The client of the second one does not poll for a while.
    let mut second = Box::pin(grow(&pool, 1));
    let mut done = false;
    while !done && pool.with(|state| state.reads) == 0 {
        done = poll_fn(|cx| Poll::Ready(second.as_mut().poll(cx).is_ready())).await;
        e.sleep(Duration::from_nanos(1)).await;
    }
    while pool.with(|state| state.reads) > 0 {
        e.sleep(Duration::from_micros(1)).await;
    }
    pool.flush_before(pool.begin_checkpoint()).await.unwrap();
    forget(&pool, 4);
    if !done {
        second.as_mut().await.unwrap();
    }
    drop(second);
    pool.flush_before(pool.begin_checkpoint()).await.unwrap();
    let found = (mapped(&pool, 4).await, pool.distrusted());
    close(pool, wal).await;
    found
}

#[test]
fn review_race_a_slot_is_written_after_it_was_read() {
    run(1, |e| async move {
        let found = a_slot_written_while_it_is_read(e).await;
        assert_eq!(found, (Ok(4), 1), "page 4 was overwritten");
    });
}

/// P2-A14: the mapping gives a free page a slot that was not given out yet, and
/// the page is there, intact. The end of the file gives that slot out later.
#[test]
fn a_free_page_past_the_last_slot_is_left_alone() {
    run(1, |e| async move {
        let (pool, wal) = start(&e, 20, unlimited()).await;
        grow(&pool, 4).await.unwrap();
        give_back(&pool, &[2, 3]).await;
        pool.flush_before(pool.begin_checkpoint()).await.unwrap();
        let (leaf, at) = (1 << 63 | 1 << 56, 32 + 16 * 3);
        let (entry, mut page) = pool.with(|state| {
            let frame = &state.frames[state.table[&PageId::new(3)]];
            let leaf = state.page(state.table[&PageId::new(leaf)]);
            (leaf.u64_at(at), frame.buf.as_ref().unwrap().to_vec())
        });
        forget(&pool, 3);
        let file = e.disk().open(FILE).await.unwrap();
        let last = e.disk().len(file).await.unwrap() / PAGE_SIZE as u64 - 1;
        let slot = Slot::new(last).unwrap();
        poke(&pool, leaf, at, (entry >> 32 << 32) + last);
        PageCodec::new([3; 16]).seal(slot, &mut page);
        let buf = AlignedBuf::from_slice(&page);
        let (done, _) = e.disk().write_at(file, slot_offset(slot), buf).await;
        done.unwrap();
        assert_eq!(mapped(&pool, 3).await, Ok(3), "it is intact there");
        forget(&pool, 3);
        assert_eq!(grow(&pool, 1).await, Ok(5));
        assert_eq!(pool.distrusted(), 1);
        close(pool, wal).await;
    });
}

/// P2-A14: a disk that lost the durable end of the log has a free page from
/// after that end. Its owner is not known to be gone, so it is left alone.
#[test]
fn a_free_page_ahead_of_the_log_is_left_alone() {
    run(1, |e| async move {
        let (pool, wal) = start(&e, 20, unlimited()).await;
        grow(&pool, 4).await.unwrap();
        give_back(&pool, &[2, 3]).await;
        pool.flush_before(pool.begin_checkpoint()).await.unwrap();
        let slot = {
            let permit = pool.permit(1).await.unwrap();
            permit.mapped(PageId::new(3)).await.unwrap().unwrap()
        };
        let mut page = pool.with(|state| {
            let frame = &state.frames[state.table[&PageId::new(3)]];
            frame.buf.as_ref().unwrap().to_vec()
        });
        forget(&pool, 3);
        page[8..16].copy_from_slice(&(1_u64 << 40).to_le_bytes());
        PageCodec::new([3; 16]).seal(slot, &mut page);
        let file = e.disk().open(FILE).await.unwrap();
        let buf = AlignedBuf::from_slice(&page);
        let (done, _) = e.disk().write_at(file, slot_offset(slot), buf).await;
        done.unwrap();
        let read = mapped(&pool, 3).await;
        assert!(
            matches!(read, Err(PoolError::AheadOfLog { .. })),
            "{read:?}"
        );
        assert_eq!(grow(&pool, 1).await, Ok(5));
        assert_eq!(pool.distrusted(), 1);
        close(pool, wal).await;
    });
}

/// P2-A14: the entry of a free page that is in memory was damaged since, and
/// names the slot of a page in use.
#[test]
fn a_free_page_in_memory_from_another_slot_is_left_alone() {
    // The list page itself, and one that it names.
    for (free, count) in [(3, 1), (2, 2)] {
        run(1, move |e| async move {
            let (pool, wal) = start(&e, 20, unlimited()).await;
            grow(&pool, 4).await.unwrap();
            give_back(&pool, &[2, 3]).await;
            let leaf = 1 << 63 | 1 << 56;
            let entry = pool.with(|state| {
                let page = state.page(state.table[&PageId::new(leaf)]);
                page.u64_at(32 + 16 * 4)
            });
            poke(&pool, leaf, 32 + 16 * free, entry);
            assert_eq!(grow(&pool, count).await, Ok(5));
            assert_eq!(pool.distrusted(), 1);
            assert_eq!(mapped(&pool, 4).await, Ok(4));
            close(pool, wal).await;
        });
    }
}

/// Writes everything and empties the pool, as a long time would.
async fn forget_all(pool: &Pool<SimEnv>) {
    pool.flush_before(pool.begin_checkpoint()).await.unwrap();
    let ids: Vec<_> = pool.with(|state| state.table.keys().map(|id| id.get()).collect());
    for id in ids {
        forget(pool, id);
    }
}

/// Overwrites the slot of a page in the file.
async fn tear(e: &SimEnv, pool: &Pool<SimEnv>, id: u64) {
    let permit = pool.permit(1).await.unwrap();
    let slot = permit.mapped(PageId::new(id)).await.unwrap().unwrap();
    drop(permit);
    let file = e.disk().open(FILE).await.unwrap();
    let buf = AlignedBuf::from_slice(&vec![7; PAGE_SIZE]);
    let (done, _) = e.disk().write_at(file, slot_offset(slot), buf).await;
    done.unwrap();
}

/// Fourth follow-up, B1 (Q11, Q12): free pages are pinned while the end of the
/// file is mapped. The largest allocation with nothing in memory, a pool of
/// just its pins, new mapping pages on two levels, and a torn page that is met
/// first, in the middle, last, or never.
#[test]
fn review4_proof_keeps_to_the_pins_of_the_permit() {
    use crate::mapping::FANOUT;
    let first = FANOUT * FANOUT - 62;
    for torn in [None, Some(1), Some(30), Some(59)] {
        run(1, move |e| async move {
            let frames = MAX_NEW + ALLOCATION_PINS;
            let (pool, wal) = start_at(&e, frames, unlimited(), first).await;
            assert_eq!(grow(&pool, 62).await, Ok(first));
            let free: Vec<_> = (first..first + 60).collect();
            give_back(&pool, &free).await;
            forget_all(&pool).await;
            if let Some(torn) = torn {
                tear(&e, &pool, first + torn).await;
                forget_all(&pool).await;
            }
            grow(&pool, MAX_NEW).await.unwrap();
            assert_eq!(pool.distrusted(), u64::from(torn.is_some()));
            let left = free_pages(&pool).await.len();
            assert_eq!(left, if torn.is_some() { 60 } else { 0 });
            for id in [first + 60, first + 61] {
                assert_eq!(mapped(&pool, id).await, Ok(id));
            }
            close(pool, wal).await;
        });
    }
}

/// Fourth follow-up, B1 (Q12): a client goes away at any await of an allocation
/// that proves pages, meets a torn one and falls back. Nothing stays behind.
#[test]
fn review4_a_dropped_proof_leaves_nothing() {
    for torn in [false, true] {
        let mut polls = 0;
        let ended = std::rc::Rc::new(std::cell::Cell::new(false));
        while !ended.get() {
            let over = ended.clone();
            run(1, move |e| async move {
                let (pool, wal) = start(&e, 16, unlimited()).await;
                grow(&pool, 8).await.unwrap();
                give_back(&pool, &[2, 3, 4, 5]).await;
                forget_all(&pool).await;
                if torn {
                    tear(&e, &pool, 3).await;
                    forget_all(&pool).await;
                }
                let permit = pool.permit(6 + ALLOCATION_PINS).await.unwrap();
                {
                    let mut new = Box::pin(permit.allocate(6));
                    for _ in 0..polls {
                        if poll_fn(|cx| Poll::Ready(new.as_mut().poll(cx).is_ready())).await {
                            over.set(true);
                            break;
                        }
                        e.sleep(Duration::from_millis(1)).await;
                    }
                }
                drop(permit);
                let all = pool.permit(16).await.unwrap();
                pool.with(|state| {
                    assert!(!state.allocating, "{polls}: the turn is lost");
                    let frames = || state.table.values().map(|&at| &state.frames[at]);
                    assert!(frames().all(|f| f.contents != Contents::Fresh), "{polls}");
                });
                drop(all);
                assert_eq!(free_pages(&pool).await, [2, 3, 4, 5], "{polls}");
                grow(&pool, 6).await.unwrap();
                let left: &[u64] = if torn { &[2, 3, 4, 5] } else { &[] };
                assert_eq!(free_pages(&pool).await, left, "{polls}");
                for id in 6..9 {
                    assert_eq!(mapped(&pool, id).await, Ok(id), "{polls}");
                }
                close(pool, wal).await;
            });
            polls += 1;
        }
        assert!(polls > 5, "{polls} polls reach no read");
    }
}

/// Fourth follow-up, B1 (Q11): an entry changes while the page is being read.
/// This was an assertion, which ends the server.
#[test]
fn review4_a_page_wanted_from_two_slots_is_an_error() {
    run(1, |e| async move {
        let (pool, wal) = start(&e, 20, unlimited()).await;
        grow(&pool, 4).await.unwrap();
        let permit = pool.permit(2).await.unwrap();
        let slot = permit.mapped(PageId::new(3)).await.unwrap().unwrap();
        let other = permit.mapped(PageId::new(4)).await.unwrap().unwrap();
        pool.flush_before(pool.begin_checkpoint()).await.unwrap();
        forget(&pool, 3);
        let mut read = Box::pin(permit.load(PageId::new(3), slot));
        assert!(poll_fn(|cx| Poll::Ready(read.as_mut().poll(cx).is_pending())).await);
        let refused = permit.load(PageId::new(3), other).await.err();
        assert_eq!(refused, Some(PoolError::Mapping(PageId::new(3))));
        let state = refused.unwrap().sqlstate();
        assert_eq!(state, SqlState::DATA_CORRUPTED);
        drop(read.await.unwrap());
        drop(permit);
        assert_eq!(mapped(&pool, 3).await, Ok(3));
        close(pool, wal).await;
    });
}

/// Follow-up B2g (Q14): what an allocation costs while the last page on the list
/// is torn. Every one reads it again, and only one that is torn.
#[test]
fn b2g_a_torn_free_page_costs_one_read_each_time() {
    for torn in [false, true] {
        run(1, move |e| async move {
            let (pool, wal) = start(&e, 60, unlimited()).await;
            grow(&pool, 40).await.unwrap();
            let free: Vec<_> = (2..=31).collect();
            give_back(&pool, &free).await;
            forget_all(&pool).await;
            if torn {
                let last = *free_pages(&pool).await.last().unwrap();
                tear(&e, &pool, last).await;
            }
            // The space page, the mapping and the list come into memory.
            grow(&pool, 1).await.unwrap();
            // The log is written, so what follows are reads.
            wal.wait_durable(wal.insert_position()).await.unwrap();
            e.sleep(Duration::from_millis(50)).await;
            let mut reads = Vec::new();
            for _ in 0..8 {
                let permit = pool.permit(1 + ALLOCATION_PINS).await.unwrap();
                let before = e.sim_disk().io_count();
                let new = permit.allocate(1).await.unwrap();
                reads.push(e.sim_disk().io_count() - before);
                drop(new);
            }
            println!(
                "torn={torn} reads={reads:?} distrusted={}",
                pool.distrusted()
            );
            let wanted = if torn {
                [1; 8]
            } else {
                [1, 0, 0, 0, 0, 0, 0, 0]
            };
            assert_eq!(reads, wanted);
            assert_eq!(pool.distrusted(), if torn { 9 } else { 0 });
            close(pool, wal).await;
        });
    }
}
