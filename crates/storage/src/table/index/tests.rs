// SPDX-License-Identifier: AGPL-3.0-only

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::future::poll_fn;
use std::pin::{Pin as Pinned, pin};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use columnite_base::error::{SqlError, SqlState};
use columnite_base::memory::{Limit, MemoryBudget};
use columnite_buffer::page::PAGE_SIZE;
use columnite_hot::page::{Column, numbered};
use columnite_sys::sim::{DiskFaults, SimConfig, SimEnv};
use columnite_types::{DataType, Datum};
use columnite_wal::segment::Geometry;

use super::*;
use crate::check::check;
use crate::create::create;
use crate::database::{Database, MIN_LOG_BUFFER};
use crate::store::{Checkpoints, Config};
use crate::system::Roots;
use crate::table::{MAX_PINS, Schema};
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

/// A number, one that can be null, and a text; no index.
fn schema() -> Schema {
    let column = |data_type, nullable| Column {
        id: 1,
        data_type,
        nullable,
    };
    Schema {
        version: 1,
        columns: numbered([
            column(DataType::Int4, false),
            column(DataType::Int4, true),
            column(DataType::Text, false),
        ]),
        indexes: vec![],
    }
}

fn on(column: usize, unique: bool) -> IndexSchema {
    IndexSchema {
        columns: vec![(column, false)],
        unique,
    }
}

fn row(key: i32, other: Option<i32>, len: usize) -> Row {
    vec![
        Datum::Int4(key),
        other.map_or(Datum::Null, Datum::Int4),
        Datum::Text(Cow::Owned("x".repeat(len))),
    ]
}

fn key(key: i32) -> [(usize, Datum<'static>); 1] {
    [(0, Datum::Int4(key))]
}

fn run<F: Future<Output = ()> + 'static>(f: impl FnOnce(SimEnv, Rc<Db>, T) -> F + 'static) {
    let env = SimEnv::new(1, SimConfig::default());
    let e = env.clone();
    env.block_on(async move {
        let c = config();
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        let db = Rc::new(Database::open(e.clone(), c).await.unwrap());
        let table = db.create_table(schema()).await.unwrap();
        f(e, Rc::clone(&db), table.clone()).await;
        exact(&db, &table).await;
        drop(table);
        Rc::into_inner(db).unwrap().close().await.unwrap();
    })
    .unwrap();
}

/// Inserts rows with the keys from 1 on, in one transaction.
async fn fill_with(db: &Db, table: &T, rows: i32, len: usize) {
    let mut t = db.begin(RC);
    for n in 1..=rows {
        let row = row(n, Some(n % 7), len);
        table.insert_in(&mut t, &row).await.unwrap();
    }
    t.commit().await.unwrap();
}

/// Polls a call once.
async fn once<F: Future>(mut call: Pinned<&mut F>) -> Poll<F::Output> {
    poll_fn(|cx| Poll::Ready(call.as_mut().poll(cx))).await
}

/// Lets a call go on until it waits for somebody.
async fn waits<F: Future>(e: &SimEnv, mut call: Pinned<&mut F>) {
    for _ in 0..50 {
        let mut context = Context::from_waker(Waker::noop());
        assert!(call.as_mut().poll(&mut context).is_pending(), "it ends");
        e.sleep(Duration::from_micros(200)).await;
    }
}

/// The keys of all rows that a statement sees. All indexes that it can use
/// have to agree.
async fn keys_by(table: &T, statement: &Statement<SimEnv>) -> Result<Vec<i32>, TableError> {
    let (mut rows, mut from) = (BTreeMap::new(), Some(FIRST_ROW));
    while let Some(first) = from {
        let part = table.scan_in(statement, first).await?;
        rows.extend(part.rows);
        from = part.next;
    }
    for (id, _) in table.indexes(statement)? {
        let (mut found, mut from, mut count) = (BTreeMap::new(), Some(Vec::new()), 0);
        while let Some(first) = from {
            let part = table.scan_index_in(statement, id, &first, None).await?;
            count += part.rows.len();
            found.extend(part.rows);
            from = part.next;
        }
        assert_eq!((count, &found), (rows.len(), &rows), "index {}", id.get());
    }
    let keys = rows.values().map(|row| match row[0] {
        Datum::Int4(key) => key,
        _ => panic!("{row:?}"),
    });
    Ok(keys.collect())
}

/// The same for a new statement, and the indexes that it can use.
async fn see(table: &T, t: &mut Transaction<SimEnv>) -> (Vec<i32>, Vec<u32>) {
    let statement = t.statement().unwrap();
    let keys = keys_by(table, &statement).await.unwrap();
    (keys, usable(table, &statement))
}

fn usable(table: &T, statement: &Statement<SimEnv>) -> Vec<u32> {
    let indexes = table.indexes(statement).unwrap();
    indexes.into_iter().map(|(id, _)| id.get()).collect()
}

/// When nobody needs an old version any more, each index has the entries of
/// the rows, and no others.
async fn exact(db: &Db, table: &T) {
    db.quiet().await;
    db.check_versions().unwrap();
    assert_eq!(db.version_counts().used, 0);
    let mut t = db.begin(RC);
    let statement = t.statement().unwrap();
    let mut rows = BTreeMap::new();
    let mut next = Some(FIRST_ROW);
    while let Some(first) = next {
        let part = table.scan_in(&statement, first).await.unwrap();
        rows.extend(part.rows);
        next = part.next;
    }
    let indexes = table.indexes(&statement).unwrap();
    assert_eq!(indexes, table.current_indexes());
    for (id, schema) in indexes {
        let mut needed = BTreeSet::new();
        for (id, row) in &rows {
            let key = table.0.schema.index_key(&schema, row).unwrap();
            needed.insert(with_row_id(key, *id));
        }
        let (mut found, mut from) = (BTreeSet::new(), Some(Vec::<u8>::new()));
        while let Some(first) = from.take() {
            let part = table.index_entries(id, &first).await.unwrap();
            found.extend(part.peek().entries.iter().map(|(key, _)| key.clone()));
            from.clone_from(&part.peek().next);
        }
        assert!(needed == found, "index {} is wrong", id.get());
    }
    assert_eq!(table.missed_entries(), 0);
    drop(statement);
    drop(t);
    let permit = db.store().pool().permit(1).await.unwrap();
    let read = async |id| {
        permit.page(id).await?.read(|page| {
            let mut bytes = Vec::new();
            page.copy_to(0..PAGE_SIZE, &mut bytes);
            bytes
        })
    };
    check(read, |_| {}).await.unwrap();
}

/// The indexes of the first table for everybody.
async fn listed(db: &Db) -> Vec<u32> {
    let tables: Vec<Roots> = db.tables().await.unwrap();
    assert!(tables[0].indexes.iter().all(|index| !index.dropped));
    let indexes = tables[0].indexes.iter();
    indexes.map(|index| index.id.get()).collect()
}

