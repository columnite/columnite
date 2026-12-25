// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::Duration;

use columnite_base::error::{SqlError, SqlState};
use columnite_base::id::Ts;
use columnite_base::memory::{Limit, MemoryBudget};
use columnite_buffer::page::PAGE_SIZE;
use columnite_hot::page::{Column, numbered};
use columnite_sys::rng::Rng;
use columnite_sys::sim::{DiskFaults, SimConfig, SimEnv};
use columnite_sys::{Env, SysError};
use columnite_types::DataType;
use columnite_wal::segment::Geometry;

use super::*;
use crate::check::check;
use crate::create::create;
use crate::database::{Database, MIN_LOG_BUFFER, MIN_VERSIONS};
use crate::store::{Checkpoints, Config, yield_now};
use crate::table::{IndexSchema, MAX_PINS, Schema};
use crate::transaction::{BASE, TransactionError};
use crate::versions::Versions;

fn config() -> Config {
    Config {
        geometry: Geometry::new(1 << 20).unwrap(),
        log_buffer: MIN_LOG_BUFFER,
        versions: 64 << 20,
        budget: MemoryBudget::root("test", Limit::Unlimited),
        max_frames: MAX_PINS,
        grow_by: 1 << 18,
        apply: |_, _| false,
        check: |_| None,
        undo: |_| None,
        checkpoints: Checkpoints::DEFAULT,
        free_trees: true,
    }
}

/// A key that is unique, a number, and a text that may fill the page.
fn schema() -> Schema {
    let column = |data_type, nullable| Column {
        id: 1,
        data_type,
        nullable,
    };
    let index = |column, unique| IndexSchema {
        columns: vec![(column, false)],
        unique,
    };
    Schema {
        version: 1,
        columns: numbered([
            column(DataType::Int4, true),
            column(DataType::Int4, false),
            column(DataType::Text, false),
        ]),
        indexes: vec![index(0, true), index(1, false)],
    }
}

fn row(key: i32, number: i32, len: usize) -> Row {
    let text = "x".repeat(len).into();
    vec![Datum::Int4(key), Datum::Int4(number), Datum::Text(text)]
}

fn number(number: i32) -> [(usize, Datum<'static>); 1] {
    [(1, Datum::Int4(number))]
}

type Db = Database<SimEnv>;
type T = Table<SimEnv>;

const RC: Level = Level::ReadCommitted;
const RR: Level = Level::RepeatableRead;

fn run<F: Future<Output = ()> + 'static>(f: impl FnOnce(SimEnv, Rc<Db>, T) -> F + 'static) {
    run_with(config(), f);
}

fn run_with<F: Future<Output = ()> + 'static>(
    c: Config,
    f: impl FnOnce(SimEnv, Rc<Db>, T) -> F + 'static,
) {
    let env = SimEnv::new(1, SimConfig::default());
    let e = env.clone();
    env.block_on(async move {
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        let db = Rc::new(Database::open(e.clone(), c).await.unwrap());
        let table = db.create_table(schema()).await.unwrap();
        f(e.clone(), Rc::clone(&db), table.clone()).await;
        look(&db).await;
        // Nothing is left when nobody needs it.
        e.sleep(Duration::from_secs(1)).await;
        let left = format!("{:?}", table.0.versions.borrow());
        assert!(table.0.versions.borrow().is_empty(), "{left}");
        assert_eq!(db.version_counts().used, 0);
        Rc::into_inner(db).unwrap().close().await.unwrap();
    })
    .unwrap();
}

/// Checks all pages.
async fn look(db: &Db) -> crate::check::Summary {
    let permit = db.store().pool().permit(1).await.unwrap();
    let read = async |id| {
        permit.page(id).await?.read(|page| {
            let mut bytes = Vec::new();
            page.copy_to(0..PAGE_SIZE, &mut bytes);
            bytes
        })
    };
    let found = check(read, |_| {}).await.unwrap();
    drop(permit);
    found
}

/// Everything that a statement sees, by all ways, which have to agree.
async fn all(table: &T, statement: &Statement<SimEnv>) -> Result<BTreeMap<u64, Row>, TableError> {
    let (mut rows, mut from) = (BTreeMap::new(), Some(FIRST_ROW));
    while let Some(first) = from {
        let part = table.scan_in(statement, first).await?;
        rows.extend(part.rows.into_iter().map(|(id, row)| (id.get(), row)));
        from = part.next;
    }
    for index in 0..table.schema().indexes.len() {
        let (mut found, mut from) = (Vec::new(), Some(Vec::new()));
        while let Some(first) = from {
            let part = table
                .scan_index_in(statement, table.nth(index), &first, None)
                .await?;
            found.extend(part.rows);
            from = part.next;
        }
        let keys = found.iter().map(|(_, row)| match row[index] {
            Datum::Int4(n) => Some(n),
            _ => None,
        });
        // Nulls are last.
        assert!(keys.map(|k| (k.is_none(), k)).is_sorted(), "index {index}");
        let count = found.len();
        let found: BTreeMap<_, _> = found.into_iter().map(|(id, r)| (id.get(), r)).collect();
        assert_eq!((found.len(), &found), (count, &rows), "index {index}");
    }
    Ok(rows)
}

fn numbers(rows: &BTreeMap<u64, Row>) -> Vec<(u64, i32)> {
    let number = |row: &Row| match row[1] {
        Datum::Int4(n) => n,
        _ => panic!("{row:?}"),
    };
    rows.iter().map(|(&id, row)| (id, number(row))).collect()
}

async fn see(table: &T, transaction: &mut Transaction<SimEnv>) -> Vec<(u64, i32)> {
    let statement = transaction.statement().unwrap();
    numbers(&all(table, &statement).await.unwrap())
}

/// The levels differ in what they see of others, and nobody sees his own
/// changes in the statement that makes them.
#[test]
fn a_statement_sees_its_snapshot() {
    run(|_, db, table| async move {
        for n in 1..=3 {
            let _ = table.insert(&row(n, n, 5)).await.unwrap();
        }
        let (mut rc, mut rr) = (db.begin(RC), db.begin(RR));
        let before = [(1, 1), (2, 2), (3, 3)];
        assert_eq!(see(&table, &mut rr).await, before);
        let cursor = rc.statement().unwrap();
        let mut a = db.begin(RC);
        let own = a.statement().unwrap();
        let done = table.update_in(&mut a, &own, 1.into(), &number(10)).await;
        assert_eq!(done, Ok(Outcome::Done(1.into())));
        let again = table.update_in(&mut a, &own, 1.into(), &number(11)).await;
        assert_eq!(again, Ok(Outcome::Passed));
        let done = table.delete_in(&mut a, &own, 2.into()).await;
        assert_eq!(done, Ok(Outcome::Done(2.into())));
        let gone = table.delete_in(&mut a, &own, 2.into()).await;
        assert_eq!(gone, Ok(Outcome::Passed));
        assert_eq!(table.insert_in(&mut a, &row(2, 20, 5)).await, Ok(4.into()));
        assert_eq!(numbers(&all(&table, &own).await.unwrap()), before);
        let after = [(1, 10), (3, 3), (4, 20)];
        assert_eq!(see(&table, &mut a).await, after);
        assert_eq!(see(&table, &mut rc).await, before);
        a.commit().await.unwrap();
        assert_eq!(numbers(&all(&table, &cursor).await.unwrap()), before);
        assert_eq!(see(&table, &mut rc).await, after);
        assert_eq!(see(&table, &mut rr).await, before);
        let gone = table.get_in(&cursor, 9.into()).await;
        assert_eq!(gone, Ok(None));
        // Only a part of an index.
        let key = |n| schema().key(0, &row(n, 0, 0)).unwrap();
        let statement = rc.statement().unwrap();
        let (from, to) = (key(2), key(3));
        let part = table
            .scan_index_in(&statement, table.nth(0), &from, Some(&to))
            .await;
        let part = part.unwrap();
        assert_eq!((part.rows.len(), part.next), (1, None));
        assert_eq!(part.rows[0].0, RowId::new(4));
    });
}

/// Polls a call once, which has to wait.
macro_rules! waits {
    ($call:expr) => {{
        let mut call = Box::pin($call);
        let waker = std::task::Waker::noop();
        for _ in 0..3 {
            let polled = call
                .as_mut()
                .poll(&mut std::task::Context::from_waker(waker));
            assert!(polled.is_pending(), "it does not wait");
        }
        call
    }};
}

/// What a change finds when the one that it has waited for has ended.
#[test]
fn a_change_waits_for_the_one_before() {
    run(|_, db, table| async move {
        // Each row is changed by another one in the meantime, in this way.
        for (level, how, expected) in [
            (RC, "update", "changed"),
            (RC, "delete", "gone"),
            (RC, "undone", "done"),
            (RC, "lock", "done"),
            (RR, "update", "error"),
            (RR, "delete", "error"),
            (RR, "undone", "done"),
            (RR, "lock", "done"),
        ] {
            let id = table.insert(&row(1, 1, 5)).await.unwrap();
            let id = *id.peek();
            let (mut a, mut b) = (db.begin(RC), db.begin(level));
            let (sa, sb) = (a.statement().unwrap(), b.statement().unwrap());
            let done = match how {
                "delete" => table.delete_in(&mut a, &sa, id).await,
                "lock" => table.lock_in(&mut a, &sa, id).await,
                _ => table.update_in(&mut a, &sa, id, &number(2)).await,
            };
            assert_eq!(done, Ok(Outcome::Done(id)));
            let values = number(3);
            let call = waits!(table.update_in(&mut b, &sb, id, &values));
            // Others are not in the way.
            let _ = table.insert(&row(9, 9, 5)).await.unwrap();
            drop(sa);
            if how == "undone" {
                a.rollback().await.unwrap();
            } else {
                a.commit().await.unwrap();
            }
            let found = call.await;
            match expected {
                "changed" => {
                    let now = row(1, 2, 5);
                    assert_eq!(found, Ok(Outcome::Changed { id, row: now }));
                    // It is locked now, and the second time it is done.
                    let done = table.update_in(&mut b, &sb, id, &number(3)).await;
                    assert_eq!(done, Ok(Outcome::Done(id)));
                }
                "gone" => assert_eq!(found, Ok(Outcome::Gone)),
                "done" => assert_eq!(found, Ok(Outcome::Done(id))),
                _ => {
                    assert_eq!(found, Err(TableError::Serialization));
                    let state = found.unwrap_err().sqlstate();
                    assert_eq!(state, SqlState::SERIALIZATION_FAILURE);
                    assert!(b.has_failed());
                }
            }
            drop(sb);
            let failed = b.has_failed();
            let done = b.commit().await;
            assert_eq!(done.is_err(), failed);
            for id in rows(&table).await {
                assert!(*table.delete(id).await.unwrap().peek());
            }
        }
    });
}

