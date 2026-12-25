// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::Cell;
use std::future::poll_fn;
use std::pin::{Pin as Pinned, pin};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use columnite_base::memory::{Limit, MemoryBudget};
use columnite_buffer::change::{item_len, run_need};
use columnite_hot::page::Column;
use columnite_sys::sim::{SimConfig, SimEnv};
use columnite_types::{DataType, Datum};
use columnite_wal::segment::Geometry;

use super::*;
use crate::create::create;
use crate::database::{Database, MIN_LOG_BUFFER};
use crate::store::{Checkpoints, Config, yield_now};
use crate::table::{FIRST_ROW, IndexSchema, MAX_PINS, Row, Schema};
use crate::transaction::{BASE, Level, TransactionError};

const RC: Level = Level::ReadCommitted;
const RR: Level = Level::RepeatableRead;

type Db = Database<SimEnv>;
type T = Table<SimEnv>;

fn config() -> Config {
    Config {
        geometry: Geometry::new(1 << 20).unwrap(),
        log_buffer: MIN_LOG_BUFFER,
        versions: 4 << 20,
        budget: MemoryBudget::root("test", Limit::Unlimited),
        max_frames: 2 * MAX_PINS,
        grow_by: 1 << 18,
        apply: |_, _| false,
        check: |_| None,
        undo: |_| None,
        checkpoints: Checkpoints::DEFAULT,
        free_trees: true,
    }
}

/// One number, which is unique.
fn schema() -> Schema {
    Schema {
        version: 1,
        columns: vec![Column {
            id: 1,
            data_type: DataType::Int4,
            nullable: false,
        }],
        indexes: vec![IndexSchema {
            columns: vec![(0, false)],
            unique: true,
        }],
    }
}

fn row(n: i32) -> Row {
    vec![Datum::Int4(n)]
}

fn run<F: Future<Output = ()> + 'static>(f: impl FnOnce(SimEnv, Rc<Db>) -> F + 'static) {
    let env = SimEnv::new(1, SimConfig::default());
    let e = env.clone();
    env.block_on(async move {
        let c = config();
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        let db = Rc::new(Database::open(e.clone(), c).await.unwrap());
        f(e, Rc::clone(&db)).await;
        // Nothing is left when nobody needs it.
        db.quiet().await;
        db.check_versions().unwrap();
        assert_eq!(db.version_counts().used, 0);
        Rc::into_inner(db).unwrap().close().await.unwrap();
    })
    .unwrap();
}

/// Lets a call go on until it waits for somebody.
async fn waits<F: Future>(e: &SimEnv, mut call: Pinned<&mut F>) {
    for _ in 0..50 {
        let mut context = Context::from_waker(Waker::noop());
        assert!(call.as_mut().poll(&mut context).is_pending(), "it ends");
        e.sleep(Duration::from_micros(200)).await;
    }
}

/// The tables that everybody can see.
async fn there(db: &Db) -> Vec<u32> {
    let tables = db.tables().await.unwrap();
    assert!(tables.iter().all(|roots| !roots.dropped));
    tables.iter().map(|roots| roots.table.get()).collect()
}

/// The number of rows that a new statement sees, by all ways.
async fn count(table: &T, t: &mut Transaction<SimEnv>) -> Result<usize, TableError> {
    let statement = t.statement()?;
    count_by(table, &statement).await
}

async fn count_by(table: &T, statement: &Statement<SimEnv>) -> Result<usize, TableError> {
    let rows = table.scan_in(statement, FIRST_ROW).await;
    let one = table.get_in(statement, FIRST_ROW).await;
    let found = table
        .scan_index_in(statement, table.nth(0), &[], None)
        .await;
    match (rows, one, found) {
        (Ok(rows), Ok(_), Ok(found)) => {
            assert_eq!(rows.rows.len(), found.rows.len());
            Ok(rows.rows.len())
        }
        (Err(a), Err(b), Err(c)) => {
            assert!(a == b && b == c, "{a}, {b}, {c}");
            Err(a)
        }
        other => panic!("{other:?}"),
    }
}