/// Others read while an index is filled, and write into another table. Who
/// wants to write into this one waits, and has to maintain the index then.
#[test]
fn an_index_over_many_rows() {
    run(|e, db, table| async move {
        let other = db.create_table(schema()).await.unwrap();
        fill_with(&db, &table, 400, 200).await;
        // Some of them move, and some go.
        for n in 1..=40 {
            let long = [(2, row(0, None, 1500).remove(2))];
            let _ = table.update(n.into(), &long).await.unwrap();
            let _ = table.delete((n + 100).into()).await.unwrap();
        }
        let mut old = db.begin(RR);
        assert_eq!(see(&table, &mut old).await.0.len(), 360);

        let mut a = db.begin(RC);
        let (mut reads, mut writes) = (0, 0);
        let late_row = row(1000, None, 1);
        let mut late = pin!(table.insert(&late_row));
        {
            let mut create = pin!(db.create_index_in(&mut a, &table, on(0, true)));
            // Until it has its lock.
            while table.0.versions.borrow().is_empty() {
                assert!(once(create.as_mut()).await.is_pending());
                yield_now().await;
            }
            let id = loop {
                if let Poll::Ready(done) = once(create.as_mut()).await {
                    break done.unwrap();
                }
                assert!(once(late.as_mut()).await.is_pending());
                assert!(table.get(60.into()).await.unwrap().peek().is_some());
                reads += 1;
                if reads % 3 == 0 {
                    let _ = other.insert(&row(1, None, 1)).await.unwrap();
                    writes += 1;
                }
                yield_now().await;
            };
            assert_eq!(id.get(), 1);
        }
        assert!(reads > 5 && writes > 1, "{reads} {writes}");
        // Only the creator can use it.
        assert_eq!(see(&table, &mut a).await.1, [1]);
        assert_eq!(see(&table, &mut old).await.1, []);
        assert_eq!(see(&table, &mut db.begin(RC)).await.1, []);
        assert_eq!(listed(&db).await, []);
        waits(&e, late.as_mut()).await;
        a.commit().await.unwrap();
        let _ = late.await.unwrap();
        let (keys, usable) = see(&table, &mut db.begin(RC)).await;
        assert_eq!(
            (keys.len(), keys.last(), usable),
            (361, Some(&1000), vec![1])
        );
        // Its snapshot is older.
        assert_eq!(see(&table, &mut old).await.1, []);
        assert_eq!(listed(&db).await, [1]);
        let refused = table.insert(&row(1000, None, 1)).await.map(|_| ());
        assert_eq!(refused, Err(TableError::Unique { index: 1.into() }));
    });
}

/// Whoever began before the index maintains it, although it cannot see it.
#[test]
fn an_older_writer_maintains_it() {
    run(|_, db, table| async move {
        fill_with(&db, &table, 10, 10).await;
        let mut old = db.begin(RR);
        drop(old.statement().unwrap());
        assert_eq!(db.create_index(&table, on(0, true)).await.unwrap().get(), 1);
        table.insert_in(&mut old, &row(11, None, 1)).await.unwrap();
        let statement = old.statement().unwrap();
        let change = key(33);
        let done = table.update_in(&mut old, &statement, 3.into(), &change);
        done.await.unwrap();
        assert_eq!(see(&table, &mut old).await.1, []);
        let error = table.scan_index_in(&statement, 1.into(), &[], None).await;
        assert_eq!(error.err(), Some(TableError::NoIndex(1.into())));
        assert!(!old.has_failed());
        old.commit().await.unwrap();
        let (keys, usable) = see(&table, &mut db.begin(RC)).await;
        assert_eq!((keys.len(), usable), (11, vec![1]));
    });
}

/// Going back undoes an index in the order of the changes around it.
#[test]
fn savepoints_and_indexes() {
    run(|_, db, table| async move {
        fill_with(&db, &table, 20, 10).await;
        db.create_index(&table, on(1, false)).await.unwrap();
        for ends in 0..3 {
            let mut a = db.begin(RC);
            let first = a.savepoint().unwrap();
            table.insert_in(&mut a, &row(50, None, 1)).await.unwrap();
            let before = a.savepoint().unwrap();
            let id = db.create_index_in(&mut a, &table, on(0, true)).await;
            let id = id.unwrap();
            table.insert_in(&mut a, &row(51, None, 1)).await.unwrap();
            let after = a.savepoint().unwrap();
            db.drop_index_in(&mut a, &table, 1.into()).await.unwrap();
            // These are not maintained in the dropped one.
            let statement = a.statement().unwrap();
            let change = [(1, Datum::Int4(99)), (0, Datum::Int4(52))];
            let done = table.update_in(&mut a, &statement, 5.into(), &change).await;
            done.unwrap();
            table.insert_in(&mut a, &row(53, Some(3), 1)).await.unwrap();
            let done = table.delete_in(&mut a, &statement, 6.into()).await;
            done.unwrap();
            assert_eq!(see(&table, &mut a).await.1, [id.get()]);
            a.rollback_to(after).await.unwrap();
            let (keys, usable) = see(&table, &mut a).await;
            assert_eq!((keys.len(), usable), (22, vec![1, id.get()]));
            if ends > 0 {
                a.rollback_to(before).await.unwrap();
                let (keys, usable) = see(&table, &mut a).await;
                assert_eq!((keys.len(), usable), (21, vec![1]));
            }
            if ends > 1 {
                a.rollback_to(first).await.unwrap();
            }
            a.rollback().await.unwrap();
            exact(&db, &table).await;
            assert_eq!(listed(&db).await, [1]);
        }
    });
}

/// The blocker of the first review: a transaction changes rows after somebody
/// else has dropped an index that its snapshot still has. The index has no
/// entries for these rows.
#[test]
fn own_changes_after_a_foreign_drop() {
    for change in 0..4 {
        run(move |_, db, table| async move {
            fill_with(&db, &table, 60, 200).await;
            db.create_index(&table, on(0, true)).await.unwrap();
            let mut a = db.begin(RR);
            let before = a.statement().unwrap();
            db.drop_index(&table, 1.into()).await.unwrap();
            // Without own changes it still leads to all rows.
            assert_eq!(see(&table, &mut a).await.1, [1]);
            assert_eq!(see(&table, &mut db.begin(RC)).await.1, []);
            let point = a.savepoint().unwrap();
            let statement = a.statement().unwrap();
            match change {
                0 => drop(table.insert_in(&mut a, &row(61, None, 1)).await.unwrap()),
                1 => {
                    let change = key(93);
                    let done = table.update_in(&mut a, &statement, 3.into(), &change);
                    done.await.unwrap();
                }
                2 => {
                    // It moves to another page.
                    let long = [(2, row(0, None, 2000).remove(2))];
                    let done = table.update_in(&mut a, &statement, 3.into(), &long);
                    done.await.unwrap();
                }
                _ => {
                    // A change of another table does not matter.
                    let other = db.create_table_in(&mut a, schema()).await.unwrap();
                    other.insert_in(&mut a, &row(1, None, 1)).await.unwrap();
                    assert_eq!(see(&table, &mut a).await.1, [1]);
                    let done = table.delete_in(&mut a, &statement, 3.into());
                    done.await.unwrap();
                }
            }
            let after = a.statement().unwrap();
            assert_eq!(usable(&table, &after), []);
            let error = table.scan_index_in(&after, 1.into(), &[], None).await;
            assert_eq!(error.err(), Some(TableError::NoIndex(1.into())));
            keys_by(&table, &after).await.unwrap();
            // Older statements do not see the change.
            assert_eq!(usable(&table, &before), [1]);
            assert_eq!(keys_by(&table, &before).await.unwrap().len(), 60);
            assert_eq!(usable(&table, &statement), [1]);
            a.rollback_to(point).await.unwrap();
            assert_eq!(see(&table, &mut a).await.1, [1]);
        });
    }
}

