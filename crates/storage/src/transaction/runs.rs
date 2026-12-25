// SPDX-License-Identifier: AGPL-3.0-only

//! Tests of the log space for undo, which goes by runs (P2-A11).

use std::future::Future;

use columnite_base::memory::{Limit, MemoryBudget};
use columnite_buffer::change::IMAGE;
use columnite_hot::page::Column;
use columnite_sys::sim::{DiskFaults, SimConfig, SimEnv};
use columnite_types::DataType;
use columnite_wal::segment::Geometry;
use columnite_wal::writer::undo_need;

use super::*;
use crate::create::create;
use crate::database::{Database, MIN_LOG_BUFFER};
use crate::store::{Checkpoints, Config};
use crate::table::{FIRST_ROW, IndexSchema, MAX_PINS, Schema, Table};

const RC: Level = Level::ReadCommitted;
/// What begins a run reserves besides its size.
const START: u64 = undo_need(IMAGE);

type Db = Database<SimEnv>;
type T = Table<SimEnv>;

fn config() -> Config {
    Config {
        geometry: Geometry::new(1 << 20).unwrap(),
        log_buffer: MIN_LOG_BUFFER,
        versions: 64 << 20,
        budget: MemoryBudget::root("test", Limit::Unlimited),
        max_frames: MAX_PINS,
        grow_by: 1 << 20,
        apply: |_, _| false,
        check: |_| None,
        undo: |_| None,
        checkpoints: Checkpoints::DEFAULT,
        free_trees: true,
    }
}

fn schema(texts: usize, indexes: usize) -> Schema {
    let column = |data_type| Column {
        id: 0,
        data_type,
        nullable: false,
    };
    let mut columns = vec![column(DataType::Int4)];
    columns.extend((0..texts).map(|_| column(DataType::Text)));
    for (id, column) in (1..).zip(&mut columns) {
        column.id = id;
    }
    let index = IndexSchema {
        columns: vec![(0, false)],
        unique: false,
    };
    Schema {
        version: 1,
        columns,
        indexes: vec![index; indexes],
    }
}

fn row(number: i32, texts: usize, length: usize) -> Vec<Datum<'static>> {
    let text = Datum::Text("x".repeat(length).into());
    let mut row = vec![Datum::Int4(number)];
    row.extend((0..texts).map(|_| text.clone()));
    row
}

/// All columns, for an update.
fn all(row: Vec<Datum<'static>>) -> Vec<(usize, Datum<'static>)> {
    row.into_iter().enumerate().collect()
}

async fn start(e: &SimEnv) -> Db {
    let c = config();
    create(e.clone(), c.geometry, &c.budget).await.unwrap();
    Database::open(e.clone(), c).await.unwrap()
}

fn run<F: Future<Output = ()> + 'static>(f: impl FnOnce(SimEnv) -> F) {
    let env = SimEnv::new(1, SimConfig::default());
    env.block_on(f(env.clone())).unwrap();
}

/// What a transaction has reserved.
fn reserved(t: &Transaction<SimEnv>) -> u64 {
    t.core.space.reserved()
}

/// The sizes of the runs of a transaction, from the first to the last.
fn runs(t: &Transaction<SimEnv>) -> Vec<usize> {
    let mut runs = Vec::new();
    for logged in t.core.items.borrow().iter().filter_map(|item| item.logged) {
        if logged.begins {
            runs.push(0);
        }
        *runs.last_mut().unwrap() += item_len(logged.at.reserved);
    }
    runs
}

/// A number of rows, in a transaction that stays open.
async fn insert(t: &mut Transaction<SimEnv>, table: &T, rows: i32, length: usize) {
    for n in 0..rows {
        table.insert_in(t, &row(n, 1, length)).await.unwrap();
    }
}

async fn is_empty(table: &T) -> bool {
    let mut from = Some(FIRST_ROW);
    while let Some(first) = from {
        let part = table.scan(first).await.unwrap();
        if !part.peek().rows.is_empty() {
            return false;
        }
        from = part.peek().next;
    }
    true
}

