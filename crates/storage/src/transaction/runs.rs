// SPDX-License-Identifier: AGPL-3.0-only

//! Tests of the log space for undo, which goes by runs (P2-A11).

use std::future::Future;

use columnite_base::memory::{Limit, MemoryBudget};
use columnite_buffer::change::IMAGE;
use columnite_hot::page::Column;
use columnite_sys::rng::Rng;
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
const RR: Level = Level::RepeatableRead;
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

/// Review 2A, lens A2: a log that is really full (not only reserved) of one
/// transaction with long runs, and 25 openings, for which the reserve is
/// made, that die at varying places, so that runs are cut in the middle.
#[test]
#[allow(clippy::too_many_lines)] // one scenario, step by step
fn review_cut_runs_on_a_full_disk() {
    let (mut cuts, mut full) = (0, Vec::new());
    // Operations of an opening before it dies.
    let (from, range) = (80, 60);
    let openings = 25;
    // One that fails without the space for images; debug builds are slow.
    let seeds = if cfg!(debug_assertions) { 4..5 } else { 0..8 };
    let at_least = 6 * (seeds.end - seeds.start);
    for seed in seeds {
        let env = SimEnv::new(seed, SimConfig::default());
        let e = env.clone();
        let (capacity, paid) = env
            .block_on(async move {
                let c = config();
                create(e.clone(), c.geometry, &c.budget).await.unwrap();
                let db = Database::open(e.clone(), c).await.unwrap();
                let table = db.create_table(schema(1, 0)).await.unwrap();
                let mut load = db.begin(RC);
                insert(&mut load, &table, ROWS, 100).await;
                load.commit().await.unwrap();
                db.checkpoint().await.unwrap();
                db.checkpoint().await.unwrap();
                let capacity = e.sim_disk().used() + (3 << 20);
                e.sim_disk().set_faults(DiskFaults {
                    capacity: Some(capacity),
                    ..DiskFaults::default()
                });
                let probe = db.store().wal().undo_space(None);
                let mut t = db.begin(RC);
                let mut imaged = false;
                // Each page is one run. After the checkpoint each needs an
                // image again, for its undo.
                'full: loop {
                    for id in 1..=u64::try_from(ROWS).unwrap() {
                        if !imaged && probe.credit(500, 400_000).await.is_err() {
                            db.store().checkpoint().await.unwrap();
                            imaged = true;
                        }
                        // A change that is refused would roll it back.
                        if probe.credit(500, 30_000).await.is_err() {
                            break 'full;
                        }
                        let s = t.statement().unwrap();
                        let new = [(0, Datum::Int4(-1))];
                        table
                            .update_in(&mut t, &s, RowId::new(id), &new)
                            .await
                            .unwrap();
                    }
                }
                // They take what ordinary requests may still have.
                for _ in 0..60 {
                    let _ = db.store().checkpoint().await;
                }
                let paid = runs(&t).len() as u64;
                let wal = db.store().wal().clone();
                wal.wait_durable(wal.insert_position()).await.unwrap();
                std::mem::forget((t, probe, db));
                (capacity, paid)
            })
            .unwrap();
        let mut left = Vec::new();
        for opening in 0..=openings {
            if (opening + seed) % 3 == 0 {
                env.kill();
            } else {
                env.crash();
            }
            let e = env.clone();
            let last = opening == openings;
            let crash = (!last).then(|| e.sim_disk().io_count() + from + e.next_u64() % range);
            e.sim_disk().set_faults(DiskFaults {
                capacity: Some(capacity),
                crash_after_io: crash,
                ..DiskFaults::default()
            });
            let done = env
                .block_on(async move {
                    let db = match Database::open(e.clone(), config()).await {
                        Ok(db) => db,
                        Err(error) => return Err((error.is_disk_full(), error.to_string())),
                    };
                    let runs = db.store().undone_runs();
                    if last {
                        let table = db.table(1.into(), &schema(1, 0), &[]).await.unwrap();
                        let (mut from, mut n) = (Some(FIRST_ROW), 0);
                        while let Some(first) = from {
                            let part = table.scan(first).await.unwrap();
                            for (_, found) in &part.peek().rows {
                                assert_eq!(*found, row(n, 1, 100));
                                n += 1;
                            }
                            from = part.peek().next;
                        }
                        assert_eq!(n, ROWS);
                        db.close().await.unwrap();
                    } else {
                        std::mem::forget(db);
                    }
                    Ok(runs)
                })
                .unwrap();
            match done {
                Ok(runs) => left.push((opening, runs)),
                Err((true, error)) => full.push((seed, opening, error)),
                Err((false, error)) => {
                    assert!(!last, "seed {seed}: {error}");
                    cuts += 1;
                }
            }
        }
        println!("seed {seed}: {paid} runs paid, undone by {left:?}");
    }
    println!("{cuts} cut, full {full:?}");
    assert!(full.is_empty(), "{full:?}");
    assert!(cuts > at_least, "{cuts}");
}