/// The creator's snapshot can be older than changes that the index was filled
/// over. Then it cannot use its own index.
#[test]
fn an_index_that_is_younger_than_the_snapshot() {
    run(|_, db, table| async move {
        fill_with(&db, &table, 10, 10).await;
        for (next, changes, by_others) in [(1, false, false), (2, false, true), (3, true, false)] {
            let mut keeper = db.begin(RR);
            drop(keeper.statement().unwrap());
            let mut a = db.begin(RR);
            let first = a.statement().unwrap();
            if changes {
                let _ = table.update(3.into(), &key(40)).await.unwrap();
            }
            if by_others {
                // Commits of others in another table do not matter.
                let other = db.create_table(schema()).await.unwrap();
                let _ = other.insert(&row(1, None, 1)).await.unwrap();
            }
            let id = db.create_index_in(&mut a, &table, on(0, true)).await;
            assert_eq!(id.unwrap().get(), next);
            let expected = if changes { vec![] } else { vec![next] };
            let (keys, usable_now) = see(&table, &mut a).await;
            assert_eq!((keys.contains(&3), usable_now), (true, expected));
            // An older statement of the creator.
            assert_eq!(usable(&table, &first), []);
            drop(keeper);
            a.commit().await.unwrap();
            // Others can.
            assert_eq!(see(&table, &mut db.begin(RR)).await.1, [next]);
            db.drop_index(&table, next.into()).await.unwrap();
        }
    });
}

/// What row 0 says of one index tells nothing about another one.
#[test]
fn a_snapshot_sees_only_the_later_one() {
    run(|_, db, table| async move {
        fill_with(&db, &table, 10, 10).await;
        let mut a = db.begin(RR);
        drop(a.statement().unwrap());
        db.create_index(&table, on(0, true)).await.unwrap();
        db.create_index_in(&mut a, &table, on(1, false))
            .await
            .unwrap();
        assert_eq!(see(&table, &mut a).await.1, [2]);
        db.drop_index_in(&mut a, &table, 1.into()).await.unwrap();
        assert_eq!(see(&table, &mut a).await.1, [2]);
        assert_eq!(see(&table, &mut db.begin(RC)).await.1, [1]);
        a.commit().await.unwrap();
        assert_eq!(see(&table, &mut db.begin(RC)).await.1, [2]);
    });
}

/// What finds no index, or no place for one, has done nothing.
#[test]
fn a_second_drop_and_one_too_many() {
    run(|e, db, table| async move {
        fill_with(&db, &table, 10, 10).await;
        for n in 0..16 {
            let id = db.create_index(&table, on(n % 3, false)).await.unwrap();
            assert_eq!(id.get(), u32::try_from(n).unwrap() + 1);
        }
        let mut a = db.begin(RC);
        let refused = db.create_index_in(&mut a, &table, on(0, false)).await;
        let error = refused.unwrap_err();
        assert_eq!(error, TableError::TooManyIndexes);
        assert_eq!(error.sqlstate(), SqlState::PROGRAM_LIMIT_EXCEEDED);
        assert!(!a.has_failed());
        // Nothing is locked.
        let _ = table.insert(&row(11, None, 1)).await.unwrap();

        let (mut old, mut read) = (db.begin(RR), db.begin(RR));
        drop((old.statement().unwrap(), read.statement().unwrap()));
        db.drop_index_in(&mut a, &table, 3.into()).await.unwrap();
        // The second one waits, and so does one more index.
        let mut b = db.begin(RC);
        {
            let mut second = pin!(db.drop_index_in(&mut b, &table, 3.into()));
            waits(&e, second.as_mut()).await;
            a.commit().await.unwrap();
            assert_eq!(second.await, Err(TableError::NoIndex(3.into())));
        }
        assert!(!b.has_failed());
        assert_eq!(
            TableError::NoIndex(3.into()).sqlstate(),
            SqlState::UNDEFINED_OBJECT
        );
        // The next statement would find it again.
        let again = db.drop_index_in(&mut old, &table, 3.into()).await;
        assert_eq!(again, Err(TableError::Serialization));
        assert!(old.has_failed());
        let never = db.drop_index_in(&mut read, &table, 77.into()).await;
        assert_eq!(never, Err(TableError::NoIndex(77.into())));
        assert!(!read.has_failed());
        // There is a place again, and it is told when that is durable.
        assert_eq!(
            db.create_index(&table, on(0, true)).await.unwrap().get(),
            17
        );
        let done = db.create_index(&table, on(0, true)).await;
        assert_eq!(done, Err(TableError::TooManyIndexes));
        let mut a = db.begin(RC);
        db.drop_index_in(&mut a, &table, 17.into()).await.unwrap();
        let end = a.commit().await.unwrap().end;
        let wal = db.store().wal();
        assert!(wal.durable() < end);
        let done = db.drop_index(&table, 17.into()).await;
        assert_eq!(done, Err(TableError::NoIndex(17.into())));
        assert!(wal.durable() >= end);

        for wrong in [
            on(3, false),
            IndexSchema {
                columns: vec![],
                unique: false,
            },
        ] {
            let done = db.create_index(&table, wrong).await;
            assert_eq!(done, Err(TableError::Schema));
        }
        let gone = db.create_table(schema()).await.unwrap();
        db.create_index(&gone, on(0, true)).await.unwrap();
        db.drop_table(&gone).await.unwrap();
        let mut a = db.begin(RC);
        let done = db.create_index_in(&mut a, &gone, on(0, true)).await;
        assert_eq!(done, Err(TableError::NoTable(2.into())));
        let done = db.drop_index_in(&mut a, &gone, 18.into()).await;
        assert_eq!(done, Err(TableError::NoTable(2.into())));
        assert!(!a.has_failed());
    });
}

/// A unique index needs unique keys, but deleted rows and nulls do not count.
/// Whatever it finds, the table is as before.
#[test]
fn rows_that_an_index_refuses() {
    run(|_, db, table| async move {
        fill_with(&db, &table, 100, 10).await;
        let twice = table.insert(&row(50, None, 1)).await.unwrap();
        // The last version of a key is what counts.
        let mut old = db.begin(RR);
        drop(old.statement().unwrap());
        let mut a = db.begin(RC);
        let done = db.create_index_in(&mut a, &table, on(0, true)).await;
        assert_eq!(done, Err(TableError::Unique { index: 1.into() }));
        assert!(a.has_failed());
        a.rollback().await.unwrap();
        assert_eq!(listed(&db).await, []);
        assert_eq!(table.current_indexes(), []);
        let _ = table.delete(*twice.peek()).await.unwrap();
        let id = db.create_index(&table, on(0, true)).await.unwrap();
        assert_eq!(id.get(), 2);
        assert_eq!(see(&table, &mut old).await.1, []);

        let done = db.create_index(&table, on(1, true)).await;
        assert_eq!(done, Err(TableError::Unique { index: 3.into() }));
        let mut a = db.begin(RC);
        let statement = a.statement().unwrap();
        for id in 1..=100 {
            let null = [(1, Datum::Null)];
            let done = table.update_in(&mut a, &statement, id.into(), &null);
            done.await.unwrap();
        }
        // Also what it has changed itself counts, and not what was before.
        let id = db.create_index_in(&mut a, &table, on(1, true)).await;
        assert_eq!(id.unwrap().get(), 4);
        assert_eq!(see(&table, &mut a).await.1, [2, 4]);
        a.commit().await.unwrap();

        let long = table.insert(&row(101, None, 2040)).await.unwrap();
        let done = db.create_index(&table, on(2, false)).await;
        assert_eq!(done, Err(TableError::TooLong));
        let _ = table.delete(*long.peek()).await.unwrap();
        db.create_index(&table, on(2, false)).await.unwrap();
        let done = table.insert(&row(101, None, 2040)).await.map(|_| ());
        assert_eq!(done, Err(TableError::TooLong));
    });
}