const fn gone<X>(table: u32) -> Result<X, TableError> {
    Err(TableError::NoTable(columnite_base::id::TableId::new(table)))
}

#[test]
fn a_new_table_is_there_for_others_after_the_commit() {
    run(|e, db| async move {
        for commits in [true, false] {
            let id = if commits { 1 } else { 2 };
            let mut old = db.begin(RR);
            let (mut a, mut b) = (db.begin(RC), db.begin(RC));
            let before = there(&db).await;
            let seen = old.statement().unwrap();
            let table = db.create_table_in(&mut a, schema()).await.unwrap();
            table.insert_in(&mut a, &row(1)).await.unwrap();
            assert_eq!(count(&table, &mut a).await, Ok(1));
            assert_eq!(count(&table, &mut b).await, gone(id));
            assert_eq!(there(&db).await, before);
            let one = row(2);
            let mut insert = Box::pin(table.insert_in(&mut b, &one));
            waits(&e, insert.as_mut()).await;
            if commits {
                a.commit().await.unwrap();
                assert_eq!(insert.await, Ok(2.into()));
                assert_eq!(count(&table, &mut b).await, Ok(2));
                b.commit().await.unwrap();
                assert_eq!(there(&db).await, [1]);
                assert!(db.reopen(id.into(), &schema()).await.is_ok());
            } else {
                a.rollback().await.unwrap();
                assert_eq!(insert.await, gone(id));
                // It can go on, and its other changes stay.
                assert!(!b.has_failed());
                assert_eq!(count(&table, &mut b).await, gone(id));
                b.commit().await.unwrap();
                assert_eq!(there(&db).await, [1]);
                assert_eq!(db.drop_table(&table).await, gone(id));
                let opened = db.reopen(id.into(), &schema()).await;
                assert_eq!(opened.map(|_| ()), gone(id));
            }
            // The table is younger than the snapshot.
            assert_eq!(count_by(&table, &seen).await, gone(id));
        }
    });
}

/// Who drops a table waits for those who use it. These go on, others wait.
#[test]
fn a_drop_waits_for_the_users() {
    run(|e, db| async move {
        let table = db.create_table(schema()).await.unwrap();
        let _ = table.insert(&row(1)).await.unwrap();
        let (mut user, mut late) = (db.begin(RC), db.begin(RC));
        let mut reader = db.begin(RR);
        assert_eq!(count(&table, &mut reader).await, Ok(1));
        table.insert_in(&mut user, &row(2)).await.unwrap();
        let mut a = db.begin(RC);
        let cursor = a.statement().unwrap();
        let mut drops = Box::pin(db.drop_table_in(&mut a, &table));
        waits(&e, drops.as_mut()).await;
        let three = row(3);
        let mut insert = Box::pin(table.insert_in(&mut late, &three));
        waits(&e, insert.as_mut()).await;
        // Otherwise both would wait for each other.
        table.insert_in(&mut user, &row(4)).await.unwrap();
        assert_eq!(count(&table, &mut user).await, Ok(3));
        user.commit().await.unwrap();
        drops.await.unwrap();
        waits(&e, insert.as_mut()).await;
        // The statement of before still sees it, a new one does not.
        assert_eq!(count_by(&table, &cursor).await, Ok(1));
        assert_eq!(count(&table, &mut a).await, gone(1));
        assert_eq!(table.insert_in(&mut a, &row(5)).await, gone(1));
        assert_eq!(db.drop_table_in(&mut a, &table).await, gone(1));
        assert!(!a.has_failed());
        assert_eq!(there(&db).await, [1]);
        let mut other = db.begin(RC);
        assert_eq!(count(&table, &mut other).await, Ok(3));
        drop(cursor);
        a.commit().await.unwrap();
        assert_eq!(insert.await, gone(1));
        assert!(!late.has_failed());
        assert_eq!(count(&table, &mut other).await, gone(1));
        assert_eq!(count(&table, &mut reader).await, Ok(1));
        assert_eq!(there(&db).await, []);
        // Its snapshot would find the same table again.
        let done = table.insert_in(&mut reader, &row(6)).await;
        assert_eq!(done, Err(TableError::Serialization));
        assert!(reader.has_failed());
        assert_eq!(table.insert(&row(7)).await.map(|_| ()), gone(1));
        assert_eq!(table.get(FIRST_ROW).await.map(|_| ()), gone(1));
    });
}