/// Of the table: more than the log has room for.
const ROWS: i32 = 15_000;

type Model = std::collections::BTreeMap<u32, ReviewTable>;

/// A table as the model has it: its rows, and its indexes by their IDs, each
/// with its column.
#[derive(Clone, Debug, Default, PartialEq)]
struct ReviewTable {
    rows: std::collections::BTreeMap<u64, Vec<Datum<'static>>>,
    indexes: std::collections::BTreeMap<u32, usize>,
}

fn review_index(column: usize) -> IndexSchema {
    IndexSchema {
        columns: vec![(column, false)],
        unique: false,
    }
}

/// Compares a table with the model, by its rows and by each index.
async fn review_same(db: &Db, id: u32, model: &ReviewTable, what: &str) {
    let ids: Vec<IndexId> = model.indexes.keys().map(|&id| id.into()).collect();
    let schema = Schema {
        indexes: model.indexes.values().map(|&c| review_index(c)).collect(),
        ..schema(1, 0)
    };
    let table = db.table(id.into(), &schema, &ids).await.unwrap();
    let mut t = db.begin(RC);
    let s = t.statement().unwrap();
    let (mut found, mut from) = (std::collections::BTreeMap::new(), Some(FIRST_ROW));
    while let Some(first) = from {
        let part = table.scan_in(&s, first).await.unwrap();
        found.extend(part.rows.into_iter().map(|(id, row)| (id.get(), row)));
        from = part.next;
    }
    assert_eq!(found, model.rows, "{what}: table {id}");
    for index in ids {
        let (mut by_index, mut from) = (std::collections::BTreeMap::new(), Some(Vec::new()));
        while let Some(first) = from {
            let part = table.scan_index_in(&s, index, &first, None).await.unwrap();
            by_index.extend(part.rows.into_iter().map(|(id, row)| (id.get(), row)));
            from = part.next;
        }
        assert_eq!(by_index, model.rows, "{what}: index {index} of {id}");
    }
    drop(s);
    t.rollback().await.unwrap();
}

/// Review 2A, lens A2: one client does everything in one transaction: rows
/// that change and move several times, indexes and tables that come and go,
/// savepoints. Another one stays open. At any I/O the machine dies, and up to
/// four openings too. Then everything is compared with the last commit, and
/// each page of the file has one owner or is free.
#[test]
fn review_all_forms_of_undo() {
    let (mut undone, mut cut, mut reused, mut backs) = (0, 0, 0, 0);
    let seeds = if cfg!(debug_assertions) { 10 } else { 60 };
    for seed in 0..seeds {
        let env = SimEnv::new(seed, SimConfig::default());
        let state = Rc::new(RefCell::new((Model::new(), None::<Model>)));
        let counts = Rc::new(Cell::new((0, 0)));
        let (e, s, c) = (env.clone(), Rc::clone(&state), Rc::clone(&counts));
        let ran = env.block_on(async move {
            let db = start(&e).await;
            let after = 50 + e.next_u64() % 1500;
            e.sim_disk().set_faults(DiskFaults {
                crash_after_io: Some(e.sim_disk().io_count() + after),
                ..DiskFaults::default()
            });
            let _ = review_work(&e, &db, &s, &c).await;
            std::mem::forget(db);
        });
        ran.unwrap();
        backs += counts.get().0;
        reused += counts.get().1;
        let rounds = seed % 5;
        for round in 0..=rounds {
            if (seed / 5 + round) % 2 == 0 {
                env.crash();
            } else {
                env.kill();
            }
            let e = env.clone();
            let last = round == rounds;
            let crash = (!last).then(|| e.sim_disk().io_count() + 10 + e.next_u64() % 80);
            e.sim_disk().set_faults(DiskFaults {
                crash_after_io: crash,
                ..DiskFaults::default()
            });
            let state = Rc::clone(&state);
            let runs = env.block_on(async move {
                let db = match Database::open(e.clone(), config()).await {
                    Ok(db) => db,
                    Err(error) => {
                        assert!(!last, "seed {seed}: {error}");
                        return None;
                    }
                };
                let runs = db.store().undone_runs();
                if !last {
                    // Trees are given back until the next death.
                    e.sleep(Duration::from_millis(e.next_u64() % 20)).await;
                    std::mem::forget(db);
                    return Some(runs);
                }
                let (before, committing) = state.borrow().clone();
                let there = db.tables().await.unwrap();
                let there: Vec<_> = there
                    .iter()
                    .map(|r| {
                        let indexes = r.indexes.iter().filter(|i| !i.dropped);
                        (r.table.get(), indexes.map(|i| i.id.get()).collect())
                    })
                    .collect();
                let names = |model: &Model| -> Vec<(u32, Vec<u32>)> {
                    let ids = |t: &ReviewTable| t.indexes.keys().copied().collect();
                    model.iter().map(|(&id, t)| (id, ids(t))).collect()
                };
                // A commit under way may be there or not, as a whole. The
                // mark in table 1 tells it.
                let mut model = before;
                if let Some(new) = committing {
                    let mark = db.table(1.into(), &schema(1, 0), &[]).await.unwrap();
                    let row = mark.get(FIRST_ROW).await.unwrap().peek().clone();
                    if row.as_ref() == new[&1].rows.get(&1) {
                        model = new;
                    }
                }
                assert_eq!(there, names(&model), "seed {seed}");
                for (&id, table) in &model {
                    review_same(&db, id, table, &format!("seed {seed}")).await;
                }
                db.quiet().await;
                db.check_versions().unwrap();
                let space = db.space().await.unwrap();
                assert_eq!((space.dead_trees, space.damaged_trees), (0, 0));
                db.checkpoint().await.unwrap();
                let id = db.store().log().cluster_id;
                db.close().await.unwrap();
                let end = columnite_base::id::Lsn::new(u64::MAX);
                let report = crate::verify::verify(&e, id, end).await;
                let report = report.unwrap_or_else(|error| panic!("seed {seed}: {error}"));
                let rows: usize = model.values().map(|t| t.rows.len()).sum();
                assert_eq!(report.tables.rows, rows as u64, "seed {seed}");
                Some(runs)
            });
            match runs.unwrap() {
                Some(runs) => undone += runs,
                None => cut += 1,
            }
        }
    }
    println!("{undone} runs undone, {cut} cut, {reused} pages reused, {backs} back");
    assert!(undone > seeds && cut > 0 && reused > 0 && backs > 0);
}