/// A key that is there twice is told when the commit that wrote it is durable.
#[test]
fn a_refusal_waits_for_the_commit() {
    run(|_, db, table| async move {
        fill_with(&db, &table, 3, 10).await;
        let done = table.insert(&row(3, None, 1)).await.unwrap();
        let wal = db.store().wal();
        assert!(wal.durable() < done.lsn());
        let refused = db.create_index(&table, on(0, true)).await;
        assert_eq!(refused, Err(TableError::Unique { index: 1.into() }));
        assert!(wal.durable() >= done.lsn());
    });
}

/// Without an index from the beginning a table still removes old entries.
#[test]
fn old_entries_go_from_a_new_index() {
    run(|_, db, table| async move {
        fill_with(&db, &table, 300, 10).await;
        for column in 0..3 {
            db.create_index(&table, on(column, false)).await.unwrap();
        }
        let mut a = db.begin(RC);
        let statement = a.statement().unwrap();
        for id in 1..=300 {
            if id % 3 == 0 {
                let done = table.delete_in(&mut a, &statement, id.into()).await;
                done.unwrap();
            } else {
                let change = key(1000 + i32::try_from(id).unwrap());
                let done = table.update_in(&mut a, &statement, id.into(), &change);
                done.await.unwrap();
            }
        }
        db.drop_index_in(&mut a, &table, 2.into()).await.unwrap();
        a.commit().await.unwrap();
        exact(&db, &table).await;
        // The one that is gone is forgotten.
        assert_eq!(table.0.versions.borrow().indexes().len(), 2);
    });
}

/// The caller names the indexes by their IDs when it opens a table.
#[test]
fn an_opening_needs_all_definitions() {
    let env = SimEnv::new(1, SimConfig::default());
    let e = env.clone();
    env.block_on(async move {
        let c = config();
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        let db = Rc::new(Database::open(e.clone(), c).await.unwrap());
        let table = db.create_table(schema()).await.unwrap();
        fill_with(&db, &table, 50, 10).await;
        for (column, unique) in [(1, false), (0, true), (2, false)] {
            db.create_index(&table, on(column, unique)).await.unwrap();
        }
        db.drop_index(&table, 1.into()).await.unwrap();
        let open = async |db: &Db, indexes: &[(u32, usize)]| {
            let schema = Schema {
                indexes: indexes.iter().map(|i| on(i.1, i.1 == 0)).collect(),
                ..schema()
            };
            let ids: Vec<_> = indexes.iter().map(|i| i.0.into()).collect();
            db.table(1.into(), &schema, &ids).await.map(|_| ())
        };
        let refused = Err(TableError::Schema);
        // It is open: only what is there is compared.
        assert_eq!(open(&db, &[(2, 0), (3, 2)]).await, Ok(()));
        assert_eq!(open(&db, &[(9, 1)]).await, Ok(()));
        assert_eq!(open(&db, &[(2, 2), (3, 0)]).await, refused);
        drop(table);
        Rc::into_inner(db).unwrap().close().await.unwrap();

        let db = Rc::new(Database::open(e.clone(), config()).await.unwrap());
        assert_eq!(listed(&db).await, [2, 3]);
        assert_eq!(open(&db, &[]).await, refused);
        assert_eq!(open(&db, &[(1, 1), (3, 2)]).await, refused);
        let too_few = db.table(1.into(), &schema(), &[2.into(), 3.into()]).await;
        assert_eq!(too_few.map(|_| ()), refused);
        let all: Vec<_> = (4..40).map(|id| (id, 1)).collect();
        let all = [&[(3, 2), (1, 1), (2, 0)], &all[..]].concat();
        assert_eq!(open(&db, &all).await, Ok(()));
        let table = db.table(1.into(), &schema(), &[]).await.unwrap();
        assert_eq!(see(&table, &mut db.begin(RC)).await.1, [2, 3]);
        assert_eq!(table.current_indexes()[0], (2.into(), on(0, true)));
        let refused = table.insert(&row(7, None, 1)).await.map(|_| ());
        assert_eq!(refused, Err(TableError::Unique { index: 2.into() }));
        exact(&db, &table).await;
        drop(table);
        Rc::into_inner(db).unwrap().close().await.unwrap();
    })
    .unwrap();
}

/// Polls a call so many times, once at least. If it is not done then, it is
/// dropped, or its transaction is rolled back by the database and the call
/// goes on.
async fn disturb<X>(
    e: &SimEnv,
    polls: u32,
    call: impl Future<Output = X>,
    evict: Option<impl FnOnce()>,
) -> Option<X> {
    let mut call = pin!(call);
    for _ in 0..=polls {
        if let Poll::Ready(done) = once(call.as_mut()).await {
            return Some(done);
        }
        e.sleep(Duration::from_micros(50)).await;
    }
    evict?();
    Some(call.await)
}

/// Takes the room in the log again and again, so that others wait for it in
/// the middle of what they do.
async fn hog(e: SimEnv, db: Rc<Db>, ends: Rc<Cell<bool>>) {
    let room = usize::try_from(MIN_LOG_BUFFER).unwrap() - 5000;
    while !ends.get() {
        let credit = db.store().wal().credit(room).await.unwrap();
        e.sleep(Duration::from_micros(120)).await;
        drop(credit);
        e.sleep(Duration::from_micros(10)).await;
    }
}

/// A creation can end at any wait: its future is dropped, or it is rolled
/// back while it goes on and others change the rows at once, also those that
/// are in the tree already.
#[test]
fn a_creation_ends_at_any_wait() {
    for evicts in [false, true] {
        run(move |e, db, table| async move {
            fill_with(&db, &table, 100, 100).await;
            let (mut disturbed, mut polls, mut key_now) = (0, 0, 1000);
            loop {
                let mut a = db.begin(RC);
                // Something to undo, so that a rollback takes some time.
                table.insert_in(&mut a, &row(500, None, 1)).await.unwrap();
                let evict = evicts.then(|| a.evictor());
                let (others, all) = (table.clone(), Rc::clone(&db));
                let writer = e.spawn(async move {
                    for id in [1, 2, 99, 1] {
                        key_now += 1;
                        let change = key(key_now);
                        let done = others.update(id.into(), &change).await;
                        let _ = done.unwrap();
                        all.check_versions().unwrap();
                    }
                });
                let unique = polls % 2 == 0;
                let ends = Rc::new(Cell::new(false));
                let hogs = e.spawn(hog(e.clone(), Rc::clone(&db), Rc::clone(&ends)));
                let call = db.create_index_in(&mut a, &table, on(0, unique));
                let done = disturb(&e, polls, call, evict).await;
                key_now += 4;
                ends.set(true);
                hogs.await;
                match done {
                    Some(Ok(id)) => {
                        assert_eq!(see(&table, &mut a).await.1, [id.get()]);
                        a.rollback().await.unwrap();
                        writer.await;
                        break;
                    }
                    Some(Err(error)) => {
                        assert!(evicts, "{error}");
                        assert_eq!(error, TransactionError::Evicted.into());
                    }
                    None => assert!(!evicts && a.has_failed()),
                }
                disturbed += 1;
                let _ = a.rollback().await;
                writer.await;
                assert_eq!(table.current_indexes(), []);
                assert_eq!(listed(&db).await, []);
                exact(&db, &table).await;
                // Each wait at first, and then some of them.
                polls += 1 + polls / 12;
            }
            assert!(disturbed > 15, "{disturbed}");
            db.create_index(&table, on(0, true)).await.unwrap();
        });
    }
}