async fn rows(table: &T) -> Vec<RowId> {
    let (mut ids, mut from) = (Vec::new(), Some(FIRST_ROW));
    while let Some(first) = from {
        let part = table.scan(first).await.unwrap();
        ids.extend(part.peek().rows.iter().map(|(id, _)| *id));
        from = part.peek().next;
    }
    ids
}

/// A row that has moved is followed, and the statement that has moved it does
/// not change it again.
#[test]
fn a_moved_row_is_followed() {
    run(|_, db, table| async move {
        let small = row(20, 1, 10);
        let _ = table.insert(&small).await.unwrap();
        for n in 1..=8 {
            let _ = table.insert(&row(n, n, 1900)).await.unwrap();
        }
        let id = FIRST_ROW;
        let (mut a, mut b, mut c) = (db.begin(RC), db.begin(RC), db.begin(RR));
        let (sa, sb) = (a.statement().unwrap(), b.statement().unwrap());
        let sc = c.statement().unwrap();
        // Its page has no room for this.
        let long = [(2, row(0, 0, 1900).remove(2))];
        let done = table.update_in(&mut a, &sa, id, &long).await;
        let Ok(Outcome::Done(now)) = done else {
            panic!("{done:?}");
        };
        assert_ne!(now, id);
        for id in [id, now] {
            let again = table.update_in(&mut a, &sa, id, &number(5)).await;
            assert_eq!(again, Ok(Outcome::Passed));
        }
        assert_eq!(table.get_in(&sa, now).await, Ok(None));
        assert_eq!(table.get_in(&sa, id).await, Ok(Some(small.clone())));
        let values = number(7);
        let call = waits!(table.update_in(&mut b, &sb, id, &values));
        a.commit().await.unwrap();
        let moved = row(20, 1, 1900);
        assert_eq!(
            call.await,
            Ok(Outcome::Changed {
                id: now,
                row: moved
            })
        );
        let done = table.update_in(&mut b, &sb, now, &number(7)).await;
        assert_eq!(done, Ok(Outcome::Done(now)));
        assert_eq!(table.get_in(&sc, id).await, Ok(Some(small)));
        let error = table.lock_in(&mut c, &sc, id).await;
        assert_eq!(error, Err(TableError::Serialization));
        b.commit().await.unwrap();
    });
}

/// A lock that a later statement took does not let an earlier one overwrite
/// what it has not seen.
#[test]
fn a_lock_is_of_its_statement() {
    run(|_, db, table| async move {
        for n in 1..=3 {
            let _ = table.insert(&row(n, 100, 1000)).await.unwrap();
        }
        for n in 4..=20 {
            let _ = table.insert(&row(n, 0, 1000)).await.unwrap();
        }
        let mut a = db.begin(RC);
        let old = a.statement().unwrap();
        let _ = table.update(1.into(), &number(50)).await.unwrap();
        let _ = table.update(2.into(), &number(50)).await.unwrap();
        let long = [(2, row(0, 0, 2000).remove(2))];
        let moved = table.update(3.into(), &long).await.unwrap();
        let to = moved.peek().unwrap();
        assert_ne!(to, 3.into());
        let new = a.statement().unwrap();
        for id in [1.into(), 2.into(), to] {
            let done = table.lock_in(&mut a, &new, id).await;
            assert_eq!(done, Ok(Outcome::Done(id)));
        }
        let told = |id, row| Ok(Outcome::Changed { id, row });
        let first = table.update_in(&mut a, &old, 1.into(), &number(90)).await;
        assert_eq!(first, told(1.into(), row(1, 50, 1000)));
        let second = table.delete_in(&mut a, &old, 2.into()).await;
        assert_eq!(second, told(2.into(), row(2, 50, 1000)));
        let third = table.update_in(&mut a, &old, 3.into(), &number(90)).await;
        assert_eq!(third, told(to, row(3, 100, 2000)));
        // It knows the row now, as the other one does.
        let first = table.update_in(&mut a, &old, 1.into(), &number(60)).await;
        assert_eq!(first, Ok(Outcome::Done(1.into())));
        let second = table.delete_in(&mut a, &new, 2.into()).await;
        assert_eq!(second, Ok(Outcome::Done(2.into())));
        a.commit().await.unwrap();
    });
}

/// Nobody waits for a lock when the log has stopped, with and without
/// checkpoints of the task's own.
#[test]
fn a_stopped_log_ends_the_waits() {
    for enabled in [true, false] {
        let env = SimEnv::new(1, SimConfig::default());
        let e = env.clone();
        env.block_on(async move {
            let mut c = config();
            c.checkpoints.enabled = enabled;
            create(e.clone(), c.geometry, &c.budget).await.unwrap();
            let db = Rc::new(Database::open(e.clone(), c).await.unwrap());
            let table = db.create_table(schema()).await.unwrap();
            let _ = table.insert(&row(1, 1, 10)).await.unwrap();
            let mut a = db.begin(RC);
            let s = a.statement().unwrap();
            table.delete_in(&mut a, &s, 1.into()).await.unwrap();
            let waits = {
                let table = table.clone();
                e.spawn(async move { table.update(1.into(), &number(2)).await.map(|_| ()) })
            };
            e.sleep(Duration::from_secs(5)).await;
            db.store().wal().stop("test", "wal", SysError::Io);
            let ended = waits.await;
            let stopped = |e: &TableError| e.to_string().contains("test");
            assert!(ended.as_ref().is_err_and(stopped), "{ended:?}");
            drop((a, s, table));
            assert!(Rc::into_inner(db).unwrap().close().await.is_err());
        })
        .unwrap();
    }
}

fn full(e: &TableError) -> bool {
    e.sqlstate() == SqlState::DISK_FULL
}

/// Works on a small disk.
fn run_small<F: Future<Output = ()> + 'static>(f: impl FnOnce(SimEnv, Rc<Db>, T) -> F + 'static) {
    let env = SimEnv::new(1, SimConfig::default());
    let e = env.clone();
    env.block_on(async move {
        let c = config();
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        let db = Rc::new(Database::open(e.clone(), c).await.unwrap());
        let table = db.create_table(schema()).await.unwrap();
        for n in 1..=10 {
            let _ = table.insert(&row(n, 0, 1000)).await.unwrap();
        }
        e.sim_disk().set_faults(DiskFaults {
            capacity: Some(10 << 20),
            ..DiskFaults::default()
        });
        f(e.clone(), Rc::clone(&db), table.clone()).await;
        look(&db).await;
        drop(table);
        Rc::into_inner(db).unwrap().close().await.unwrap();
    })
    .unwrap();
}

/// Changes a row again and again until the disk is full.
async fn fill(table: &T, id: u64) {
    for n in 0..20_000 {
        let long = [(2, row(0, 0, 900 + n % 100).remove(2))];
        match table.update(id.into(), &long).await {
            Ok(_) => {}
            Err(e) if full(&e) => return,
            Err(e) => panic!("{e}"),
        }
    }
    panic!("the disk is never full");
}

/// Writes when the disk has room again, which has to be soon.
async fn write_soon(e: &SimEnv, table: &T, id: u64) {
    for _ in 0..100 {
        match table.update(id.into(), &number(7)).await {
            Ok(done) => {
                assert_eq!(*done.peek(), Some(id.into()));
                return;
            }
            Err(error) => assert!(full(&error), "{error}"),
        }
        e.sleep(Duration::from_millis(50)).await;
    }
    panic!("the disk stays full");
}

/// One client that does nothing cannot keep the others from writing. Only
/// the transaction that is in the way is rolled back, and it is told so.
#[test]
fn a_forgotten_transaction_makes_room() {
    run_small(|e, db, table| async move {
        let mut old = db.begin(RC);
        let savepoint = old.savepoint().unwrap();
        let s = old.statement().unwrap();
        let done = table.update_in(&mut old, &s, 1.into(), &number(1)).await;
        assert_eq!(done, Ok(Outcome::Done(1.into())));
        // It keeps no log, whatever it has locked.
        let mut locks = db.begin(RC);
        let s2 = locks.statement().unwrap();
        table.lock_in(&mut locks, &s2, 3.into()).await.unwrap();
        fill(&table, 2).await;
        // Its first change is late.
        write_soon(&e, &table, 2).await;
        let mut young = db.begin(RC);
        let s3 = young.statement().unwrap();
        let done = table.update_in(&mut young, &s3, 4.into(), &number(4)).await;
        assert_eq!(done, Ok(Outcome::Done(4.into())));
        for error in [
            old.statement().err().unwrap(),
            old.savepoint().unwrap_err(),
            s.view(&Versions::default()).err().unwrap(),
            old.rollback_to(savepoint).await.unwrap_err(),
            old.rollback_to(savepoint).await.unwrap_err(),
            old.statement().err().unwrap(),
        ] {
            assert_eq!(error, TransactionError::Evicted);
            assert_eq!(error.sqlstate(), SqlState::DISK_FULL);
        }
        old.rollback().await.unwrap();
        let first = table.get(1.into()).await.unwrap();
        assert_eq!(*first.peek(), Some(row(1, 0, 1000)));
        locks.commit().await.unwrap();
        young.commit().await.unwrap();
        let fourth = table.get(4.into()).await.unwrap();
        assert_eq!(*fourth.peek(), Some(row(4, 4, 1000)));
    });
}

/// A call that waits for somebody's lock ends when its transaction is rolled
/// back, and a commit is told of it.
#[test]
fn a_waiting_call_ends_with_its_transaction() {
    run_small(|e, db, table| async move {
        let mut lock = db.begin(RC);
        let s = lock.statement().unwrap();
        table.lock_in(&mut lock, &s, 3.into()).await.unwrap();
        let waits = {
            let (db, table) = (Rc::clone(&db), table.clone());
            e.spawn(async move {
                let mut old = db.begin(RC);
                let s = old.statement().unwrap();
                table.delete_in(&mut old, &s, 1.into()).await.unwrap();
                let error = table.delete_in(&mut old, &s, 3.into()).await;
                (error, old.commit().await)
            })
        };
        fill(&table, 2).await;
        write_soon(&e, &table, 1).await;
        let (error, commit) = waits.await;
        let evicted = TransactionError::Evicted;
        assert_eq!(error, Err(TableError::Transaction(evicted.clone())));
        assert_eq!(commit.unwrap_err(), evicted);
        lock.commit().await.unwrap();
    });
}