/// Works until the machine dies or there is nothing left to do.
#[allow(clippy::too_many_lines)] // one scenario, step by step
async fn review_work(
    e: &SimEnv,
    db: &Db,
    state: &RefCell<(Model, Option<Model>)>,
    counts: &Cell<(u64, u64)>,
) -> Result<(), TableError> {
    let mark = db.create_table(schema(1, 0)).await?;
    let other = db.create_table(schema(1, 0)).await?;
    let first = mark.insert(&row(0, 1, 1)).await?;
    let first = mark.confirm(first).await?;
    let mut model = Model::new();
    model.entry(1).or_default().rows.insert(1, row(0, 1, 1));
    model.entry(2).or_default();
    state.borrow_mut().0 = model.clone();
    // It pins the log, and its undo comes besides.
    let mut open = db.begin(RC);
    other.insert_in(&mut open, &row(7, 1, 7)).await?;
    let mut tables = std::collections::BTreeMap::new();
    let mut commits = 0;
    let pick = |n: usize| usize::try_from(e.next_u64()).unwrap() % n;
    loop {
        let before = (model.clone(), tables.clone());
        let mut t = db.begin(RC);
        let mut points = Vec::new();
        for _ in 0..5 + pick(60) {
            let ids: Vec<u32> = model.keys().copied().filter(|&id| id > 2).collect();
            let what = pick(100);
            if ids.is_empty() || what < 4 && ids.len() < 5 {
                let table = db.create_table_in(&mut t, schema(1, 0)).await?;
                model.insert(table.id().get(), ReviewTable::default());
                tables.insert(table.id().get(), table);
                continue;
            }
            let id = ids[pick(ids.len())];
            let table: T = Clone::clone(&tables[&id]);
            let now = model.get_mut(&id).unwrap();
            let rows: Vec<u64> = now.rows.keys().copied().collect();
            match what {
                4..=6 => {
                    db.drop_table_in(&mut t, &table).await?;
                    model.remove(&id);
                }
                7..=12 if now.indexes.len() < 3 => {
                    let column = pick(2);
                    let new = db.create_index_in(&mut t, &table, review_index(column));
                    now.indexes.insert(new.await?.get(), column);
                }
                13..=16 if !now.indexes.is_empty() => {
                    let at = pick(now.indexes.len());
                    let index = *now.indexes.keys().nth(at).unwrap();
                    db.drop_index_in(&mut t, &table, index.into()).await?;
                    now.indexes.remove(&index);
                }
                17..=24 => points.push((t.savepoint()?, model.clone(), tables.clone())),
                25..=32 if !points.is_empty() => {
                    points.truncate(1 + pick(points.len()));
                    let (point, old, handles) = points.last().unwrap().clone();
                    t.rollback_to(point).await?;
                    (model, tables) = (old, handles);
                    counts.set((counts.get().0 + 1, counts.get().1));
                }
                33..=34 => {
                    db.checkpoint().await?;
                }
                35 => {
                    other.insert_in(&mut open, &row(8, 1, 8)).await?;
                }
                36..=60 if !rows.is_empty() => {
                    let old = rows[pick(rows.len())];
                    let new = row(i32::try_from(pick(9)).unwrap(), 1, pick(1500));
                    let s = t.statement()?;
                    let values = all(new.clone());
                    let done = table.update_in(&mut t, &s, RowId::new(old), &values);
                    let crate::table::within::Outcome::Done(moved) = done.await? else {
                        panic!("the row is there");
                    };
                    now.rows.remove(&old);
                    now.rows.insert(moved.get(), new);
                }
                61..=70 if !rows.is_empty() => {
                    let old = rows[pick(rows.len())];
                    let s = t.statement()?;
                    table.delete_in(&mut t, &s, RowId::new(old)).await?;
                    now.rows.remove(&old);
                }
                _ => {
                    for _ in 0..=pick(12) {
                        let new = row(i32::try_from(pick(9)).unwrap(), 1, pick(700));
                        let id = table.insert_in(&mut t, &new).await?;
                        now.rows.insert(id.get(), new);
                    }
                }
            }
        }
        if pick(3) > 0 {
            commits += 1;
            let s = t.statement()?;
            let new = [(0, Datum::Int4(commits))];
            mark.update_in(&mut t, &s, first, &new).await?;
            drop(s);
            model
                .get_mut(&1)
                .unwrap()
                .rows
                .insert(1, row(commits, 1, 1));
            state.borrow_mut().1 = Some(model.clone());
            let end = t.commit().await?.end;
            let durable = db.store().wal().wait_durable(end).await;
            durable.map_err(PoolError::Log)?;
            *state.borrow_mut() = (model.clone(), None);
        } else {
            t.rollback().await?;
            (model, tables) = before;
        }
        // What nobody sees any more is given back sometimes, before the next
        // tables come.
        if pick(2) == 0 {
            let free = db.space().await?.free;
            db.quiet().await;
            if free > db.space().await?.free || free > 0 {
                counts.set((counts.get().0, counts.get().1 + 1));
            }
        }
        for (&id, table) in &model {
            // Also while it runs, on the pages that are in memory.
            if pick(4) == 0 {
                let mut t = db.begin(RC);
                let s = t.statement()?;
                let handle = tables.get(&id).cloned();
                let Some(handle) = handle else { continue };
                let (mut n, mut from) = (0, Some(FIRST_ROW));
                while let Some(first) = from {
                    let part = handle.scan_in(&s, first).await?;
                    for (id, found) in &part.rows {
                        assert_eq!(table.rows.get(&id.get()), Some(found));
                        n += 1;
                    }
                    from = part.next;
                }
                assert_eq!(n, table.rows.len());
            }
        }
    }
}