/// Holds what a creation needs, and gives it back one after the other: the
/// database's turn, pins, room in the log, and memory.
async fn obstruct(e: SimEnv, db: Rc<Db>, ready: Rc<Cell<bool>>) {
    let pause = || e.sleep(Duration::from_micros(500));
    let turn = db.turns().take().await;
    let pins = db.store().pool().permit(2 * MAX_PINS - 3).await.unwrap();
    let room = usize::try_from(MIN_LOG_BUFFER).unwrap() - 5000;
    let log = db.store().wal().credit(room).await.unwrap();
    ready.set(true);
    pause().await;
    let mut other = db.begin(RC);
    let mut call = other.call().unwrap();
    assert!(call.has_memory(config().versions / 2));
    drop(turn);
    pause().await;
    drop(pins);
    pause().await;
    drop(log);
    pause().await;
    call.done();
}

/// The same with a table of the same transaction, which is gone then.
#[test]
fn a_creation_ends_with_its_table() {
    for evicts in [false, true] {
        run(move |e, db, _| async move {
            let mut disturbed = 0;
            for polls in 0..100 {
                let mut a = db.begin(RC);
                let new = db.create_table_in(&mut a, schema()).await.unwrap();
                new.insert_in(&mut a, &row(1, None, 1)).await.unwrap();
                let evict = evicts.then(|| a.evictor());
                // The pages have to be logged again.
                db.checkpoint().await.unwrap();
                let ready = Rc::new(Cell::new(false));
                let task = e.spawn(obstruct(e.clone(), Rc::clone(&db), Rc::clone(&ready)));
                while !ready.get() {
                    e.sleep(Duration::from_micros(10)).await;
                }
                let call = db.create_index_in(&mut a, &new, on(0, true));
                let done = disturb(&e, polls, call, evict).await;
                task.await;
                match done {
                    Some(Ok(_)) => break,
                    Some(Err(error)) => {
                        assert_eq!(error, TransactionError::Evicted.into());
                    }
                    None => assert!(!evicts),
                }
                disturbed += 1;
                let _ = a.rollback().await;
                db.quiet().await;
                assert!(new.is_gone());
                assert_eq!(db.tables().await.unwrap().len(), 1);
            }
            assert!((20..100).contains(&disturbed), "{disturbed}");
        });
    }
}

/// After a crash an index is there if its commit was durable, and then it is
/// whole. One that was not filled is dead.
#[test]
fn a_crash_at_any_time() {
    // How often the creation is polled, and what comes after it.
    let cases = (0..30).map(|n| (n * 3, 0));
    let mut seen = BTreeSet::new();
    for (polls, more) in cases.chain((0..5).map(|more| (u32::MAX, more))) {
        let env = SimEnv::new(1, SimConfig::default());
        let e = env.clone();
        let ends = env.block_on(async move {
            let c = config();
            create(e.clone(), c.geometry, &c.budget).await.unwrap();
            let db = Database::open(e.clone(), c).await.unwrap();
            let table = db.create_table(schema()).await.unwrap();
            fill_with(&db, &table, 100, 100).await;
            let old = db.create_index(&table, on(1, false)).await.unwrap();
            let mut a = db.begin(RC);
            table.insert_in(&mut a, &row(101, None, 1)).await.unwrap();
            {
                let mut call = pin!(db.create_index_in(&mut a, &table, on(0, true)));
                let mut left = polls;
                while left > 0 && once(call.as_mut()).await.is_pending() {
                    left -= 1;
                    yield_now().await;
                }
                if left == 0 {
                    // It stays where it is.
                    let wal = db.store().wal();
                    wal.wait_durable(wal.insert_position()).await.unwrap();
                    let system = db.store().pool().permit(1).await.unwrap();
                    let system = system.page(crate::system::SYSTEM_ROOT).await.unwrap();
                    let system = system.read(crate::system::System::read).unwrap();
                    return system.unwrap().tables[0].indexes.len();
                }
            }
            if more > 0 {
                table.insert_in(&mut a, &row(102, None, 1)).await.unwrap();
            }
            if more > 1 {
                db.drop_index_in(&mut a, &table, old).await.unwrap();
                table.insert_in(&mut a, &row(103, None, 1)).await.unwrap();
            }
            if more > 2 {
                a.commit().await.unwrap();
                a = db.begin(RC);
            }
            if more > 3 {
                db.drop_index_in(&mut a, &table, 2.into()).await.unwrap();
                table.insert_in(&mut a, &row(104, None, 1)).await.unwrap();
            }
            let wal = db.store().wal();
            wal.wait_durable(wal.insert_position()).await.unwrap();
            // No undo any more.
            std::mem::forget(a);
            std::mem::forget(db);
            10 + more
        });
        seen.insert(ends.unwrap());
        env.crash();
        let e = env.clone();
        env.block_on(async move {
            let db = Rc::new(Database::open(e, config()).await.unwrap());
            let committed = polls == u32::MAX && more > 2;
            let id = if committed { 2 } else { 1 };
            assert_eq!(listed(&db).await, [id]);
            let schema = Schema {
                indexes: vec![if committed { on(0, true) } else { on(1, false) }],
                ..schema()
            };
            let table = db.table(1.into(), &schema, &[id.into()]).await.unwrap();
            let (keys, usable) = see(&table, &mut db.begin(RC)).await;
            let rows = if committed { 103 } else { 100 };
            assert_eq!((keys.len(), usable), (rows, vec![id]));
            db.create_index(&table, on(0, true)).await.unwrap();
            exact(&db, &table).await;
            drop(table);
            Rc::into_inner(db).unwrap().close().await.unwrap();
        })
        .unwrap();
    }
    // Before the tree and with it, and all that comes after the creation.
    assert_eq!(seen, [1, 2, 10, 11, 12, 13, 14].into());
}

/// A creation needs little of the memory for versions, and none while it
/// fills; and the log can be freed meanwhile.
#[test]
fn others_go_on_during_a_filling() {
    run(|_, db, table| async move {
        fill_with(&db, &table, 400, 200).await;
        db.quiet().await;
        let mut a = db.begin(RC);
        let mut call = pin!(db.create_index_in(&mut a, &table, on(0, true)));
        // With what the two transactions take themselves.
        let lock = 2 * (LOCK_CHARGE + BASE);
        let (mut checks, mut redo) = (0, BTreeSet::new());
        while once(call.as_mut()).await.is_pending() {
            if !table.0.versions.borrow().is_empty() {
                let mut other = db.begin(RC);
                let mut change = other.call().unwrap();
                assert!(change.has_memory(config().versions - lock));
                change.done();
                checks += 1;
                if checks % 3 == 0 {
                    db.checkpoint().await.unwrap();
                    redo.insert(db.store().wal().insert_position());
                }
            }
            yield_now().await;
        }
        assert!(checks > 10 && redo.len() > 2, "{checks}");
    });
}

