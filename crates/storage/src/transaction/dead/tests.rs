// SPDX-License-Identifier: AGPL-3.0-only

//! Directed tests. The scenarios `table` and `catalog` of `testing/sim` drop
//! trees while others use them, with crashes.

use std::future::Future;
use std::pin::Pin as Pinned;
use std::task::{Context, Waker};

use columnite_base::id::{IndexId, Lsn, PageId, RowId, Slot};
use columnite_base::memory::{Limit, MemoryBudget};
use columnite_buffer::page::{PAGE_SIZE, PageCodec};
use columnite_hot::page::Column;
use columnite_sys::Disk;
use columnite_sys::buf::AlignedBuf;
use columnite_sys::io::{read_all, write_all};
use columnite_sys::rng::Rng;
use columnite_sys::sim::{DiskFaults, SimConfig, SimEnv};
use columnite_types::{DataType, Datum};
use columnite_wal::segment::Geometry;

use super::*;
use crate::create::create;
use crate::database::{Database, MIN_LOG_BUFFER, SpaceCounts};
use crate::manifests::PAGE_FILE;
use crate::store::{Checkpoints, Config};
use crate::table::{FIRST_ROW, IndexSchema, MAX_PINS, Schema};
use crate::transaction::Level;
use crate::verify::{Report, verify};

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

fn on(column: usize) -> IndexSchema {
    IndexSchema {
        columns: vec![(column, false)],
        unique: false,
    }
}

/// A number and a text, with an index on each.
fn schema() -> Schema {
    let column = |id, data_type| Column {
        id,
        data_type,
        nullable: false,
    };
    Schema {
        version: 1,
        columns: vec![column(1, DataType::Int4), column(2, DataType::Text)],
        indexes: vec![on(0), on(1)],
    }
}

async fn start(e: &SimEnv) -> Db {
    let c = config();
    create(e.clone(), c.geometry, &c.budget).await.unwrap();
    Database::open(e.clone(), c).await.unwrap()
}

/// Closes the database and checks the file.
async fn close(e: &SimEnv, db: Db) -> Report {
    // What is changed after the checkpoint need not be in the file.
    db.quiet().await;
    db.checkpoint().await.unwrap();
    let id = db.store().log().cluster_id;
    db.close().await.unwrap();
    verify(e, id, Lsn::new(u64::MAX)).await.unwrap()
}

fn run<F: Future<Output = ()> + 'static>(f: impl FnOnce(SimEnv) -> F) {
    let env = SimEnv::new(1, SimConfig::default());
    env.block_on(f(env.clone())).unwrap();
}

/// Keys that are long, so that the trees of the texts have three levels.
async fn fill(db: &Db, table: &T, rows: i32) {
    let mut t = db.begin(RC);
    for n in 0..rows {
        let text = format!("{n:05}{}", "x".repeat(1900));
        let row = [Datum::Int4(n), Datum::Text(text.into())];
        table.insert_in(&mut t, &row).await.unwrap();
    }
    t.commit().await.unwrap();
}

async fn space(db: &Db) -> SpaceCounts {
    db.space().await.unwrap()
}

/// The next page ID and the next slot.
async fn counters(db: &Db) -> (u64, u64) {
    let permit = db.store().pool().permit(1).await.unwrap();
    permit.counters().await.unwrap()
}

/// Whether a call still waits after some time.
async fn waits<F: Future>(e: &SimEnv, mut call: Pinned<&mut F>) -> bool {
    for _ in 0..50 {
        let mut context = Context::from_waker(Waker::noop());
        if call.as_mut().poll(&mut context).is_ready() {
            return false;
        }
        e.sleep(Duration::from_micros(200)).await;
    }
    true
}