/// A user that goes back to a savepoint is none any more.
#[test]
fn a_drop_goes_on_when_a_user_goes_back() {
    run(|e, db| async move {
        let table = db.create_table(schema()).await.unwrap();
        let mut user = db.begin(RC);
        let savepoint = user.savepoint().unwrap();
        table.insert_in(&mut user, &row(2)).await.unwrap();
        let mut a = db.begin(RC);
        let mut drops = Box::pin(db.drop_table_in(&mut a, &table));
        waits(&e, drops.as_mut()).await;
        user.rollback_to(savepoint).await.unwrap();
        drops.await.unwrap();
        a.commit().await.unwrap();
        assert_eq!(table.insert_in(&mut user, &row(2)).await, gone(1));
        user.commit().await.unwrap();
    });
}

/// Two that use a table and want to drop it wait for each other.
#[test]
fn two_droppers() {
    run(|e, db| async move {
        let table = db.create_table(schema()).await.unwrap();
        let (mut a, mut b) = (db.begin(RC), db.begin(RC));
        table.insert_in(&mut a, &row(1)).await.unwrap();
        table.insert_in(&mut b, &row(2)).await.unwrap();
        let mut first = Box::pin(db.drop_table_in(&mut a, &table));
        waits(&e, first.as_mut()).await;
        let error = db.drop_table_in(&mut b, &table).await.unwrap_err();
        assert!(error.to_string().contains("deadlock"), "{error}");
        first.await.unwrap();
        // Without a use there is no circle: the second one waits, and finds
        // nothing.
        let mut c = db.begin(RC);
        let mut second = Box::pin(db.drop_table_in(&mut c, &table));
        waits(&e, second.as_mut()).await;
        a.commit().await.unwrap();
        assert_eq!(second.await, gone(1));
        drop((b, c));
    });
}

/// Creates and drops in one transaction, back to each savepoint, while
/// others look on.
#[test]
fn savepoints_and_tables() {
    run(|_, db| async move {
        for back in 0..4 {
            let base = there(&db).await;
            let mut a = db.begin(RC);
            let mut points = vec![a.savepoint().unwrap()];
            let table = db.create_table_in(&mut a, schema()).await.unwrap();
            let id = table.0.id.get();
            points.push(a.savepoint().unwrap());
            table.insert_in(&mut a, &row(1)).await.unwrap();
            points.push(a.savepoint().unwrap());
            db.drop_table_in(&mut a, &table).await.unwrap();
            points.push(a.savepoint().unwrap());
            let mut other = db.begin(RC);
            assert_eq!(count(&table, &mut other).await, gone(id));
            assert_eq!(there(&db).await, base);
            a.rollback_to(points[back]).await.unwrap();
            let expected = [gone(id), Ok(0), Ok(1), gone(id)];
            assert_eq!(count(&table, &mut a).await, expected[back]);
            assert_eq!(count(&table, &mut other).await, gone(id));
            assert_eq!(there(&db).await, base);
            a.commit().await.unwrap();
            assert_eq!(count(&table, &mut other).await, expected[back]);
            let stays = expected[back].is_ok();
            assert_eq!(there(&db).await.contains(&id), stays);
        }
        assert_eq!(there(&db).await, [2, 3]);
    });
}