/// A disk that is full ends the creation, and leaves the table as it was.
#[test]
fn a_full_disk_ends_a_filling() {
    run(|e, db, table| async move {
        fill_with(&db, &table, 2000, 200).await;
        db.checkpoint().await.unwrap();
        let used = e.sim_disk().used();
        e.sim_disk().set_faults(DiskFaults {
            capacity: Some(used + (200 << 10)),
            ..DiskFaults::default()
        });
        let mut full = 0;
        for column in [2, 0, 2, 0] {
            let mut a = db.begin(RC);
            match db.create_index_in(&mut a, &table, on(column, false)).await {
                Ok(_) => a.rollback().await.unwrap(),
                Err(error) => {
                    assert_eq!(error.sqlstate(), SqlState::DISK_FULL, "{error}");
                    assert!(a.has_failed());
                    full += 1;
                    a.rollback().await.unwrap()
                }
            };
        }
        assert!(full > 0);
        assert_eq!(table.current_indexes(), []);
        e.sim_disk().set_faults(DiskFaults::default());
        let _ = table.update(1.into(), &key(0)).await.unwrap();
        db.create_index(&table, on(0, true)).await.unwrap();
    });
}

/// A key can be too long for an index that has just been committed. That is
/// told when the commit is durable.
#[test]
fn too_long_waits_for_the_index() {
    for updates in [false, true] {
        run(move |_, db, table| async move {
            fill_with(&db, &table, 3, 10).await;
            let mut b = db.begin(RC);
            let statement = b.statement().unwrap();
            let mut a = db.begin(RC);
            let create = db.create_index_in(&mut a, &table, on(2, false));
            create.await.unwrap();
            let end = a.commit().await.unwrap().end;
            let wal = db.store().wal();
            assert!(wal.durable() < end);
            let long = row(4, None, 2040);
            if updates {
                // The statement is older than the index.
                let values = [(2, long[2].clone())];
                let done = table.update_in(&mut b, &statement, 1.into(), &values);
                assert_eq!(done.await.err(), Some(TableError::TooLong));
                assert!(b.txn().depends_on() >= end);
            } else {
                let done = table.insert(&long).await.map(|_| ());
                assert_eq!(done, Err(TableError::TooLong));
                assert!(wal.durable() >= end);
            }
        });
    }
}

/// Pages on which all rows are deleted do not hold up the others.
#[test]
fn a_filling_over_deleted_rows_yields() {
    run(|_, db, table| async move {
        fill_with(&db, &table, 560, 1900).await;
        let mut a = db.begin(RC);
        let statement = a.statement().unwrap();
        for id in 1..=560 {
            let done = table.delete_in(&mut a, &statement, id.into()).await;
            done.unwrap();
        }
        a.commit().await.unwrap();
        db.quiet().await;
        let mut a = db.begin(RC);
        // Now the pages are in memory.
        assert_eq!(see(&table, &mut a).await.0, []);
        let index = Index {
            id: 1.into(),
            schema: Rc::new(on(0, false)),
            dropped: false,
            since: Ts::ZERO,
        };
        // It writes nothing, so the tree does not matter.
        table.add_tree(index.id, 2.into());
        let call = a.call().unwrap();
        let mut polls = 0;
        {
            let mut fill = pin!(table.fill(&call, &index));
            while once(fill.as_mut()).await.is_pending() {
                polls += 1;
                yield_now().await;
            }
        }
        call.done();
        assert!(polls >= 2, "{polls}");
    });
}

/// An old snapshot reads by a dropped index what others change and delete
/// meanwhile: an entry stays as long as a version has its key.
#[test]
fn a_dropped_index_serves_an_old_snapshot() {
    run(|e, db, table| async move {
        fill_with(&db, &table, 60, 200).await;
        db.create_index(&table, on(0, true)).await.unwrap();
        db.create_index(&table, on(1, false)).await.unwrap();
        let mut old = db.begin(RR);
        let before = see(&table, &mut old).await;
        assert_eq!(before.1, [1, 2]);
        db.drop_index(&table, 1.into()).await.unwrap();
        for id in 1..=60 {
            match id % 3 {
                0 => drop(table.delete(id.into()).await.unwrap()),
                1 => {
                    let change = key(1000 + i32::try_from(id).unwrap());
                    let _ = table.update(id.into(), &change).await.unwrap();
                }
                _ => {
                    let long = [(2, row(0, None, 2000).remove(2))];
                    let _ = table.update(id.into(), &long).await.unwrap();
                }
            }
            // The keys are used again.
            let again = row(i32::try_from(id).unwrap(), None, 1);
            let _ = table.insert(&again).await.unwrap();
        }
        e.sleep(Duration::from_millis(5)).await;
        assert_eq!(see(&table, &mut old).await, before);
        old.commit().await.unwrap();
        db.quiet().await;
        assert_eq!(table.0.versions.borrow().indexes().len(), 1);
    });
}

/// Entries are removed while an index is dropped, and then it comes back.
#[test]
fn a_drop_is_undone_after_the_cleaning() {
    run(|e, db, table| async move {
        fill_with(&db, &table, 60, 10).await;
        db.create_index(&table, on(0, true)).await.unwrap();
        db.create_index(&table, on(1, false)).await.unwrap();
        // It keeps the versions of these changes.
        let mut old = db.begin(RR);
        drop(old.statement().unwrap());
        for id in 1..=40 {
            let change = key(100 + i32::try_from(id).unwrap());
            let _ = table.update(id.into(), &change).await.unwrap();
        }
        let mut a = db.begin(RC);
        db.drop_index_in(&mut a, &table, 1.into()).await.unwrap();
        let statement = a.statement().unwrap();
        for id in 20..=50 {
            // Back to the first key, for some.
            let change = key(i32::try_from(id).unwrap());
            let done = table.update_in(&mut a, &statement, id.into(), &change);
            done.await.unwrap();
        }
        drop(old);
        e.sleep(Duration::from_millis(20)).await;
        a.rollback().await.unwrap();
        exact(&db, &table).await;
        assert_eq!(see(&table, &mut db.begin(RC)).await.1, [1, 2]);
    });
}

/// A drop can end at any wait too, and leaves the index as it was.
#[test]
fn a_drop_ends_at_any_wait() {
    for evicts in [false, true] {
        run(move |e, db, table| async move {
            fill_with(&db, &table, 20, 10).await;
            db.create_index(&table, on(0, true)).await.unwrap();
            let mut disturbed = 0;
            for polls in 0..100 {
                db.checkpoint().await.unwrap();
                let mut a = db.begin(RC);
                table.insert_in(&mut a, &row(50, None, 1)).await.unwrap();
                let mut user = db.begin(RC);
                table.insert_in(&mut user, &row(51, None, 1)).await.unwrap();
                let evict = evicts.then(|| a.evictor());
                let ready = Rc::new(Cell::new(false));
                let task = e.spawn(obstruct(e.clone(), Rc::clone(&db), Rc::clone(&ready)));
                while !ready.get() {
                    e.sleep(Duration::from_micros(10)).await;
                }
                let pause = e.sleep(Duration::from_micros(300));
                let user = e.spawn(async move {
                    pause.await;
                    drop(user);
                });
                let call = db.drop_index_in(&mut a, &table, 1.into());
                let done = disturb(&e, polls, call, evict).await;
                user.await;
                task.await;
                match done {
                    Some(Ok(())) => break,
                    Some(Err(error)) => {
                        assert_eq!(error, TransactionError::Evicted.into());
                    }
                    None => assert!(!evicts && a.has_failed()),
                }
                disturbed += 1;
                let _ = a.rollback().await;
                assert_eq!(listed(&db).await, [1]);
                exact(&db, &table).await;
            }
            assert!((10..100).contains(&disturbed), "{disturbed}");
        });
    }
}