#[test]
fn review_savepoint_budget() {
    run(|e| async move {
        const LIMIT: usize = 16 << 20;
        let mut c = config();
        c.versions = 128 << 10;
        let budget = MemoryBudget::root("review", Limit::Bytes(LIMIT));
        c.budget = budget.clone();
        create(e.clone(), c.geometry, &budget).await.unwrap();
        let db = Database::open(e, c).await.unwrap();
        let mut t = db.begin(RC);
        let before = budget.used();
        let first = t.savepoint().unwrap();
        for _ in 1..1 << 21 {
            if t.savepoint().is_err() {
                break;
            }
        }
        let count = t.core.savepoints.borrow().last().map_or(0, |p| p.depth);
        let bytes = |t: &Transaction<SimEnv>| t.core.savepoints.borrow().capacity() * POINT;
        let peak = bytes(&t);
        if !t.has_failed() {
            t.release(first).unwrap();
            assert!(t.core.savepoints.borrow().is_empty());
        }
        println!(
            "count={count} peak={peak} retained={} budget={before}->{} versions={}",
            bytes(&t),
            budget.used(),
            db.version_counts().used
        );
        assert_eq!(count, 1 << 21);
        assert!(peak <= 4 * POINT, "{peak}");
        t.rollback().await.unwrap();
        db.close().await.unwrap();
    });
}

#[test]
fn review_million() {
    run(|e| async move {
        let mut c = config();
        c.versions = 768 << 20;
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        let db = Database::open(e, c).await.unwrap();
        let table = db.create_table(schema(1, 0)).await.unwrap();
        let mut t = db.begin(RC);
        // Debug builds are slow.
        let rows = if cfg!(debug_assertions) {
            50_000
        } else {
            1_000_000
        };
        insert(&mut t, &table, rows, 50).await;
        let bytes = reserved(&t);
        println!(
            "runs={} reserved={bytes} charged={}",
            runs(&t).len(),
            t.core.charged.get()
        );
        assert!(bytes < 300 * u64::from(rows.unsigned_abs()), "{bytes}");
        t.commit().await.unwrap();
        db.quiet().await;
        db.close().await.unwrap();
    });
}