/// The same when the timing is rare: a page had to be read meanwhile.
#[test]
fn overtaken_says_why() {
    run(|_, db, table| async move {
        let _ = table.insert(&row(1, 0, 10)).await.unwrap();
        let mut lock = db.begin(RC);
        let s = lock.statement().unwrap();
        table.lock_in(&mut lock, &s, 1.into()).await.unwrap();
        let mut a = db.begin(RC);
        let evict = a.evictor();
        let mut call = a.call().unwrap();
        let other = lock.txn().writer().unwrap();
        let unique = || Err::<(), _>(TableError::Unique { index: 1.into() });
        assert_eq!(table.heed(unique(), &call), unique());
        evict();
        let evicted = Err(TableError::Transaction(TransactionError::Evicted));
        assert_eq!(table.heed(unique(), &call), evicted);
        // It does not begin to wait.
        assert_eq!(cut(1, T::wait(&mut call, &other)).await, Some(evicted));
        drop(call);
        lock.commit().await.unwrap();
    });
}

/// Rolled back at any wait, a call ends at once and says why, also if it has
/// seen its own changes undone or was about to wait for somebody.
#[test]
fn overtaken_at_any_wait() {
    run(|_, db, table| async move {
        for n in 1..=2 {
            let _ = table.insert(&row(n, 0, 10)).await.unwrap();
        }
        let mut lock = db.begin(RC);
        let s = lock.statement().unwrap();
        table.lock_in(&mut lock, &s, 2.into()).await.unwrap();
        for inserts in [true, false] {
            for polls in 1..40 {
                let mut a = db.begin(RC);
                let s = a.statement().unwrap();
                table.delete_in(&mut a, &s, 1.into()).await.unwrap();
                let mut evict = Some(a.evictor());
                let mut call = Box::pin(async {
                    if inserts {
                        table.insert_in(&mut a, &row(1, 1, 10)).await.map(|_| ())
                    } else {
                        table.delete_in(&mut a, &s, 2.into()).await.map(|_| ())
                    }
                });
                let mut left = polls;
                let done = std::future::poll_fn(|cx| {
                    let done = call.as_mut().poll(cx);
                    left -= i32::from(left > 0);
                    if left == 0
                        && let Some(evict) = evict.take()
                    {
                        evict();
                    }
                    // It is polled again also while it waits for a lock.
                    cx.waker().wake_by_ref();
                    done
                });
                let done = done.await;
                drop(call);
                if evict.is_none() && done.is_err() {
                    let evicted = TableError::Transaction(TransactionError::Evicted);
                    assert_eq!(done, Err(evicted), "after {polls}");
                } else {
                    assert_eq!(done, Ok(()));
                }
                a.rollback().await.unwrap();
            }
        }
        lock.commit().await.unwrap();
        let rows = table.scan(1.into()).await.unwrap();
        assert_eq!(rows.peek().rows.len(), 2);
    });
}

/// The transaction that fills the disk alone is the one that has to go, and
/// one that commits in time does not.
#[test]
fn who_fills_the_disk_goes() {
    run_small(|e, db, table| async move {
        for commits in [true, false] {
            let mut large = db.begin(RC);
            let mut changes = 0;
            let error = loop {
                let s = large.statement().unwrap();
                let id = 1 + changes % 10;
                let savepoint = large.savepoint().unwrap();
                match table.update_in(&mut large, &s, id.into(), &number(1)).await {
                    Ok(_) => large.release(savepoint).unwrap(),
                    Err(error) => break error,
                }
                changes += 1;
                assert!(changes < 20_000, "the disk is never full");
                if commits && changes == 20 {
                    break TableError::Limits;
                }
            };
            if commits {
                large.commit().await.unwrap();
            } else {
                assert!(full(&error), "{error}");
                let after = large.commit().await.unwrap_err();
                assert_eq!(after, TransactionError::Evicted);
            }
            write_soon(&e, &table, 2).await;
            let first = table.get(1.into()).await.unwrap();
            assert_eq!(*first.peek(), Some(row(1, 1, 1000)));
        }
    });
}

/// If one transaction has reserved all the space, small ones that began
/// before it stay, also when many are refused while it is undone.
#[test]
fn a_small_one_does_not_go_for_a_large_one() {
    run_small(|e, db, table| async move {
        let mut small = Vec::new();
        for id in 1..=3 {
            let mut t = db.begin(RC);
            let s = t.statement().unwrap();
            let done = table.update_in(&mut t, &s, id.into(), &number(5)).await;
            assert_eq!(done, Ok(Outcome::Done(id.into())));
            small.push(t);
        }
        let mut large = db.begin(RC);
        for changes in 0.. {
            let s = large.statement().unwrap();
            // A savepoint: its own failure gives nearly nothing back.
            let savepoint = large.savepoint().unwrap();
            match table
                .update_in(&mut large, &s, 9.into(), &number(changes))
                .await
            {
                Ok(_) => large.release(savepoint).unwrap(),
                Err(error) => {
                    assert!(full(&error), "{error}");
                    break;
                }
            }
        }
        let writers: Vec<_> = (4..=8)
            .map(|id| {
                let (e, table) = (e.clone(), table.clone());
                e.clone()
                    .spawn(async move { write_soon(&e, &table, id).await })
            })
            .collect();
        for writer in writers {
            writer.await;
        }
        assert_eq!(large.commit().await.unwrap_err(), TransactionError::Evicted);
        for t in small {
            t.commit().await.unwrap();
        }
    });
}

/// Room that a rollback needs is not given to others, whatever its page looks
/// like; and it is theirs after the end.
#[test]
fn a_rollback_finds_its_room() {
    run(|_, db, table| async move {
        for n in 1..=20 {
            let _ = table.insert(&row(n, n, 1000)).await.unwrap();
        }
        let text = |len| [(2, row(0, 0, len).remove(2))];
        for commits in [false, true] {
            let mut a = db.begin(RC);
            let s = a.statement().unwrap();
            let done = table.update_in(&mut a, &s, 1.into(), &text(0)).await;
            assert_eq!(done, Ok(Outcome::Done(1.into())));
            let done = table.delete_in(&mut a, &s, 2.into()).await;
            assert_eq!(done, Ok(Outcome::Done(2.into())));
            // These want more than the page has without that.
            let grown = table.update(3.into(), &text(2000)).await.unwrap();
            if commits {
                a.commit().await.unwrap();
                let grown = table.update(4.into(), &text(2000)).await.unwrap();
                assert_eq!(*grown.peek(), Some(4.into()));
            } else {
                assert_ne!(*grown.peek(), Some(3.into()));
                a.rollback().await.unwrap();
                let first = table.get(1.into()).await.unwrap();
                assert_eq!(*first.peek(), Some(row(1, 1, 1000)));
                // For the next round.
                let _ = table.delete(3.into()).await.unwrap();
                let _ = table.delete(5.into()).await.unwrap();
            }
        }
    });
}

/// A unique key belongs to a row, not to an entry of the index.
#[test]
fn a_unique_key_waits_for_who_may_have_it() {
    run(|_, db, table| async move {
        let one = row(1, 1, 5);
        for commits in [true, false] {
            let (mut a, mut b) = (db.begin(RC), db.begin(RC));
            let id = table.insert_in(&mut a, &one).await.unwrap();
            let call = waits!(table.insert_in(&mut b, &one));
            let refused = Err(TableError::Unique { index: 1.into() });
            if commits {
                a.commit().await.unwrap();
                assert_eq!(call.await, refused);
                let end = b.txn().depends_on();
                assert_eq!(end, db.store().wal().last_group_end());
                // Who has it can give it up, and take it again.
                let mut owner = db.begin(RC);
                let statement = owner.statement().unwrap();
                let done = table.delete_in(&mut owner, &statement, id).await;
                assert_eq!(done, Ok(Outcome::Done(id)));
                let mut other = db.begin(RC);
                let call = waits!(table.insert_in(&mut other, &one));
                let again = table.insert_in(&mut owner, &one).await.unwrap();
                assert_eq!(table.insert_in(&mut owner, &one).await, refused);
                owner.rollback().await.unwrap();
                // The first row has it again.
                assert_eq!(call.await, refused);
                assert_ne!(again, id);
                assert_eq!(rows(&table).await, [id]);
                assert!(*table.delete(id).await.unwrap().peek());
            } else {
                a.rollback().await.unwrap();
                call.await.unwrap();
                b.commit().await.unwrap();
            }
        }
        // There are many entries with this key by now, and one row. An update
        // may take a key that is gone from another row.
        let _ = table.insert(&row(2, 2, 5)).await.unwrap();
        let ids = rows(&table).await;
        let key = |n| [(0, Datum::Int4(n))];
        let refused = table.update(ids[1], &key(1)).await;
        assert_eq!(refused.unwrap_err(), TableError::Unique { index: 1.into() });
        for (id, n) in [(0, 3), (1, 1), (0, 2), (1, 3), (0, 1)] {
            let done = table.update(ids[id], &key(n)).await.unwrap();
            assert_eq!(*done.peek(), Some(ids[id]));
        }
        let null = [Datum::Null, Datum::Int4(0), Datum::Text("".into())];
        for _ in 0..2 {
            let _ = table.insert(&null).await.unwrap();
        }
    });
}

/// Two that wait for each other: the younger one gives way, at once.
#[test]
fn a_deadlock_ends() {
    run(|e, db, table| async move {
        for n in 1..=2 {
            let _ = table.insert(&row(n, n, 5)).await.unwrap();
        }
        let results = Rc::new(RefCell::new(Vec::new()));
        let mut tasks = Vec::new();
        for (first, second) in [(1, 2), (2, 1)] {
            let (mut t, table) = (db.begin(RC), table.clone());
            let results = Rc::clone(&results);
            let sleep = e.sleep(Duration::from_millis(5));
            tasks.push(e.spawn(async move {
                let s = t.statement().unwrap();
                let done = table.lock_in(&mut t, &s, first.into()).await;
                assert_eq!(done, Ok(Outcome::Done(first.into())));
                sleep.await;
                let done = table.lock_in(&mut t, &s, second.into()).await;
                results.borrow_mut().push((first, done));
            }));
        }
        for task in tasks {
            task.await;
        }
        let results = results.borrow();
        let [(2, Err(e)), (1, Ok(_))] = &results[..] else {
            panic!("{results:?}");
        };
        assert_eq!(e.sqlstate(), SqlState::DEADLOCK_DETECTED);
    });
}