/// Takes all the space in the log that ordinary requests can get.
async fn fill_the_log(e: &SimEnv, db: &Db) -> Vec<WalCredit<SimEnv>> {
    e.sim_disk().set_faults(DiskFaults {
        capacity: Some(e.sim_disk().used()),
        ..DiskFaults::default()
    });
    let hog = db.store().wal().undo_space(None);
    let mut held = Vec::new();
    for bytes in [1 << 16, 1 << 12, 1 << 6] {
        while let Ok(credit) = hog.credit(64, bytes).await {
            held.push(credit);
        }
    }
    held
}

/// Neighbours on a page pay for one image and one padding. A savepoint,
/// another page and the longest size end a run, a lock does not.
#[test]
fn a_run_pays_once() {
    run(|e| async move {
        let db = start(&e).await;
        let table = db.create_table(schema(1, 0)).await.unwrap();
        let other = db.create_table(schema(1, 0)).await.unwrap();
        let kept = db.create_table(schema(1, 0)).await.unwrap();
        for n in 0..5 {
            let _ = kept.insert(&row(n, 1, 9)).await.unwrap();
        }
        let mut t = db.begin(RC);
        insert(&mut t, &table, 10, 20).await;
        assert_eq!(runs(&t).len(), 1);
        for n in 1..5 {
            let s = t.statement().unwrap();
            let locked = kept.lock_in(&mut t, &s, RowId::new(n)).await;
            locked.unwrap();
        }
        assert!(
            t.core
                .items
                .borrow()
                .iter()
                .any(|item| item.logged.is_none())
        );
        insert(&mut t, &table, 10, 20).await;
        let sizes = runs(&t);
        assert_eq!(sizes.len(), 1);
        assert_eq!(reserved(&t), START + sizes[0] as u64);
        // Undo may stop here.
        let point = t.savepoint().unwrap();
        insert(&mut t, &table, 5, 20).await;
        assert_eq!(runs(&t).len(), 2);
        // What was divided stays so after a release.
        let inner = t.savepoint().unwrap();
        t.release(inner).unwrap();
        insert(&mut t, &table, 1, 20).await;
        assert_eq!(runs(&t).len(), 3);
        // In turn: nothing is saved.
        for _ in 0..3 {
            insert(&mut t, &other, 1, 20).await;
            insert(&mut t, &table, 1, 20).await;
        }
        let sizes = runs(&t);
        assert_eq!(sizes.len(), 9);
        let sum: usize = sizes.iter().sum();
        assert_eq!(reserved(&t), 9 * START + sum as u64);
        t.rollback_to(point).await.unwrap();
        assert_eq!(runs(&t).len(), 1);
        assert_eq!(reserved(&t), START + runs(&t)[0] as u64);
        // Not longer, even if it is the same page.
        insert(&mut t, &table, 1, 20).await;
        assert_eq!(runs(&t).len(), 2);
        t.rollback().await.unwrap();
        assert!(is_empty(&table).await && is_empty(&other).await);
        db.close().await.unwrap();
    });
}

/// Many updates of one row make a page with more than one run.
#[test]
fn a_run_has_a_longest_size() {
    run(|e| async move {
        let db = start(&e).await;
        let table = db.create_table(schema(5, 0)).await.unwrap();
        let id = *table.insert(&row(0, 5, 1900)).await.unwrap().peek();
        let mut t = db.begin(RC);
        for n in 1..40 {
            // The long ones have the old and the new values.
            let length = if n % 4 == 0 { 1900 } else { 1899 - n };
            let s = t.statement().unwrap();
            let number = i32::try_from(n).unwrap();
            table
                .update_in(&mut t, &s, id, &all(row(number, 5, length)))
                .await
                .unwrap();
        }
        let sizes = runs(&t);
        assert!(sizes.len() > 5, "{sizes:?}");
        assert!(sizes.iter().all(|&size| size <= MAX_RUN), "{sizes:?}");
        // No ordinary request gets anything now.
        let held = fill_the_log(&e, &db).await;
        t.rollback().await.unwrap();
        drop(held);
        e.sim_disk().set_faults(DiskFaults::default());
        let part = table.scan(FIRST_ROW).await.unwrap();
        assert_eq!(part.peek().rows, [(id, row(0, 5, 1900))]);
        db.close().await.unwrap();
    });
}