/// Short lists of locks do not outlast their commit.
#[test]
fn a_burst_of_locks_leaves_nothing() {
    run(|e| async move {
        let mut c = config();
        c.versions = 1 << 20;
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        let db = Database::open(e.clone(), c).await.unwrap();
        let table = db.create_table(schema(0, 0)).await.unwrap();
        let id = *table.insert(&row(1, 0, 0)).await.unwrap().peek();
        db.quiet().await;
        for _ in 0..4097 {
            let mut t = db.begin(RC);
            let s = t.statement().unwrap();
            table.lock_in(&mut t, &s, id).await.unwrap();
            t.commit().await.unwrap();
            assert!(!db.transactions().has_locks());
            assert_eq!(db.version_counts().used, 0);
        }
        // Longer ones wait for the task, and go too.
        for i in 0..600 {
            let _ = table.insert(&row(i + 2, 0, 0)).await.unwrap();
        }
        db.quiet().await;
        let mut t = db.begin(RC);
        let s = t.statement().unwrap();
        for id in 1..=600 {
            table.lock_in(&mut t, &s, RowId::new(id)).await.unwrap();
        }
        drop(s);
        t.commit().await.unwrap();
        assert!(db.transactions().has_locks() && db.version_counts().used > 0);
        db.quiet().await;
        assert_eq!(db.version_counts().used, 0);
        assert!(db.transactions().0.locks.borrow().capacity() <= 4);
        db.close().await.unwrap();
    });
}

/// Everything that many short transactions leave is charged.
#[test]
fn short_transactions_that_have_ended_are_charged() {
    run(|e| async move {
        let mut c = config();
        c.versions = 16 << 20;
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        let db = Database::open(e, c).await.unwrap();
        let table = db.create_table(schema(0, 0)).await.unwrap();
        db.quiet().await;
        // It needs all that follows.
        let mut old = db.begin(RR);
        let statement = old.statement().unwrap();
        for i in 0..4097 {
            let _ = table.insert(&row(i, 0, 0)).await.unwrap();
        }
        let there = {
            let ended = db.transactions().0.ended.borrow();
            assert_eq!(ended.len(), 4097);
            let lists: usize = ended.iter().map(|l| l.items.as_slice().len() * ITEM).sum();
            let entry = size_of::<versions::Change>() + size_of::<Writer>() + 16;
            lists + ended.capacity() * size_of::<Ended>() + ended.len() * (entry + TXN_SIZE)
        };
        let charge = db.version_counts().used;
        assert!(there <= charge && charge < 4 * there, "{there} {charge}");
        // The slack of the entries is for what is half empty.
        let entries = 4097 * versions::LOCK_CHARGE;
        let queue = db.transactions().0.ended.borrow().capacity() * size_of::<Ended>();
        assert!(charge - entries >= queue + 4097 * TXN_SIZE);
        drop(statement);
        old.rollback().await.unwrap();
        db.quiet().await;
        assert_eq!(db.version_counts().used, 0);
        assert!(db.transactions().0.ended.borrow().capacity() <= 4);
        db.close().await.unwrap();
    });
}

fn hot(idle: usize) {
    run(move |e| async move {
        let db = start(&e).await;
        let table = db.create_table(schema(0, 0)).await.unwrap();
        let others: Vec<_> = (0..idle).map(|_| db.begin(RC)).collect();
        let wal = db.store().wal();
        let start = wal.insert_position().get();
        let mut last = Lsn::ZERO;
        for i in 0..10_000 {
            let id = *table.insert(&[Datum::Int4(i)]).await.unwrap().peek();
            let value = Datum::Int4(i + 1);
            let update = table.update(id, &[(0, value.clone())]).await.unwrap();
            assert_eq!(*update.peek(), Some(id));
            let read = table.get(id).await.unwrap();
            assert_eq!(read.peek().as_deref(), Some([value].as_slice()));
            last = read.lsn();
        }
        wal.wait_durable(last).await.unwrap();
        println!("idle={idle} log={}", wal.insert_position().get() - start);
        drop(others);
        db.close().await.unwrap();
    });
}

#[test]
fn review_hot_one() {
    hot(0);
}

#[test]
fn review_hot_many() {
    hot(4096);
}