/// Polls a call so many times. If it is not done then, it is dropped, or its
/// transaction is rolled back by the database and the call goes on.
async fn disturb<X>(
    polls: u32,
    call: impl Future<Output = X>,
    evict: Option<impl FnOnce()>,
) -> Option<X> {
    let (mut call, mut left, mut evict) = (pin!(call), polls, evict);
    poll_fn(|cx| match call.as_mut().poll(cx) {
        Poll::Ready(done) => Poll::Ready(Some(done)),
        Poll::Pending if left > 0 => {
            left -= 1;
            Poll::Pending
        }
        Poll::Pending => match evict.take() {
            Some(evict) => {
                evict();
                left = u32::MAX;
                call.as_mut().poll(cx).map(Some)
            }
            None => Poll::Ready(None),
        },
    })
    .await
}

/// Holds what a call needs, and gives it back one after the other: memory, a
/// turn, and then a user of the table, or pins and room in the log.
async fn obstruct(
    e: SimEnv,
    db: Rc<Db>,
    table: T,
    creates: bool,
    in_use: bool,
    ready: Rc<Cell<bool>>,
) {
    let pause = || e.sleep(Duration::from_micros(500));
    let (mut user, mut other) = (db.begin(RC), db.begin(RC));
    if in_use {
        table.insert_in(&mut user, &row(2)).await.unwrap();
    }
    let pins = if in_use {
        None
    } else {
        Some(db.store().pool().permit(2 * MAX_PINS).await.unwrap())
    };
    let room = usize::try_from(MIN_LOG_BUFFER).unwrap() - 5000;
    let log = if in_use {
        None
    } else {
        Some(db.store().wal().credit(room).await.unwrap())
    };
    let turns = if creates { db.turns() } else { &table.0.turns };
    let turn = turns.take().await;
    let mut call = other.call().unwrap();
    assert!(call.has_memory(config().versions - LOCK_CHARGE - 2 * BASE));
    ready.set(true);
    pause().await;
    call.done();
    pause().await;
    drop(turn);
    pause().await;
    drop(user);
    drop(pins);
    pause().await;
    drop(log);
}

/// A create and a drop that end at any wait leave nothing.
#[test]
fn calls_end_at_any_wait() {
    for evicts in [false, true] {
        run(move |e, db| async move {
            let kept = db.create_table(schema()).await.unwrap();
            let _ = kept.insert(&row(1)).await.unwrap();
            for (creates, uses) in [(true, false), (false, false), (false, true)] {
                let mut disturbed = 0;
                for polls in 0..12 {
                    db.quiet().await;
                    let mut a = db.begin(RC);
                    // The pages have to be logged again.
                    db.checkpoint().await.unwrap();
                    let evict = evicts.then(|| a.evictor());
                    let ready = Rc::new(Cell::new(false));
                    let (table, all) = (kept.clone(), Rc::clone(&db));
                    let task = obstruct(e.clone(), all, table, creates, uses, Rc::clone(&ready));
                    let task = e.spawn(task);
                    while !ready.get() {
                        e.sleep(Duration::from_micros(10)).await;
                    }
                    let done = if creates {
                        let call = db.create_table_in(&mut a, schema());
                        disturb(polls, call, evict).await.map(|t| t.map(|_| ()))
                    } else {
                        disturb(polls, db.drop_table_in(&mut a, &kept), evict).await
                    };
                    match done {
                        Some(Ok(())) => {}
                        Some(Err(error)) => {
                            assert!(evicts, "{error}");
                            assert_eq!(error, TransactionError::Evicted.into());
                            disturbed += 1;
                        }
                        None => {
                            assert!(!evicts && a.has_failed());
                            disturbed += 1;
                        }
                    }
                    let _ = a.rollback().await;
                    task.await;
                    assert_eq!(there(&db).await, [1]);
                    let mut reader = db.begin(RC);
                    assert_eq!(count(&kept, &mut reader).await, Ok(1));
                }
                assert!((3..12).contains(&disturbed), "{creates} {uses} {disturbed}");
            }
            // Nobody has it locked.
            db.drop_table(&kept).await.unwrap();
        });
    }
}