/// The second change of a row hides the first one until it is undone. The
/// entries of both go.
#[test]
fn a_row_changes_twice_in_a_run() {
    run(|e| async move {
        let db = start(&e).await;
        let table = db.create_table(schema(1, 1)).await.unwrap();
        let index = table.current_indexes()[0].0;
        let mut t = db.begin(RC);
        let id = table.insert_in(&mut t, &row(1, 1, 9)).await.unwrap();
        for n in 2..5 {
            let s = t.statement().unwrap();
            table
                .update_in(&mut t, &s, id, &all(row(n, 1, 9)))
                .await
                .unwrap();
        }
        let s = t.statement().unwrap();
        table.delete_in(&mut t, &s, id).await.unwrap();
        drop(s);
        assert_eq!(runs(&t).len(), 1);
        t.rollback().await.unwrap();
        db.quiet().await;
        assert!(is_empty(&table).await);
        let entries = table.index_entries(index, &[]).await.unwrap();
        assert!(entries.peek().entries.is_empty());
        assert_eq!(table.missed_entries(), 0);
        db.close().await.unwrap();
    });
}

/// Any change that is left after a rollback to a savepoint belongs to a run
/// that is whole, whose space is more than a commit needs.
#[test]
fn commits_after_a_rollback_on_a_full_disk() {
    run(|e| async move {
        let db = start(&e).await;
        let table = db.create_table(schema(1, 0)).await.unwrap();
        let mut open = Vec::new();
        for n in 0..60 {
            let mut t = db.begin(RC);
            table.insert_in(&mut t, &row(n, 1, 9)).await.unwrap();
            let point = t.savepoint().unwrap();
            table.insert_in(&mut t, &row(n, 1, 9)).await.unwrap();
            t.rollback_to(point).await.unwrap();
            open.push(t);
        }
        let held = fill_the_log(&e, &db).await;
        for t in open {
            // Each in a batch of its own.
            t.commit().await.unwrap();
            e.sleep(Duration::from_millis(5)).await;
        }
        drop(held);
        e.sim_disk().set_faults(DiskFaults::default());
        let part = table.scan(FIRST_ROW).await.unwrap();
        assert_eq!(part.peek().rows.len(), 60);
        db.close().await.unwrap();
    });
}

/// A load reserves some 300 bytes for a small row, where it was 20 KB.
#[test]
fn a_load_reserves_little() {
    run(|e| async move {
        let db = start(&e).await;
        let table = db.create_table(schema(1, 0)).await.unwrap();
        let mut t = db.begin(RC);
        insert(&mut t, &table, 10_000, 50).await;
        let each = reserved(&t) / 10_000;
        assert!(each < 300, "{each} bytes for each row");
        let before = db.store().wal().insert_position().get();
        let most = reserved(&t);
        t.rollback().await.unwrap();
        let written = db.store().wal().insert_position().get() - before;
        println!("reserved {each} for each row, {most} in all, written {written}");
        // Of the fillers at the ends of segments undo knows nothing.
        assert!(written < most + (32 << 10) * (1 + (written >> 20)));
        assert!(is_empty(&table).await);
        db.close().await.unwrap();
    });
}

/// Openings die in the middle of undo, also within a run. What is undone is
/// undone for good, and pages that have an image in the log get none again.
#[test]
fn recovery_needs_no_more_than_was_reserved() {
    let env = SimEnv::new(5, SimConfig::default());
    let e = env.clone();
    let (most, begin) = env
        .block_on(async move {
            let db = start(&e).await;
            let table = db.create_table(schema(1, 0)).await.unwrap();
            let other = db.create_table(schema(1, 0)).await.unwrap();
            let mut t = db.begin(RC);
            for n in 0..40 {
                insert(&mut t, &table, 40, 50).await;
                // Joined with the run before it by recovery.
                let point = t.savepoint().unwrap();
                insert(&mut t, &table, 3, 50).await;
                if n % 2 == 0 {
                    t.rollback_to(point).await.unwrap();
                }
                insert(&mut t, &other, 1, 500).await;
            }
            let wal = db.store().wal().clone();
            let end = wal.insert_position();
            wal.wait_durable(end).await.unwrap();
            // All pages were changed since the last checkpoint, so none needs
            // an image.
            let sizes: usize = runs(&t).iter().sum();
            assert!(reserved(&t) > 10 * sizes as u64);
            std::mem::forget((t, db));
            (sizes as u64, end.get())
        })
        .unwrap();
    let (mut openings, mut cut) = (0, 0);
    let end = loop {
        env.crash();
        openings += 1;
        let e = env.clone();
        // At another place each time.
        let crash = (openings < 25).then(|| e.sim_disk().io_count() + 25 + openings);
        e.sim_disk().set_faults(DiskFaults {
            crash_after_io: crash,
            ..DiskFaults::default()
        });
        let done = env.block_on(async move {
            let db = match Database::open(e.clone(), config()).await {
                Ok(db) => db,
                Err(error) => {
                    assert!(crash.is_some(), "{error}");
                    return None;
                }
            };
            // It may still die while it is read.
            e.sim_disk().set_faults(DiskFaults::default());
            let end = db.store().wal().insert_position().get();
            for roots in db.tables().await.unwrap() {
                let table = db.table(roots.table, &schema(1, 0), &[]).await.unwrap();
                assert!(is_empty(&table).await);
            }
            db.close().await.unwrap();
            Some(end)
        });
        match done.unwrap() {
            Some(end) => break end,
            None => cut += 1,
        }
    };
    assert!(cut > 10, "{cut} openings died");
    // Each opening has a record with its padding and some batches of undo,
    // and each segment a filler.
    let written = end - begin;
    let extra = openings * 2 * 4136 + (32 << 10) * (1 + (written >> 20));
    println!("{cut} {written} {most} {extra}");
    assert!(written <= most + extra, "{written} of {most}");
}