/// A rollback to a savepoint takes rows, locks and index entries back as far
/// as anybody can see, and closes the statements that saw them.
#[test]
fn back_to_a_savepoint() {
    run(|_, db, table| async move {
        for n in 1..=3 {
            let _ = table.insert(&row(n, n, 5)).await.unwrap();
        }
        let mut a = db.begin(RC);
        let s = a.statement().unwrap();
        let values = [(0, Datum::Int4(10)), (1, Datum::Int4(10))];
        table
            .update_in(&mut a, &s, 1.into(), &values)
            .await
            .unwrap();
        let savepoint = a.savepoint().unwrap();
        let old = a.statement().unwrap();
        table.delete_in(&mut a, &old, 2.into()).await.unwrap();
        let new = a.statement().unwrap();
        table
            .update_in(&mut a, &new, 1.into(), &number(11))
            .await
            .unwrap();
        // An error undoes it too.
        let twice = table.insert_in(&mut a, &row(3, 0, 0)).await;
        assert_eq!(twice, Err(TableError::Unique { index: 1.into() }));
        let failed = Err(TableError::Transaction(TransactionError::Failed));
        assert_eq!(table.get_in(&new, 1.into()).await, failed);
        assert_eq!(
            table.insert_in(&mut a, &row(4, 0, 0)).await,
            failed.map(|_| 0.into())
        );
        a.rollback_to(savepoint).await.unwrap();
        let before = [(1, 1), (2, 2), (3, 3)];
        assert_eq!(numbers(&all(&table, &s).await.unwrap()), before);
        let since = [(1, 10), (2, 2), (3, 3)];
        assert_eq!(numbers(&all(&table, &old).await.unwrap()), since);
        // As many changes again: it is not the same list.
        let s = a.statement().unwrap();
        table.delete_in(&mut a, &s, 3.into()).await.unwrap();
        let closed = table.get_in(&new, 1.into()).await.unwrap_err();
        assert_eq!(closed.sqlstate(), SqlState::INVALID_CURSOR_STATE);
        assert_eq!(see(&table, &mut a).await, [(1, 10), (2, 2)]);
        a.commit().await.unwrap();
        assert_eq!(rows(&table).await, [1.into(), 2.into()]);
    });
}

/// The table after a commit.
type State = BTreeMap<u64, Row>;

struct World {
    e: SimEnv,
    db: Rc<Db>,
    table: T,
    states: RefCell<Vec<(Ts, State)>>,
    /// How often things happened that have to be tested.
    counts: Cell<[u32; 7]>,
}

const CHANGED: usize = 0;
const SERIALIZATION: usize = 1;
const DEADLOCK: usize = 2;
const UNIQUE: usize = 3;
const MOVED: usize = 4;
const BACK: usize = 5;
const CUT: usize = 6;

/// A transaction with what it did.
struct Client {
    t: Transaction<SimEnv>,
    writes: Vec<(u64, Option<Row>)>,
}

impl World {
    fn count(&self, what: usize) {
        let mut counts = self.counts.get();
        counts[what] += 1;
        self.counts.set(counts);
    }

    fn below(&self, n: u64) -> usize {
        usize::try_from(self.e.below(n)).unwrap()
    }

    fn number(&self, n: u64) -> i32 {
        i32::try_from(self.e.below(n)).unwrap()
    }

    /// What a statement that begins now has to see.
    fn expected(&self, client: &Client, statement: &Statement<SimEnv>) -> State {
        let ts = statement.view(&Versions::default()).unwrap().snapshot.ts();
        let states = self.states.borrow();
        let (_, state) = states.iter().rfind(|(at, _)| *at <= ts).unwrap();
        let mut state = state.clone();
        apply(&mut state, &client.writes);
        state
    }

    fn latest(&self) -> State {
        self.states.borrow().last().unwrap().1.clone()
    }

    fn row(&self) -> Row {
        let len = [3, 1200, 1900, 2040][self.below(4)];
        let mut row = row(self.number(12), self.number(5), len);
        if self.e.below(6) == 0 {
            row[0] = Datum::Null;
        }
        row
    }

    /// One transaction.
    async fn transaction(&self) {
        let level = if self.e.below(2) == 0 { RC } else { RR };
        let mut client = Client {
            t: self.db.begin(level),
            writes: Vec::new(),
        };
        let mut savepoint = None;
        for _ in 0..=self.e.below(5) {
            if self.e.below(4) == 0 {
                let made = client.t.savepoint().unwrap();
                savepoint = Some((made, client.writes.len()));
            }
            let done = if self.e.below(12) == 0 {
                // The client goes away in the middle.
                let polls = 1 + self.e.below(6);
                let done = cut(polls, self.statement(&mut client)).await;
                if done.is_none() {
                    self.count(CUT);
                }
                done.unwrap_or(Ok(()))
            } else {
                self.statement(&mut client).await
            };
            if let Err(error) = &done {
                self.count(match error {
                    TableError::Serialization => {
                        assert_eq!(level, RR);
                        SERIALIZATION
                    }
                    TableError::Unique { .. } => UNIQUE,
                    TableError::Transaction(_)
                        if error.sqlstate() == SqlState::DEADLOCK_DETECTED =>
                    {
                        DEADLOCK
                    }
                    e => panic!("{e}"),
                });
                assert!(client.t.has_failed());
            }
            if client.t.has_failed() || self.e.below(8) == 0 {
                let Some((savepoint, length)) = savepoint else {
                    break;
                };
                client.t.rollback_to(savepoint).await.unwrap();
                client.writes.truncate(length);
                self.count(BACK);
            }
        }
        if client.t.has_failed() || self.e.below(6) == 0 {
            if self.e.below(2) == 0 {
                client.t.rollback().await.unwrap();
            }
            return;
        }
        let done = client.t.commit().await.unwrap();
        if let Some(ts) = done.ts {
            let mut state = self.latest();
            apply(&mut state, &client.writes);
            let keys = state
                .values()
                .map(|row| &row[0])
                .filter(|key| !key.is_null());
            let mut keys: Vec<_> = keys.map(|key| format!("{key:?}")).collect();
            let count = keys.len();
            keys.sort();
            keys.dedup();
            assert_eq!(keys.len(), count, "a key is there twice");
            self.states.borrow_mut().push((ts, state));
        }
        let durable = self.db.store().wal().wait_durable(done.end);
        durable.await.unwrap();
    }

    async fn statement(&self, client: &mut Client) -> Result<(), TableError> {
        let statement = client.t.statement()?;
        let expected = self.expected(client, &statement);
        let what = self.e.below(10);
        if what < 3 {
            let row = self.row();
            let id = self.table.insert_in(&mut client.t, &row).await?;
            client.writes.push((id.get(), Some(row)));
        } else if what < 5 {
            assert_eq!(all(&self.table, &statement).await?, expected);
        } else {
            // One or more rows, as they were found.
            for (id, seen) in &expected {
                if self.e.below(expected.len() as u64) < 2 {
                    self.change(client, &statement, *id, seen).await?;
                }
            }
        }
        // It has not seen anything of its own changes, nor of others.
        yield_now().await;
        if self.e.below(3) == 0 {
            assert_eq!(all(&self.table, &statement).await?, expected);
        }
        Ok(())
    }

    /// Changes a row, as an executor will.
    async fn change(
        &self,
        client: &mut Client,
        statement: &Statement<SimEnv>,
        id: u64,
        seen: &Row,
    ) -> Result<(), TableError> {
        let got = self.table.get_in(statement, id.into()).await?;
        assert_eq!(got.as_ref(), Some(seen));
        let what = self.e.below(6);
        let new = self.row();
        let (mut id, mut seen) = (RowId::new(id), seen.clone());
        let mut again = false;
        loop {
            let t = &mut client.t;
            let columns = if what == 0 { 0..3 } else { 1..3 };
            let values: Vec<_> = columns.map(|c| (c, new[c].clone())).collect();
            let done = match what {
                4 => self.table.delete_in(t, statement, id).await?,
                5 => self.table.lock_in(t, statement, id).await?,
                _ => self.table.update_in(t, statement, id, &values).await?,
            };
            match done {
                Outcome::Done(now) => {
                    let mut new = seen.clone();
                    for (c, value) in values {
                        new[c] = value;
                    }
                    match what {
                        4 => client.writes.push((id.get(), None)),
                        5 => assert_eq!(now, id),
                        _ => {
                            if now != id {
                                self.count(MOVED);
                                client.writes.push((id.get(), None));
                            }
                            client.writes.push((now.get(), Some(new)));
                        }
                    }
                    return Ok(());
                }
                Outcome::Changed { id: now, row } => {
                    assert!(!again, "it is locked");
                    assert_eq!(statement.level(), RC);
                    // Nobody has it but this one: that is what is committed.
                    assert_eq!(self.latest().get(&now.get()), Some(&row));
                    self.count(CHANGED);
                    (id, seen, again) = (now, row, true);
                }
                Outcome::Gone => {
                    assert_eq!(statement.level(), RC);
                    assert!(!self.latest().contains_key(&id.get()));
                    return Ok(());
                }
                // Each row is changed once here, but one may have moved to
                // where another transaction's row was.
                Outcome::Passed => panic!("row {id} was not changed yet"),
            }
        }
    }
}

fn apply(state: &mut State, writes: &[(u64, Option<Row>)]) {
    for (id, row) in writes {
        match row {
            Some(row) => state.insert(*id, row.clone()),
            None => state.remove(id),
        };
    }
}

/// Polls a future so many times at most, and drops it then.
async fn cut<O>(polls: u64, future: impl Future<Output = O>) -> Option<O> {
    let mut future = std::pin::pin!(future);
    let mut left = polls;
    std::future::poll_fn(|cx| match future.as_mut().poll(cx) {
        std::task::Poll::Ready(done) => std::task::Poll::Ready(Some(done)),
        std::task::Poll::Pending if left == 1 => std::task::Poll::Ready(None),
        std::task::Poll::Pending => {
            left -= 1;
            std::task::Poll::Pending
        }
    })
    .await
}