/// `tables` and `table` tell of a commit only when it is durable.
#[test]
fn the_list_waits_for_the_commit() {
    run(|e, db| async move {
        let table = db.create_table(schema()).await.unwrap();
        let wal = db.store().wal().clone();
        let mut a = db.begin(RC);
        db.drop_table_in(&mut a, &table).await.unwrap();
        // The page's change is durable long before.
        e.sleep(Duration::from_millis(5)).await;
        let end = wal.insert_position();
        wal.wait_durable(end).await.unwrap();
        let end = a.commit().await.unwrap().end;
        assert!(wal.durable() < end);
        assert_eq!(there(&db).await, []);
        assert!(wal.durable() >= end);

        let table = db.create_table(schema()).await.unwrap();
        let mut a = db.begin(RC);
        db.drop_table_in(&mut a, &table).await.unwrap();
        let end = a.commit().await.unwrap().end;
        // Until then an old snapshot could still want it.
        while !table.is_gone() {
            yield_now().await;
        }
        assert!(wal.durable() < end);
        let opened = db.reopen(2.into(), &schema()).await;
        assert_eq!(opened.map(|_| ()), gone(2));
        assert!(wal.durable() >= end);

        let table = db.create_table(schema()).await.unwrap();
        let mut a = db.begin(RC);
        db.drop_table_in(&mut a, &table).await.unwrap();
        let end = a.commit().await.unwrap().end;
        assert!(wal.durable() < end);
        assert_eq!(table.insert(&row(1)).await.map(|_| ()), gone(3));
        assert!(wal.durable() >= end);
    });
}

/// After a crash there are the tables of the commits that were durable.
#[test]
fn a_crash_after_each_record() {
    // What is durable at the crash: the steps of a transaction.
    for steps in 0..=6_usize {
        let env = SimEnv::new(1, SimConfig::default());
        let budget = MemoryBudget::root("test", Limit::Unlimited);
        let (e, b) = (env.clone(), budget);
        env.block_on(async move {
            let mut c = config();
            c.budget = b.clone();
            create(e.clone(), c.geometry, &c.budget).await.unwrap();
            let db = Database::open(e.clone(), c).await.unwrap();
            let old = db.create_table(schema()).await.unwrap();
            let _ = old.insert(&row(7)).await.unwrap();
            let mut a = db.begin(RC);
            let mut new = None;
            for step in 0..steps {
                match step {
                    0 => new = Some(db.create_table_in(&mut a, schema()).await.unwrap()),
                    1 => {
                        let new = new.as_ref().unwrap();
                        new.insert_in(&mut a, &row(1)).await.unwrap();
                    }
                    2 => db.drop_table_in(&mut a, &old).await.unwrap(),
                    3 => {
                        let other = db.create_table_in(&mut a, schema()).await.unwrap();
                        db.drop_table_in(&mut a, &other).await.unwrap();
                    }
                    4 => {
                        // Another one, whose records are between these.
                        let _ = db.create_table(schema()).await.unwrap();
                    }
                    _ => {
                        a.commit().await.unwrap();
                        a = db.begin(RC);
                    }
                }
            }
            let wal = db.store().wal();
            wal.wait_durable(wal.insert_position()).await.unwrap();
            // No undo any more.
            std::mem::forget(a);
            std::mem::forget(db);
        })
        .unwrap();
        env.crash();
        let e = env.clone();
        env.block_on(async move {
            let db = Database::open(e, config()).await.unwrap();
            let expected: &[u32] = match steps {
                0..=4 => &[1],
                5 => &[1, 4],
                _ => &[2, 4],
            };
            assert_eq!(there(&db).await, expected, "after {steps} steps");
            for id in 1..=4 {
                let there = expected.contains(&id);
                match db.reopen(id.into(), &schema()).await {
                    Ok(table) => {
                        assert!(there);
                        let rows = usize::from(id != 4);
                        let found = count(&table, &mut db.begin(RC)).await;
                        assert_eq!(found, Ok(rows), "table {id}");
                        db.drop_table(&table).await.unwrap();
                    }
                    Err(error) => {
                        assert!(!there);
                        assert_eq!(Err::<(), _>(error), gone(id));
                    }
                }
            }
            // The IDs are used up.
            let next = db.create_table(schema()).await.unwrap().0.id.get();
            assert_eq!(
                next,
                if steps < 1 {
                    2
                } else {
                    [3, 3, 3, 4, 5, 5][steps - 1]
                }
            );
            db.close().await.unwrap();
        })
        .unwrap();
    }
}