/// An old handle goes to the state that it was made for, or nowhere.
#[test]
fn old_savepoints_do_not_name_other_states() {
    run(|e| async move {
        let db = start(&e).await;
        let table = db.create_table(schema(0, 0)).await.unwrap();
        let below = |n: usize| usize::try_from(e.below(n as u64)).unwrap();
        let (mut old, mut refused, mut fitted) = (Vec::new(), 0, 0);
        let mut t = db.begin(Level::ReadCommitted);
        // The savepoints that there are, and the last item at each.
        let mut stack: Vec<(Savepoint, usize)> = Vec::new();
        for n in 0..3000 {
            match below(6) {
                0 | 1 => {
                    let savepoint = t.savepoint().unwrap();
                    stack.push((savepoint, t.length()));
                    old.push((savepoint, t.core.serial_at(t.length())));
                }
                2 => {
                    let _ = table.insert_in(&mut t, &[Datum::Int4(n)]).await.unwrap();
                }
                3 if !stack.is_empty() => {
                    let at = below(stack.len());
                    t.release(stack[at].0).unwrap();
                    stack.truncate(at);
                }
                4 if !stack.is_empty() => {
                    let at = below(stack.len());
                    t.rollback_to(stack[at].0).await.unwrap();
                    stack.truncate(at + 1);
                    assert_eq!(t.length(), stack[at].1);
                }
                5 if !old.is_empty() => {
                    let (savepoint, last) = old[old.len() - 1 - below(old.len().min(4))];
                    let at = usize::try_from(savepoint.depth).unwrap() - 1;
                    let there = stack.get(at).map(|&(_, n)| t.core.serial_at(n));
                    let found = t.find(savepoint);
                    assert_eq!(found.is_some(), there == Some(last));
                    if let Some(found) = found {
                        fitted += 1;
                        let length = t.core.savepoints.borrow()[found].length;
                        assert_eq!(length, stack[at].1);
                    } else {
                        refused += 1;
                    }
                }
                _ => {}
            }
            let points = t.core.savepoints.borrow();
            assert_eq!(points.last().map_or(0, |p| p.depth), stack.len() as u64);
            assert!(points.len() <= t.length() + 1);
        }
        assert!(refused > 50 && fitted > 50, "{refused} {fitted}");
        // A statement that is still held keeps no savepoints, and neither
        // does a client whose transaction is gone.
        let _ = table.insert_in(&mut t, &row(0, 0, 0)).await.unwrap();
        let _point = t.savepoint().unwrap();
        let _statement = t.statement().unwrap();
        let core = Rc::clone(&t.core);
        t.commit().await.unwrap();
        assert_eq!(core.savepoints.borrow().capacity(), 0);
        let mut t = db.begin(RC);
        let _ = table.insert_in(&mut t, &row(0, 0, 0)).await.unwrap();
        let _point = t.savepoint().unwrap();
        t.evictor()();
        db.quiet().await;
        assert_eq!(t.core.savepoints.borrow().capacity(), 0);
    });
}

/// The memory for the undo of many transactions is there before the pool takes
/// the rest, or the opening is refused.
#[test]
fn an_opening_with_many_unfinished_transactions_keeps_to_its_budget() {
    // Debug builds are slow.
    const OPEN: i32 = if cfg!(debug_assertions) { 2000 } else { 10_000 };
    let env = SimEnv::new(1, SimConfig::default());
    let e = env.clone();
    env.block_on(async move {
        let mut c = config();
        c.versions = 32 << 20;
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        let db = Database::open(e.clone(), c).await.unwrap();
        let table = db.create_table(schema(0, 0)).await.unwrap();
        let mut open = Vec::new();
        for i in 0..OPEN {
            let mut t = db.begin(RC);
            let _ = table.insert_in(&mut t, &row(i, 0, 0)).await.unwrap();
            open.push(t);
        }
        let wal = db.store().wal();
        wal.wait_durable(wal.last_group_end()).await.unwrap();
        std::mem::forget((open, table, db));
    })
    .unwrap();
    env.crash();
    let e = env.clone();
    env.block_on(async move {
        let (mut refused, mut limit) = (0, 3 << 20);
        let db = loop {
            let mut c = config();
            c.versions = crate::database::MIN_VERSIONS;
            c.max_frames = 1 << 20;
            c.budget = MemoryBudget::root("small", Limit::Bytes(limit));
            let budget = c.budget.clone();
            match Database::open(e.clone(), c).await {
                Ok(db) => break db,
                Err(error) => {
                    assert_eq!(error.sqlstate(), SqlState::OUT_OF_MEMORY, "{error}");
                    assert_eq!(budget.used(), 0);
                }
            }
            refused += 1;
            limit += 512 << 10;
        };
        assert!((1..60).contains(&refused), "{refused}");
        assert!(db.store().undone_runs() > 0);
        let table = db.table(1.into(), &schema(0, 0), &[]).await.unwrap();
        assert_eq!(table.scan(FIRST_ROW).await.unwrap().peek().rows.len(), 0);
        db.close().await.unwrap();
    })
    .unwrap();
}