/// Two users of a table that both want to change its indexes: one goes.
#[test]
fn two_users_with_indexes() {
    run(|e, db, table| async move {
        db.create_index(&table, on(1, false)).await.unwrap();
        let (mut a, mut b) = (db.begin(RC), db.begin(RC));
        table.insert_in(&mut a, &row(1, None, 1)).await.unwrap();
        table.insert_in(&mut b, &row(2, None, 1)).await.unwrap();
        {
            let mut create = pin!(db.create_index_in(&mut a, &table, on(0, true)));
            waits(&e, create.as_mut()).await;
            let error = db.drop_index_in(&mut b, &table, 1.into()).await;
            let error = error.unwrap_err();
            assert_eq!(error.sqlstate(), SqlState::DEADLOCK_DETECTED);
            b.rollback().await.unwrap();
            assert_eq!(create.await, Ok(2.into()));
        }
        a.commit().await.unwrap();
        assert_eq!(see(&table, &mut db.begin(RC)).await.1, [1, 2]);
    });
}

/// A filling goes on for a moment after its transaction was rolled back.
/// Somebody else can change a row then whose key it finds again. That is no
/// broken lock.
#[test]
fn others_change_rows_under_a_dead_filling() {
    run(|e, db, table| async move {
        fill_with(&db, &table, 250, 100).await;
        // The first key comes again at the end.
        let _ = table.update(250.into(), &key(1)).await.unwrap();
        let mut evicted = 0;
        for polls in 0.. {
            db.quiet().await;
            let mut a = db.begin(RC);
            let evict = a.evictor();
            let mut create = Box::pin(db.create_index_in(&mut a, &table, on(0, true)));
            let mut ended = None;
            for _ in 0..=polls {
                if let Poll::Ready(done) = once(create.as_mut()).await {
                    ended = Some(done);
                    break;
                }
            }
            if let Some(done) = ended {
                assert!(matches!(done, Err(TableError::Unique { .. })), "{done:?}");
                drop(create);
                a.rollback().await.unwrap();
                break;
            }
            evict();
            let (other, all) = (table.clone(), Rc::clone(&db));
            let changed = e.spawn(async move {
                let mut b = all.begin(RC);
                let statement = b.statement().unwrap();
                let change = key(1000);
                let done = other.update_in(&mut b, &statement, 1.into(), &change);
                done.await.unwrap();
                b
            });
            // The other one is faster.
            let done = loop {
                e.sleep(Duration::from_millis(5)).await;
                if let Poll::Ready(done) = once(create.as_mut()).await {
                    break done;
                }
            };
            assert_eq!(done, Err(TransactionError::Evicted.into()));
            evicted += 1;
            changed.await.rollback().await.unwrap();
            drop(create);
            let _ = a.rollback().await;
        }
        assert!(evicted > 3, "{evicted}");
    });
}

/// A dropped unique index refuses nothing any more, also while an old
/// snapshot can still use it; and undone, it is unique again.
#[test]
fn a_dropped_index_refuses_nothing() {
    run(|_, db, table| async move {
        fill_with(&db, &table, 5, 10).await;
        db.create_index(&table, on(0, true)).await.unwrap();
        let mut old = db.begin(RR);
        drop(old.statement().unwrap());
        let mut a = db.begin(RC);
        db.drop_index_in(&mut a, &table, 1.into()).await.unwrap();
        table.insert_in(&mut a, &row(3, None, 1)).await.unwrap();
        a.rollback().await.unwrap();
        let refused = table.insert(&row(3, None, 1)).await.map(|_| ());
        assert_eq!(refused, Err(TableError::Unique { index: 1.into() }));
        db.drop_index(&table, 1.into()).await.unwrap();
        let _ = table.insert(&row(3, None, 1)).await.unwrap();
        let _ = table.update(1.into(), &key(2)).await.unwrap();
        assert_eq!(see(&table, &mut old).await, (vec![1, 2, 3, 4, 5], vec![1]));
    });
}

/// Review 2A (Q3, Q7): a unique key while its owner deletes the row, moves the
/// key away or only goes back, with old readers and stale entries around.
#[test]
fn review_a_unique_key_across_savepoints_and_cleaning() {
    for moves in [false, true] {
        for commits in [false, true] {
            run(move |e, db, table| async move {
                db.create_index(&table, on(0, true)).await.unwrap();
                fill_with(&db, &table, 5, 10).await;
                let mut old = db.begin(RR);
                assert_eq!(see(&table, &mut old).await.0, [1, 2, 3, 4, 5]);
                let give = async |a: &mut Transaction<SimEnv>| {
                    let statement = a.statement().unwrap();
                    let done = if moves {
                        let change = key(9);
                        table.update_in(a, &statement, 1.into(), &change).await
                    } else {
                        table.delete_in(a, &statement, 1.into()).await
                    };
                    done.unwrap();
                };
                let mut a = db.begin(RC);
                // An own change before the savepoint keeps `a` a writer.
                table.insert_in(&mut a, &row(50, None, 1)).await.unwrap();
                let point = a.savepoint().unwrap();
                give(&mut a).await;
                let wanted = row(1, Some(77), 1);
                {
                    // The key may come back, so nobody may have it, and nobody
                    // may be refused.
                    let mut b = db.begin(RC);
                    let mut insert = pin!(table.insert_in(&mut b, &wanted));
                    waits(&e, insert.as_mut()).await;
                    a.rollback_to(point).await.unwrap();
                    // `a` stays open: its undo alone has to end the wait.
                    e.sleep(Duration::from_millis(50)).await;
                    let Poll::Ready(done) = once(insert.as_mut()).await else {
                        panic!("the wait goes on after the rollback to the savepoint");
                    };
                    assert_eq!(done, Err(TableError::Unique { index: 1.into() }));
                }
                give(&mut a).await;
                let mut b = db.begin(RC);
                {
                    let mut insert = pin!(table.insert_in(&mut b, &wanted));
                    waits(&e, insert.as_mut()).await;
                    if commits {
                        a.commit().await.unwrap();
                        insert.await.unwrap();
                    } else {
                        a.rollback().await.unwrap();
                        let done = insert.await;
                        assert_eq!(done, Err(TableError::Unique { index: 1.into() }));
                    }
                }
                // The reader still finds the first row by its stale entry.
                assert_eq!(see(&table, &mut old).await, (vec![1, 2, 3, 4, 5], vec![1]));
                b.rollback().await.unwrap();
                if commits {
                    // The undone row has left no key, the old version neither.
                    let _ = table.insert(&wanted).await.unwrap();
                }
                let again = table.insert(&wanted).await.map(|_| ());
                assert_eq!(again, Err(TableError::Unique { index: 1.into() }));
                assert_eq!(see(&table, &mut old).await, (vec![1, 2, 3, 4, 5], vec![1]));
            });
        }
    }
}

