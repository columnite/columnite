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
use crate::change::change_len;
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
    };
    let pool = Pool::start(e, config, anchor.redo, opening.end());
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
    let first = new.first().get();
    let bytes = count * 2 * change_len(8).unwrap();
    let credit = pool.credit_new(bytes, 0, &new).await?;
    let done = pool.with_new(&[], new, credit, |w| {
        for i in 0..count {
            w.init(i, 9, 1, &[]);
            w.change(i, 9, 2, &(first + i as u64).to_le_bytes());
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
            let pin = permit.try_pin(id).unwrap();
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
            "mapping page 0x8100000000000002",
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
            SqlState::PROGRAM_LIMIT_EXCEEDED,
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
}

/// A record without an image for a page that this redo has not written is
/// corruption (wal.md), even when the page in the file is intact; the same
/// record applies to a page that this redo has written.
#[test]
fn redo_refuses_a_page_without_an_image() {
    use columnite_wal::record::{Record, Seed, stamp};
    run(1, |e| async move {
        let (pool, wal) = start(&e, 4, unlimited()).await;
        make(&pool, 5).await;
        let redo = pool.begin_checkpoint();
        pool.flush_before(redo).await.unwrap();
        close(pool, wal).await;
        let log = LogId {
            cluster_id: [3; 16],
            timeline: 1,
            geometry: Geometry::new(128 << 10).unwrap(),
        };
        let seed = Seed::new(&log);
        let (id, slot) = page(5);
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
            };
            let end = Lsn::new(redo.get() + (1 << 20));
            let pool = Pool::start(&e, config, redo, end);
            let permit = pool.permit(1).await.unwrap();
            let mut at = redo;
            if image_first {
                // Starts from an empty page, as a new one does.
                let mut bytes = Vec::new();
                let body = encode(id, slot, Base::Empty, &[]);
                header(9, 1, false).append_to(&body, &mut bytes).unwrap();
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
