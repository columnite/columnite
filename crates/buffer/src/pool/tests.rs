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
    let config = Config {
        file,
        codec: PageCodec::new([3; 16]),
        budget,
        max_frames,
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
            PoolError::InUse(id),
            "page 7 is being created",
            SqlState::INTERNAL_ERROR,
            false,
            false,
        ),
        (
            PoolError::Redo(lsn),
            "record at 9",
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