/// A table that comes and goes again and again needs no more room after the
/// first time, and all of its pages are free in the end.
#[test]
fn pages_are_used_again() {
    run(|e| async move {
        let db = start(&e).await;
        let mut after = None;
        for round in 0..6 {
            let table = db.create_table(schema()).await.unwrap();
            fill(&db, &table, 400).await;
            let used = space(&db).await;
            assert!(used.pages - used.free > 50, "{used:?}");
            match round % 3 {
                0 => db.drop_table(&table).await.unwrap(),
                1 => {
                    db.drop_index(&table, table.nth(1)).await.unwrap();
                    db.drop_table(&table).await.unwrap();
                }
                _ => {
                    // Both in one transaction.
                    let mut t = db.begin(RC);
                    db.drop_index_in(&mut t, &table, table.nth(0))
                        .await
                        .unwrap();
                    db.drop_table_in(&mut t, &table).await.unwrap();
                    t.commit().await.unwrap();
                }
            }
            db.quiet().await;
            let now = space(&db).await;
            assert_eq!(now.free, now.pages - 1, "all but the system root");
            assert_eq!((now.dead_trees, now.damaged_trees), (0, 0));
            let next = counters(&db).await;
            assert_eq!(*after.get_or_insert(next), next, "{round}");
        }
        assert_eq!(db.tables().await.unwrap(), []);
        let report = close(&e, db).await;
        assert_eq!((report.tables.pages, report.tables.dropped), (1, 0));
    });
}

/// What a rollback leaves goes as well: a table with its indexes, an index,
/// and one whose filling was given up.
#[test]
fn creations_that_are_undone() {
    run(|e| async move {
        let db = start(&e).await;
        let table = db.create_table(schema()).await.unwrap();
        fill(&db, &table, 100).await;
        let before = space(&db).await;
        let mut t = db.begin(RC);
        let new = db.create_table_in(&mut t, schema()).await.unwrap();
        let row = [Datum::Int4(1), Datum::Text("1".into())];
        new.insert_in(&mut t, &row).await.unwrap();
        db.create_index_in(&mut t, &new, on(0)).await.unwrap();
        db.create_index_in(&mut t, &table, on(1)).await.unwrap();
        t.rollback().await.unwrap();
        db.quiet().await;
        let used = |space: SpaceCounts| space.pages - space.free;
        assert_eq!(used(space(&db).await), used(before));
        // Its future is dropped at one wait after the other.
        for polls in 0..60 {
            let mut t = db.begin(RC);
            {
                let mut call = pin!(db.create_index_in(&mut t, &table, on(1)));
                for _ in 0..polls {
                    let mut context = Context::from_waker(Waker::noop());
                    if call.as_mut().poll(&mut context).is_ready() {
                        break;
                    }
                    e.sleep(Duration::from_micros(20)).await;
                }
            }
            let _ = t.rollback().await;
            db.quiet().await;
            assert_eq!(used(space(&db).await), used(before), "{polls}");
        }
        assert_eq!(table.current_indexes().len(), 2);
        let report = close(&e, db).await;
        assert_eq!(report.tables.dropped_indexes, 0);
    });
}

/// Whoever may still use a tree keeps it: a snapshot that sees it, and a
/// permit from before the end. Later permits do not.
#[test]
fn uses_under_way_are_waited_for() {
    run(|e| async move {
        let db = start(&e).await;
        let table = db.create_table(schema()).await.unwrap();
        fill(&db, &table, 200).await;
        let mut old = db.begin(RR);
        let statement = old.statement().unwrap();
        let index = table.nth(1);
        db.drop_index(&table, index).await.unwrap();
        e.sleep(Duration::from_millis(5)).await;
        assert_eq!(space(&db).await.dead_trees, 0);
        let found = table.scan_index_in(&statement, index, &[], None).await;
        assert!(!found.unwrap().rows.is_empty());
        // It is in the tree when the snapshot goes.
        let permit = db.store().pool().permit(1).await.unwrap();
        let tree = table.tree(&permit, index).unwrap();
        drop(statement);
        old.commit().await.unwrap();
        e.sleep(Duration::from_millis(5)).await;
        assert_eq!(space(&db).await.dead_trees, 1);
        assert!(tree.scan(&permit, &[]).await.unwrap().entries.len() > 1);
        assert_eq!(
            table.tree(&permit, index).err(),
            Some(TableError::NoIndex(index))
        );
        let lookup = table.index_entries(index, &[]).await.err();
        assert_eq!(lookup, Some(TableError::NoIndex(index)));
        // The table is never without a reader.
        let mut later = db.store().pool().permit(1).await.unwrap();
        drop(permit);
        for _ in 0..200 {
            let next = db.store().pool().permit(1).await.unwrap();
            later = next;
            e.sleep(Duration::from_micros(100)).await;
        }
        assert_eq!(space(&db).await.dead_trees, 0);
        drop(later);
        // A handle of a dropped table finds nothing, by any way.
        db.drop_table(&table).await.unwrap();
        db.quiet().await;
        let mut t = db.begin(RC);
        let statement = t.statement().unwrap();
        let gone = TableError::NoTable(table.id());
        let scan = table.scan_in(&statement, FIRST_ROW).await;
        assert_eq!(scan.err().as_ref(), Some(&gone));
        let get = table.get_in(&statement, FIRST_ROW).await;
        assert_eq!(get.err().as_ref(), Some(&gone));
        let row = [Datum::Int4(1), Datum::Text("1".into())];
        assert_eq!(table.insert_in(&mut t, &row).await.err(), Some(gone));
        drop(statement);
        t.commit().await.unwrap();
        close(&e, db).await;
    });
}