/// Otherwise a full disk could keep a create or a drop from being undone.
#[test]
fn undo_has_its_space_in_the_log() {
    run(|_, db| async move {
        let reserved = |t: &mut Transaction<SimEnv>| {
            let call = t.call().unwrap();
            let bytes = call.space().reserved();
            call.done();
            bytes
        };
        let mut a = db.begin(RC);
        let start = a.savepoint().unwrap();
        let none = reserved(&mut a);
        let table = db.create_table_in(&mut a, schema()).await.unwrap();
        let roots = crate::system::Roots {
            table: table.id(),
            rows: 1.into(),
            indexes: vec![crate::system::IndexRoot {
                id: 1.into(),
                root: 2.into(),
                dropped: false,
            }],
            dropped: false,
        };
        let need = |body: usize| run_need(item_len(change_len(body).unwrap()));
        let created = none + need(roots.encode().len());
        assert_eq!(reserved(&mut a), created);
        let point = a.savepoint().unwrap();
        db.drop_table_in(&mut a, &table).await.unwrap();
        let dropped = created + need(8);
        assert_eq!(reserved(&mut a), dropped);
        a.rollback_to(point).await.unwrap();
        assert_eq!(reserved(&mut a), created);
        a.rollback_to(start).await.unwrap();
        assert_eq!(reserved(&mut a), none);
    });
}

/// Who tries again after an error of serialization has to have a chance.
#[test]
fn a_snapshot_without_the_table_is_no_conflict() {
    run(|_, db| async move {
        // Nobody else has anything to do with it.
        let mut a = db.begin(RR);
        drop(a.statement().unwrap());
        let start = a.savepoint().unwrap();
        let table = db.create_table_in(&mut a, schema()).await.unwrap();
        a.rollback_to(start).await.unwrap();
        assert_eq!(table.insert_in(&mut a, &row(1)).await, gone(1));
        assert_eq!(db.drop_table_in(&mut a, &table).await, gone(1));
        assert!(!a.has_failed());
        // Dropped before the transaction, with and without a snapshot.
        let table = db.create_table(schema()).await.unwrap();
        db.drop_table(&table).await.unwrap();
        for has_snapshot in [false, true] {
            let mut b = db.begin(RR);
            if has_snapshot {
                drop(b.statement().unwrap());
            }
            assert_eq!(table.insert_in(&mut b, &row(1)).await, gone(2));
            assert!(!b.has_failed());
        }
        // Its own drop is none either.
        let table = db.create_table(schema()).await.unwrap();
        let mut c = db.begin(RR);
        assert_eq!(count(&table, &mut c).await, Ok(0));
        db.drop_table_in(&mut c, &table).await.unwrap();
        assert_eq!(table.insert_in(&mut c, &row(1)).await, gone(3));
        assert!(!c.has_failed());
    });
}

/// Somebody who creates a table and is not polled any more has the turn.
#[test]
fn open_tables_are_found_without_the_turn() {
    run(|e, db| async move {
        let table = db.create_table(schema()).await.unwrap();
        let old = db.create_table(schema()).await.unwrap();
        db.drop_table(&old).await.unwrap();
        let turn = db.turns().take().await;
        let limit = Duration::from_secs(1);
        let schema = schema();
        for (id, expected) in [(table.id(), Ok(())), (old.id(), gone(2))] {
            let mut find = Box::pin(db.reopen(id, &schema));
            let mut late = Box::pin(e.sleep(limit));
            let found = poll_fn(|cx| match find.as_mut().poll(cx) {
                Poll::Ready(found) => Poll::Ready(Some(found.map(|_| ()))),
                Poll::Pending => late.as_mut().poll(cx).map(|()| None),
            });
            assert_eq!(found.await, Some(expected));
        }
        drop(turn);
    });
}