/// A client that gives up a rollback to a savepoint and asks again leaves
/// nothing behind, however often.
#[test]
fn b2_cancelled_savepoint_retries() {
    use std::sync::Arc;
    use std::task::{Wake, Waker};

    struct Client;
    // Each is another one, unlike `Waker::noop`.
    #[allow(clippy::manual_noop_waker)]
    impl Wake for Client {
        fn wake(self: Arc<Self>) {}
    }

    run(|e| async move {
        let mut c = config();
        c.versions = crate::database::MIN_VERSIONS;
        c.budget = MemoryBudget::root("retry", Limit::Bytes(16 << 20));
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        let db = Database::open(e, c).await.unwrap();
        let table = db.create_table(schema(0, 0)).await.unwrap();
        db.quiet().await;
        let mut t = db.begin(RC);
        let p = t.savepoint().unwrap();
        table.insert_in(&mut t, &[Datum::Int4(1)]).await.unwrap();
        let permits = db.store().pool().permit(MAX_PINS).await.unwrap();
        let waiting = &db.transactions().0.waiting;
        let initial = waiting.borrow().len();
        for n in 0..16384 {
            if n == 8192 {
                t.evictor()();
            }
            let waker = Waker::from(Arc::new(Client));
            let mut cx = Context::from_waker(&waker);
            {
                let mut retry = std::pin::pin!(t.rollback_to(p));
                assert!(retry.as_mut().poll(&mut cx).is_pending(), "retry {n}");
            }
            if n % 256 == 0 {
                yield_now().await;
            }
        }
        let extra = waiting.borrow().len() - initial;
        drop(permits);
        assert!(matches!(
            t.rollback_to(p).await,
            Err(TransactionError::Evicted)
        ));
        db.close().await.unwrap();
        assert!(
            extra <= 1,
            "{extra} stale registrations for one transaction"
        );
    });
}

/// A queue that has become shorter gives back what nobody pays for.
#[test]
fn b2_partly_drained_queue() {
    run(|e| async move {
        let db = start(&e).await;
        let table = db.create_table(schema(0, 0)).await.unwrap();
        db.quiet().await;
        let mut first = db.begin(RR);
        let _first = first.statement().unwrap();
        for i in 0..3072 {
            let _ = table.insert(&[Datum::Int4(i)]).await.unwrap();
        }
        let mut second = db.begin(RR);
        let _second = second.statement().unwrap();
        for i in 3072..4096 {
            let _ = table.insert(&[Datum::Int4(i)]).await.unwrap();
        }
        first.rollback().await.unwrap();
        db.quiet().await;
        let (len, cap) = {
            let q = db.transactions().0.ended.borrow();
            (q.len(), q.capacity())
        };
        assert_eq!(len, 1024);
        let charged = db.version_counts().used - len * versions::LOCK_CHARGE;
        let needed = cap * size_of::<Ended>() + len * TXN_SIZE;
        second.rollback().await.unwrap();
        db.quiet().await;
        assert_eq!(db.version_counts().used, 0);
        db.close().await.unwrap();
        assert!(
            charged >= needed,
            "base short by {} bytes",
            needed - charged
        );
    });
}

/// Follow-up review AF (Q4, Q6): honest logs of transactions that go back to
/// savepoints, are cut by checkpoints and undone by openings that die at any
/// I/O. The count of changes (P2-A13) must refuse none of them, and exactly
/// what was acknowledged is there.
#[test]
#[allow(clippy::too_many_lines, clippy::type_complexity)]
fn review_af_honest_logs_are_not_refused() {
    let (mut cut, mut undone) = (0, 0);
    for seed in 0..60 {
        let env = SimEnv::new(seed, SimConfig::default());
        let e = env.clone();
        let wanted = env
            .block_on(async move {
                let db = start(&e).await;
                let table = db.create_table(schema(1, 0)).await.unwrap();
                let below = |n: u64| usize::try_from(e.below(n)).unwrap();
                let mut kept = Vec::new();
                let mut open: Vec<(Transaction<SimEnv>, Vec<(Savepoint, usize)>, Vec<RowId>)> =
                    (0..3).map(|_| (db.begin(RC), vec![], vec![])).collect();
                for n in 0..220 {
                    let at = below(3);
                    let (t, points, rows) = &mut open[at];
                    match below(12) {
                        0..=3 => {
                            let new = row(n, 1, 10 + 100 * below(8));
                            rows.push(table.insert_in(t, &new).await.unwrap());
                        }
                        4 if !rows.is_empty() => {
                            let s = t.statement().unwrap();
                            let id = rows[below(rows.len() as u64)];
                            table.lock_in(t, &s, id).await.unwrap();
                        }
                        5 | 6 => points.push((t.savepoint().unwrap(), rows.len())),
                        7 | 8 if !points.is_empty() => {
                            let to = below(points.len() as u64);
                            t.rollback_to(points[to].0).await.unwrap();
                            rows.truncate(points[to].1);
                            points.truncate(to + 1);
                        }
                        9 if !points.is_empty() => {
                            let to = below(points.len() as u64);
                            t.release(points[to].0).unwrap();
                            points.truncate(to);
                        }
                        10 if below(3) == 0 => db.checkpoint().await.unwrap(),
                        11 if below(4) == 0 => {
                            let new = (db.begin(RC), vec![], vec![]);
                            let (t, _, rows) = std::mem::replace(&mut open[at], new);
                            if below(2) == 0 {
                                t.commit().await.unwrap();
                                kept.extend(rows);
                            } else {
                                t.rollback().await.unwrap();
                            }
                        }
                        _ => {}
                    }
                    db.check_versions().unwrap();
                }
                let wal = db.store().wal().clone();
                wal.wait_durable(wal.last_group_end()).await.unwrap();
                std::mem::forget((open, table, db));
                kept.sort_unstable();
                kept
            })
            .unwrap();
        for opening in 0.. {
            env.crash();
            let e = env.clone();
            let crash =
                (opening < 8).then(|| e.sim_disk().io_count() + 8 + (seed + 7 * opening) % 40);
            e.sim_disk().set_faults(DiskFaults {
                crash_after_io: crash,
                ..DiskFaults::default()
            });
            let found = env.block_on(async move {
                let db = match Database::open(e.clone(), config()).await {
                    Ok(db) => db,
                    Err(error) => {
                        assert!(crash.is_some(), "seed {seed}: {error}");
                        let state = error.sqlstate();
                        assert_ne!(state, SqlState::DATA_CORRUPTED, "seed {seed}: {error}");
                        return None;
                    }
                };
                e.sim_disk().set_faults(DiskFaults::default());
                let runs = db.store().undone_runs();
                let table = db.table(1.into(), &schema(1, 0), &[]).await.unwrap();
                let (mut ids, mut from) = (Vec::new(), Some(FIRST_ROW));
                while let Some(first) = from {
                    let part = table.scan(first).await.unwrap();
                    ids.extend(part.peek().rows.iter().map(|(id, _)| *id));
                    from = part.peek().next;
                }
                db.close().await.unwrap();
                Some((runs, ids))
            });
            match found.unwrap() {
                Some((runs, ids)) => {
                    undone += runs;
                    assert_eq!(ids, wanted, "seed {seed}");
                    break;
                }
                None => cut += 1,
            }
        }
    }
    println!("{cut} openings died, {undone} runs undone by those that did not");
    assert!(cut > 60 && undone > 60, "{cut} {undone}");
}