/// Recovery sees no savepoints. It makes no more runs than were paid for,
/// none that is too long, and joins those that savepoints had divided.
#[test]
fn recovery_joins_runs() {
    let env = SimEnv::new(6, SimConfig::default());
    let e = env.clone();
    let (paid, joined) = env
        .block_on(async move {
            let db = start(&e).await;
            let table = db.create_table(schema(5, 0)).await.unwrap();
            let id = *table.insert(&row(0, 5, 300)).await.unwrap().peek();
            let mut t = db.begin(RC);
            for n in 1..60 {
                if n % 7 == 0 {
                    let _ = t.savepoint().unwrap();
                }
                let length = 299 + usize::try_from(n % 2).unwrap();
                let s = t.statement().unwrap();
                let new = all(row(n, 5, length));
                table.update_in(&mut t, &s, id, &new).await.unwrap();
            }
            let sizes = runs(&t);
            let wal = db.store().wal().clone();
            wal.wait_durable(wal.insert_position()).await.unwrap();
            // The fewest that there can be.
            let logged = |item: &Item| item.logged;
            let changes: Vec<_> = t.core.items.borrow().iter().filter_map(logged).collect();
            assert!(changes.iter().all(|c| c.at.page == changes[0].at.page));
            let (mut fewest, mut size) = (0, MAX_RUN);
            for logged in changes.iter().rev() {
                size += item_len(logged.at.reserved);
                if size > MAX_RUN {
                    size = item_len(logged.at.reserved);
                    fewest += 1;
                }
            }
            std::mem::forget((t, db));
            (sizes.len() as u64, fewest)
        })
        .unwrap();
    assert!(1 < joined && joined < paid, "{joined} {paid}");
    env.crash();
    let e = env.clone();
    env.block_on(async move {
        let db = Database::open(e, config()).await.unwrap();
        assert_eq!(db.store().undone_runs(), joined);
        db.close().await.unwrap();
    })
    .unwrap();
}

/// The locks in a run go in one step with it, so there are not too many.
#[test]
fn many_locks_end_a_run() {
    run(|e| async move {
        let db = start(&e).await;
        let table = db.create_table(schema(1, 0)).await.unwrap();
        let kept = db.create_table(schema(1, 0)).await.unwrap();
        let mut ids = Vec::new();
        for n in 0..300 {
            ids.push(*kept.insert(&row(n, 1, 9)).await.unwrap().peek());
        }
        for (locks, number) in [(PORTION, 1), (PORTION + 1, 2)] {
            let mut t = db.begin(RC);
            insert(&mut t, &table, 1, 20).await;
            for &id in &ids[..locks] {
                let s = t.statement().unwrap();
                kept.lock_in(&mut t, &s, id).await.unwrap();
            }
            insert(&mut t, &table, 1, 20).await;
            assert_eq!(runs(&t).len(), number);
            t.rollback().await.unwrap();
            assert!(is_empty(&table).await);
        }
        db.close().await.unwrap();
    });
}