/// A crash after any group leaves a tree that the check accepts, and the next
/// opening goes on.
#[test]
fn a_crash_between_two_groups() {
    let mut partly = 0;
    for step in 0..25u64 {
        let env = SimEnv::new(step, SimConfig::default());
        let e = env.clone();
        let done = env.block_on(async move {
            let db = start(&e).await;
            let table = db.create_table(schema()).await.unwrap();
            fill(&db, &table, 300).await;
            let kept = db.create_table(schema()).await.unwrap();
            fill(&db, &kept, 20).await;
            // Until then nothing goes.
            let permit = db.store().pool().permit(1).await.unwrap();
            db.drop_index(&kept, kept.nth(1)).await.unwrap();
            db.drop_table(&table).await.unwrap();
            drop(permit);
            // The log up to here is durable after the crash, and little more.
            for _ in 0..step {
                yield_now().await;
            }
            let wal = db.store().wal();
            let end = wal.insert_position();
            wal.wait_durable(end).await.unwrap();
        });
        done.unwrap();
        env.crash();
        let e = env.clone();
        let some = env.block_on(async move {
            // First without the task, to see what is left.
            let off = Config {
                free_trees: false,
                ..config()
            };
            let db = Database::open(e.clone(), off).await.unwrap();
            db.quiet().await;
            let left = space(&db).await;
            let report = close(&e, db).await;
            assert_eq!(report.tables.rows, 20);
            let db = Database::open(e.clone(), config()).await.unwrap();
            assert!(space(&db).await.dead_trees <= left.dead_trees);
            db.quiet().await;
            let now = space(&db).await;
            assert_eq!((now.dead_trees, now.damaged_trees), (0, 0));
            let report = close(&e, db).await;
            let tables = report.tables;
            assert_eq!((tables.tables, tables.dropped), (1, 0));
            assert_eq!((tables.indexes, tables.dropped_indexes), (1, 0));
            (left.dead_trees, left.free)
        });
        let some = some.unwrap();
        partly += u32::from(some.0 > 0 && some.1 > 0);
    }
    assert!(partly > 5, "{partly}");
}

/// Changes a page in the page file, behind the back of the database.
async fn damage(e: &SimEnv, page: PageId, how: impl Fn(Slot, &mut [u8])) {
    let file = e.disk().open(PAGE_FILE).await.unwrap();
    for slot in 1..e.disk().len(file).await.unwrap() / PAGE_SIZE as u64 {
        let (mut io, mut bytes) = (AlignedBuf::zeroed(PAGE_SIZE), Vec::new());
        let at = slot * PAGE_SIZE as u64;
        let read = read_all(e.disk(), file, at, PAGE_SIZE, &mut io, &mut bytes);
        read.await.unwrap();
        if bytes[16..24] == page.get().to_le_bytes() {
            how(Slot::new(slot).unwrap(), &mut bytes);
            let buf = AlignedBuf::from_slice(&bytes);
            let written = write_all(e.disk(), &|| Ok(file), &|e| e, at, buf).await;
            written.0.unwrap();
            e.disk().close(file).await.unwrap();
            return;
        }
    }
    panic!("{page:?} is not in the file");
}

/// A damaged index stays with the rows of its table; the other trees go, and
/// the next opening finds the same.
#[test]
fn a_damaged_tree_is_left_alone() {
    leaves_alone(|_, _, page| page.fill(7));
}