/// Follow-up review AF (Q3, Q4): a commit with nothing but locks takes them
/// out of the chains in its own step, up to 256. The chains have older
/// versions that a snapshot needs, each row is asked for twice, and a
/// change was undone. Somebody waits for a row.
#[test]
fn review_af_commits_of_locks_around_the_portion() {
    for locks in [1, PORTION - 1, PORTION, PORTION + 1] {
        run(move |e| async move {
            let db = start(&e).await;
            let table = db.create_table(schema(0, 0)).await.unwrap();
            let mut t = db.begin(RC);
            for n in 0..300 {
                let _ = table.insert_in(&mut t, &row(n, 0, 0)).await.unwrap();
            }
            t.commit().await.unwrap();
            let mut old = db.begin(RR);
            let before = old.statement().unwrap();
            for id in 1..=300 {
                let _ = table
                    .update(id.into(), &[(0, Datum::Int4(-1))])
                    .await
                    .unwrap();
            }
            let mut t = db.begin(RC);
            for _ in 0..2 {
                let s = t.statement().unwrap();
                for id in 1..=locks as u64 {
                    table.lock_in(&mut t, &s, id.into()).await.unwrap();
                }
            }
            let point = t.savepoint().unwrap();
            let s = t.statement().unwrap();
            let two = [(0, Datum::Int4(2))];
            table.update_in(&mut t, &s, 1.into(), &two).await.unwrap();
            drop(s);
            t.rollback_to(point).await.unwrap();
            let items = t.length();
            assert_eq!(items, locks);
            db.check_versions().unwrap();
            let mut other = db.begin(RC);
            let s = other.statement().unwrap();
            {
                let mut wait = std::pin::pin!(table.update_in(&mut other, &s, 1.into(), &two));
                let mut cx = Context::from_waker(Waker::noop());
                for _ in 0..20 {
                    assert!(wait.as_mut().poll(&mut cx).is_pending());
                    e.sleep(Duration::from_micros(100)).await;
                }
                t.commit().await.unwrap();
                assert_eq!(db.transactions().has_locks(), items > PORTION);
                db.check_versions().unwrap();
                wait.await.unwrap();
            }
            drop(s);
            db.check_versions().unwrap();
            for id in 1..=300 {
                let seen = table.get_in(&before, id.into()).await.unwrap();
                assert_eq!(seen, Some(row(i32::try_from(id).unwrap() - 1, 0, 0)));
            }
            other.commit().await.unwrap();
            drop(before);
            old.rollback().await.unwrap();
            db.quiet().await;
            db.check_versions().unwrap();
            assert_eq!(db.version_counts().used, 0);
            println!("{locks} rows, {items} items");
            db.close().await.unwrap();
        });
    }
}