/// Clients run transactions at the same time, at both levels. Every
/// statement sees the table as it was after the last commit in its snapshot,
/// with the earlier changes of its transaction; and an opening after a crash
/// finds what was committed.
#[test]
fn every_statement_sees_one_state() {
    let mut counts = [0; 7];
    for seed in 0..60 {
        let env = SimEnv::new(seed, SimConfig::default());
        let e = env.clone();
        let run = env.block_on(async move {
            let c = config();
            create(e.clone(), c.geometry, &c.budget).await.unwrap();
            let db = Rc::new(Database::open(e.clone(), c).await.unwrap());
            let table = db.create_table(schema()).await.unwrap();
            let world = Rc::new(World {
                e: e.clone(),
                db,
                table,
                states: RefCell::new(vec![(Ts::ZERO, State::new())]),
                counts: Cell::default(),
            });
            let mut tasks = Vec::new();
            for _ in 0..4 {
                let world = Rc::clone(&world);
                tasks.push(e.spawn(async move {
                    for _ in 0..12 {
                        world.transaction().await;
                    }
                }));
            }
            for task in tasks {
                task.await;
            }
            let mut last = world.db.begin(RC);
            let statement = last.statement().unwrap();
            // What was dropped may still be undone.
            let found = all(&world.table, &statement).await.unwrap();
            assert_eq!(found, world.latest());
            drop((statement, last));
            exact(&world.db, &world.table).await;
            assert_eq!(world.table.missed_entries(), 0);
            (world.latest(), world.counts.get())
        });
        let (expected, count) = run.unwrap();
        (0..7).for_each(|n| counts[n] += count[n]);
        env.crash();
        let e = env.clone();
        env.block_on(async move {
            let db = Database::open(e.clone(), config()).await.unwrap();
            let roots = db.tables().await.unwrap().remove(0);
            let table = db.reopen(roots.table, &schema()).await.unwrap();
            let mut t = db.begin(RC);
            let s = t.statement().unwrap();
            assert_eq!(all(&table, &s).await.unwrap(), expected, "seed {seed}");
            let found = look(&db).await;
            assert_eq!(found.rows, expected.len() as u64);
            drop((s, t));
            db.close().await.unwrap();
        })
        .unwrap();
    }
    assert!(counts.iter().all(|&n| n > 5), "{counts:?}");
}

/// The entries of the indexes when nothing is left to do.
async fn entries(db: &Db, table: &T) -> Vec<Vec<Vec<u8>>> {
    db.quiet().await;
    let mut all = Vec::new();
    for index in 0..table.schema().indexes.len() {
        let (mut found, mut from) = (Vec::new(), Some(Vec::new()));
        while let Some(first) = from {
            let part = table.index_entries(table.nth(index), &first).await.unwrap();
            let part = part.peek().clone();
            found.extend(part.entries.into_iter().map(|(key, _)| key));
            from = part.next;
        }
        all.push(found);
    }
    all
}

/// Those that the rows need, which are read without an index.
async fn needed(db: &Db, table: &T) -> Vec<Vec<Vec<u8>>> {
    let mut t = db.begin(RC);
    let statement = t.statement().unwrap();
    let (mut all, mut from) = (vec![Vec::new(); 2], Some(FIRST_ROW));
    while let Some(first) = from {
        let part = table.scan_in(&statement, first).await.unwrap();
        for (id, row) in part.rows {
            for (index, keys) in all.iter_mut().enumerate() {
                keys.push(with_row_id(table.schema().key(index, &row).unwrap(), id));
            }
        }
        from = part.next;
    }
    for keys in &mut all {
        keys.sort();
    }
    all
}

/// The indexes have what the rows need, and nothing else. No index is read
/// before that by a statement, which would find what freeing and undo forget.
async fn exact(db: &Db, table: &T) {
    let found = entries(db, table).await;
    assert_eq!(found, needed(db, table).await);
}

#[test]
fn entries_go_with_the_last_version_that_needs_them() {
    run(|_, db, table| async move {
        let mut t = db.begin(RC);
        let mut ids = Vec::new();
        for n in 0..4 {
            ids.push(table.insert_in(&mut t, &row(n, 10 + n, 9)).await.unwrap());
        }
        t.commit().await.unwrap();

        // An old snapshot keeps the entries of what it sees.
        let mut old = db.begin(RR);
        let seen = old.statement().unwrap();
        let mut t = db.begin(RC);
        for (id, to) in [(0, 50), (0, 60), (0, 10), (1, 70)] {
            let s = t.statement().unwrap();
            let done = table.update_in(&mut t, &s, ids[id], &number(to)).await;
            assert_eq!(done, Ok(Outcome::Done(ids[id])));
        }
        let s = t.statement().unwrap();
        table.delete_in(&mut t, &s, ids[2]).await.unwrap();
        drop(s);
        t.commit().await.unwrap();
        let found = entries(&db, &table).await;
        assert_eq!((found[0].len(), found[1].len()), (4, 7));
        let found = all(&table, &seen).await.unwrap();
        assert_eq!(numbers(&found), [(1, 10), (2, 11), (3, 12), (4, 13)]);
        drop(seen);
        drop(old);
        exact(&db, &table).await;

        // Undone, whole and to a savepoint, also of a row that has moved.
        for whole in [true, false] {
            let mut t = db.begin(RC);
            let savepoint = t.savepoint().unwrap();
            let s = t.statement().unwrap();
            table.insert_in(&mut t, &row(80, 80, 9)).await.unwrap();
            table
                .update_in(&mut t, &s, ids[1], &number(81))
                .await
                .unwrap();
            table.delete_in(&mut t, &s, ids[3]).await.unwrap();
            drop(s);
            if whole {
                t.rollback().await.unwrap();
            } else {
                t.rollback_to(savepoint).await.unwrap();
                // One of the keys comes back at once.
                let s = t.statement().unwrap();
                table
                    .update_in(&mut t, &s, ids[1], &number(81))
                    .await
                    .unwrap();
                drop(s);
                t.commit().await.unwrap();
            }
            exact(&db, &table).await;
        }
        assert_eq!(table.missed_entries(), 0);
    });
}

#[test]
fn moved_rows_take_their_entries_along() {
    run(|_, db, table| async move {
        let mut t = db.begin(RC);
        for n in 0..8 {
            table.insert_in(&mut t, &row(n, n, 1900)).await.unwrap();
        }
        t.commit().await.unwrap();
        for commits in [false, true] {
            let mut t = db.begin(RC);
            let s = t.statement().unwrap();
            let mut moved = 0;
            for id in 1..=8_u64 {
                let long = [(2, Datum::Text("y".repeat(2040).into()))];
                let done = table.update_in(&mut t, &s, id.into(), &long).await;
                moved += u32::from(done != Ok(Outcome::Done(id.into())));
            }
            assert!(moved > 0);
            drop(s);
            if commits {
                t.commit().await.unwrap();
            } else {
                t.rollback().await.unwrap();
            }
            exact(&db, &table).await;
        }
    });
}

/// A deletion with more keys than the queue takes waits for it.
#[test]
fn a_large_deletion_leaves_nothing() {
    run(|_, db, table| async move {
        let mut t = db.begin(RC);
        for n in 0..300 {
            table.insert_in(&mut t, &row(n, n % 7, 9)).await.unwrap();
        }
        t.commit().await.unwrap();
        let mut t = db.begin(RC);
        let s = t.statement().unwrap();
        for id in 1..=290_u64 {
            table.delete_in(&mut t, &s, id.into()).await.unwrap();
        }
        drop(s);
        t.commit().await.unwrap();
        exact(&db, &table).await;
        assert_eq!(entries(&db, &table).await[0].len(), 10);
        assert_eq!(table.missed_entries(), 0);
    });
}

/// What a crash has left is found by those who read it.
#[test]
fn readers_find_stale_entries() {
    run(|_, db, table| async move {
        let mut t = db.begin(RC);
        for n in 0..3 {
            table.insert_in(&mut t, &row(n, n, 9)).await.unwrap();
        }
        t.commit().await.unwrap();
        let stale = async |index: usize, key: i32| {
            let row = row(key, key, 9);
            let key = table.schema().key(index, &row).unwrap();
            let permit = table.0.pool.permit(columnite_btree::tree::SPLIT_PINS);
            let permit = permit.await.unwrap();
            let entry = with_row_id(key, 2.into());
            let tree = table.tree(&permit, table.nth(index)).unwrap();
            tree.put(&permit, &entry, b"").await.unwrap();
        };
        stale(0, 40).await;
        stale(1, 41).await;
        assert_ne!(entries(&db, &table).await, needed(&db, &table).await);
        let mut t = db.begin(RC);
        let s = t.statement().unwrap();
        assert_eq!(all(&table, &s).await.unwrap().len(), 3);
        exact(&db, &table).await;
        // The check of a unique key is a reader too.
        stale(0, 40).await;
        table.insert_in(&mut t, &row(40, 40, 9)).await.unwrap();
        drop(s);
        t.commit().await.unwrap();
        exact(&db, &table).await;
    });
}

/// That a key is free may rest on a commit that is not durable, also when
/// nothing in the index tells of it any more.
#[test]
fn a_free_key_waits_for_the_commit_that_freed_it() {
    run(|_, db, table| async move {
        let mut t = db.begin(RC);
        let id = table.insert_in(&mut t, &row(1, 1, 9)).await.unwrap();
        t.commit().await.unwrap();
        let mut t = db.begin(RC);
        let s = t.statement().unwrap();
        table.delete_in(&mut t, &s, id).await.unwrap();
        drop(s);
        let end = t.commit().await.unwrap().end;
        assert!(entries(&db, &table).await[0].is_empty());
        let mut t = db.begin(RC);
        table.insert_in(&mut t, &row(1, 1, 9)).await.unwrap();
        assert!(t.txn().depends_on() >= end);
        t.commit().await.unwrap();
    });
}