/// The same for a tree that is not damaged, but that this release cannot
/// read.
#[test]
fn an_unreadable_tree_is_left_alone() {
    leaves_alone(|id, slot, page| {
        // The format of the page type.
        page[6] += 1;
        PageCodec::new(id).seal(slot, page);
    });
}

fn leaves_alone(how: impl Fn([u8; 16], Slot, &mut [u8]) + 'static) {
    run(|e| async move {
        let db = start(&e).await;
        let mut tables = Vec::new();
        for _ in 0..3 {
            let table = db.create_table(schema()).await.unwrap();
            fill(&db, &table, 60).await;
            tables.push(table);
        }
        let mut roots = db.tables().await.unwrap();
        let bad = roots.remove(0).indexes[0];
        drop(tables);
        db.close().await.unwrap();
        let off = Config {
            free_trees: false,
            ..config()
        };
        let db = Database::open(e.clone(), off).await.unwrap();
        for roots in db.tables().await.unwrap() {
            let ids = roots.index_ids();
            let table = db.table(roots.table, &schema(), &ids).await.unwrap();
            db.drop_table(&table).await.unwrap();
        }
        let id = db.store().log().cluster_id;
        db.close().await.unwrap();
        damage(&e, bad.root, |slot, page| how(id, slot, page)).await;
        let mut free = None;
        for _ in 0..2 {
            let db = Database::open(e.clone(), config()).await.unwrap();
            db.quiet().await;
            let now = space(&db).await;
            // The index, and the table that cannot go without it.
            assert_eq!((now.dead_trees, now.damaged_trees), (0, 2));
            assert_eq!(*free.get_or_insert(now.free), now.free);
            let system = {
                let permit = db.store().pool().permit(1).await.unwrap();
                let root = permit.page(SYSTEM_ROOT).await.unwrap();
                root.read(System::read).unwrap().unwrap()
            };
            assert_eq!(system.tables.len(), 1);
            assert_eq!(system.tables[0].index_ids(), [bad.id]);
            db.close().await.unwrap();
        }
    });
}

/// The system root is full: a creation waits for trees that go now, but
/// neither for those that a snapshot holds nor for long for a client.
#[test]
fn a_creation_waits_for_room() {
    run(|e| async move {
        let db = start(&e).await;
        let wide = Schema {
            indexes: vec![on(0); 16],
            ..schema()
        };
        let mut tables = Vec::new();
        let full = loop {
            match db.create_table(wide.clone()).await {
                Ok(table) => tables.push(table),
                Err(e) => break e,
            }
        };
        assert_eq!(full, TableError::TooManyTables);
        // At once, without waiting for the task.
        for _ in 0..5 {
            db.drop_table(&tables.pop().unwrap()).await.unwrap();
            tables.push(db.create_table(wide.clone()).await.unwrap());
        }
        // A snapshot holds it.
        let mut old = db.begin(RR);
        drop(old.statement().unwrap());
        db.drop_table(&tables.pop().unwrap()).await.unwrap();
        let begin = e.now();
        assert_eq!(db.create_table(wide.clone()).await.err(), Some(full));
        assert!(e.now() - begin < Duration::from_millis(500));
        // A permit that nobody polls.
        let permit = db.store().pool().permit(1).await.unwrap();
        old.commit().await.unwrap();
        let begin = e.now();
        let refused = db.create_table(wide.clone()).await.err();
        assert_eq!(refused, Some(TableError::TooManyTables));
        let waited = e.now() - begin;
        assert!((RETRY..2 * RETRY).contains(&waited), "{waited:?}");
        {
            let mut call = pin!(db.create_table(wide.clone()));
            assert!(waits(&e, call.as_mut()).await);
            // Others can use its memory.
            assert_eq!(db.transactions().0.room.granted.get(), 0);
            drop(permit);
            tables.push(call.await.unwrap());
        }
        // An index as well.
        let small = db.create_table(schema()).await;
        if let Ok(small) = small {
            tables.push(small);
        }
        let last = tables[0].clone();
        while db.create_index(&last, on(0)).await.is_ok() {}
        let id = last.nth(0);
        db.drop_index(&last, id).await.unwrap();
        db.create_index(&last, on(0)).await.unwrap();
        db.quiet().await;
        drop((tables, last));
        close(&e, db).await;
    });
}