/// Review 2A (Q3): a circle through the locks of two rows and that of the whole
/// table. Only the youngest goes, whoever closes it.
#[test]
fn review_a_circle_through_rows_and_the_table() {
    run(|e, db, table| async move {
        db.create_index(&table, on(0, true)).await.unwrap();
        db.create_index(&table, on(1, false)).await.unwrap();
        fill_with(&db, &table, 3, 10).await;
        let (mut a, mut b, mut c) = (db.begin(RC), db.begin(RC), db.begin(RC));
        let of_a = a.statement().unwrap();
        let eleven = [(1, Datum::Int4(11))];
        table
            .update_in(&mut a, &of_a, 1.into(), &eleven)
            .await
            .unwrap();
        let of_c = c.statement().unwrap();
        table.lock_in(&mut c, &of_c, 2.into()).await.unwrap();
        let of_b = b.statement().unwrap();
        let ten = [(1, Datum::Int4(10))];
        table
            .update_in(&mut b, &of_b, 3.into(), &ten)
            .await
            .unwrap();
        {
            // c waits for a, which is a user, b for c's row, and a for b's.
            let mut drops = Box::pin(db.drop_index_in(&mut c, &table, 2.into()));
            waits(&e, drops.as_mut()).await;
            let mut second = Box::pin(table.update_in(&mut b, &of_b, 2.into(), &ten));
            let mut first = pin!(table.update_in(&mut a, &of_a, 3.into(), &eleven));
            assert!(once(second.as_mut()).await.is_pending(), "b must wait");
            assert!(once(first.as_mut()).await.is_pending(), "a must wait");
            let Poll::Ready(done) = once(drops.as_mut()).await else {
                panic!("the youngest does not go");
            };
            let error = done.unwrap_err();
            assert_eq!(error.sqlstate(), SqlState::DEADLOCK_DETECTED);
            drop(drops);
            assert!(c.has_failed());
            // It has given its locks up, so the others go on by themselves.
            e.sleep(Duration::from_millis(50)).await;
            let Poll::Ready(done) = once(second.as_mut()).await else {
                panic!("b waits for one that has failed");
            };
            done.unwrap();
            drop(second);
            assert!(once(first.as_mut()).await.is_pending(), "b has the row");
            b.commit().await.unwrap();
            let done = first.await.unwrap();
            assert!(
                matches!(done, crate::table::Outcome::Changed { .. }),
                "{done:?}"
            );
        }
        c.rollback().await.unwrap();
        a.commit().await.unwrap();
    });
}

/// Review 2A (Q7, Q8): the index on which an insert waits is dropped, or
/// stays, while the insert waits for the owner of its key.
#[test]
fn review_an_index_goes_while_its_key_is_waited_for() {
    for commits in [false, true] {
        for drop_first in [false, true] {
            run(move |e, db, table| async move {
                db.create_index(&table, on(0, true)).await.unwrap();
                let mut a = db.begin(RC);
                table.insert_in(&mut a, &row(1, None, 1)).await.unwrap();
                let (mut b, mut c) = (db.begin(RC), db.begin(RC));
                let wanted = row(1, Some(2), 1);
                let inserts = async {
                    let done = table.insert_in(&mut b, &wanted).await;
                    if done.is_ok() {
                        b.commit().await.unwrap();
                    } else {
                        b.rollback().await.unwrap();
                    }
                    done.map(|_| ())
                };
                let drops = async {
                    db.drop_index_in(&mut c, &table, 1.into()).await.unwrap();
                    c.commit().await.unwrap();
                };
                let (mut inserts, mut drops) = (pin!(inserts), pin!(drops));
                if drop_first {
                    waits(&e, drops.as_mut()).await;
                    waits(&e, inserts.as_mut()).await;
                } else {
                    waits(&e, inserts.as_mut()).await;
                    waits(&e, drops.as_mut()).await;
                }
                if commits {
                    a.commit().await.unwrap();
                } else {
                    a.rollback().await.unwrap();
                }
                let (mut inserted, mut dropped) = (None, false);
                for _ in 0..200 {
                    if inserted.is_none()
                        && let Poll::Ready(done) = once(inserts.as_mut()).await
                    {
                        inserted = Some((done, dropped));
                    }
                    if !dropped && once(drops.as_mut()).await.is_ready() {
                        dropped = true;
                    }
                    e.sleep(Duration::from_micros(200)).await;
                }
                assert!(dropped, "the drop never ends");
                let (done, after) = inserted.expect("the insert never ends");
                println!("commits {commits}, drop first {drop_first}: {done:?}, after {after}");
                if after || !commits {
                    assert_eq!(done, Ok(()));
                }
                let rows = usize::from(commits) + usize::from(done.is_ok());
                let (keys, usable) = see(&table, &mut db.begin(RC)).await;
                assert_eq!((keys.len(), usable), (rows, vec![]));
                // The rows decide whether a new one can be unique.
                let new = db.create_index(&table, on(0, true)).await.map(|_| ());
                assert_eq!(new.is_ok(), rows == 1, "{new:?}");
            });
        }
    }
}

/// Review 2A (Q7, Q15): a key comes back while its old entry is being removed.
/// Both wait for the leaf, the change first, so it comes between the first
/// look of the removal at the row and its last step.
#[test]
fn review_a_key_comes_back_during_the_removal() {
    run(|e, db, table| async move {
        db.create_index(&table, on(1, false)).await.unwrap();
        fill_with(&db, &table, 3000, 10).await;
        // Read to push the leaves of the index out.
        let other = db.create_table(schema()).await.unwrap();
        for _ in 0..4 {
            fill_with(&db, &other, 900, 1000).await;
        }
        let set = |n: i32| [(1, Datum::Int4(n))];
        for delay in 0..200 {
            let id = RowId::new(1 + delay);
            let there = 1000 + i32::try_from(delay).unwrap();
            let _ = table.update(id, &set(there)).await.unwrap();
            // The entry is needed as long as this one can read the version.
            let mut old = db.begin(RR);
            drop(old.statement().unwrap());
            let _ = table.update(id, &set(-there)).await.unwrap();
            db.quiet().await;
            let mut from = Some(FIRST_ROW);
            while let Some(first) = from {
                from = other.scan(first).await.unwrap().peek().next;
            }
            let back = table.clone();
            let back = e.spawn(async move {
                let _ = back.update(id, &set(there)).await.unwrap();
            });
            e.sleep(Duration::from_micros(delay)).await;
            drop(old);
            back.await;
        }
    });
}

/// Follow-up review AF (Q8): an index is filled 32 rows at a time. Rows and
/// gaps end just at, before and after such a portion, on the last page and on
/// others, committed or of the same transaction. `exact` compares.
#[test]
fn review_af_portions_of_a_filling_end_anywhere() {
    for rows in [1, 31, 32, 33, 63, 64, 65, 96, 97, 700] {
        for gaps in 0..4 {
            run(move |_, db, table| async move {
                fill_with(&db, &table, rows, 40).await;
                let mut t = db.begin(RC);
                for n in 1..=rows {
                    let gone = match gaps {
                        0 => false,
                        1 => n % 2 == 0,
                        // All after the first portion, or all of it.
                        2 => n > 32,
                        _ => n <= 32,
                    };
                    if gone {
                        let s = t.statement().unwrap();
                        let id = u64::try_from(n).unwrap().into();
                        table.delete_in(&mut t, &s, id).await.unwrap();
                    }
                }
                table.insert_in(&mut t, &row(9999, None, 1)).await.unwrap();
                db.create_index_in(&mut t, &table, on(0, true))
                    .await
                    .unwrap();
                let (keys, usable) = see(&table, &mut t).await;
                assert_eq!((keys.last(), usable), (Some(&9999), vec![1]));
                t.commit().await.unwrap();
            });
        }
    }
}