/// On a full disk entries stay until there is space, and closing does not
/// wait for that.
#[test]
fn a_full_disk_only_delays_the_removal() {
    for closes in [false, true] {
        let env = SimEnv::new(3, SimConfig::default());
        let e = env.clone();
        env.block_on(async move {
            let c = config();
            create(e.clone(), c.geometry, &c.budget).await.unwrap();
            let db = Database::open(e.clone(), c).await.unwrap();
            let table = db.create_table(schema()).await.unwrap();
            let mut old = db.begin(RR);
            let seen = old.statement().unwrap();
            for n in 0..40 {
                let mut t = db.begin(RC);
                let id = table.insert_in(&mut t, &row(n, n, 9)).await.unwrap();
                let s = t.statement().unwrap();
                table.delete_in(&mut t, &s, id).await.unwrap();
                drop(s);
                t.commit().await.unwrap();
            }
            let capacity = Some(e.sim_disk().used());
            e.sim_disk().set_faults(DiskFaults {
                capacity,
                ..DiskFaults::default()
            });
            // Fills the log that there is.
            let mut n = 100;
            loop {
                let mut t = db.begin(RC);
                if table.insert_in(&mut t, &row(n, n, 2000)).await.is_err() {
                    break;
                }
                if t.commit().await.is_err() {
                    break;
                }
                n += 1;
            }
            drop(seen);
            drop(old);
            e.sleep(Duration::from_secs(5)).await;
            if !closes {
                e.sim_disk().set_faults(DiskFaults::default());
                exact(&db, &table).await;
                assert_eq!(table.missed_entries(), 0);
            }
            let before = e.now();
            let _ = db.close().await;
            assert!(e.now() - before < Duration::from_millis(900));
        })
        .unwrap();
    }
}

/// A transaction that deletes many rows, more than the queue takes.
async fn delete_many(db: &Db, table: &T) {
    let mut t = db.begin(RC);
    for n in 0..200 {
        table.insert_in(&mut t, &row(n, n, 9)).await.unwrap();
    }
    t.commit().await.unwrap();
    let mut t = db.begin(RC);
    let s = t.statement().unwrap();
    for id in 1..=200_u64 {
        table.delete_in(&mut t, &s, id.into()).await.unwrap();
    }
    drop(s);
    t.commit().await.unwrap();
}

/// If the log stops while versions wait for the queue, nobody waits for ever.
#[test]
fn nothing_waits_for_the_queue_when_the_log_has_stopped() {
    let env = SimEnv::new(4, SimConfig::default());
    let e = env.clone();
    env.block_on(async move {
        let c = config();
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        let db = Database::open(e.clone(), c).await.unwrap();
        let table = db.create_table(schema()).await.unwrap();
        delete_many(&db, &table).await;
        let cause = SysError::InvalidInput("stopped by the test");
        db.store().wal().stop("test", "wal", cause);
        db.quiet().await;
        assert!(table.0.versions.borrow().is_empty());
        assert!(db.close().await.is_err());
    })
    .unwrap();
}

/// Closing does not wait for a permit that a call without a poll holds up.
#[test]
fn closing_does_not_wait_for_a_removal() {
    let env = SimEnv::new(5, SimConfig::default());
    let e = env.clone();
    env.block_on(async move {
        let c = config();
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        let db = Database::open(e.clone(), c).await.unwrap();
        let table = db.create_table(schema()).await.unwrap();
        let permit = table.0.pool.permit(MAX_PINS).await.unwrap();
        table
            .0
            .versions
            .borrow_mut()
            .met(1.into(), 1.into(), b"key");
        e.sleep(Duration::from_millis(1)).await;
        assert!(table.0.cleaning.get());
        db.transactions().close().await.unwrap();
        assert!(!table.0.cleaning.get());
        drop(permit);
        // It is closed already.
        assert!(db.close().await.is_err());
    })
    .unwrap();
}

/// A key that is undone may be that of an older version, which somebody
/// still sees.
#[test]
fn an_older_version_keeps_its_entry() {
    run(|_, db, table| async move {
        let mut t = db.begin(RC);
        table.insert_in(&mut t, &row(1, 10, 9)).await.unwrap();
        t.commit().await.unwrap();
        let mut old = db.begin(RR);
        let seen = old.statement().unwrap();
        set(&table, &db, 20).await;
        let mut t = db.begin(RC);
        let s = t.statement().unwrap();
        let ten = number(10);
        let back = table.update_in(&mut t, &s, FIRST_ROW, &ten).await;
        assert_eq!(back, Ok(Outcome::Done(FIRST_ROW)));
        drop(s);
        t.rollback().await.unwrap();
        assert_eq!(entries(&db, &table).await[1].len(), 2);
        assert_eq!(numbers(&all(&table, &seen).await.unwrap()), [(1, 10)]);
        drop(seen);
        drop(old);
        exact(&db, &table).await;
    });
}

/// Gives the first row another number.
async fn set(table: &T, db: &Db, to: i32) {
    let mut t = db.begin(RC);
    let s = t.statement().unwrap();
    let done = table.update_in(&mut t, &s, FIRST_ROW, &number(to)).await;
    assert_eq!(done, Ok(Outcome::Done(FIRST_ROW)));
    drop(s);
    t.commit().await.unwrap();
}

/// A writer brings a key back while the task reads the leaf to remove its
/// entry, which was stale until then.
#[test]
fn a_key_that_comes_back_keeps_its_entry() {
    run(|e, db, table| async move {
        // Several leaves, and more pages than the pool has.
        let mut t = db.begin(RC);
        for n in 0..1500 {
            table.insert_in(&mut t, &row(n, n, 700)).await.unwrap();
        }
        t.commit().await.unwrap();
        let id = FIRST_ROW;
        for delay in 0..200 {
            let mut old = db.begin(RR);
            let seen = old.statement().unwrap();
            set(&table, &db, 1_000_000).await;
            // The leaf of the old key leaves the pool, the row's page stays.
            let mut from = Some(FIRST_ROW);
            while let Some(first) = from {
                from = table.scan_in(&seen, first).await.unwrap().next;
            }
            table.get_in(&seen, id).await.unwrap();
            let writer = {
                let (table, db) = (table.clone(), Rc::clone(&db));
                e.spawn(async move { set(&table, &db, 0).await })
            };
            e.sleep(Duration::from_micros(2 * delay)).await;
            // Now nobody needs the old key.
            drop(seen);
            drop(old);
            writer.await;
            db.quiet().await;
            let first = table.index_entries(table.nth(1), &[]).await.unwrap();
            let entry = with_row_id(table.schema().key(1, &row(0, 0, 0)).unwrap(), id);
            assert_eq!(first.peek().entries[0].0, entry, "after {delay}");
        }
        exact(&db, &table).await;
    });
}

const TOO_OLD: TableError = TableError::Transaction(TransactionError::TooOld);

/// All ways to look at rows. The row and the entry that the last ones ask
/// for are gone altogether.
async fn look_by(
    way: usize,
    table: &T,
    a: &mut Transaction<SimEnv>,
    s: &Statement<SimEnv>,
) -> Result<(), TableError> {
    let id = 1.into();
    match way {
        0 => table.get_in(s, id).await.map(drop),
        1 => table.scan_in(s, FIRST_ROW).await.map(drop),
        2 => table
            .scan_index_in(s, table.nth(0), &[], None)
            .await
            .map(drop),
        3 => table.lock_in(a, s, id).await.map(drop),
        4 => table.update_in(a, s, id, &number(7)).await.map(drop),
        _ => table.delete_in(a, s, id).await.map(drop),
    }
}

/// A snapshot without protection can read a table that has kept its
/// versions. In one that has not, every way to look at rows says so, and the
/// transaction cannot commit what it did before.
#[test]
fn a_snapshot_is_too_old_only_where_versions_are_gone() {
    run(|_, db, quiet| async move {
        let busy = db.create_table(schema()).await.unwrap();
        let _ = quiet.insert(&row(1, 1, 10)).await.unwrap();
        for way in 0..6 {
            for deletes in [false, true] {
                let id = busy.insert(&row(1, 1, 10)).await.unwrap();
                let id = *id.peek();
                let mut a = db.begin(if way % 2 == 0 { RC } else { RR });
                a.savepoint().unwrap();
                quiet.insert_in(&mut a, &row(100, 0, 10)).await.unwrap();
                let s = a.statement().unwrap();
                if deletes {
                    let _ = busy.delete(id).await.unwrap();
                } else {
                    let _ = busy.update(id, &number(2)).await.unwrap();
                }
                db.quiet().await;
                assert_eq!(all(&busy, &s).await.unwrap().len(), 1);
                db.transactions().unprotect();
                db.quiet().await;
                // The row is not there any more, nor is its entry.
                assert!(!busy.0.versions.borrow().any(id..RowId::MAX));
                // The other one is its own.
                assert_eq!(all(&quiet, &s).await.unwrap().len(), 2, "way {way}");
                let before = a.txn().depends_on();
                assert_eq!(look_by(way, &busy, &mut a, &s).await, Err(TOO_OLD));
                assert!(a.txn().depends_on() > before);
                assert_eq!(TOO_OLD.sqlstate(), SqlState::SNAPSHOT_TOO_OLD);
                assert!(TOO_OLD.hint().is_some());
                let after = quiet.get_in(&s, 1.into()).await.unwrap_err();
                assert_eq!(after, TransactionError::Failed.into());
                assert_eq!(a.commit().await.unwrap_err(), TransactionError::Failed);
                if !deletes {
                    let _ = busy.delete(id).await.unwrap();
                }
                db.quiet().await;
            }
        }
        assert_eq!(rows(&quiet).await.len(), 1);
    });
}

/// Going back to a savepoint does not bring versions back: with the same
/// snapshot it fails again, with a new one it does not.
#[test]
fn a_savepoint_does_not_help_an_old_snapshot() {
    run(|_, db, table| async move {
        let _ = table.insert(&row(1, 1, 10)).await.unwrap();
        for (level, again) in [(RC, false), (RR, true)] {
            let mut a = db.begin(level);
            let s = a.statement().unwrap();
            let savepoint = a.savepoint().unwrap();
            let _ = table.update(1.into(), &number(2)).await.unwrap();
            db.transactions().unprotect();
            db.quiet().await;
            assert_eq!(table.get_in(&s, 1.into()).await, Err(TOO_OLD));
            a.rollback_to(savepoint).await.unwrap();
            let s = a.statement().unwrap();
            let done = table.get_in(&s, 1.into()).await;
            assert_eq!(done.is_err(), again, "{done:?}");
        }
    });
}