/// Without room for the log it tries again, and nobody waits for it for long.
#[test]
fn a_full_disk_only_delays() {
    run(|e| async move {
        let db = start(&e).await;
        let table = db.create_table(schema()).await.unwrap();
        fill(&db, &table, 400).await;
        let permit = db.store().pool().permit(1).await.unwrap();
        db.drop_table(&table).await.unwrap();
        e.sleep(Duration::from_millis(5)).await;
        assert_eq!(space(&db).await.dead_trees, 1);
        // What is left of the log's room is taken.
        e.sim_disk().set_faults(DiskFaults {
            capacity: Some(e.sim_disk().used()),
            ..DiskFaults::default()
        });
        let wal = db.store().wal().clone();
        let mut held = Vec::new();
        // Space for undo takes none in the buffer, which would only wait.
        let undo = wal.undo_space(None);
        for bytes in [1 << 16, 1 << 12, 1 << 8] {
            while let Ok(credit) = undo.credit(64, bytes).await {
                held.push(credit);
            }
        }
        // It leaves some to others.
        for bytes in [1 << 14, 1 << 10, 1 << 6] {
            while let Ok(credit) = wal.credit(bytes).await {
                held.push(credit);
            }
        }
        drop(permit);
        // A new tree is refused at once after an attempt that has failed, and
        // waits for a second at most for one that waits for the log.
        for (pause, most) in [(RETRY / 2, Duration::ZERO), (3 * RETRY, RETRY)] {
            e.sleep(pause).await;
            assert_eq!(space(&db).await.dead_trees, 1);
            let mut t = db.begin(RC);
            let call = t.call().unwrap();
            let begin = e.now();
            let removed = db.transactions().removed_trees();
            let waited = db.transactions().wait_for_room(&call, removed).await;
            assert_eq!(waited, Ok(false));
            assert!(e.now() - begin <= most + Duration::from_millis(1));
            call.done();
            t.rollback().await.unwrap();
        }
        drop(held);
        e.sim_disk().set_faults(DiskFaults::default());
        db.quiet().await;
        let now = space(&db).await;
        assert_eq!((now.dead_trees, now.damaged_trees), (0, 0));
        assert_eq!(now.free, now.pages - 1);
        close(&e, db).await;
    });
}

/// A queue of old index entries that is closed gives its room back.
#[test]
fn a_closed_queue_takes_no_room() {
    let all = Rc::new(crate::stale::Queues::default());
    let mut stale = crate::stale::Stale::new(Rc::clone(&all));
    let key = |n: u8| (IndexId::new(1), vec![n; 200]);
    for n in 0..100 {
        stale.add(u64::from(n).into(), vec![key(n)]);
    }
    assert!(!stale.takes() && !all.takes());
    stale.close();
    assert!(stale.takes() && all.takes() && stale.is_empty());
    stale.add(1.into(), vec![key(1)]);
    stale.put_back(1.into(), key(1));
    assert_eq!(stale.take(), None);
    drop(stale);
    assert!(all.takes());
}