/// A cursor is read while a change of the same transaction waits for a row.
/// When the read fails, the change must not wait on.
#[test]
fn a_failed_read_ends_the_wait_of_a_change() {
    run(|e, db, table| async move {
        for key in 1..=2 {
            let _ = table.insert(&row(key, 1, 10)).await.unwrap();
        }
        for with_savepoint in [false, true] {
            let mut holder = db.begin(RC);
            let s = holder.statement().unwrap();
            table.lock_in(&mut holder, &s, 2.into()).await.unwrap();
            let mut a = db.begin(RC);
            if with_savepoint {
                a.savepoint().unwrap();
            }
            let cursor = a.statement().unwrap();
            let _ = table.update(1.into(), &number(2)).await.unwrap();
            db.transactions().unprotect();
            db.quiet().await;
            let change = e.spawn({
                let table = table.clone();
                async move {
                    let s = a.statement().unwrap();
                    let done = table.update_in(&mut a, &s, 2.into(), &number(3)).await;
                    (done, a)
                }
            });
            e.sleep(Duration::from_millis(1)).await;
            assert_eq!(table.get_in(&cursor, 1.into()).await, Err(TOO_OLD));
            // The holder has not ended.
            let (done, a) = change.await;
            assert_eq!(done, Err(TransactionError::Failed.into()));
            // Nor is it in the way of anybody who waits for the other one.
            drop(a);
            holder.commit().await.unwrap();
        }
    });
}

/// A client can keep the cursor of a transaction that has ended. It keeps no
/// versions.
#[test]
fn a_dead_cursor_keeps_nothing() {
    run(|_, db, table| async move {
        let _ = table.insert(&row(1, 1, 10)).await.unwrap();
        let mut cursors = Vec::new();
        for ends in 0..3 {
            let mut a = db.begin(RR);
            cursors.push(a.statement().unwrap());
            match ends {
                0 => drop(a.commit().await.unwrap()),
                1 => drop(a),
                _ => {
                    a.fail();
                    cursors.push(db.begin(RC).statement().unwrap());
                }
            }
        }
        let _ = table.update(1.into(), &number(2)).await.unwrap();
        db.quiet().await;
        assert!(table.0.versions.borrow().is_empty());
    });
}

/// Works with the least memory for versions, on ten rows.
fn run_tight<F: Future<Output = ()> + 'static>(f: impl FnOnce(SimEnv, Rc<Db>, T) -> F + 'static) {
    let c = Config {
        versions: MIN_VERSIONS,
        ..config()
    };
    run_with(c, |e, db, table| async move {
        for key in 1..=10 {
            let _ = table.insert(&row(key, 0, 1000)).await.unwrap();
        }
        db.quiet().await;
        f(e, db, table).await;
    });
}