/// Readers without a snapshot go through an index while it is dropped and its
/// pages are used again. There are few frames, so they wait at every node.
/// They may find that it is gone, but never a page of somebody else.
#[test]
fn readers_never_meet_the_pages_of_others() {
    run(|e| async move {
        let c = Config {
            max_frames: MAX_PINS,
            ..config()
        };
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        let db = Rc::new(Database::open(e.clone(), c).await.unwrap());
        let table = db.create_table(schema()).await.unwrap();
        fill(&db, &table, 300).await;
        let (mut gone, mut read) = (0, 0);
        for _ in 0..12 {
            let index = table.current_indexes().last().unwrap().0;
            let mut readers = Vec::new();
            for reader in 0..4 {
                let (table, e) = (table.clone(), e.clone());
                readers.push(e.clone().spawn(async move {
                    let mut leaves = 0;
                    loop {
                        let key = format!("{:05}", e.below(300));
                        let mut from = vec![1];
                        from.extend(key.as_bytes());
                        match table.index_entries(index, &from).await {
                            Ok(_) => leaves += 1,
                            Err(error) => {
                                assert_eq!(error, TableError::NoIndex(index), "{reader}");
                                return leaves;
                            }
                        }
                    }
                }));
            }
            e.sleep(Duration::from_millis(e.below(5))).await;
            db.drop_index(&table, index).await.unwrap();
            // It takes what is free.
            db.create_index(&table, on(1)).await.unwrap();
            for reader in readers {
                gone += 1;
                read += reader.await;
            }
        }
        assert!(gone == 48 && read > 100, "{gone} {read}");
        db.quiet().await;
        drop(table);
        close(&e, Rc::into_inner(db).unwrap()).await;
    });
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

/// A transaction is rolled back at any wait of an insert into its own table,
/// which needs new pages and splits, while others take what becomes free.
#[test]
fn a_change_goes_on_in_a_table_that_is_undone() {
    run(|e| async move {
        let c = Config {
            max_frames: MAX_PINS,
            ..config()
        };
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        let db = Rc::new(Database::open(e.clone(), c).await.unwrap());
        let kept = db.create_table(schema()).await.unwrap();
        for polls in 0..60 {
            let mut t = db.begin(RC);
            let own = db.create_table_in(&mut t, schema()).await.unwrap();
            let row = |n: i32| {
                let text = format!("{n:05}{}", "x".repeat(1900));
                [Datum::Int4(n), Datum::Text(text.into())]
            };
            // The next one finds full pages now and then.
            for n in 0..polls % 9 {
                own.insert_in(&mut t, &row(n)).await.unwrap();
            }
            db.checkpoint().await.unwrap();
            let evict = t.evictor();
            let (others, all) = (kept.clone(), Rc::clone(&db));
            let writer = e.spawn(async move { fill(&all, &others, 4).await });
            let ends = Rc::new(Cell::new(false));
            let hogs = e.spawn(hog(e.clone(), Rc::clone(&db), Rc::clone(&ends)));
            let error = {
                // Until it is rolled back.
                let mut call = pin!(async {
                    for n in 100.. {
                        own.insert_in(&mut t, &row(n)).await?;
                    }
                    Ok::<_, TableError>(())
                });
                for _ in 0..polls {
                    let mut context = Context::from_waker(Waker::noop());
                    assert!(call.as_mut().poll(&mut context).is_pending());
                    e.sleep(Duration::from_micros(30)).await;
                }
                evict();
                call.await.err()
            };
            assert_eq!(error, Some(TransactionError::Evicted.into()));
            let _ = t.rollback().await;
            writer.await;
            ends.set(true);
            hogs.await;
            db.quiet().await;
            let now = space(&db).await;
            assert_eq!((now.dead_trees, now.damaged_trees), (0, 0));
        }
        drop(kept);
        let report = close(&e, Rc::into_inner(db).unwrap()).await;
        assert_eq!((report.tables.tables, report.tables.rows), (1, 240));
    });
}

/// The file does not grow, however often a table comes and goes.
#[test]
fn five_thousand_tables() {
    run(|e| async move {
        let db = start(&e).await;
        let mut after = None;
        for round in 0..5000 {
            let table = db.create_table(schema()).await.unwrap();
            let row = [Datum::Int4(round), Datum::Text("a".into())];
            let _ = table.insert(&row).await.unwrap();
            db.drop_table(&table).await.unwrap();
            db.quiet().await;
            if round >= 2 {
                let next = counters(&db).await;
                assert_eq!(*after.get_or_insert(next), next, "{round}");
            }
        }
        close(&e, db).await;
    });
}

/// Review 2A, lens A2: an intact page of the list of free pages that names a
/// page in use, as a lost write of the space page or of a list page leaves
/// it (`storage` seed 5111) or somebody has made it. That must not stop the
/// server; since P2-A14 the next creation does without the list.
#[test]
fn review_a_free_page_that_is_a_root() {
    run(|e| async move {
        let db = start(&e).await;
        let table = db.create_table(schema()).await.unwrap();
        fill(&db, &table, 20).await;
        let other = db.create_table(schema()).await.unwrap();
        fill(&db, &other, 60).await;
        db.drop_table(&other).await.unwrap();
        db.quiet().await;
        let root = db.tables().await.unwrap()[0].rows;
        let list = {
            let permit = db.store().pool().permit(2).await.unwrap();
            permit.free_pages().await.unwrap()[0]
        };
        let id = db.store().log().cluster_id;
        drop((table, other));
        db.close().await.unwrap();
        damage(&e, list, |slot, page| {
            // The last one goes first.
            let count = usize::from(u16::from_le_bytes([page[28], page[29]]));
            let at = 48 + 8 * (count - 1);
            assert_ne!(page[at..at + 8], [0; 8]);
            page[at..at + 8].copy_from_slice(&root.get().to_le_bytes());
            PageCodec::new(id).seal(slot, page);
        })
        .await;
        let db = Database::open(e.clone(), config()).await.unwrap();
        let created = db.create_table(schema()).await;
        assert!(created.is_ok());
        let ids = db.tables().await.unwrap()[0].index_ids();
        let table = db.table(1.into(), &schema(), &ids).await.unwrap();
        let index = schema().indexes[0].clone();
        assert!(db.create_index(&table, index).await.is_ok());
        assert_eq!(space(&db).await.distrusted, 2);
        // All that was there can still be read.
        let row = table.get(RowId::new(20)).await.unwrap();
        assert!(row.peek().is_some());
    });
}

/// P2-A14: a table with indexes is dropped, and the database closes before the
/// pages are given back. The indexes have no mark of their own, but nobody
/// uses them after the opening.
#[test]
fn pages_of_a_table_dropped_before_the_opening_are_used_again() {
    run(|e| async move {
        let off = Config {
            free_trees: false,
            ..config()
        };
        create(e.clone(), off.geometry, &off.budget).await.unwrap();
        let db = Database::open(e.clone(), off).await.unwrap();
        let table = db.create_table(schema()).await.unwrap();
        fill(&db, &table, 60).await;
        db.drop_table(&table).await.unwrap();
        assert_eq!(db.check_owners().await, Ok(None));
        drop(table);
        db.close().await.unwrap();
        let db = Database::open(e.clone(), config()).await.unwrap();
        assert_eq!(db.check_owners().await, Ok(None));
        db.quiet().await;
        let before = space(&db).await;
        assert!(before.free > 10);
        let table = db.create_table(schema()).await.unwrap();
        fill(&db, &table, 60).await;
        let after = space(&db).await;
        assert_eq!((after.distrusted, after.pages), (0, before.pages));
        drop(table);
        close(&e, db).await;
    });
}

/// P2-A14: a transaction creates a table and fills an index on it when it is
/// rolled back for others, and its client does not go on. The index goes with
/// the table, though no version knows it yet.
#[test]
fn an_index_being_filled_goes_with_its_table() {
    run(|e| async move {
        let db = start(&e).await;
        let mut reached = 0;
        for polls in 0..40 {
            let mut t = db.begin(RC);
            let own = db.create_table_in(&mut t, schema()).await.unwrap();
            for n in 0..200 {
                let row = [Datum::Int4(n), Datum::Text(format!("{n}").into())];
                own.insert_in(&mut t, &row).await.unwrap();
            }
            let evict = t.evictor();
            let mut call = Box::pin(db.create_index_in(&mut t, &own, on(0)));
            let mut waits = true;
            for _ in 0..polls {
                let mut context = Context::from_waker(Waker::noop());
                waits &= call.as_mut().poll(&mut context).is_pending();
                if !waits {
                    break;
                }
                e.sleep(Duration::from_micros(30)).await;
            }
            if !waits {
                break;
            }
            evict();
            // Nobody asks for the call any more, but it is still there.
            e.sleep(Duration::from_secs(3)).await;
            assert_eq!(db.check_owners().await, Ok(None), "{polls}");
            let other = db.create_table(schema()).await.unwrap();
            fill(&db, &other, 30).await;
            assert_eq!(space(&db).await.distrusted, 0, "{polls}");
            drop(call);
            db.drop_table(&other).await.unwrap();
            db.quiet().await;
            assert_eq!(db.check_owners().await, Ok(None), "{polls}");
            reached += 1;
        }
        assert!(reached > 5, "{reached}");
        close(&e, db).await;
    });
}