fn text(len: usize) -> [(usize, Datum<'static>); 1] {
    [(2, row(0, 0, len).remove(2))]
}

/// Changes texts of a row until so much of the memory is used.
async fn use_memory(db: &Db, table: &T, id: u64, until: usize) {
    for n in 0.. {
        if db.version_counts().used >= until {
            break;
        }
        let _ = table.update(id.into(), &text(900 + n % 100)).await.unwrap();
    }
}

fn is_out_of_memory(e: &TableError) -> bool {
    matches!(
        e,
        TableError::Transaction(TransactionError::VersionMemory { .. })
    )
}

/// An idle reader with an old snapshot: the writers go on, and it is told.
/// Those with newer snapshots are left alone.
#[test]
fn an_idle_reader_does_not_stop_the_writers() {
    run_tight(|_, db, table| async move {
        let mut old = db.begin(RR);
        let s = old.statement().unwrap();
        use_memory(&db, &table, 1, MIN_VERSIONS / 2).await;
        let mut newer = db.begin(RR);
        let s2 = newer.statement().unwrap();
        while db.version_counts().unprotected == 0 {
            let _ = table.update(1.into(), &text(900)).await.unwrap();
        }
        let _ = table.update(1.into(), &text(900)).await.unwrap();
        let counts = db.version_counts();
        assert!(counts.waited > 0 && counts.used <= MIN_VERSIONS);
        assert_eq!((counts.refused, counts.own), (0, 0));
        assert!(table.get_in(&s2, 1.into()).await.unwrap().is_some());
        assert_eq!(table.get_in(&s, 1.into()).await, Err(TOO_OLD));
        for _ in 0..200 {
            let _ = table.update(1.into(), &text(900)).await.unwrap();
        }
        assert_eq!(table.get_in(&s2, 1.into()).await, Err(TOO_OLD));
        db.quiet().await;
    });
}

/// If open transactions need all of it, the one that asks fails, and no
/// reader is touched. Going back to a savepoint is enough to go on.
#[test]
fn a_large_transaction_fails_alone() {
    run_tight(|_, db, table| async move {
        let mut reader = db.begin(RR);
        let s = reader.statement().unwrap();
        let _ = table.update(1.into(), &text(900)).await.unwrap();
        let mut large = db.begin(RC);
        let own = large.statement().unwrap();
        let done = table
            .update_in(&mut large, &own, 2.into(), &number(5))
            .await;
        done.unwrap();
        let savepoint = large.savepoint().unwrap();
        // The reader's versions would not be enough.
        let mut call = large.call().unwrap();
        assert!(!call.has_memory(MIN_VERSIONS));
        let error = call.wait_for_memory(MIN_VERSIONS).await.unwrap_err();
        assert_eq!(error.sqlstate(), SqlState::OUT_OF_MEMORY);
        drop(call);
        let counts = db.version_counts();
        assert_eq!((counts.refused, counts.unprotected), (1, 0));
        assert!(table.get_in(&s, 1.into()).await.unwrap().is_some());
        large.rollback_to(savepoint).await.unwrap();
        let error = loop {
            let s = large.statement().unwrap();
            let done = table.update_in(&mut large, &s, 2.into(), &text(900)).await;
            if let Err(e) = done {
                break e;
            }
        };
        assert!(is_out_of_memory(&error), "{error}");
        assert_eq!(error.sqlstate(), SqlState::OUT_OF_MEMORY);
        assert!(error.hint().is_some() && error.to_string().contains("131072"));
        assert_eq!(db.version_counts().refused, 2);
        large.rollback_to(savepoint).await.unwrap();
        let s = large.statement().unwrap();
        table
            .update_in(&mut large, &s, 2.into(), &text(900))
            .await
            .unwrap();
        large.commit().await.unwrap();
        let now = table.get(2.into()).await.unwrap();
        assert_eq!(now.peek().as_ref().unwrap()[1], Datum::Int4(5));
    });
}

/// Memory that a rollback is about to give back is waited for: nobody else
/// fails or loses a snapshot because of it.
#[test]
fn a_rollback_under_way_is_waited_for() {
    run_tight(|_, db, table| async move {
        let mut reader = db.begin(RR);
        let s = reader.statement().unwrap();
        let _ = table.update(1.into(), &text(900)).await.unwrap();
        let mut large = db.begin(RC);
        while db.version_counts().used < MIN_VERSIONS - 1000 {
            let s = large.statement().unwrap();
            table
                .update_in(&mut large, &s, 2.into(), &text(900))
                .await
                .unwrap();
        }
        large.fail();
        // In the same step, so all of it is still there.
        let mut next = db.begin(RC);
        let mut call = next.call().unwrap();
        assert!(!call.has_memory(20_000));
        call.wait_for_memory(20_000).await.unwrap();
        call.done();
        let counts = db.version_counts();
        assert_eq!((counts.refused, counts.unprotected), (0, 0));
        assert!(counts.waited > 0);
        assert!(table.get_in(&s, 1.into()).await.unwrap().is_some());
    });
}

/// Whose own snapshot is in the way fails alone. Others with old snapshots
/// keep them.
#[test]
fn who_is_in_the_way_itself_fails() {
    run_tight(|_, db, table| async move {
        let mut a = db.begin(RR);
        drop(a.statement().unwrap());
        let mut other = db.begin(RR);
        let s2 = other.statement().unwrap();
        use_memory(&db, &table, 1, MIN_VERSIONS - 4000).await;
        assert_eq!(db.version_counts().unprotected, 0);
        let error = loop {
            // The snapshot is that of the first one.
            let s = a.statement().unwrap();
            let done = table.update_in(&mut a, &s, 2.into(), &text(900)).await;
            match done {
                Ok(_) => {}
                Err(e) => break e,
            }
        };
        assert_eq!(error, TOO_OLD);
        let counts = db.version_counts();
        assert_eq!((counts.own, counts.unprotected), (1, 0));
        assert!(a.has_failed());
        assert!(table.get_in(&s2, 1.into()).await.unwrap().is_some());
    });
}

/// Who waits first gets its memory first, though smaller ones could go on,
/// and keeps it until its change.
#[test]
fn small_changes_do_not_overtake_a_large_one() {
    run_tight(|e, db, _| async move {
        let mut a = db.begin(RC);
        let mut holder = a.call().unwrap();
        let most = MIN_VERSIONS - 8000;
        assert!(holder.has_memory(most));
        let order = Rc::new(RefCell::new(Vec::new()));
        let mut tasks = Vec::new();
        for n in 0..6_u64 {
            let (db, order) = (Rc::clone(&db), Rc::clone(&order));
            tasks.push(e.spawn(async move {
                let mut t = db.begin(RC);
                let mut call = t.call().unwrap();
                let bytes = if n == 0 { 100_000 } else { 1000 };
                if !call.has_memory(bytes) {
                    call.wait_for_memory(bytes).await.unwrap();
                }
                order.borrow_mut().push(n);
                assert!(call.has_memory(bytes));
                call.done();
            }));
            e.sleep(Duration::from_millis(1)).await;
        }
        // There is room for the small ones.
        assert!(order.borrow().is_empty());
        holder.done();
        for task in tasks {
            task.await;
        }
        assert_eq!(*order.borrow(), [0, 1, 2, 3, 4, 5]);
        a.commit().await.unwrap();
    });
}

/// A wait for memory ends when it is dropped, when the transaction is rolled
/// back, when a cursor fails it, and when the log stops. Nothing stays
/// granted.
#[test]
fn a_wait_for_memory_ends() {
    for way in 0..4 {
        let env = SimEnv::new(1, SimConfig::default());
        let e = env.clone();
        env.block_on(async move {
            let c = Config {
                versions: MIN_VERSIONS,
                ..config()
            };
            create(e.clone(), c.geometry, &c.budget).await.unwrap();
            let db = Rc::new(Database::open(e.clone(), c).await.unwrap());
            let table = db.create_table(schema()).await.unwrap();
            let _ = table.insert(&row(1, 0, 10)).await.unwrap();
            let mut holder = db.begin(RC);
            let mut granted = holder.call().unwrap();
            let mut a = db.begin(RC);
            let cursor = a.statement().unwrap();
            let evict = a.evictor();
            let _ = table.update(1.into(), &number(1)).await.unwrap();
            db.transactions().unprotect();
            db.quiet().await;
            assert!(granted.has_memory(MIN_VERSIONS - BASE));
            let mut waits = Box::pin(async {
                let done = table.insert_in(&mut a, &row(2, 0, 10)).await;
                done.unwrap_err()
            });
            // It is not woken, so it has to be polled again.
            for _ in 0..100 {
                assert_eq!(cut(1, waits.as_mut()).await, None);
                e.sleep(Duration::from_micros(100)).await;
            }
            let expected = match way {
                0 => None,
                1 => {
                    evict();
                    Some(SqlState::DISK_FULL)
                }
                2 => {
                    assert_eq!(table.get_in(&cursor, 1.into()).await, Err(TOO_OLD));
                    Some(SqlState::IN_FAILED_SQL_TRANSACTION)
                }
                _ => {
                    db.store().wal().stop("test", "wal", SysError::Io);
                    Some(SqlState::IO_ERROR)
                }
            };
            if let Some(expected) = expected {
                assert_eq!(waits.await.sqlstate(), expected, "way {way}");
            } else {
                drop(waits);
            }
            assert_eq!(db.version_counts().used, MIN_VERSIONS);
            granted.done();
            assert_eq!(db.version_counts().used, 0);
            drop((a, holder, cursor, table));
            let closed = Rc::into_inner(db).unwrap().close().await;
            assert_eq!(closed.is_err(), way == 3);
        })
        .unwrap();
    }
}

/// Whether a new transaction gets so many bytes, which has to be soon.
async fn gets(db: &Rc<Db>, e: &SimEnv, bytes: usize) -> Result<(), TransactionError> {
    let db = Rc::clone(db);
    let task = e.spawn(async move {
        let mut t = db.begin(RC);
        let mut call = t.call().unwrap();
        call.wait_for_memory(bytes).await?;
        call.done();
        Ok(())
    });
    task.await
}

/// A client can stop to go on with a call. When its transaction has to go,
/// neither its grant nor its place in the queue is in the way of others.
#[test]
fn a_silent_client_does_not_keep_memory() {
    run_tight(|e, db, table| async move {
        let mut a = db.begin(RC);
        let evict = a.evictor();
        let mut granted = a.call().unwrap();
        assert!(granted.has_memory(MIN_VERSIONS - BASE));
        let mut b = db.begin(RC);
        let evict_b = b.evictor();
        let new = row(100, 0, 10);
        let mut first = Box::pin(table.insert_in(&mut b, &new));
        while db.transactions().nobody_waits() {
            assert!(cut(1, first.as_mut()).await.is_none());
            e.sleep(Duration::from_micros(100)).await;
        }
        evict();
        evict_b();
        assert_eq!(db.version_counts().used, 0);
        gets(&db, &e, MIN_VERSIONS - BASE).await.unwrap();
        // It cannot get anything any more.
        assert!(!granted.has_memory(10));
        let error = first.await.unwrap_err();
        assert_eq!(error, TransactionError::Evicted.into());
        drop(granted);
    });
}

/// Who waits for a row keeps no memory: the one that has the row may need
/// it.
#[test]
fn who_waits_for_a_row_returns_its_memory() {
    run_tight(|e, db, table| async move {
        let mut holder = db.begin(RC);
        let s = holder.statement().unwrap();
        table.lock_in(&mut holder, &s, 1.into()).await.unwrap();
        let used = db.version_counts().used;
        let waits = {
            let table = table.clone();
            e.spawn(async move { table.update(1.into(), &number(2)).await.map(|_| ()) })
        };
        e.sleep(Duration::from_millis(5)).await;
        assert_eq!(db.version_counts().used, used);
        gets(&db, &e, MIN_VERSIONS - used - BASE).await.unwrap();
        holder.commit().await.unwrap();
        waits.await.unwrap();
    });
}

/// If the versions that its own snapshot keeps are too many anyway, older
/// snapshots of others are left alone.
#[test]
fn nobody_loses_a_snapshot_in_vain() {
    run_tight(|_, db, table| async move {
        let mut old = db.begin(RR);
        let s = old.statement().unwrap();
        use_memory(&db, &table, 1, MIN_VERSIONS / 6).await;
        let mut a = db.begin(RR);
        drop(a.statement().unwrap());
        use_memory(&db, &table, 1, MIN_VERSIONS * 2 / 3).await;
        let before = a.txn().depends_on();
        let mut call = a.call().unwrap();
        // More than is left, also without the versions of the first part.
        let error = call.wait_for_memory(MIN_VERSIONS * 5 / 8).await;
        assert_eq!(error, Err(TransactionError::TooOld));
        // It tells of commits that its snapshot does not have.
        assert!(call.txn().depends_on() > before);
        drop(call);
        let counts = db.version_counts();
        assert_eq!((counts.own, counts.unprotected), (1, 0));
        assert!(table.get_in(&s, 1.into()).await.unwrap().is_some());
        // Less is there when only the oldest one gives way.
        let mut b = db.begin(RR);
        let mut call = b.call().unwrap();
        call.wait_for_memory(MIN_VERSIONS * 5 / 8).await.unwrap();
        call.done();
        assert_eq!(table.get_in(&s, 1.into()).await, Err(TOO_OLD));
    });
}

/// A single operation that fails for its old snapshot waits until the commit
/// is durable of which that tells.
#[test]
fn too_old_is_told_when_the_commit_is_durable() {
    run(|e, db, table| async move {
        for key in 1..=2 {
            let _ = table.insert(&row(key, 0, 10)).await.unwrap();
        }
        let mut holder = db.begin(RC);
        let s = holder.statement().unwrap();
        table.lock_in(&mut holder, &s, 1.into()).await.unwrap();
        let waits = {
            let (db, table) = (Rc::clone(&db), table.clone());
            e.spawn(async move {
                let done = table.update(1.into(), &number(2)).await.map(|_| ());
                (done, db.store().wal().durable())
            })
        };
        e.sleep(Duration::from_millis(5)).await;
        let mut other = db.begin(RC);
        let s = other.statement().unwrap();
        table
            .update_in(&mut other, &s, 2.into(), &number(3))
            .await
            .unwrap();
        drop(s);
        let end = other.commit().await.unwrap().end;
        db.transactions().unprotect();
        while table.0.versions.borrow().freed() == Ts::ZERO {
            yield_now().await;
        }
        assert!(db.store().wal().durable() < end);
        holder.commit().await.unwrap();
        let (done, durable) = waits.await;
        assert_eq!(done, Err(TOO_OLD));
        assert!(durable >= end);
    });
}

/// Closing ends a wait for memory too.
#[test]
fn closing_ends_a_wait_for_memory() {
    let env = SimEnv::new(1, SimConfig::default());
    let e = env.clone();
    env.block_on(async move {
        let c = config();
        let (budget, limit) = (c.budget.clone(), c.versions);
        create(e.clone(), c.geometry, &budget).await.unwrap();
        let db = Database::open(e.clone(), c).await.unwrap();
        let (mut a, mut b) = (db.begin(RC), db.begin(RC));
        let mut granted = a.call().unwrap();
        assert!(granted.has_memory(limit - BASE));
        let waits = e.spawn(async move {
            let mut call = b.call().unwrap();
            call.wait_for_memory(10).await
        });
        yield_now().await;
        db.close().await.unwrap();
        assert!(waits.await.is_err());
        assert_eq!(budget.used(), 0);
        granted.done();
    })
    .unwrap();
}

/// Several calls that belong together fail the transaction if they end in the
/// middle, but only if they have changed or locked something.
#[test]
fn several_calls_are_not_left_half_done() {
    run(|_, db, table| async move {
        let id = *table.insert(&row(1, 1, 10)).await.unwrap().peek();
        for locks in [false, true] {
            let mut a = db.begin(RC);
            table.insert_in(&mut a, &row(2, 2, 10)).await.unwrap();
            // Nothing has happened since, however it ends.
            drop(a.several());
            let mut t = a.several();
            let s = t.statement().unwrap();
            assert_eq!(all(&table, &s).await.unwrap().len(), 2);
            drop(t);
            assert!(!a.has_failed());
            // It is done.
            let mut t = a.several();
            table.insert_in(&mut t, &row(3, 3, 10)).await.unwrap();
            t.done();
            assert!(!a.has_failed());
            // The list gets shorter, and as long as before again.
            let savepoint = a.savepoint().unwrap();
            table.insert_in(&mut a, &row(4, 4, 10)).await.unwrap();
            let mut t = a.several();
            t.rollback_to(savepoint).await.unwrap();
            if locks {
                let s = t.statement().unwrap();
                table.lock_in(&mut t, &s, id).await.unwrap();
            } else {
                table.insert_in(&mut t, &row(5, 5, 10)).await.unwrap();
            }
            drop(t);
            assert!(a.has_failed());
            a.rollback().await.unwrap();
        }
        assert_eq!(rows(&table).await.len(), 1);
    });
}

/// What a statement says of something that it should have found, in the
/// order of what excuses it.
#[test]
fn why_something_is_gone() {
    run(|_, db, table| async move {
        let _ = table.insert(&row(1, 1, 10)).await.unwrap();
        let mut a = db.begin(RR);
        let s = a.statement().unwrap();
        assert_eq!(s.gone().sqlstate(), SqlState::DATA_CORRUPTED);
        assert!(!a.has_failed());
        // It has seen what is undone since.
        let savepoint = a.savepoint().unwrap();
        table.insert_in(&mut a, &row(2, 2, 10)).await.unwrap();
        let closed = a.statement().unwrap();
        a.rollback_to(savepoint).await.unwrap();
        assert_eq!(closed.gone(), TransactionError::Closed.into());
        assert!(!a.has_failed());
        // Others have gone on, and its snapshot is not protected any more.
        let _ = table.update(1.into(), &number(2)).await.unwrap();
        db.transactions().unprotect();
        assert_eq!(closed.gone(), TransactionError::Closed.into());
        let before = a.txn().depends_on();
        assert_eq!(s.gone(), TOO_OLD);
        assert!(a.has_failed() && a.txn().depends_on() > before);
        assert_eq!(s.gone(), TransactionError::Failed.into());
        // One that was rolled back for a full disk.
        let mut b = db.begin(RC);
        table.insert_in(&mut b, &row(3, 3, 10)).await.unwrap();
        let s = b.statement().unwrap();
        b.evictor()();
        assert_eq!(s.gone().sqlstate(), SqlState::DISK_FULL);
    });
}
