// SPDX-License-Identifier: AGPL-3.0-only

//! Directed tests. The scenario `table` of `testing/sim` covers concurrent
//! operations and crashes.

use std::collections::BTreeMap;
use std::future::Future;

use columnite_base::error::{SqlError, SqlState};
use columnite_base::id::RowId;
use columnite_base::memory::{Limit, MemoryBudget};
use columnite_btree::check::Stopped;
use columnite_btree::tree::{SPLIT_PINS, Tree};
use columnite_buffer::page::PAGE_SIZE;
use columnite_hot::page::{Column, numbered};
use columnite_sys::sim::{SimConfig, SimEnv};
use columnite_types::{DataType, Datum};
use columnite_wal::segment::Geometry;

use super::*;
use crate::check::{Summary, check};
use crate::create::create;
use crate::table::{FIRST_ROW, IndexSchema, Row};

fn config() -> Config {
    Config {
        geometry: Geometry::new(1 << 20).unwrap(),
        log_buffer: MIN_LOG_BUFFER,
        versions: MIN_VERSIONS,
        budget: MemoryBudget::root("test", Limit::Unlimited),
        max_frames: MAX_PINS,
        grow_by: 1 << 18,
        apply: |_, _| false,
        check: |_| None,
        undo: |_| None,
        checkpoints: crate::store::Checkpoints::DEFAULT,
        free_trees: true,
    }
}

fn run<F: Future<Output = ()> + 'static>(f: impl FnOnce(SimEnv) -> F) {
    let env = SimEnv::new(1, SimConfig::default());
    env.block_on(f(env.clone())).unwrap();
}

async fn start(e: &SimEnv) -> Database<SimEnv> {
    let c = config();
    create(e.clone(), c.geometry, &c.budget).await.unwrap();
    Database::open(e.clone(), c).await.unwrap()
}

const fn column(data_type: DataType, nullable: bool) -> Column {
    Column {
        id: 1,
        data_type,
        nullable,
    }
}

fn index(columns: &[(usize, bool)], unique: bool) -> IndexSchema {
    IndexSchema {
        columns: columns.to_vec(),
        unique,
    }
}

/// A number, a text and a float; the number is unique, and so are the float
/// with the text.
fn schema() -> Schema {
    Schema {
        version: 1,
        columns: numbered([
            column(DataType::Int4, false),
            column(DataType::Text, true),
            column(DataType::Float8, true),
        ]),
        indexes: vec![
            index(&[(0, false)], true),
            index(&[(2, true), (1, false)], true),
            index(&[(1, false)], false),
        ],
    }
}

fn row(n: i32, text: &str, float: Option<f64>) -> Row {
    let text = Datum::Text(text.to_owned().into());
    vec![
        Datum::Int4(n),
        text,
        float.map_or(Datum::Null, Datum::Float8),
    ]
}

async fn insert(table: &Table<SimEnv>, row: &[Datum<'_>]) -> Result<RowId, TableError> {
    let answer = table.insert(row).await?;
    table.confirm(answer).await
}

async fn update(
    table: &Table<SimEnv>,
    id: RowId,
    values: &[(usize, Datum<'_>)],
) -> Result<Option<RowId>, TableError> {
    let answer = table.update(id, values).await?;
    table.confirm(answer).await
}

async fn get(table: &Table<SimEnv>, id: RowId) -> Option<Row> {
    let answer = table.get(id).await.unwrap();
    table.confirm(answer).await.unwrap()
}

async fn rows(table: &Table<SimEnv>) -> Vec<(RowId, Row)> {
    let (mut found, mut from) = (Vec::new(), Some(RowId::ZERO));
    while let Some(id) = from {
        let answer = table.scan(id).await.unwrap();
        let page = table.confirm(answer).await.unwrap();
        found.extend(page.rows);
        from = page.next;
    }
    found
}

async fn checked(db: &Database<SimEnv>) -> Result<Summary, Stopped<PoolError>> {
    let permit = db.store().pool().permit(1).await.unwrap();
    let mut seen = std::collections::BTreeSet::new();
    let read = async |id| {
        permit.page(id).await?.read(|page| {
            let mut bytes = Vec::new();
            page.copy_to(0..PAGE_SIZE, &mut bytes);
            bytes
        })
    };
    check(read, |id| assert!(seen.insert(id), "{id} is used twice")).await
}

#[test]
fn rows_come_and_go() {
    run(|e| async move {
        let db = start(&e).await;
        let table = db.create_table(schema()).await.unwrap();
        assert_eq!(rows(&table).await, []);
        assert_eq!(get(&table, FIRST_ROW).await, None);
        let (one, two) = (row(1, "one", Some(0.5)), row(2, "two", None));
        assert_eq!(insert(&table, &one).await, Ok(RowId::new(1)));
        assert_eq!(insert(&table, &two).await, Ok(RowId::new(2)));
        // Nulls are never equal.
        assert_eq!(insert(&table, &row(3, "two", None)).await, Ok(3.into()));

        let refused = insert(&table, &row(2, "x", Some(7.0))).await;
        assert_eq!(refused, Err(TableError::Unique { index: 1.into() }));
        let refused = update(
            &table,
            2.into(),
            &[(1, one[1].clone()), (2, one[2].clone())],
        )
        .await;
        assert_eq!(refused, Err(TableError::Unique { index: 2.into() }));
        let refused = refused.unwrap_err();
        assert_eq!(refused.sqlstate(), SqlState::UNIQUE_VIOLATION);

        // The same key again is no conflict with oneself, also if the value
        // is another one.
        let zero = [(2, Datum::Float8(0.0))];
        assert_eq!(update(&table, 1.into(), &zero).await, Ok(Some(1.into())));
        let minus = [(2, Datum::Float8(-0.0))];
        assert_eq!(update(&table, 1.into(), &minus).await, Ok(Some(1.into())));
        assert_eq!(get(&table, 1.into()).await, Some(row(1, "one", Some(-0.0))));
        let nothing = update(&table, 9.into(), &zero).await;
        assert_eq!(nothing, Ok(None));

        for (id, there) in [(2, true), (2, false), (9, false)] {
            let answer = table.delete(id.into()).await.unwrap();
            assert_eq!(*answer.peek(), there);
            assert!(answer.lsn() > Lsn::ZERO);
        }
        assert_eq!(update(&table, 2.into(), &zero).await, Ok(None));
        // Its key is free again, its ID is not.
        assert_eq!(insert(&table, &two).await, Ok(RowId::new(4)));
        let found: Vec<u64> = rows(&table).await.iter().map(|(id, _)| id.get()).collect();
        assert_eq!(found, [1, 3, 4]);
        // Those of the deleted row are gone, and that of the first row's old
        // number.
        db.quiet().await;
        let first = table.index_entries(table.nth(0), &[]).await.unwrap();
        assert_eq!(first.peek().entries.len(), 3);
        let summary = checked(&db).await.unwrap();
        assert_eq!((summary.tables, summary.indexes, summary.rows), (1, 3, 3));
        assert_eq!(summary.stale, 0);
        // The root, four trees and a page of rows.
        assert_eq!(summary.pages, 6);
        db.close().await.unwrap();
        assert_eq!(
            table.get(1.into()).await.unwrap_err().sqlstate(),
            SqlState::ADMIN_SHUTDOWN
        );
    });
}

/// A key is refused only when the row that has it cannot be lost any more.
#[test]
fn refusals_are_certain() {
    run(|e| async move {
        let db = start(&e).await;
        let table = db.create_table(schema()).await.unwrap();
        let first = table.insert(&row(1, "", None)).await.unwrap();
        assert!(db.store().wal().durable() < first.lsn());
        let refused = table.insert(&row(1, "", None)).await;
        assert_eq!(refused, Err(TableError::Unique { index: 1.into() }));
        assert!(db.store().wal().durable() >= first.lsn());
        db.close().await.unwrap();
    });
}

/// Rows that grow move to another page, and are found after an opening.
#[test]
fn rows_that_move() {
    run(|e| async move {
        let db = start(&e).await;
        let table = db.create_table(schema()).await.unwrap();
        for n in 0..200 {
            insert(&table, &row(n, "", None)).await.unwrap();
        }
        let long = "x".repeat(2000);
        let mut moved = 0;
        for n in 1..=200 {
            let values = [(1, Datum::Text(long.as_str().into()))];
            let id = update(&table, n.into(), &values).await.unwrap().unwrap();
            assert_eq!(get(&table, id).await.unwrap()[1], values[0].1);
            if id != n.into() {
                moved += 1;
                assert_eq!(get(&table, n.into()).await, None);
            }
        }
        assert!(moved > 150, "{moved}");
        let before = rows(&table).await;
        assert_eq!(before.len(), 200);
        assert_eq!(checked(&db).await.unwrap().rows, 200);
        db.checkpoint().await.unwrap();
        db.close().await.unwrap();

        let db = Database::open(e.clone(), config()).await.unwrap();
        let id = db.tables().await.unwrap()[0].table;
        let table = db.reopen(id, &schema()).await.unwrap();
        assert_eq!(rows(&table).await, before);
        let next = insert(&table, &row(999, "", None)).await.unwrap();
        assert!(next > before[199].0);
        db.close().await.unwrap();
    });
}

/// A crash can leave the last page empty. If its layout has no room for the
/// next row, it gets another one, and no page is lost.
#[test]
fn an_empty_page_gets_another_layout() {
    run(|e| async move {
        let db = start(&e).await;
        let schema = Schema {
            version: 1,
            columns: numbered([column(DataType::Text, true); 7]),
            indexes: vec![],
        };
        let table = db.create_table(schema).await.unwrap();
        let permit = db.store().pool().permit(MAX_PINS).await.unwrap();
        drop(table.add_page(&permit, 0, 0).await.unwrap());
        drop(permit);
        let long = vec![Datum::Text("x".repeat(2048).into()); 7];
        assert_eq!(insert(&table, &long).await, Ok(FIRST_ROW));
        assert_eq!(get(&table, FIRST_ROW).await, Some(long));
        db.checkpoint().await.unwrap();
        let id = db.store().log().cluster_id;
        let end = db.store().wal().insert_position();
        db.close().await.unwrap();
        let report = crate::verify::verify(&e, id, end).await.unwrap();
        assert_eq!(report.tables.pages, 3);
    });
}

/// Rows of very different lengths do not waste pages.
#[test]
fn pages_are_filled() {
    run(|e| async move {
        let db = start(&e).await;
        let table = db
            .create_table(Schema {
                indexes: vec![],
                ..schema()
            })
            .await
            .unwrap();
        for n in 0..4000 {
            let text = "y".repeat(if n % 2 == 0 { 0 } else { 100 });
            insert(&table, &row(n, &text, None)).await.unwrap();
        }
        let pages = checked(&db).await.unwrap().pages - 2;
        // 50 bytes of text and 17 of arrays per row.
        assert!(pages < 24, "{pages}");
        db.close().await.unwrap();
    });
}

#[test]
fn what_is_refused() {
    run(|e| async move {
        let c = config();
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        for wrong in [
            Config {
                log_buffer: MIN_LOG_BUFFER - 1,
                ..c.clone()
            },
            Config {
                max_frames: MAX_PINS - 1,
                ..c.clone()
            },
            Config {
                versions: MIN_VERSIONS - 1,
                ..c.clone()
            },
        ] {
            let error = Database::open(e.clone(), wrong).await.err().unwrap();
            assert_eq!(error, TableError::Limits);
            assert!(error.hint().is_some());
        }
        let db = Database::open(e.clone(), c).await.unwrap();
        let none = db.reopen(1.into(), &schema()).await.err();
        assert_eq!(none, Some(TableError::NoTable(1.into())));
        let wrong = [
            Schema {
                columns: vec![],
                indexes: vec![],
                version: 1,
            },
            Schema {
                indexes: vec![index(&[(3, false)], true)],
                ..schema()
            },
            Schema {
                indexes: vec![index(&[], true)],
                ..schema()
            },
            Schema {
                indexes: vec![index(&[(0, false)], true); 17],
                ..schema()
            },
            // IDs of columns that no page takes.
            Schema {
                columns: vec![column(DataType::Int4, false); 3],
                ..schema()
            },
            Schema {
                columns: vec![Column {
                    id: 0,
                    ..column(DataType::Int4, false)
                }],
                indexes: vec![],
                version: 1,
            },
        ];
        for schema in wrong {
            assert_eq!(
                db.create_table(schema).await.err(),
                Some(TableError::Schema)
            );
        }
        let table = db.create_table(schema()).await.unwrap();
        let id = TableId::new(1);
        assert!(db.reopen(id, &schema()).await.is_ok());
        let other = Schema {
            version: 2,
            ..schema()
        };
        assert_eq!(db.reopen(id, &other).await.err(), Some(TableError::Schema));

        let long = "x".repeat(2049);
        let refused = [
            (row(1, &long, None), TableError::TooLong),
            // A key has 11 bytes more.
            (row(1, &long[..2030], None), TableError::TooLong),
            (row(1, "", None)[..2].to_vec(), TableError::Columns),
            (
                vec![Datum::Null, Datum::Null, Datum::Null],
                TableError::Null { column: 0 },
            ),
            (
                vec![Datum::Int8(1), Datum::Null, Datum::Null],
                TableError::Columns,
            ),
        ];
        for (row, error) in refused {
            assert_eq!(insert(&table, &row).await, Err(error));
        }
        insert(&table, &row(1, "", None)).await.unwrap();
        let no_column = update(&table, 1.into(), &[(3, Datum::Null)]).await;
        assert_eq!(no_column, Err(TableError::Columns));
        db.close().await.unwrap();

        // The pages have other columns, the system root other indexes.
        let db = Database::open(e.clone(), config()).await.unwrap();
        let mut other = schema();
        other.columns[0].nullable = true;
        assert_eq!(db.reopen(id, &other).await.err(), Some(TableError::Schema));
        other.indexes.pop();
        assert_eq!(db.reopen(id, &other).await.err(), Some(TableError::Schema));
        db.close().await.unwrap();
    });
}

/// A gap in the row IDs ends a scan with an error, not never.
#[test]
fn a_gap_in_the_row_ids() {
    run(|e| async move {
        let db = start(&e).await;
        let table = db.create_table(schema()).await.unwrap();
        for n in 0..400 {
            insert(&table, &row(n, "text", None)).await.unwrap();
        }
        let first = table.scan(FIRST_ROW).await.unwrap();
        let second = first.peek().next.unwrap();
        // The entry of the second page says that it begins one row later.
        let roots = db.tables().await.unwrap().remove(0);
        let pool = db.store().pool();
        let owner = Owner::table(roots.table).unwrap();
        let tree = Tree::new(pool.clone(), roots.rows, owner);
        let permit = pool.permit(SPLIT_PINS).await.unwrap();
        let key = second.get().to_be_bytes();
        let (found, _) = tree.get(&permit, &key).await.unwrap();
        assert!(tree.delete(&permit, &key).await.unwrap().0);
        let key = (second.get() + 1).to_be_bytes();
        tree.put(&permit, &key, &found.unwrap()).await.unwrap();
        drop(permit);
        let error = table.scan(second).await.unwrap_err();
        assert!(matches!(error, TableError::Damaged(_)), "{error}");
        db.close().await.unwrap();
    });
}

/// Damage that no checksum shows is found, with its page.
#[test]
fn contradictions_between_pages() {
    run(|e| async move {
        let db = start(&e).await;
        let table = db.create_table(schema()).await.unwrap();
        for n in 0..400 {
            insert(&table, &row(n, "text", None)).await.unwrap();
        }
        let permit = db.store().pool().permit(1).await.unwrap();
        let pages = std::cell::RefCell::new(BTreeMap::new());
        let read = async |id| {
            let pin = permit.page(id).await?;
            let bytes = pin.read(|page| {
                let mut bytes = Vec::new();
                page.copy_to(0..PAGE_SIZE, &mut bytes);
                bytes
            })?;
            pages.borrow_mut().insert(id, bytes.clone());
            Ok::<_, PoolError>(bytes)
        };
        check(read, |_| {}).await.unwrap();
        let pages = pages.into_inner();
        let roots = db.tables().await.unwrap().remove(0);
        let hot = |page: &&PageId| pages[*page][4] == 5;
        let rows: Vec<PageId> = pages.keys().filter(hot).copied().collect();
        assert!(rows.len() > 1);
        let last = rows[rows.len() - 1];

        // A page, a byte of it, its new value, what is said and about which.
        let tree = roots.rows;
        let count = pages[&last][28];
        for (page, at, value, problem, named) in [
            (
                SYSTEM_ROOT,
                28,
                2,
                "the system root is damaged",
                SYSTEM_ROOT,
            ),
            (tree, 24, 9, "it belongs to something else", tree),
            // The kind of the first target: the last byte is before the key.
            (
                tree,
                16_320 - 16,
                2,
                "an entry of the row ID tree is damaged",
                tree,
            ),
            (last, 4, 4, "not a page of rows", last),
            (last, 24, 9, "it belongs to something else", last),
            (last, 50, 1, "unused bytes are not zero", last),
            (last, 32, 1, "it has the wrong row IDs", last),
            // A row less: its text belongs to nobody then.
            (last, 28, count - 1, "the sizes do not add up", last),
        ] {
            let mut pages = pages.clone();
            let byte = &mut pages.get_mut(&page).unwrap()[at];
            assert_ne!(*byte, value, "{problem}");
            *byte = value;
            let read = async |id| Ok::<_, ()>(pages[&id].clone());
            let Err(Stopped::Fault(fault)) = check(read, |_| {}).await else {
                panic!("{problem}: not noticed");
            };
            assert_eq!((fault.problem, fault.page), (problem, named));
        }

        // An index without the entry of a row.
        let key = table
            .index_entries(table.nth(0), &[])
            .await
            .unwrap()
            .peek()
            .entries[7]
            .0
            .clone();
        drop(permit);
        let pool = db.store().pool();
        let (id, root) = (roots.indexes[0].id, roots.indexes[0].root);
        let tree = Tree::new(pool.clone(), root, Owner::index(id).unwrap());
        let permit = pool.permit(1).await.unwrap();
        assert!(tree.delete(&permit, &key).await.unwrap().0);
        drop(permit);
        let Err(Stopped::Fault(fault)) = checked(&db).await else {
            panic!("not noticed");
        };
        assert_eq!(fault.problem, "the index lacks the entry of a row");
        let permit = pool.permit(SPLIT_PINS).await.unwrap();
        tree.put(&permit, b"another12345678", &[]).await.unwrap();
        let Err(Stopped::Fault(fault)) = checked(&db).await else {
            panic!("not noticed");
        };
        assert_eq!(fault.problem, "an entry of the index belongs to no row");
        drop(permit);
        // A delete does not look at the indexes, so it does not mind.
        assert!(*table.delete(8.into()).await.unwrap().peek());
        assert!(get(&table, 8.into()).await.is_none());

        let read = async |_| Err::<Vec<u8>, _>(5);
        assert_eq!(check(read, |_| {}).await, Err(Stopped::Read(5)));
        let read = async |_| Ok::<_, ()>(vec![0; 7]);
        assert!(check(read, |_| {}).await.is_err());
        db.close().await.unwrap();
    });
}

#[test]
fn many_tables() {
    run(|e| async move {
        let db = start(&e).await;
        let wide = Schema {
            indexes: vec![index(&[(0, false)], true); 16],
            ..schema()
        };
        let mut created = 0;
        let error = loop {
            match db.create_table(wide.clone()).await {
                Ok(table) => {
                    created += 1;
                    insert(&table, &row(created, "", None)).await.unwrap();
                }
                Err(error) => break error,
            }
        };
        assert_eq!(error, TableError::TooManyTables);
        assert_eq!(created, 59);
        let summary = checked(&db).await.unwrap();
        assert_eq!(
            (summary.tables, summary.indexes, summary.rows),
            (59, 59 * 16, 59)
        );
        db.close().await.unwrap();
    });
}

#[test]
fn errors_speak_for_their_source() {
    use std::error::Error;
    let errors = [
        (TableError::from(PoolError::Full), "53100"),
        (TableError::Damaged(7.into()), "XX001"),
        (TableError::Limits, "F0000"),
        (TableError::Schema, "XX000"),
        (TableError::NoTable(7.into()), "42P01"),
        (TableError::TooManyTables, "54000"),
        (TableError::Columns, "XX000"),
        (TableError::Null { column: 7 }, "23502"),
        (TableError::TooLong, "54000"),
        (TableError::Unique { index: 8.into() }, "23505"),
        (TableError::Changed, "XX000"),
    ];
    for (error, state) in errors {
        assert_eq!(error.sqlstate().as_str(), state, "{error}");
        assert_eq!(
            error.source().is_some(),
            matches!(error, TableError::Store(_))
        );
        assert!(!error.to_string().is_empty());
        let _ = error.hint();
    }
}

/// Polls both futures until both are ready.
async fn both<A: Future, B: Future>(a: A, b: B) -> (A::Output, B::Output) {
    let (mut a, mut b) = (std::pin::pin!(a), std::pin::pin!(b));
    let (mut x, mut y) = (None, None);
    std::future::poll_fn(|cx| {
        if x.is_none()
            && let std::task::Poll::Ready(v) = a.as_mut().poll(cx)
        {
            x = Some(v);
        }
        if y.is_none()
            && let std::task::Poll::Ready(v) = b.as_mut().poll(cx)
        {
            y = Some(v);
        }
        if x.is_some() && y.is_some() {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    })
    .await;
    (x.unwrap(), y.unwrap())
}

/// Checkpoints are taken when the log has grown and then stays still, and
/// not again while it stays still; asked-for ones never collide, and a
/// dropped request harms nothing (P1-A26).
#[test]
fn checkpoints_by_themselves() {
    use std::time::Duration;
    run(|e| async move {
        let db = start(&e).await;
        let table = db.create_table(schema()).await.unwrap();
        let store = db.store();
        e.sleep(Duration::from_secs(12)).await;
        assert_eq!(store.automatic_checkpoints(), 1);
        e.sleep(Duration::from_secs(3600)).await;
        assert_eq!(store.automatic_checkpoints(), 1, "a still log needs none");
        insert(&table, &row(1, "a", None)).await.unwrap();
        e.sleep(Duration::from_secs(12)).await;
        assert_eq!(store.automatic_checkpoints(), 2);
        let (a, b) = both(store.checkpoint(), store.checkpoint()).await;
        assert_eq!((a, b), (Ok(()), Ok(())));
        {
            let mut dropped = std::pin::pin!(store.checkpoint());
            let once = std::future::poll_fn(|cx| {
                let _ = dropped.as_mut().poll(cx);
                std::task::Poll::Ready(())
            });
            once.await;
        }
        store.checkpoint().await.unwrap();
        assert_eq!(store.automatic_checkpoints(), 2);
        drop(table);
        db.close().await.unwrap();
    });
}

/// Closing takes a checkpoint if the log has grown since the last one, so
/// that the next opening needs nothing of it (P1-A15); `OFF` takes none.
#[test]
fn closing_takes_the_last_checkpoint() {
    for (checkpoints, taken) in [
        (crate::store::Checkpoints::DEFAULT, true),
        (crate::store::Checkpoints::OFF, false),
    ] {
        run(move |e| async move {
            let c = Config {
                checkpoints,
                free_trees: true,
                ..config()
            };
            create(e.clone(), c.geometry, &c.budget).await.unwrap();
            let db = Database::open(e.clone(), c.clone()).await.unwrap();
            let table = db.create_table(schema()).await.unwrap();
            insert(&table, &row(1, "a", None)).await.unwrap();
            let end = db.store().wal().insert_position();
            drop(table);
            db.close().await.unwrap();
            let manifests = crate::manifests::Manifests::open(e.clone(), c.geometry).await;
            let anchor = manifests.unwrap().anchor();
            assert_eq!(anchor.redo >= end, taken, "{anchor:?} {end:?}");
        });
    }
}

/// An index entry that a new row would add, there already: damage, and the
/// row is not added.
#[test]
fn an_entry_that_is_there_already() {
    run(|e| async move {
        let db = start(&e).await;
        let table = db.create_table(schema()).await.unwrap();
        insert(&table, &row(1, "a", None)).await.unwrap();
        let next = RowId::new(FIRST_ROW.get() + 1);
        let new = row(2, "b", None);
        let mut key = schema().key(2, &new).unwrap();
        columnite_types::key::encode_row_id(next, &mut key);
        let roots = db.tables().await.unwrap().remove(0);
        let (id, root) = (roots.indexes[2].id, roots.indexes[2].root);
        let pool = db.store().pool();
        let tree = Tree::new(pool.clone(), root, Owner::index(id).unwrap());
        let permit = pool.permit(SPLIT_PINS).await.unwrap();
        tree.put(&permit, &key, &[]).await.unwrap();
        drop(permit);
        let answer = table.insert(&new).await;
        assert!(matches!(answer, Err(TableError::Damaged(_))), "{answer:?}");
        assert!(get(&table, next).await.is_none());
        drop(table);
        db.close().await.unwrap();
    });
}

/// Modifies the first page in `pages/main.db` matching `filter` and reseals
/// its slot checksum.
async fn tamper_page_where(
    e: &SimEnv,
    cluster_id: [u8; 16],
    filter: impl Fn(&columnite_buffer::page::PageHeader, &[u8]) -> bool,
    edit: impl FnOnce(&mut [u8]),
) {
    use columnite_base::id::Slot;
    use columnite_buffer::page::{PageCodec, PageHeader, slot_offset};
    use columnite_sys::buf::AlignedBuf;
    use columnite_sys::{Disk, Env};

    let disk = e.disk();
    let file = disk.open("pages/main.db").await.unwrap();
    let codec = PageCodec::new(cluster_id);
    let mut found = false;
    for raw in 1..128_u64 {
        let slot = Slot::new(raw).unwrap();
        let (res, buf) = disk
            .read_at(file, slot_offset(slot), AlignedBuf::zeroed(PAGE_SIZE))
            .await;
        if res.unwrap_or(0) < PAGE_SIZE {
            break;
        }
        if let Ok(h) = PageHeader::read_from(&buf)
            && filter(&h, &buf)
        {
            let mut bytes = buf.to_vec();
            edit(&mut bytes);
            codec.seal(slot, &mut bytes);
            let (w, _) = disk
                .write_at(file, slot_offset(slot), AlignedBuf::from_slice(&bytes))
                .await;
            assert_eq!(w.unwrap(), PAGE_SIZE);
            found = true;
            break;
        }
    }
    assert!(found, "target page not found in pages/main.db");
    disk.fsync(file).await.unwrap();
    disk.close(file).await.unwrap();
}

/// A damaged `GARBAGE` header value on a sealed hot page must return
/// `TableError::Damaged`, not log `COMPACT` + `INSERT` and panic in
/// `Writer::change` (Questions 2 and 7).
#[test]
fn damaged_garbage_does_not_panic_after_logging() {
    run(|e| async move {
        let s = Schema {
            version: 1,
            columns: vec![column(DataType::Text, false)],
            indexes: vec![],
        };
        let db = start(&e).await;
        let table = db.create_table(s.clone()).await.unwrap();
        // First row is empty -> capacity ~439 slots, ~14,048 bytes of heap.
        insert(&table, &[Datum::Text("".into())]).await.unwrap();
        let chunk = "x".repeat(1950);
        for _ in 0..7 {
            insert(&table, &[Datum::Text(chunk.as_str().into())])
                .await
                .unwrap();
        }
        let cluster_id = db.store().log().cluster_id;
        drop(table);
        db.close().await.unwrap();

        // Inflate `GARBAGE` (offset 48..50) to 1,000 bytes (still <= END - heap,
        // so `HotPage::open` and `find_end` accept it).
        tamper_page_where(
            &e,
            cluster_id,
            |_, b| b[4] == 5,
            |bytes| bytes[48..50].copy_from_slice(&1000_u16.to_le_bytes()),
        )
        .await;

        let db = Database::open(e.clone(), config()).await.unwrap();
        // The pool refuses the page as it reads it (broad review B1), here
        // when the table is opened and its last page is read.
        let res = db.reopen(TableId::new(1), &s).await.err();
        let state = res.as_ref().map(SqlError::sqlstate);
        assert_eq!(state, Some(SqlState::DATA_CORRUPTED), "{res:?}");
        db.close().await.unwrap();
    });
}

/// An older hot page whose directory has fewer columns than `Schema` must
/// return `TableError::Damaged`, not panic out of bounds in `Table::update`
/// (Questions 2 and 7).
#[test]
fn damaged_older_page_schema_does_not_panic() {
    run(|e| async move {
        let db = start(&e).await;
        let table = db.create_table(schema()).await.unwrap();
        for n in 0..400 {
            insert(&table, &row(n, "text", None)).await.unwrap();
        }
        let cluster_id = db.store().log().cluster_id;
        drop(table);
        db.close().await.unwrap();

        // Replace the first hot page (`base == 1`, not `last`) with a valid
        // 1-column hot page of the same table ID, page ID and page LSN.
        tamper_page_where(
            &e,
            cluster_id,
            |_, b| b[4] == 5 && u64::from_le_bytes(b[32..40].try_into().unwrap()) == 1,
            |bytes| {
                let id = PageId::new(u64::from_le_bytes(bytes[16..24].try_into().unwrap()));
                let lsn = Lsn::new(u64::from_le_bytes(bytes[8..16].try_into().unwrap()));
                let owner = Owner::table(TableId::new(1)).unwrap();
                let one_col = [column(DataType::Int4, false)];
                let mut page = PageMut::empty(bytes, id).unwrap();
                assert!(hot::apply(
                    Change {
                        rm: hot::RM_HOT,
                        kind: hot::INIT,
                        body: &hot::init_body(owner, 1, FIRST_ROW, 4, &one_col),
                    },
                    &mut page,
                ));
                assert!(hot::apply(
                    Change {
                        rm: hot::RM_HOT,
                        kind: hot::INSERT,
                        body: &hot::insert_body(0, &[Datum::Int4(0)]),
                    },
                    &mut page,
                ));
                bytes[8..16].copy_from_slice(&lsn.get().to_le_bytes());
            },
        )
        .await;

        let db = Database::open(e.clone(), config()).await.unwrap();
        let table = db.reopen(TableId::new(1), &schema()).await.unwrap();
        let res = table.update(FIRST_ROW, &[(2, Datum::Float8(1.0))]).await;
        assert!(matches!(res, Err(TableError::Damaged(_))), "{res:?}");
        drop(table);
        db.close().await.unwrap();
    });
}

/// A hot page with `base = u64::MAX` and `count = 2` must be rejected as
/// `TableError::Damaged`, not panic on `base + slot` overflow in `Table::scan`
/// (Questions 5 and 7).
#[test]
fn damaged_base_overflow_does_not_panic() {
    run(|e| async move {
        let s = Schema {
            version: 1,
            columns: vec![column(DataType::Int4, false)],
            indexes: vec![],
        };
        let db = start(&e).await;
        let table = db.create_table(s.clone()).await.unwrap();
        insert(&table, &[Datum::Int4(1)]).await.unwrap();
        insert(&table, &[Datum::Int4(2)]).await.unwrap();

        let roots = db.tables().await.unwrap().remove(0);
        let pool = db.store().pool();
        let tree = Tree::new(pool.clone(), roots.rows, Owner::table(roots.table).unwrap());
        let permit = pool.permit(SPLIT_PINS).await.unwrap();
        let key1 = 1_u64.to_be_bytes();
        let (target, _) = tree.get(&permit, &key1).await.unwrap();
        assert!(tree.delete(&permit, &key1).await.unwrap().0);
        tree.put(&permit, &u64::MAX.to_be_bytes(), &target.unwrap())
            .await
            .unwrap();
        drop(permit);
        let cluster_id = db.store().log().cluster_id;
        drop(table);
        db.close().await.unwrap();

        tamper_page_where(
            &e,
            cluster_id,
            |_, b| b[4] == 5,
            |bytes| bytes[32..40].copy_from_slice(&u64::MAX.to_le_bytes()),
        )
        .await;

        let db = Database::open(e.clone(), config()).await.unwrap();
        // The page is refused when it is first read, here as the last page of
        // the table when it is opened.
        let res = db.reopen(TableId::new(1), &s).await.err();
        let state = res.as_ref().map(SqlError::sqlstate);
        assert_eq!(state, Some(SqlState::DATA_CORRUPTED), "{res:?}");
        db.close().await.unwrap();
    });
}

/// `Database::tables` must not expose a newly created table before its WAL
/// group is durable (Question 4).
#[test]
fn tables_does_not_expose_unconfirmed_table() {
    let env = SimEnv::new(9, SimConfig::default());
    let e = env.clone();
    let listed = env
        .block_on(async move {
            let c = Config {
                checkpoints: crate::store::Checkpoints::OFF,
                free_trees: true,
                ..config()
            };
            create(e.clone(), c.geometry, &c.budget).await.unwrap();
            let db = Database::open(e.clone(), c).await.unwrap();
            let mut creating = std::pin::pin!(db.create_table(schema()));
            std::future::poll_fn(|cx| {
                // First poll appends `system::ADD` to `SYSTEM_ROOT` and
                // suspends inside `wal.wait_durable`.
                assert!(creating.as_mut().poll(cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            db.tables().await.unwrap().len()
        })
        .unwrap();
    env.crash();
    let e = env.clone();
    let survived = env
        .block_on(async move {
            let db = Database::open(e, config()).await.unwrap();
            let count = db.tables().await.unwrap().len();
            db.close().await.unwrap();
            count
        })
        .unwrap();
    assert!(
        listed == 0 || survived == listed,
        "Database::tables() returned {listed} unconfirmed table(s), then crash left {survived}"
    );
}

/// Kills and crashes at every I/O across `add_page` and `commit`: any empty
/// hot page left behind is reused (even when the next row needs a different
/// layout), row IDs have no gaps, and `verify` finds no leaked page
/// (Questions 1, 2 and 5).
#[test]
fn kill_and_crash_after_add_page_reuses_empty_page_without_gaps() {
    use columnite_sys::sim::DiskFaults;

    let wide = Schema {
        version: 1,
        columns: numbered([column(DataType::Text, false); 7]),
        // Non-unique so `conflict` does not preload the index leaf; `commit`
        // then suspends on loading it right after `add_page`'s group finishes.
        indexes: vec![index(&[(0, false)], false)],
    };
    let mut reused_empty = 0;
    for use_kill in [false, true] {
        for cut in 1..=12_u64 {
            let env = SimEnv::new(100 + cut, SimConfig::default());
            {
                let (e, s) = (env.clone(), wide.clone());
                env.block_on(async move {
                    let db = start(&e).await;
                    let _ = db.create_table(s).await.unwrap();
                    db.close().await.unwrap();
                })
                .unwrap();
            }
            {
                let (e, s) = (env.clone(), wide.clone());
                let _ = env.block_on(async move {
                    let db = Database::open(e.clone(), config()).await.unwrap();
                    let t = db.reopen(TableId::new(1), &s).await.unwrap();
                    let base_io = e.sim_disk().io_count();
                    e.sim_disk().set_faults(DiskFaults {
                        crash_after_io: Some(base_io + cut),
                        torn_ppm: 500_000,
                        ..DiskFaults::default()
                    });
                    // A concurrent waiter on another operation triggers group
                    // commit while `t.insert` is suspended loading the index
                    // leaf between `add_page` and `commit`.
                    let wal = db.store().wal().clone();
                    let e2 = e.clone();
                    let _flusher = e.spawn(async move {
                        for _ in 0..8 {
                            let pos = wal.insert_position();
                            let _ = wal.wait_durable(pos).await;
                            e2.sleep(std::time::Duration::from_nanos(1)).await;
                        }
                    });
                    let small = vec![Datum::Text("a".into()); 7];
                    if let Ok(u) = t.insert(&small).await {
                        let _ = t.confirm(u).await;
                    }
                });
            }
            if use_kill {
                env.kill();
            } else {
                env.crash();
            }
            env.sim_disk().set_faults(DiskFaults::default());

            let (e, s) = (env.clone(), wide.clone());
            let empty_hit = env
                .block_on(async move {
                    let db = Database::open(e.clone(), config()).await.unwrap();
                    let table = db.reopen(TableId::new(1), &s).await.unwrap();
                    let before = rows(&table).await;
                    let summary_before = checked(&db).await.unwrap();
                    // 1 system root + 2 tree roots = 3 pages without hot pages;
                    // 4 pages with 0 rows means `add_page` survived alone.
                    let empty_page_present = before.is_empty() && summary_before.pages == 4;

                    let mut big = vec![Datum::Text("z".repeat(2048).into()); 7];
                    big[0] = Datum::Text("z".repeat(1900).into());
                    let id = insert(&table, &big).await.unwrap();
                    assert_eq!(id, RowId::new(before.len() as u64 + 1));

                    let after = rows(&table).await;
                    let ids: Vec<u64> = after.iter().map(|(r, _)| r.get()).collect();
                    let expected: Vec<u64> = (1..=after.len() as u64).collect();
                    assert_eq!(ids, expected, "gap in row IDs at cut={cut} kill={use_kill}");

                    db.checkpoint().await.unwrap();
                    let cluster_id = db.store().log().cluster_id;
                    let end = db.store().wal().insert_position();
                    drop(table);
                    db.close().await.unwrap();
                    let report = crate::verify::verify(&e, cluster_id, end).await.unwrap();
                    assert_eq!(report.tables.pages, 3 + after.len() as u64);
                    empty_page_present
                })
                .unwrap();
            reused_empty += usize::from(empty_hit);
        }
    }
    assert!(
        reused_empty > 0,
        "sweep never landed between add_page and commit"
    );
}

/// Two tasks concurrently insert the same unique key while a third deletes the
/// row holding it, with index leaf page misses in a minimum-sized pool
/// (`MAX_PINS` frames). At most one live row ever holds the key (Question 3).
#[test]
fn concurrent_unique_inserts_and_delete_under_eviction() {
    run(|e| async move {
        // 51 frames lets three 3-index writers (`3 * pins(3) = 51`) hold pool
        // permits concurrently while >120 database pages force real evictions.
        let c = Config {
            max_frames: 51,
            ..config()
        };
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        let db = Database::open(e.clone(), c).await.unwrap();
        let table = db.create_table(schema()).await.unwrap();
        let pad = "p".repeat(1400);
        let target = row(42, &format!("target{pad}"), Some(3.25));
        let mut holder = insert(&table, &target).await.unwrap();
        for n in 100..360 {
            insert(&table, &row(n, &format!("{n}{pad}"), Some(f64::from(n))))
                .await
                .unwrap();
        }
        db.checkpoint().await.unwrap();
        let (mut acked, mut refused) = (0_usize, 0_usize);

        for round in 0..15 {
            if round % 3 == 0 {
                // Also test two concurrent inserts after the holder was deleted
                // and its leaves evicted from the pool.
                let u = table.delete(holder).await.unwrap();
                assert!(table.confirm(u).await.unwrap());
            }
            // Sweep >51 clean background pages to evict `target`'s leaves.
            let _ = rows(&table).await;
            let mut cursor = Some(Vec::new());
            while let Some(from) = cursor.take() {
                let batch = table.index_entries(table.nth(1), &from).await.unwrap();
                cursor.clone_from(&batch.peek().next);
            }

            let (t1, r1) = (table.clone(), target.clone());
            let (t2, r2) = (table.clone(), target.clone());
            let t3 = table.clone();
            let c_del = (round % 3 != 0).then(|| {
                e.spawn(async move {
                    let u = t3.delete(holder).await.unwrap();
                    t3.confirm(u).await.unwrap()
                })
            });
            let a = e.spawn(async move { insert(&t1, &r1).await });
            let b = e.spawn(async move { insert(&t2, &r2).await });

            if let Some(c_del) = c_del {
                assert!(c_del.await);
            }
            let (ra, rb) = (a.await, b.await);
            for res in [ra, rb] {
                match res {
                    Ok(_) => acked += 1,
                    Err(TableError::Unique { .. }) => refused += 1,
                    Err(other) => panic!("unexpected error: {other}"),
                }
            }

            let live: Vec<(RowId, Row)> = rows(&table)
                .await
                .into_iter()
                .filter(|(_, r)| r[0] == Datum::Int4(42))
                .collect();
            assert!(
                live.len() <= 1,
                "duplicate unique key acknowledged: {}",
                live.len()
            );
            holder = match live.first() {
                Some((id, _)) => *id,
                None => insert(&table, &target).await.unwrap(),
            };
        }
        assert!(acked > 0 && refused > 0, "acked={acked} refused={refused}");
        checked(&db).await.unwrap();
        drop(table);
        db.close().await.unwrap();
    });
}

/// An update that grows a `Text` column to `MAX_VALUE` (2,048 bytes) in a full
/// page of a table with 16 indexes and 2,032-byte keys (`MAX_KEY` = 2,040 with
/// the row ID), touching 18 existing pages with full page images under
/// `MIN_LOG_BUFFER` (1 MiB) and `MAX_PINS` (43 frames) (Questions 8 and 9).
#[test]
fn largest_moving_update_with_16_indexes_at_min_limits() {
    run(|e| async move {
        let mut columns = vec![column(DataType::Text, false)];
        columns.extend((0..16).map(|_| column(DataType::Int2, false)));
        columns.push(column(DataType::Text, false));
        let columns = numbered(columns);
        let indexes = (0..16)
            .map(|i| index(&[(0, i % 2 == 0), (1 + i, false)], true))
            .collect();
        let max_schema = Schema {
            version: 1,
            columns,
            indexes,
        };
        let make_row = |ch: char, n: i16, extra: usize| {
            // 2,026 ASCII bytes -> 2,029 encoded bytes; Int2 -> 3 encoded bytes;
            // total key = 2,032 bytes (+ 8-byte RowId = 2,040 == MAX_KEY).
            let mut r = vec![Datum::Text(ch.to_string().repeat(2026).into())];
            r.extend((0..16).map(|i| Datum::Int2(n * 32 + i)));
            r.push(Datum::Text("g".repeat(extra).into()));
            r
        };
        for idx in 0..16 {
            assert_eq!(
                max_schema.key(idx, &make_row('a', 0, 0)).unwrap().len(),
                2032
            );
        }

        let db = start(&e).await;
        let table = db.create_table(max_schema.clone()).await.unwrap();
        // 7 rows fill Page 1; 5 `'y'` rows + 2 `'b'`/`'d'` rows fill Page 2
        // and open Page 3 while filling index 15's rightmost (`'m'..'y'`) leaf
        // to 6 entries + 1 low fence (14,316 bytes), so moving `FIRST_ROW` to
        // `'z'` splits index 15's leaf inside `write` with 17 pins held.
        for n in 0..7_i16 {
            let ch = char::from(b'a' + u8::try_from(n * 2).unwrap());
            insert(&table, &make_row(ch, n, 0)).await.unwrap();
        }
        for n in 7..12_i16 {
            insert(&table, &make_row('y', n, 0)).await.unwrap();
        }
        insert(&table, &make_row('b', 12, 0)).await.unwrap();
        insert(&table, &make_row('d', 13, 0)).await.unwrap();
        // Force every one of the 18 pages touched next to log a full page image.
        db.checkpoint().await.unwrap();

        let updates = [
            (0, Datum::Text("z".repeat(2026).into())),
            (17, Datum::Text("g".repeat(2048).into())),
        ];
        let moved_id = update(&table, FIRST_ROW, &updates).await.unwrap().unwrap();
        assert_ne!(moved_id, FIRST_ROW, "row did not move out of full page");
        assert_eq!(get(&table, FIRST_ROW).await, None);
        assert_eq!(get(&table, moved_id).await.unwrap()[17], updates[1].1);

        let summary = checked(&db).await.unwrap();
        assert_eq!((summary.indexes, summary.rows), (16, 14));
        db.checkpoint().await.unwrap();
        let cluster_id = db.store().log().cluster_id;
        let end = db.store().wal().insert_position();
        drop(table);
        db.close().await.unwrap();
        let report = crate::verify::verify(&e, cluster_id, end).await.unwrap();
        assert_eq!(report.tables.rows, 14);
    });
}

/// Whether a page is a page of rows whose first row ID is `base`.
fn hot_page_from(bytes: &[u8], base: u64) -> bool {
    bytes[4] == 5 && bytes[32..40] == base.to_le_bytes()
}

/// A page of rows of another schema version is damage, an older one as the
/// last one: it is refused before anything is logged.
#[test]
fn pages_of_another_schema_version_are_refused() {
    for last in [false, true] {
        let env = SimEnv::new(1, SimConfig::default());
        let e = env.clone();
        env.block_on(async move {
            let db = start(&e).await;
            let table = db.create_table(schema()).await.unwrap();
            for n in 0..400 {
                insert(&table, &row(n, "text", None)).await.unwrap();
            }
            // The first row of the last page: where the last scan begins.
            let (mut base, mut from) = (FIRST_ROW, Some(FIRST_ROW));
            while let Some(next) = from {
                base = next;
                from = table.scan(next).await.unwrap().peek().next;
            }
            let base = base.get();
            assert_ne!(base, 1, "one page only");
            let cluster_id = db.store().log().cluster_id;
            drop(table);
            db.close().await.unwrap();
            let base = if last { base } else { 1 };
            let page = move |_: &_, bytes: &[u8]| hot_page_from(bytes, base);
            tamper_page_where(&e, cluster_id, page, |bytes| bytes[40] = 2).await;

            let db = Database::open(e.clone(), config()).await.unwrap();
            let opened = db.reopen(TableId::new(1), &schema()).await;
            if last {
                // Its first page has the schema: the last one is damaged
                // (broad review B1).
                assert!(
                    matches!(opened, Err(TableError::Damaged(_))),
                    "{:?}",
                    opened.err()
                );
            } else {
                let table = opened.unwrap();
                let damaged = |r| matches!(r, Err(TableError::Damaged(_)));
                assert!(damaged(table.get(FIRST_ROW).await.map(|_| ())));
                assert!(damaged(table.delete(FIRST_ROW).await.map(|_| ())));
                let changed = [(1, Datum::Null)];
                assert!(damaged(table.update(FIRST_ROW, &changed).await.map(|_| ())));
                // Rows elsewhere can still be added.
                insert(&table, &row(1000, "new", None)).await.unwrap();
                drop(table);
            }
            db.close().await.unwrap();
        })
        .unwrap();
    }
}

#[test]
fn an_index_whose_shortest_key_is_too_long_is_refused() {
    run(|e| async move {
        let db = start(&e).await;
        // A number has a key of 9 bytes, a null one of 1; a key with its row
        // ID has at most 2040.
        let wide = |columns: usize, nullable: bool| Schema {
            version: 1,
            columns: numbered(vec![column(DataType::Int8, nullable); columns]),
            indexes: vec![index(
                &(0..columns).map(|c| (c, false)).collect::<Vec<_>>(),
                false,
            )],
        };
        let refused = db.create_table(wide(226, false)).await.err();
        assert_eq!(refused, Some(TableError::Schema));
        assert!(db.create_table(wide(226, true)).await.is_ok());
        let table = db.create_table(wide(225, false)).await.unwrap();
        let values = vec![Datum::Int8(-1); 225];
        assert_eq!(insert(&table, &values).await, Ok(FIRST_ROW));
        drop(table);
        db.close().await.unwrap();
    });
}

#[test]
fn hints_name_the_limits() {
    let hint = TableError::TooLong.hint().unwrap();
    assert!(hint.contains("2048") && hint.contains("2032"), "{hint}");
    let hint = TableError::Limits.hint().unwrap();
    assert!(
        hint.contains("1 MiB") && hint.contains("43 pages"),
        "{hint}"
    );
    // The setting as the configuration names it (broad review B1).
    for hint in [hint, PoolError::TooManyPins(44).hint().unwrap()] {
        assert!(
            hint.contains("memory.limit") && !hint.contains('_'),
            "{hint}"
        );
    }
}

#[test]
fn an_update_in_place_on_values_that_share_bytes_is_refused() {
    run(|e| async move {
        let db = start(&e).await;
        let cluster_id = db.store().log().cluster_id;
        let s = Schema {
            version: 1,
            columns: vec![column(DataType::Text, false)],
            indexes: vec![],
        };
        let table = db.create_table(s.clone()).await.unwrap();
        insert(&table, &[Datum::Text("hello".into())])
            .await
            .unwrap();
        let second = insert(&table, &[Datum::Text("world".into())])
            .await
            .unwrap();
        drop(table);
        db.close().await.unwrap();

        // The second value at (16310, 5) now refers to the first's bytes at
        // (16315, 5); the sizes still add up, so only the overlap is wrong.
        tamper_page_where(
            &e,
            cluster_id,
            |_, b| b[4] == 5,
            |bytes| {
                let old = [0xB6, 0x3F, 5, 0];
                let at = bytes.windows(4).position(|w| w == old).unwrap();
                bytes[at..at + 4].copy_from_slice(&[0xBB, 0x3F, 5, 0]);
            },
        )
        .await;

        // The pool refuses the page as it reads it, before any update could
        // write into it (broad review B1); here when the table is opened,
        // which reads its last page.
        let db = Database::open(e.clone(), config()).await.unwrap();
        let opened = db.reopen(TableId::new(1), &s).await.err();
        let state = opened.as_ref().map(SqlError::sqlstate);
        assert_eq!(state, Some(SqlState::DATA_CORRUPTED), "{opened:?}");
        let _ = second;
        db.close().await.unwrap();
    });
}

async fn tamper_first_hot_page(e: &SimEnv, cluster_id: [u8; 16], f: impl FnOnce(&mut [u8])) {
    use columnite_base::id::Slot;
    use columnite_buffer::page::{PageCodec, slot_offset};
    use columnite_sys::Disk;
    use columnite_sys::buf::AlignedBuf;

    let disk = e.disk();
    let file = disk.open(crate::manifests::PAGE_FILE).await.unwrap();
    let codec = PageCodec::new(cluster_id);
    let mut found = false;
    for raw in 1..64_u64 {
        let slot = Slot::new(raw).unwrap();
        let buf = AlignedBuf::zeroed(PAGE_SIZE);
        let (res, mut buf) = disk.read_at(file, slot_offset(slot), buf).await;
        if res.unwrap() < PAGE_SIZE {
            break;
        }
        if buf[4] == 5 {
            f(&mut buf);
            codec.seal(slot, &mut buf);
            let (res, _) = disk.write_at(file, slot_offset(slot), buf).await;
            assert_eq!(res.unwrap(), PAGE_SIZE);
            found = true;
            break;
        }
    }
    assert!(found, "no hot page found in pages/main.db");
    disk.fsync(file).await.unwrap();
    disk.close(file).await.unwrap();
}

#[test]
fn damaged_garbage_field_returns_damaged_without_panicking() {
    run(|e| async move {
        let db = start(&e).await;
        let cluster_id = db.store().log().cluster_id;
        let s = Schema {
            version: 1,
            columns: vec![column(DataType::Text, false)],
            indexes: vec![],
        };
        let table = db.create_table(s.clone()).await.unwrap();
        // Capacity 9 (128 + 9 * 1750 <= 16320); fill 8 of 9 slots leaving gap = 106.
        insert(&table, &[Datum::Text("a".repeat(1750).into())])
            .await
            .unwrap();
        for _ in 0..7 {
            insert(&table, &[Datum::Text("b".repeat(2048).into())])
                .await
                .unwrap();
        }
        drop(table);
        db.close().await.unwrap();

        // Exaggerate GARBAGE to 1000 (<= END - heap = 16086, so HotPage::open passes).
        tamper_first_hot_page(&e, cluster_id, |buf| {
            buf[48..50].copy_from_slice(&1000_u16.to_le_bytes());
        })
        .await;

        let db = Database::open(e.clone(), config()).await.unwrap();
        // The pool refuses the page as it reads it (broad review B1), here
        // when the table is opened and its last page is read.
        let res = db.reopen(TableId::new(1), &s).await.err();
        let state = res.as_ref().map(SqlError::sqlstate);
        assert_eq!(state, Some(SqlState::DATA_CORRUPTED), "{res:?}");
        db.close().await.unwrap();
    });
}

#[test]
fn damaged_base_max_returns_damaged_without_overflow_panic() {
    run(|e| async move {
        let db = start(&e).await;
        let cluster_id = db.store().log().cluster_id;
        let s = Schema {
            version: 1,
            columns: vec![column(DataType::Int4, false)],
            indexes: vec![],
        };
        let table = db.create_table(s.clone()).await.unwrap();
        insert(&table, &[Datum::Int4(10)]).await.unwrap();
        insert(&table, &[Datum::Int4(20)]).await.unwrap();

        // Rewrite row ID tree key from 1 to u64::MAX so page_of(RowId::MAX) matches base.
        let roots = db.tables().await.unwrap().remove(0);
        let pool = db.store().pool().clone();
        let tree = Tree::new(pool.clone(), roots.rows, Owner::table(roots.table).unwrap());
        let permit = pool.permit(SPLIT_PINS).await.unwrap();
        let old_key = 1_u64.to_be_bytes();
        let (target, _) = tree.get(&permit, &old_key).await.unwrap();
        assert!(tree.delete(&permit, &old_key).await.unwrap().0);
        tree.put(&permit, &u64::MAX.to_be_bytes(), &target.unwrap())
            .await
            .unwrap();
        drop((permit, table));
        db.close().await.unwrap();

        tamper_first_hot_page(&e, cluster_id, |buf| {
            buf[32..40].copy_from_slice(&u64::MAX.to_le_bytes());
            let page = columnite_buffer::access::Page::from_bytes(buf).unwrap();
            // Since review 10A such a page does not open.
            assert!(columnite_hot::page::HotPage::open(page).is_none());
        })
        .await;

        let db = Database::open(e.clone(), config()).await.unwrap();
        // Its last page is read when the table is opened.
        let res = db.reopen(TableId::new(1), &s).await.err();
        let state = res.as_ref().map(SqlError::sqlstate);
        assert_eq!(state, Some(SqlState::DATA_CORRUPTED), "{res:?}");
        db.close().await.unwrap();
    });
}

#[test]
fn reopening_rejects_wrong_schema_version() {
    run(|e| async move {
        let db = start(&e).await;
        let table = db.create_table(schema()).await.unwrap();
        insert(&table, &row(1, "v1", None)).await.unwrap();
        drop(table);
        db.close().await.unwrap();

        let db = Database::open(e.clone(), config()).await.unwrap();
        let wrong_version = Schema {
            version: 2,
            ..schema()
        };
        assert_eq!(
            db.reopen(TableId::new(1), &wrong_version).await.err(),
            Some(TableError::Schema)
        );
        db.close().await.unwrap();
    });
}

#[test]
fn worst_case_move_concurrent_unique_and_crash_after_add_page() {
    let env = SimEnv::new(1, SimConfig::default());
    let cluster_id = env
        .block_on({
            let e = env.clone();
            async move {
                // 1. Table with 16 distinct unique indexes and 2,032-byte encoded keys
                // (2,040 with RowId = MAX_KEY) under exact MIN_LOG_BUFFER and MAX_PINS:
                // fill a page and grow a text column so the row moves across all 16 indexes.
                let db = start(&e).await;
                let mut cols = vec![column(DataType::Text, false), column(DataType::Text, false)];
                cols.extend(std::iter::repeat_n(column(DataType::Int2, false), 16));
                let cols = numbered(cols);
                let idx: Vec<_> = (0..16)
                    .map(|i| index(&[(0, i % 2 == 1), (2 + i, false)], true))
                    .collect();
                let wide_schema = Schema {
                    version: 1,
                    columns: cols,
                    indexes: idx,
                };
                let wide = db.create_table(wide_schema).await.unwrap();
                // Text of 2,026 non-zero ASCII bytes (2,029 encoded) + Int2 (3 encoded) = 2,032 bytes.
                let make_row = |tag: i16, pad: usize| {
                    let key_str = format!("{tag:03}{}", "k".repeat(2023));
                    assert_eq!(key_str.len(), 2026);
                    let mut r = vec![
                        Datum::Text(key_str.into()),
                        Datum::Text("p".repeat(pad).into()),
                    ];
                    r.extend((0..16).map(|i| Datum::Int2(tag * 100 + i)));
                    r
                };
                let id1 = insert(&wide, &make_row(1, 1500)).await.unwrap();
                for tag in 2..=4 {
                    insert(&wide, &make_row(tag, 2048)).await.unwrap();
                }
                // Grow column 1 to 2,048 bytes so row 1 outgrows its full page and moves.
                let moved = update(&wide, id1, &[(1, Datum::Text("g".repeat(2048).into()))])
                    .await
                    .unwrap()
                    .unwrap();
                assert_ne!(moved, id1);
                assert_eq!(checked(&db).await.unwrap().rows, 4);

                // 2. Second table on the same database: two tasks insert the same unique key
                // while a third deletes the existing row with that key.
                let other = db.create_table(schema()).await.unwrap();
                let existing = insert(&other, &row(42, "same", Some(1.0))).await.unwrap();
                let (t1, t2, t3) = (other.clone(), other.clone(), other.clone());
                let h1 = e.spawn(async move { insert(&t1, &row(42, "a", Some(2.0))).await });
                let h2 = e.spawn(async move { insert(&t2, &row(42, "b", Some(3.0))).await });
                let h3 = e.spawn(async move {
                    let ans = t3.delete(existing).await.unwrap();
                    t3.confirm(ans).await.unwrap()
                });
                let (r1, r2, deleted) = (h1.await, h2.await, h3.await);
                assert!(deleted);
                let live_42 = rows(&other)
                    .await
                    .into_iter()
                    .filter(|(_, r)| r[0] == Datum::Int4(42))
                    .count();
                let acked_inserts = usize::from(r1.is_ok()) + usize::from(r2.is_ok());
                assert!(live_42 <= 1, "two rows with unique key 42 survived");
                assert_eq!(live_42, acked_inserts);

                // 3. Persist add_page's group on a fresh third table, then kill before any insert group.
                let third = db.create_table(schema()).await.unwrap();
                let permit = db.store().pool().permit(MAX_PINS).await.unwrap();
                let pin = third.add_page(&permit, 64, 64).await.unwrap();
                let lsn = pin.read(|p| p.page_lsn()).unwrap();
                drop((pin, permit));
                db.store().wal().wait_durable(lsn).await.unwrap();
                db.store().log().cluster_id
            }
        })
        .unwrap();

    env.kill();

    env.block_on({
        let e = env.clone();
        async move {
            let db = Database::open(e.clone(), config()).await.unwrap();
            let reopened = db.reopen(TableId::new(3), &schema()).await.unwrap();
            assert_eq!(
                insert(&reopened, &row(7, "reused", None)).await,
                Ok(FIRST_ROW)
            );
            db.checkpoint().await.unwrap();
            let end = db.store().wal().insert_position();
            drop(reopened);
            db.close().await.unwrap();
            let report = crate::verify::verify(&e, cluster_id, end).await.unwrap();
            assert_eq!(report.tables.tables, 3);
        }
    })
    .unwrap();
}

/// A table refused for want of room waits until the tables that fill the
/// page are durable, also one whose creator gave up waiting (broad review
/// A1).
#[test]
fn a_refused_table_waits_for_the_tables_that_fill_the_page() {
    let env = SimEnv::new(9, SimConfig::default());
    let e = env.clone();
    env.block_on(async move {
        let c = Config {
            checkpoints: crate::store::Checkpoints::OFF,
            free_trees: true,
            ..config()
        };
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        let db = Database::open(e.clone(), c).await.unwrap();
        let wide = Schema {
            indexes: vec![index(&[(0, false)], true); 16],
            ..schema()
        };
        for _ in 0..58 {
            db.create_table(wide.clone()).await.unwrap();
        }
        // The last table that fits, given up in its wait for the log.
        let wal = db.store().wal().clone();
        let start = wal.insert_position();
        {
            let mut creating = std::pin::pin!(db.create_table(wide.clone()));
            while wal.insert_position() == start {
                std::future::poll_fn(|cx| {
                    assert!(creating.as_mut().poll(cx).is_pending());
                    std::task::Poll::Ready(())
                })
                .await;
                if wal.insert_position() == start {
                    e.sleep(std::time::Duration::from_nanos(1)).await;
                }
            }
        }
        let last = wal.insert_position();
        assert!(wal.durable() < last);
        let refused = db.create_table(wide).await.err();
        assert_eq!(refused, Some(TableError::TooManyTables));
        assert!(wal.durable() >= last, "{:?} < {last:?}", wal.durable());
        db.close().await.unwrap();
    })
    .unwrap();
}

/// A refused update waits for the row it read, not only for the entry it
/// conflicts with (broad review A1).
#[test]
fn a_refused_update_waits_for_the_row_it_read() {
    run(|e| async move {
        let db = start(&e).await;
        let table = db.create_table(schema()).await.unwrap();
        insert(&table, &row(1, "a", None)).await.unwrap();
        let second = insert(&table, &row(2, "b", None)).await.unwrap();
        // Not confirmed, and the leaf of index 0 stays as it was.
        let changed = table.update(second, &[(1, Datum::Text("c".into()))]).await;
        let lsn = changed.unwrap().lsn();
        let wal = db.store().wal().clone();
        assert!(wal.durable() < lsn);
        let refused = table.update(second, &[(0, Datum::Int4(1))]).await;
        assert_eq!(refused, Err(TableError::Unique { index: 1.into() }));
        assert!(wal.durable() >= lsn, "{:?} < {lsn:?}", wal.durable());
        drop(table);
        db.close().await.unwrap();
    });
}

#[test]
fn update_refusal_waits_for_target_row_durability() {
    let e = SimEnv::new(17, SimConfig::default());
    let s = Schema {
        version: 1,
        columns: numbered([column(DataType::Text, false), column(DataType::Int4, false)]),
        indexes: vec![index(&[(0, false), (1, false)], true)],
    };
    let key_of = |i: usize| format!("k{i:02}-{}", "x".repeat(1600));
    let high_key = key_of(11);

    let (r_low, unconfirmed_lsn, durable_at_refusal) = e
        .block_on({
            let e = e.clone();
            let s = s.clone();
            let high_key = high_key.clone();
            async move {
                let db = start(&e).await;
                let table = db.create_table(s).await.unwrap();
                let mut first_id = FIRST_ROW;
                for i in 0..12 {
                    let col1 = if i == 11 { 2 } else { 1 };
                    let r = vec![Datum::Text(key_of(i).into()), Datum::Int4(col1)];
                    let id = insert(&table, &r).await.unwrap();
                    if i == 0 {
                        first_id = id;
                    }
                }
                // Update r_low from ("k00-...", 1) to ("k00-...", 2) without confirming:
                // only the left index leaf and the hot page are dirtied; the right index
                // leaf holding ("k11-...", 2) still has its already-durable page_lsn.
                let unconfirmed = table
                    .update(first_id, &[(1, Datum::Int4(2))])
                    .await
                    .unwrap();
                assert_eq!(*unconfirmed.peek(), Some(first_id));
                assert!(db.store().wal().durable() < unconfirmed.lsn());

                // Updating r_low's col0 to "k11-..." sees old = ("k00-...", 2) at
                // unconfirmed.lsn() and conflicts with ("k11-...", 2) on the right leaf.
                let refused = table
                    .update(first_id, &[(0, Datum::Text(high_key.into()))])
                    .await;
                assert_eq!(refused, Err(TableError::Unique { index: 1.into() }));
                let durable = db.store().wal().durable();
                (first_id, unconfirmed.lsn(), durable)
            }
        })
        .unwrap();

    // Crash immediately after the caller received Err(TableError::Unique).
    e.crash();

    let after_crash = e
        .block_on({
            let e = e.clone();
            async move {
                let db = Database::open(e.clone(), config()).await.unwrap();
                let reopened = db.reopen(TableId::new(1), &s).await.unwrap();
                let retried = update(&reopened, r_low, &[(0, Datum::Text(high_key.into()))]).await;
                drop(reopened);
                db.close().await.unwrap();
                retried
            }
        })
        .unwrap();

    assert!(
        durable_at_refusal >= unconfirmed_lsn,
        "Table::update returned Unique refusal at durable={durable_at_refusal:?} \
         before target row LSN {unconfirmed_lsn:?} was durable; after crash, the \
         refused update succeeded with {after_crash:?}"
    );
}

#[test]
#[allow(clippy::too_many_lines)] // three rounds of one story
fn multi_table_checkpoint_split_move_full_disk_and_close_while_writers_wait() {
    use columnite_sys::sim::DiskFaults;
    use std::time::Duration;

    let e = SimEnv::new(23, SimConfig::default());
    let mut cols = vec![column(DataType::Text, false), column(DataType::Text, false)];
    cols.extend(std::iter::repeat_n(column(DataType::Int2, false), 16));
    let cols = numbered(cols);
    let idx: Vec<_> = (0..16)
        .map(|i| index(&[(0, i % 2 == 1), (2 + i, false)], true))
        .collect();
    let wide_schema = Schema {
        version: 1,
        columns: cols,
        indexes: idx,
    };
    let make_row = |prefix: char, tag: i16, pad: usize| {
        let key_str = format!("{prefix}{tag:03}{}", "m".repeat(1200));
        let mut r = vec![
            Datum::Text(key_str.into()),
            Datum::Text("p".repeat(pad).into()),
        ];
        r.extend((0..16).map(|i| Datum::Int2(tag * 50 + i)));
        r
    };

    let cluster_id = e
        .block_on({
            let e = e.clone();
            let wide_schema = wide_schema.clone();
            async move {
                let mut c = config();
                // Tight frame budget: two 43-pin writers must contend on permits and evict dirty pages.
                c.max_frames = MAX_PINS + 4;
                create(e.clone(), c.geometry, &c.budget).await.unwrap();
                let db = Database::open(e.clone(), c).await.unwrap();
                let t1 = db.create_table(wide_schema.clone()).await.unwrap();
                let t2 = db.create_table(wide_schema).await.unwrap();

                // Concurrent writers on two 16-index tables causing splits and moving updates,
                // racing explicit checkpoints and a temporary full disk.
                let w1 = {
                    let t = t1.clone();
                    e.spawn(async move {
                        let mut ids = Vec::new();
                        for tag in 1..=10_i16 {
                            if let Ok(id) = insert(&t, &make_row('a', tag, 1400)).await {
                                ids.push(id);
                            }
                        }
                        for id in ids {
                            let big = [(1, Datum::Text("g".repeat(2048).into()))];
                            let _ = update(&t, id, &big).await;
                        }
                    })
                };
                let w2 = {
                    let t = t2.clone();
                    e.spawn(async move {
                        let mut ids = Vec::new();
                        for tag in 1..=10_i16 {
                            if let Ok(id) = insert(&t, &make_row('b', tag, 1400)).await {
                                ids.push(id);
                            }
                        }
                        for id in ids {
                            let big = [(1, Datum::Text("h".repeat(2048).into()))];
                            let _ = update(&t, id, &big).await;
                        }
                    })
                };

                e.sleep(Duration::from_micros(200)).await;
                db.checkpoint().await.unwrap();

                // Cap disk capacity mid-run so writers or checkpoint hit NoSpace, then lift it.
                let used = e.sim_disk().used();
                e.sim_disk().set_faults(DiskFaults {
                    capacity: Some(used),
                    ..DiskFaults::default()
                });
                let _ = db.checkpoint().await;
                e.sleep(Duration::from_micros(500)).await;
                e.sim_disk().set_faults(DiskFaults::default());

                w1.await;
                w2.await;
                db.checkpoint().await.unwrap();
                let summary = checked(&db).await.unwrap();
                assert_eq!(summary.tables, 2);
                assert!(summary.rows > 0);

                // Spawn writers on both tables and run `db.close()` while they are in flight/waiting.
                let mut waiters = Vec::new();
                for (prefix, t) in [('c', t1), ('d', t2)] {
                    for tag in 1..=4_i16 {
                        let t = t.clone();
                        waiters.push(
                            e.spawn(async move { insert(&t, &make_row(prefix, tag, 1000)).await }),
                        );
                    }
                }
                let cluster_id = db.store().log().cluster_id;
                db.close().await.unwrap();
                for h in waiters {
                    if let Err(err) = h.await {
                        assert_eq!(err.sqlstate(), SqlState::ADMIN_SHUTDOWN, "{err:?}");
                    }
                }
                cluster_id
            }
        })
        .unwrap();

    // Round 2: reopen, run concurrent moving updates + checkpoint under 100% torn writes,
    // and crash mid-flight before page writeback is fsynced, so recovery relies on full page images.
    let acked_t1 = e
        .block_on({
            let e = e.clone();
            let wide_schema = wide_schema.clone();
            async move {
                let db = Database::open(e.clone(), config()).await.unwrap();
                let t1 = db.reopen(TableId::new(1), &wide_schema).await.unwrap();
                let t2 = db.reopen(TableId::new(2), &wide_schema).await.unwrap();
                db.checkpoint().await.unwrap();

                e.sim_disk().set_faults(DiskFaults {
                    torn_ppm: 1_000_000,
                    ..DiskFaults::default()
                });
                let id_a = insert(&t1, &make_row('e', 1, 1500)).await.unwrap();
                let moved_a = update(&t1, id_a, &[(1, Datum::Text("z".repeat(2048).into()))])
                    .await
                    .unwrap()
                    .unwrap();
                // Trigger background writeback of post-checkpoint pages without fsyncing main.db,
                // while concurrent unconfirmed writes dirty t2.
                let _ = t2.insert(&make_row('f', 1, 1500)).await.unwrap();
                e.sleep(Duration::from_millis(5)).await;
                moved_a
            }
        })
        .unwrap();

    e.crash();
    e.sim_disk().set_faults(DiskFaults::default());

    // Round 3: reopen after torn-write crash and verify acknowledged moving update and structure.
    e.block_on({
        let e = e.clone();
        async move {
            let db = Database::open(e.clone(), config()).await.unwrap();
            let summary = checked(&db).await.unwrap();
            assert_eq!(summary.tables, 2);
            let t1 = db.reopen(TableId::new(1), &wide_schema).await.unwrap();
            let row_a = get(&t1, acked_t1).await.unwrap();
            assert_eq!(row_a[1], Datum::Text("z".repeat(2048).into()));
            drop(t1);
            db.checkpoint().await.unwrap();
            let end = db.store().wal().insert_position();
            db.close().await.unwrap();
            let report = crate::verify::verify(&e, cluster_id, end).await.unwrap();
            assert_eq!(report.tables.rows, summary.rows);
        }
    })
    .unwrap();
}

#[test]
fn review_update_on_unsorted_checksum_valid_index_leaf_must_not_panic() {
    run(|e| async move {
        let db = start(&e).await;
        let table = db.create_table(schema()).await.unwrap();
        for (k, s) in [(10, "a"), (50, "b"), (80, "c"), (90, "d")] {
            insert(&table, &row(k, s, None)).await.unwrap();
        }
        db.checkpoint().await.unwrap();
        let cluster_id = db.store().log().cluster_id;
        let idx0_root = db.tables().await.unwrap().remove(0).indexes[0].root;
        drop(table);
        db.close().await.unwrap();

        // Permute the first 3 slot offsets in index 0's leaf from sorted
        // `[10, 50, 80, 90]` to `[50, 80, 10, 90]` and reseal with a valid CRC32C.
        tamper_page_where(
            &e,
            cluster_id,
            |h, _| h.page_id == idx0_root,
            |bytes| {
                assert_eq!(u16::from_le_bytes([bytes[28], bytes[29]]), 4);
                let s0 = [bytes[64], bytes[65]];
                let s1 = [bytes[66], bytes[67]];
                let s2 = [bytes[68], bytes[69]];
                bytes[64..66].copy_from_slice(&s1);
                bytes[66..68].copy_from_slice(&s2);
                bytes[68..70].copy_from_slice(&s0);
            },
        )
        .await;

        let db = Database::open(e.clone(), config()).await.unwrap();
        let table = db.reopen(TableId::new(1), &schema()).await.unwrap();
        let res = table.update(FIRST_ROW, &[(0, Datum::Int4(5))]).await;
        assert_eq!(
            res.expect_err("unsorted index leaf must be rejected as XX001")
                .sqlstate(),
            SqlState::DATA_CORRUPTED
        );
        drop(table);
        db.close().await.unwrap();
    });
}

fn current_rss_kib() -> u64 {
    let pid = std::process::id().to_string();
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid])
        .output()
        .unwrap();
    String::from_utf8(out.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

async fn read_slot(e: &SimEnv, slot: u64) -> Vec<u8> {
    use columnite_base::id::Slot;
    use columnite_buffer::page::slot_offset;
    use columnite_sys::buf::AlignedBuf;
    use columnite_sys::{Disk, Env};

    let disk = e.disk();
    let f = disk.open("pages/main.db").await.unwrap();
    let (r, buf) = disk
        .read_at(
            f,
            slot_offset(Slot::new(slot).unwrap()),
            AlignedBuf::zeroed(PAGE_SIZE),
        )
        .await;
    assert_eq!(r.unwrap(), PAGE_SIZE);
    disk.close(f).await.unwrap();
    buf.to_vec()
}

async fn write_sealed(
    e: &SimEnv,
    codec: &columnite_buffer::page::PageCodec,
    slot: u64,
    mut page: Vec<u8>,
) {
    use columnite_base::id::Slot;
    use columnite_buffer::page::slot_offset;
    use columnite_sys::buf::AlignedBuf;
    use columnite_sys::{Disk, Env};

    let disk = e.disk();
    let f = disk.open("pages/main.db").await.unwrap();
    let s = Slot::new(slot).unwrap();
    codec.seal(s, &mut page);
    let (w, _) = disk
        .write_at(f, slot_offset(s), AlignedBuf::from_slice(&page))
        .await;
    assert_eq!(w.unwrap(), PAGE_SIZE);
    disk.fsync(f).await.unwrap();
    disk.close(f).await.unwrap();
}

async fn craft_high_hot_page(e: &SimEnv, cluster_id: [u8; 16], lsn: Lsn, high_id: PageId) {
    use columnite_buffer::access::PageMut;
    use columnite_buffer::change::Change;
    use columnite_buffer::mapping::{END, FANOUT, node};
    use columnite_buffer::page::{PageCodec, PageHeader, PageType};

    let codec = PageCodec::new(cluster_id);
    let stamp_lsn = |mut bytes: Vec<u8>| {
        bytes[8..16].copy_from_slice(&lsn.get().to_le_bytes());
        bytes
    };
    let put_entry = |page: &mut [u8], idx: u64, slot: u64| {
        let at = 32 + 16 * usize::try_from(idx).unwrap();
        page[at..at + 8].copy_from_slice(&(slot | (1_u64 << 48)).to_le_bytes());
    };
    let make_map_page = |id: PageId, idx: u64, slot: u64| {
        let mut page = vec![0u8; PAGE_SIZE];
        PageHeader::new(PageType::Mapping, id, Owner::SYSTEM).write_to(&mut page);
        put_entry(&mut page, idx, slot);
        stamp_lsn(page)
    };

    let l2_idx = high_id.get() / (FANOUT * FANOUT);
    let l1_num = high_id.get() / FANOUT;
    let mut root_bytes = read_slot(e, 2).await;
    put_entry(&mut root_bytes, l2_idx, 8);
    write_sealed(e, &codec, 2, stamp_lsn(root_bytes)).await;
    write_sealed(
        e,
        &codec,
        8,
        make_map_page(node(2, l2_idx), l1_num % FANOUT, 9),
    )
    .await;
    write_sealed(
        e,
        &codec,
        9,
        make_map_page(node(1, l1_num), high_id.get() % FANOUT, 10),
    )
    .await;

    let mut hot_bytes = vec![0u8; PAGE_SIZE];
    let owner = Owner::table(TableId::new(1)).unwrap();
    let cols = [column(DataType::Int4, false)];
    let mut pm = PageMut::empty(&mut hot_bytes, high_id).unwrap();
    assert!(crate::database::hot::apply(
        Change {
            rm: crate::database::hot::RM_HOT,
            kind: crate::database::hot::INIT,
            body: &crate::database::hot::init_body(owner, 1, RowId::new(2), 4, &cols),
        },
        &mut pm,
    ));
    assert!(crate::database::hot::apply(
        Change {
            rm: crate::database::hot::RM_HOT,
            kind: crate::database::hot::INSERT,
            body: &crate::database::hot::insert_body(0, &[Datum::Int4(20)]),
        },
        &mut pm,
    ));
    write_sealed(e, &codec, 10, stamp_lsn(hot_bytes)).await;

    let mut space_bytes = read_slot(e, 1).await;
    space_bytes[32..40].copy_from_slice(&END.to_le_bytes());
    space_bytes[40..48].copy_from_slice(&11_u64.to_le_bytes());
    write_sealed(e, &codec, 1, stamp_lsn(space_bytes)).await;
}

#[test]
fn review_high_mapped_page_id_must_respect_memory_budget() {
    use columnite_buffer::mapping::END;

    run(|e| async move {
        let s = Schema {
            version: 1,
            columns: vec![column(DataType::Int4, false)],
            indexes: vec![],
        };
        let db = start(&e).await;
        let table = db.create_table(s.clone()).await.unwrap();
        insert(&table, &[Datum::Int4(10)]).await.unwrap();
        db.checkpoint().await.unwrap();

        let roots = db.tables().await.unwrap().remove(0);
        let high_id = PageId::new(END - 1);
        let pool = db.store().pool().clone();
        let row_tree = Tree::new(pool.clone(), roots.rows, Owner::table(roots.table).unwrap());
        let permit = pool.permit(SPLIT_PINS).await.unwrap();
        let mut target_val = 1_u64.to_le_bytes().to_vec();
        target_val.extend_from_slice(&high_id.get().to_le_bytes());
        row_tree
            .put(&permit, &2_u64.to_be_bytes(), &target_val)
            .await
            .unwrap();
        drop(permit);
        db.checkpoint().await.unwrap();
        let cluster_id = db.store().log().cluster_id;
        let lsn = db.store().wal().insert_position();
        drop(table);
        db.close().await.unwrap();

        craft_high_hot_page(&e, cluster_id, lsn, high_id).await;

        // 16 MiB since broad review B2: opening reserves what the log's
        // credit and the replay of a group can take.
        let budget = MemoryBudget::root("strict_16mib", Limit::Bytes(16 << 20));
        let bounded_cfg = Config {
            budget: budget.clone(),
            ..config()
        };
        let db = Database::open(e.clone(), bounded_cfg).await.unwrap();
        let rss_before = current_rss_kib();

        let mut handles = Vec::new();
        for _ in 0..2 {
            let t = db.reopen(TableId::new(1), &s).await.unwrap();
            let _ = t.update(FIRST_ROW, &[(0, Datum::Int4(11))]).await;
            let _ = t.update(RowId::new(2), &[(0, Datum::Int4(21))]).await;
            handles.push(t);
        }

        let rss_after = current_rss_kib();
        let rss_growth_mib = rss_after.saturating_sub(rss_before) / 1024;
        let budgeted_mib = budget.used() / (1 << 20);
        assert!(
            rss_growth_mib <= 32,
            "unbudgeted allocation: RSS grew by {rss_growth_mib} MiB under a 16 MiB MemoryBudget \
             (budget.used() = {budgeted_mib} MiB) from two Table handles on a 176 KiB page file"
        );
        drop(handles);
        db.close().await.unwrap();
    });
}

#[test]
fn review_damaged_space_slot_counter_must_not_overwrite_system_root() {
    run(|e| async move {
        let db = start(&e).await;
        let table = db.create_table(schema()).await.unwrap();
        insert(&table, &row(1, "one", None)).await.unwrap();
        db.checkpoint().await.unwrap();
        let cluster_id = db.store().log().cluster_id;
        drop(table);
        db.close().await.unwrap();

        // Corrupt `SPACE`'s `next_slot` (bytes 40..48 of slot 1) back to 3,
        // which is `SYSTEM_ROOT`'s mapped slot, and reseal slot 1.
        tamper_page_where(
            &e,
            cluster_id,
            |h, _| h.page_id == columnite_buffer::mapping::SPACE,
            |bytes| {
                bytes[40..48].copy_from_slice(&3_u64.to_le_bytes());
            },
        )
        .await;

        let db = Database::open(e.clone(), config()).await.unwrap();
        match db.create_table(schema()).await {
            Err(err) => {
                assert_eq!(err.sqlstate(), SqlState::DATA_CORRUPTED, "{err}");
                db.close().await.unwrap();
            }
            Ok(second) => {
                drop(second);
                db.checkpoint().await.unwrap();
                db.close().await.unwrap();
                let reopened = Database::open(e.clone(), config()).await.unwrap();
                let tables = reopened
                    .tables()
                    .await
                    .expect("allocation overwrote SYSTEM_ROOT's slot on disk, adding damage");
                assert_eq!(tables.len(), 2);
                reopened.close().await.unwrap();
            }
        }
    });
}

#[test]
fn review_wal_record_aliasing_existing_slot_must_fail_redo() {
    use columnite_sys::buf::AlignedBuf;
    use columnite_sys::io::{read_all, write_all};
    use columnite_sys::{Disk, Env};
    use columnite_wal::record::{RecordHeader, Seed, stamp};
    use columnite_wal::segment::file_name;

    run(|e| async move {
        let db = start(&e).await;
        let table = db.create_table(schema()).await.unwrap();
        insert(&table, &row(1, "intact", None)).await.unwrap();
        db.checkpoint().await.unwrap();
        drop(table);
        db.close().await.unwrap();

        let disk = e.disk();
        let mut manifest = None::<crate::manifest::Manifest>;
        for name in crate::manifests::FILES {
            let mf = disk.open(name).await.unwrap();
            let mlen = usize::try_from(disk.len(mf).await.unwrap()).unwrap();
            let (mut io, mut mbytes) = (AlignedBuf::zeroed(4096), Vec::new());
            read_all(disk, mf, 0, mlen, &mut io, &mut mbytes)
                .await
                .unwrap();
            disk.close(mf).await.unwrap();
            let decoded = crate::manifest::Manifest::decode(&mbytes).unwrap();
            if manifest
                .as_ref()
                .is_none_or(|m| decoded.sequence > m.sequence)
            {
                manifest = Some(decoded);
            }
        }
        let manifest = manifest.unwrap();

        let owner = Owner::table(TableId::new(1)).unwrap();
        let cols = [column(DataType::Int4, false)];
        let init = crate::database::hot::init_body(owner, 1, RowId::new(100), 4, &cols);
        let mut rec_body = Vec::new();
        rec_body.extend_from_slice(&99_u64.to_le_bytes());
        rec_body.extend_from_slice(&3_u32.to_le_bytes());
        rec_body.extend_from_slice(&1_u32.to_le_bytes());
        rec_body.extend_from_slice(&init);

        let hdr = RecordHeader {
            rm: crate::database::hot::RM_HOT,
            kind: crate::database::hot::INIT,
            group_end: true,
            page_images: false,
            space: 0,
            txn: None,
        };
        let mut rec = Vec::new();
        hdr.append_to(&rec_body, &mut rec).unwrap();
        let start_lsn = manifest.anchor.end;
        stamp(
            Seed::new(&manifest.log),
            &mut rec,
            start_lsn,
            manifest.anchor.crc,
            start_lsn,
        );

        let (seg_no, seg_off) = manifest.log.geometry.locate(start_lsn);
        let seg_path = format!("wal/{}", file_name(seg_no));
        let sf = disk.open(&seg_path).await.unwrap();
        let slen = usize::try_from(disk.len(sf).await.unwrap()).unwrap();
        let (mut sio, mut sbytes) = (AlignedBuf::zeroed(1 << 16), Vec::new());
        read_all(disk, sf, 0, slen, &mut sio, &mut sbytes)
            .await
            .unwrap();
        sbytes[seg_off..seg_off + rec.len()].copy_from_slice(&rec);
        write_all(
            disk,
            &|| Ok(sf),
            &|err| err,
            0,
            AlignedBuf::from_slice(&sbytes),
        )
        .await
        .0
        .unwrap();
        disk.fsync(sf).await.unwrap();
        disk.close(sf).await.unwrap();

        match Database::open(e.clone(), config()).await {
            Err(err) => assert_eq!(err.sqlstate(), SqlState::DATA_CORRUPTED, "{err}"),
            Ok(db) => {
                db.checkpoint().await.unwrap();
                db.close().await.unwrap();
                let reopened = Database::open(e.clone(), config()).await.unwrap();
                let tables = reopened
                    .tables()
                    .await
                    .expect("Pool::redo trusted WAL record slot=3 and overwrote SYSTEM_ROOT");
                assert_eq!(tables.len(), 1);
                reopened.close().await.unwrap();
            }
        }
    });
}

#[test]
fn review_error_hints_must_name_configurable_settings() {
    use columnite_base::config::Config as UserConfig;
    use columnite_base::memory::OutOfBudget;

    let oom = OutOfBudget {
        budget: "pool",
        requested: 16384,
        limit: 16384,
        used: 16384,
    };
    let hints = [
        ("OutOfBudget", oom.hint().unwrap()),
        (
            "PoolError::TooManyPins",
            PoolError::TooManyPins(44).hint().unwrap(),
        ),
        ("TableError::Limits", TableError::Limits.hint().unwrap()),
    ];

    for (source, hint) in hints {
        for (mentioned, sample_value) in [("memory_limit", "512MiB"), ("log_buffer", "2MiB")] {
            if hint.contains(mentioned) {
                let mut cfg = UserConfig::default();
                let res = cfg.set(&format!("{mentioned}={sample_value}"));
                assert!(
                    res.is_ok(),
                    "{source} hint `{hint}` tells user to change `{mentioned}`, \
                     which Config::set rejects with: {}",
                    res.unwrap_err()
                );
            }
        }
    }
}

async fn find_table_hot_page(e: &SimEnv, orig_leaf: &[u8], table: TableId) -> PageId {
    use columnite_buffer::mapping::entry;
    use columnite_buffer::page::{PageHeader, PageType};

    for pid in 2..64_u64 {
        if let Ok(Some(s)) = entry(
            columnite_buffer::access::Page::from_bytes(orig_leaf).unwrap(),
            pid,
        ) {
            let p = read_slot(e, s.get()).await;
            if let Ok(h) = PageHeader::read_from(&p)
                && h.page_type == PageType::HotRow
                && h.owner == Owner::table(table).unwrap()
            {
                return h.page_id;
            }
        }
    }
    panic!("expected hot-row page for {table:?}");
}

fn map_slot(bytes: &[u8], idx: u64) -> u64 {
    let page = columnite_buffer::access::Page::from_bytes(bytes).unwrap();
    columnite_buffer::mapping::entry(page, idx)
        .unwrap()
        .unwrap()
        .get()
}

#[test]
fn review_cross_layer_checksum_valid_damage_returns_xx001() {
    use columnite_buffer::mapping::node;
    use columnite_buffer::page::{PageCodec, PageHeader, PageType};

    run(|e| async move {
        let db = start(&e).await;
        let t1 = db.create_table(schema()).await.unwrap();
        let pad = "p".repeat(1500);
        for n in 0..40 {
            insert(&t1, &row(n, &format!("{n}{pad}"), Some(f64::from(n))))
                .await
                .unwrap();
        }
        let t2 = db.create_table(schema()).await.unwrap();
        insert(&t2, &row(100, "other_table", None)).await.unwrap();
        db.checkpoint().await.unwrap();
        let codec = PageCodec::new(db.store().log().cluster_id);
        let all_roots = db.tables().await.unwrap();
        let (r1, r2) = (&all_roots[0], &all_roots[1]);
        drop((t1, t2));
        db.close().await.unwrap();

        let l2_slot = map_slot(&read_slot(&e, 2).await, 0);
        let leaf_slot = map_slot(&read_slot(&e, l2_slot).await, 0);
        let orig_leaf = read_slot(&e, leaf_slot).await;
        let slot_of = |pid: PageId| map_slot(&orig_leaf, pid.get());

        // 1. Mapping page points two PageIds (`r2.rows` and `r1.rows`) at the same slot.
        let mut leaf = orig_leaf.clone();
        let off_src = 32 + 16 * usize::try_from(r1.rows.get()).unwrap();
        let off_dst = 32 + 16 * usize::try_from(r2.rows.get()).unwrap();
        leaf.copy_within(off_src..off_src + 16, off_dst);
        assert_eq!(PageHeader::read_from(&leaf).unwrap().page_id, node(1, 0));
        write_sealed(&e, &codec, leaf_slot, leaf).await;
        let db = Database::open(e.clone(), config()).await.unwrap();
        let err = db.reopen(r2.table, &schema()).await.err().unwrap();
        assert_eq!(err.sqlstate(), SqlState::DATA_CORRUPTED, "case 1: {err}");
        db.close().await.unwrap();
        write_sealed(&e, &codec, leaf_slot, orig_leaf.clone()).await;

        // 2. B+tree inner node whose child points to `r2.rows` (owned by another tree).
        let inner_slot = slot_of(r1.indexes[1].root);
        let orig_inner = read_slot(&e, inner_slot).await;
        assert_eq!(orig_inner[4], PageType::BtreeInner as u8);
        let mut damaged_inner = orig_inner.clone();
        let e0 = usize::from(u16::from_le_bytes([damaged_inner[64], damaged_inner[65]]));
        let klen = usize::from(u16::from_le_bytes([
            damaged_inner[e0],
            damaged_inner[e0 + 1],
        ]));
        damaged_inner[e0 + 4 + klen..e0 + 12 + klen].copy_from_slice(&r2.rows.get().to_le_bytes());
        write_sealed(&e, &codec, inner_slot, damaged_inner).await;
        let db = Database::open(e.clone(), config()).await.unwrap();
        let t1 = db.reopen(r1.table, &schema()).await.unwrap();
        assert_eq!(
            t1.index_entries(t1.nth(1), &[])
                .await
                .unwrap_err()
                .sqlstate(),
            SqlState::DATA_CORRUPTED
        );
        drop(t1);
        db.close().await.unwrap();
        write_sealed(&e, &codec, inner_slot, orig_inner).await;

        // 3. SYSTEM_ROOT names a HotRow page (`t2_hot_id`) as table 2's row-ID tree root.
        let t2_hot_id = find_table_hot_page(&e, &orig_leaf, r2.table).await;
        let sys_slot = slot_of(crate::system::SYSTEM_ROOT);
        let orig_sys = read_slot(&e, sys_slot).await;
        let mut damaged_sys = orig_sys.clone();
        let needle = r2.rows.get().to_le_bytes();
        let pos = damaged_sys[64..]
            .windows(8)
            .position(|w| w == needle)
            .unwrap()
            + 64;
        damaged_sys[pos..pos + 8].copy_from_slice(&t2_hot_id.get().to_le_bytes());
        write_sealed(&e, &codec, sys_slot, damaged_sys).await;
        let db = Database::open(e.clone(), config()).await.unwrap();
        assert_eq!(
            db.reopen(r2.table, &schema())
                .await
                .err()
                .unwrap()
                .sqlstate(),
            SqlState::DATA_CORRUPTED
        );
        db.close().await.unwrap();
        write_sealed(&e, &codec, sys_slot, orig_sys).await;

        // 4. Table 1's row-ID tree entry for `FIRST_ROW` points to `t2_hot_id` (owned by table 2).
        let db = Database::open(e.clone(), config()).await.unwrap();
        let pool = db.store().pool().clone();
        let tree = Tree::new(pool.clone(), r1.rows, Owner::table(r1.table).unwrap());
        let permit = pool.permit(SPLIT_PINS).await.unwrap();
        let mut val = 1_u64.to_le_bytes().to_vec();
        val.extend_from_slice(&t2_hot_id.get().to_le_bytes());
        tree.put(&permit, &1_u64.to_be_bytes(), &val).await.unwrap();
        drop(permit);
        let t1 = db.reopen(r1.table, &schema()).await.unwrap();
        assert_eq!(
            t1.get(FIRST_ROW).await.unwrap_err().sqlstate(),
            SqlState::DATA_CORRUPTED
        );
        drop(t1);
        db.close().await.unwrap();
    });
}

async fn setup_with_appended_wal(
    env: &SimEnv,
    record_header: columnite_wal::record::RecordHeader,
    record_body: Vec<u8>,
) {
    use columnite_sys::Disk;
    use columnite_sys::buf::AlignedBuf;
    use columnite_wal::record::{Seed, stamp};
    use columnite_wal::segment::file_name;

    let db = start(env).await;
    let table = db.create_table(schema()).await.unwrap();
    insert(&table, &row(1, "durable", Some(1.5))).await.unwrap();
    db.checkpoint().await.unwrap();
    drop(table);
    db.close().await.unwrap();

    let disk = env.disk();
    let mut manifests = Vec::new();
    for name in ["MANIFEST.a", "MANIFEST.b"] {
        let mf = disk.open(name).await.unwrap();
        let (n, mbuf) = disk.read_at(mf, 0, AlignedBuf::zeroed(4096)).await;
        assert_eq!(n.unwrap(), 4096);
        disk.close(mf).await.unwrap();
        manifests.push(crate::manifest::Manifest::decode(&mbuf).unwrap());
    }
    let manifest = manifests.into_iter().max_by_key(|m| m.sequence).unwrap();
    let (seg_no, offset) = manifest.log.geometry.locate(manifest.anchor.end);

    let mut raw_rec = Vec::new();
    record_header.append_to(&record_body, &mut raw_rec).unwrap();
    stamp(
        Seed::new(&manifest.log),
        &mut raw_rec,
        manifest.anchor.end,
        manifest.anchor.crc,
        manifest.anchor.end,
    );

    let wal_path = format!("wal/{}", file_name(seg_no));
    let wf = disk.open(&wal_path).await.unwrap();
    let seg_len = usize::try_from(disk.len(wf).await.unwrap()).unwrap();
    let (rn, mut seg) = disk.read_at(wf, 0, AlignedBuf::zeroed(seg_len)).await;
    assert_eq!(rn.unwrap(), seg_len);
    // Replace the post-checkpoint block padding filler with our crafted record
    // and zero the rest of the segment tail so WAL scan ends cleanly after it.
    seg[offset..].fill(0);
    seg[offset..offset + raw_rec.len()].copy_from_slice(&raw_rec);
    let (wn, _) = disk.write_at(wf, 0, seg).await;
    assert_eq!(wn.unwrap(), seg_len);
    disk.fsync(wf).await.unwrap();
    disk.close(wf).await.unwrap();
}

#[test]
fn redo_rejects_foreign_rm_on_space_page_and_impossible_checkpoint_record() {
    use columnite_buffer::mapping::{SPACE, space_slot};
    use columnite_hot::page::{INIT as HOT_INIT, RM_HOT, init_body};
    use columnite_wal::record::RecordHeader;

    // 1. A checkpoint record whose body is no value of the counter: the log leaves the body
    //    to recovery, which must not skip it.
    let ckpt_env = SimEnv::new(41, SimConfig::default());
    let ckpt = ckpt_env.clone();
    let ckpt_accepted = ckpt_env
        .block_on(async move {
            setup_with_appended_wal(&ckpt, RecordHeader::CHECKPOINT, vec![0; 8]).await;
            match Database::open(ckpt, config()).await {
                Ok(db) => {
                    let _ = db.close().await;
                    true
                }
                Err(e) => {
                    assert_eq!(e.sqlstate(), SqlState::DATA_CORRUPTED);
                    false
                }
            }
        })
        .unwrap();

    // 2. Foreign RM record (`RM_HOT::INIT` with `Base::Empty`) targeting `(SPACE, Slot(1))`:
    //    `Pool::redo` and `hot::plan_init` accept `(SPACE, Slot(1))`, turning the database's
    //    Space page into a `HotRow` page; `Database::open`, read queries, and even
    //    `db.checkpoint()` succeed (flushing `HotRow` permanently over `Slot(1)`), while
    //    `verify` (`columnitectl check`) and any subsequent allocation fail with `XX001`.
    let foreign_env = SimEnv::new(42, SimConfig::default());
    let foreign = foreign_env.clone();
    let (foreign_accepted, served_rows, verify_corrupt) = foreign_env
        .block_on(async move {
            let hot_init = init_body(
                Owner::table(TableId::new(1)).unwrap(),
                1,
                FIRST_ROW,
                16,
                &[column(DataType::Int8, false)],
            );
            // Prefix: page_id (SPACE) | slot (1) | flags (1 = Base::Empty)
            let mut page_body = SPACE.get().to_le_bytes().to_vec();
            page_body.extend_from_slice(&u32::try_from(space_slot().get()).unwrap().to_le_bytes());
            page_body.extend_from_slice(&1u32.to_le_bytes());
            page_body.extend_from_slice(&hot_init);
            let hdr = RecordHeader {
                rm: RM_HOT,
                kind: HOT_INIT,
                group_end: true,
                page_images: false,
                space: 0,
                txn: None,
            };
            setup_with_appended_wal(&foreign, hdr, page_body).await;
            match Database::open(foreign.clone(), config()).await {
                Ok(db) => {
                    let cluster_id = db.store().log().cluster_id;
                    let t = db.reopen(TableId::new(1), &schema()).await.unwrap();
                    let count = rows(&t).await.len();
                    drop(t);
                    db.checkpoint().await.unwrap();
                    let end = db.store().wal().insert_position();
                    db.close().await.unwrap();
                    let verify_err = crate::verify::verify(&foreign, cluster_id, end)
                        .await
                        .err()
                        .is_some_and(|e| e.sqlstate() == SqlState::DATA_CORRUPTED);
                    (true, count, verify_err)
                }
                Err(e) => {
                    assert_eq!(e.sqlstate(), SqlState::DATA_CORRUPTED);
                    (false, 0, false)
                }
            }
        })
        .unwrap();

    assert!(
        !ckpt_accepted && !foreign_accepted,
        "redo accepted forbidden records: impossible_checkpoint_accepted={ckpt_accepted}, \
         foreign_hot_on_space_accepted={foreign_accepted} \
         (served_rows={served_rows}, verify_corrupt={verify_corrupt})"
    );
}

fn build_killed_state() -> (SimEnv, Vec<(RowId, Row)>, Row, [u8; 16]) {
    use columnite_sys::sim::DiskFaults;

    let sim_cfg = SimConfig {
        max_io_latency_ns: 200_000,
        ..SimConfig::default()
    };
    let env = SimEnv::new(77, sim_cfg);
    let sim = env.clone();
    let (expected, extra_row, cluster_id) = env
        .block_on(async move {
            let db = start(&sim).await;
            let cluster_id = db.store().log().cluster_id;
            let table = db.create_table(schema()).await.unwrap();
            for n in 1..=8 {
                insert(&table, &row(n, "init", Some(f64::from(n))))
                    .await
                    .unwrap();
            }
            db.checkpoint().await.unwrap();

            for n in 9..=16 {
                insert(&table, &row(n, "after", Some(f64::from(n))))
                    .await
                    .unwrap();
            }
            let big = "m".repeat(1900);
            for n in 1..=6 {
                update(
                    &table,
                    RowId::new(n),
                    &[(1, Datum::Text(big.as_str().into()))],
                )
                .await
                .unwrap()
                .unwrap();
            }
            update(&table, RowId::new(10), &[(1, Datum::Text("edited".into()))])
                .await
                .unwrap();
            let del = table.delete(RowId::new(11)).await.unwrap();
            assert!(table.confirm(del).await.unwrap());
            let acked = rows(&table).await;

            // Arm 100% fsync failure and append one unconfirmed row so its WAL write
            // lands in the OS page cache (`current`) while `fsync` fails (`durable`
            // lacks/tears it and `pending` is drained, Linux errseq semantics).
            sim.sim_disk().set_faults(DiskFaults {
                fsync_error_ppm: 1_000_000,
                ..DiskFaults::default()
            });
            let extra = row(999, "unconfirmed-page-cache", Some(999.0));
            if let Ok(unconfirmed) = table.insert(&extra).await {
                let _ = table.confirm(unconfirmed).await;
            }
            (acked, extra, cluster_id)
        })
        .unwrap();
    env.kill();
    env.sim_disk().set_faults(DiskFaults::default());
    // Also corrupt one manifest copy so recovery must repair it before WAL redo.
    assert!(env.sim_disk().corrupt("MANIFEST.a", 120, 3));
    (env, expected, extra_row, cluster_id)
}

#[test]
fn crash_and_kill_at_every_io_of_recovery_preserves_acknowledged_rows() {
    use columnite_sys::sim::DiskFaults;

    // Measure how many I/Os a full recovery + prepare takes on this killed state.
    let total_recovery_ios = {
        let (env, _, _, _) = build_killed_state();
        let before = env.sim_disk().io_count();
        let sim = env.clone();
        env.block_on(async move {
            let db = Database::open(sim, config()).await.unwrap();
            db.close().await.unwrap();
        })
        .unwrap();
        env.sim_disk().io_count() - before
    };
    assert!(
        total_recovery_ios >= 10,
        "too few recovery I/Os: {total_recovery_ios}"
    );

    // Interrupt `Database::open` at EVERY I/O `k` in `1..=total_recovery_ios` with both
    // power loss (`crash`) and process death (`kill`), then recover cleanly and verify.
    for recovery_kill in [false, true] {
        for k in 1..=total_recovery_ios {
            let (env, acked, extra_row, cluster_id) = build_killed_state();
            let base_io = env.sim_disk().io_count();
            env.sim_disk().set_faults(DiskFaults {
                crash_after_io: Some(base_io + k),
                torn_ppm: 1_000_000,
                strict_dir_sync: true,
                ..DiskFaults::default()
            });
            let e1 = env.clone();
            let first_open = env
                .block_on(async move {
                    match Database::open(e1, config()).await {
                        Ok(db) => {
                            let _ = db.close().await;
                            true
                        }
                        Err(_) => false,
                    }
                })
                .unwrap();
            if recovery_kill {
                env.kill();
            } else {
                env.crash();
            }
            env.sim_disk().set_faults(DiskFaults::default());

            let e2 = env.clone();
            let (recovered, open_end) = env
                .block_on(async move {
                    let db = Database::open(e2, config()).await.unwrap_or_else(|err| {
                        panic!(
                            "failed to open after interrupted recovery at I/O {k}/{total_recovery_ios} \
                             (recovery_kill={recovery_kill}, first_open={first_open}): {err}"
                        )
                    });
                    let open_end = db.store().wal().insert_position();
                    let summary = checked(&db).await.unwrap();
                    let table = db.reopen(TableId::new(1), &schema()).await.unwrap();
                    let found = rows(&table).await;
                    assert_eq!(summary.rows, found.len() as u64);

                    let max_seen = found.iter().map(|(id, _)| *id).max().unwrap();
                    let fresh = insert(&table, &row(2000, "post-recovery", None))
                        .await
                        .unwrap();
                    assert!(fresh > max_seen, "reused RowId {fresh} <= {max_seen}");

                    db.checkpoint().await.unwrap();
                    let verify_end = db.store().wal().insert_position();
                    drop(table);
                    db.close().await.unwrap();
                    (found, open_end.max(verify_end))
                })
                .unwrap();

            if recovered.len() == acked.len() {
                assert_eq!(recovered, acked, "k={k} kill={recovery_kill}");
            } else {
                assert_eq!(
                    recovered.len(),
                    acked.len() + 1,
                    "k={k} kill={recovery_kill}"
                );
                assert_eq!(
                    &recovered[..acked.len()],
                    &acked[..],
                    "k={k} kill={recovery_kill}"
                );
                assert_eq!(
                    recovered.last().unwrap().1,
                    extra_row,
                    "k={k} kill={recovery_kill}"
                );
            }

            let e3 = env.clone();
            env.block_on(async move {
                let report = crate::verify::verify(&e3, cluster_id, open_end)
                    .await
                    .unwrap();
                assert_eq!(report.tables.rows, (recovered.len() + 1) as u64);
            })
            .unwrap();
        }
    }
}

/// Only the system root has the system root's type, and the system root no
/// other (broad review A2).
#[test]
fn the_system_root_type_belongs_to_its_page() {
    use columnite_buffer::page::{Owner, PageType};
    let page_of = |id: u64, kind: PageType| {
        let mut bytes = vec![0_u8; PAGE_SIZE];
        let mut page = PageMut::empty(&mut bytes, PageId::new(id)).unwrap();
        page.set_kind(kind, Owner::SYSTEM);
        bytes
    };
    let elsewhere = page_of(5, PageType::SystemRoot);
    let problem = crate::database::check(Page::from_bytes(&elsewhere).unwrap());
    assert_eq!(problem, Some("only the system root has its type"));
    let rows = page_of(SYSTEM_ROOT.get(), PageType::HotRow);
    let problem = crate::database::check(Page::from_bytes(&rows).unwrap());
    assert_eq!(problem, Some("only the system root has its type"));
}

#[test]
fn pool_growth_starves_shared_wal_budget() {
    run(|e| async move {
        // Populate ~200 hot pages (> 1 chunk of 128 frames), checkpoint, and close cleanly.
        let db = start(&e).await;
        let table = db.create_table(schema()).await.unwrap();
        let payload = "p".repeat(1500);
        for n in 0..1900 {
            insert(&table, &row(n, &payload, Some(f64::from(n))))
                .await
                .unwrap();
        }
        db.checkpoint().await.unwrap();
        drop(table);
        db.close().await.unwrap();

        // Measure the WAL's resting reservation (`fixed`) on a clean open, then set a real
        // `Limit::Bytes` budget with room for `fixed` + 2 chunks (256 frames = 4 MiB) of cache,
        // while `max_frames` allows up to 512 frames.
        let probe_budget = MemoryBudget::root("probe", Limit::Unlimited);
        // Adapted: with the frames of the bounded opening, so that its peak
        // is the bounded one's (broad review B2).
        let probe = Database::open(
            e.clone(),
            Config {
                budget: probe_budget.clone(),
                max_frames: 512,
                checkpoints: crate::store::Checkpoints::OFF,
                free_trees: true,
                ..config()
            },
        )
        .await
        .unwrap();
        // `prepare` pinned `SYSTEM_ROOT`, allocating one chunk of frames.
        let chunk_bytes = 128 * PAGE_SIZE;
        let wal_fixed = probe_budget.used() - chunk_bytes;
        probe.close().await.unwrap();
        assert_eq!(probe_budget.used(), 0);

        // Adapted: the opening needs more than the running log (the replay
        // of a group, broad review B2), so the limit lets it open.
        let limit = (wal_fixed + 2 * chunk_bytes).max(probe_budget.peak());
        let budget = MemoryBudget::root("bounded", Limit::Bytes(limit));
        let db = Database::open(
            e.clone(),
            Config {
                budget: budget.clone(),
                max_frames: 512,
                checkpoints: crate::store::Checkpoints::OFF,
                free_trees: true,
                ..config()
            },
        )
        .await
        .unwrap();
        let table = db.reopen(TableId::new(1), &schema()).await.unwrap();

        // A read-only table scan warms 256 frames (4 MiB) of clean, evictable cache pages,
        // consuming the shared budget down to 0 bytes remaining.
        assert_eq!(rows(&table).await.len(), 1900);
        assert!(limit - budget.used() < chunk_bytes, "{}", budget.used());

        // Even with 4 MiB of clean evictable cache frames in `Pool`, `Wal::credit` and
        // `Database::checkpoint` must still succeed rather than failing permanently with 53200.
        let ins_res = insert(&table, &row(99_999, "after_scan", None)).await;
        let ckpt_res = db.checkpoint().await;
        drop(table);
        let _ = db.close().await;

        assert!(
            ins_res.is_ok() && ckpt_res.is_ok(),
            "Pool greedily consumed shared MemoryBudget ({limit} B), starving writes and checkpoints:\n\
             insert={ins_res:?}\ncheckpoint={ckpt_res:?}"
        );
    });
}

#[test]
fn close_after_io_error_releases_budget_and_handles() {
    use columnite_sys::sim::DiskFaults;

    run(|e| async move {
        let budget = MemoryBudget::root("bounded_close", Limit::Bytes(32 << 20));
        create(e.clone(), Geometry::new(1 << 20).unwrap(), &budget)
            .await
            .unwrap();
        let db = Database::open(
            e.clone(),
            Config {
                budget: budget.clone(),
                max_frames: 256,
                ..config()
            },
        )
        .await
        .unwrap();
        let table = db.create_table(schema()).await.unwrap();
        for n in 0..20 {
            insert(&table, &row(n, "ok", None)).await.unwrap();
        }
        assert!(budget.used() > 0);

        // Inject guaranteed fsync failure so the WAL flusher stops the engine with IO_ERROR.
        e.sim_disk().set_faults(DiskFaults {
            fsync_error_ppm: 1_000_000,
            ..DiskFaults::default()
        });
        let wal = db.store().wal().clone();
        let err = insert(&table, &row(99, "boom", None)).await.unwrap_err();
        assert_eq!(err.sqlstate(), SqlState::IO_ERROR, "{err}");
        drop(table);

        // Keep a cloned `Wal` handle alive across `db.close()`: `Wal::close` must explicitly
        // release its reservation and buffers even on an error path, and all files must close.
        e.sim_disk().set_faults(DiskFaults::default());
        let close_err = db.close().await.unwrap_err();
        assert_eq!(close_err.sqlstate(), SqlState::IO_ERROR, "{close_err}");
        assert_eq!(
            budget.used(),
            0,
            "MemoryBudget leaked {} bytes after close() while a Wal handle lived",
            budget.used()
        );
        drop(wal);

        // Reopening under the same bounded budget must succeed cleanly with the 20 durable rows.
        let reopened = Database::open(
            e.clone(),
            Config {
                budget: budget.clone(),
                max_frames: 256,
                ..config()
            },
        )
        .await
        .unwrap();
        let table = reopened.reopen(TableId::new(1), &schema()).await.unwrap();
        assert!(rows(&table).await.len() >= 20);
        drop(table);
        reopened.close().await.unwrap();
        assert_eq!(budget.used(), 0);
    });
}

#[test]
fn pool_close_retains_frame_reservations_while_table_handle_lives() {
    run(|e| async move {
        let budget = MemoryBudget::root("pool_close", Limit::Bytes(32 << 20));
        create(e.clone(), Geometry::new(1 << 20).unwrap(), &budget)
            .await
            .unwrap();
        let db = Database::open(
            e.clone(),
            Config {
                budget: budget.clone(),
                max_frames: 128,
                ..config()
            },
        )
        .await
        .unwrap();
        let table = db.create_table(schema()).await.unwrap();
        insert(&table, &row(1, "held", None)).await.unwrap();

        // A concurrent client task still holding a `Table` clone after `db.close()` completes
        // receives `ADMIN_SHUTDOWN`, yet `Pool::close` never clears `state.frames` or `state.memory`.
        db.close().await.unwrap();
        let used_after_close = budget.used();
        drop(table);
        assert_eq!(
            used_after_close, 0,
            "Pool::close retained {used_after_close} B of frames/reservations after db.close() finished"
        );
    });
}

/// What the log can need is reserved when it opens: a budget that the pool
/// has filled afterwards refuses no write and no checkpoint (broad review
/// B2).
#[test]
fn a_full_budget_refuses_no_write_and_no_checkpoint() {
    run(|e| async move {
        let budget = MemoryBudget::root("full", Limit::Unlimited);
        let c = Config {
            budget: budget.clone(),
            max_frames: 512,
            ..config()
        };
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        let db = Database::open(e.clone(), c).await.unwrap();
        let table = db.create_table(schema()).await.unwrap();
        // The log grows its groups only to what it reserved at the opening.
        budget.set_limit(Limit::Bytes(budget.used()));
        for n in 0..200 {
            insert(&table, &row(n, &"f".repeat(1500), None))
                .await
                .unwrap();
        }
        db.checkpoint().await.unwrap();
        assert_eq!(rows(&table).await.len(), 200);
        drop(table);
        db.close().await.unwrap();
        assert_eq!(budget.used(), 0);
    });
}

/// The memory for versions is reserved before recovery lets the pool grow, so
/// a database that has opened with a budget opens with it after a crash too.
#[test]
fn recovery_leaves_the_memory_for_versions() {
    let env = SimEnv::new(1, SimConfig::default());
    let small = |limit| Config {
        versions: 8 << 20,
        max_frames: 1024,
        budget: MemoryBudget::root("tight", limit),
        // So recovery needs more pages than the pool begins with.
        checkpoints: crate::store::Checkpoints::OFF,
        free_trees: true,
        ..config()
    };
    let e = env.clone();
    let limit = env.block_on(async move {
        let c = small(Limit::Unlimited);
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        let db = Database::open(e.clone(), c.clone()).await.unwrap();
        // Recovery needs 3 MiB more for a while. Without the reservation the
        // pool would take 4 MiB for its pages, and keep them.
        let limit = c.budget.used() + (7 << 19);
        let table = db.create_table(schema()).await.unwrap();
        for n in 0..2500 {
            let answer = insert(&table, &row(n, &"f".repeat(2000), None)).await;
            answer.unwrap();
        }
        limit
    });
    let limit = limit.unwrap();
    env.crash();
    let e = env.clone();
    let done = env.block_on(async move {
        let c = small(Limit::Bytes(limit));
        let budget = c.budget.clone();
        let db = Database::open(e, c).await.unwrap();
        let table = db.reopen(1.into(), &schema()).await.unwrap();
        assert_eq!(rows(&table).await.len(), 2500);
        drop(table);
        db.close().await.unwrap();
        assert_eq!(budget.used(), 0);
    });
    done.unwrap();
}

/// A table without indexes of texts that cannot be null.
fn texts(columns: usize) -> Schema {
    Schema {
        version: 1,
        columns: numbered(vec![column(DataType::Text, false); columns]),
        indexes: Vec::new(),
    }
}

/// An update whose old and new values do not fit beside an image of the page
/// is preceded by a compaction, and the row stays where it is (P2-A2).
#[test]
fn a_long_update_stays_in_its_page() {
    run(|e| async move {
        let db = start(&e).await;
        let table = db.create_table(texts(7)).await.unwrap();
        let text = |letter: &str| Datum::Text(letter.repeat(hot::MAX_VALUE).into());
        let mut row = vec![text("a"); 7];
        let id = insert(&table, &row).await.unwrap();
        for letter in ["b", "c"] {
            let values: Vec<_> = (0..7).map(|c| (c, text(letter))).collect();
            let body = hot::update_body(0, &values, &row);
            assert_eq!(change_len(body.len()), None);
            // Right after a checkpoint the page needs an image.
            db.store().checkpoint().await.unwrap();
            assert_eq!(update(&table, id, &values).await, Ok(Some(id)));
            row = vec![text(letter); 7];
            assert_eq!(get(&table, id).await.as_ref(), Some(&row));
        }
        assert_eq!(update(&table, id, &[]).await, Ok(Some(id)));
        drop(table);
        db.close().await.unwrap();
        let db = Database::open(e.clone(), config()).await.unwrap();
        let roots = db.tables().await.unwrap().remove(0);
        let table = db.reopen(roots.table, &texts(7)).await.unwrap();
        assert_eq!(rows(&table).await, [(id, row)]);
        assert_eq!(checked(&db).await.unwrap().rows, 1);
        drop(table);
        db.close().await.unwrap();
    });
}

/// On a full page a text of the same length or a shorter one stays, and one
/// that grows moves its row to another page.
#[test]
fn only_growth_moves_a_row_from_a_full_page() {
    run(|e| async move {
        let db = start(&e).await;
        let table = db.create_table(texts(1)).await.unwrap();
        let text = |letter: &str, len| Datum::Text(letter.repeat(len).into());
        for _ in 0..12 {
            insert(&table, &[text("a", 2000)]).await.unwrap();
        }
        let first = FIRST_ROW;
        for (letter, len) in [("b", 2000), ("c", 1990), ("d", 2000)] {
            let new = [(0, text(letter, len))];
            assert_eq!(update(&table, first, &new).await, Ok(Some(first)));
        }
        let new = [(0, text("e", hot::MAX_VALUE))];
        let mut moved = 0;
        for (id, _) in rows(&table).await {
            let now = update(&table, id, &new).await.unwrap().unwrap();
            moved += u32::from(now != id);
            assert_eq!(get(&table, now).await.unwrap(), [new[0].1.clone()]);
        }
        assert!(moved > 0);
        assert_eq!(rows(&table).await.len(), 12);
        checked(&db).await.unwrap();
        drop(table);
        db.close().await.unwrap();
    });
}

/// A page of rows of format 1 is one of another release, not damage.
#[test]
fn hot_rows_of_format_1_are_not_supported() {
    run(|e| async move {
        let db = start(&e).await;
        let cluster = db.store().log().cluster_id;
        let table = db.create_table(texts(1)).await.unwrap();
        let row = [Datum::Text("a".into())];
        insert(&table, &row).await.unwrap();
        drop(table);
        db.close().await.unwrap();
        let hot_row = columnite_buffer::page::PageType::HotRow;
        tamper_page_where(
            &e,
            cluster,
            |h, _| h.page_type == hot_row,
            |page| {
                assert_eq!(page[6..8], [2, 0]);
                page[6] = 1;
            },
        )
        .await;
        let db = Database::open(e.clone(), config()).await.unwrap();
        let roots = db.tables().await.unwrap().remove(0);
        let error = match db.reopen(roots.table, &texts(1)).await {
            Ok(table) => table.get(FIRST_ROW).await.err().unwrap().sqlstate(),
            Err(error) => error.sqlstate(),
        };
        assert_eq!(error, SqlState::FEATURE_NOT_SUPPORTED);
    });
}

/// A table keeps the IDs of its columns: another number is another column.
#[test]
fn column_ids_are_on_the_pages() {
    let gaps = |ids: [u16; 2]| Schema {
        version: 1,
        columns: ids
            .map(|id| Column {
                id,
                ..column(DataType::Int4, false)
            })
            .to_vec(),
        indexes: vec![],
    };
    run(move |e| async move {
        let c = config();
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        let db = Database::open(e.clone(), c.clone()).await.unwrap();
        let table = db.create_table(gaps([2, 7])).await.unwrap();
        let row = [Datum::Int4(1), Datum::Int4(2)];
        let id = table.insert(&row).await.unwrap();
        let id = table.confirm(id).await.unwrap();
        let other = db.table(table.id(), &gaps([2, 8]), &[]).await.err();
        assert_eq!(other, Some(TableError::Schema));
        let number = table.id();
        drop(table);
        db.close().await.unwrap();
        let db = Database::open(e, c).await.unwrap();
        for wrong in [[1, 2], [2, 8]] {
            let other = db.table(number, &gaps(wrong), &[]).await.err();
            assert_eq!(other, Some(TableError::Schema));
        }
        let table = db.table(number, &gaps([2, 7]), &[]).await.unwrap();
        let found = table.get(id).await.unwrap();
        assert_eq!(table.confirm(found).await.unwrap(), Some(row.to_vec()));
        drop(table);
        db.close().await.unwrap();
    });
}

/// The tables of the catalog are there from the beginning, always with the
/// same IDs, and an opening that expects them finds exactly them.
#[test]
fn first_tables_come_with_the_system_root() {
    run(|e| async move {
        let c = config();
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        let open = async |system: &[usize]| Database::open_with(e.clone(), config(), system).await;
        let db = open(&[2, 1]).await.unwrap();
        let there = db.tables().await.unwrap();
        let there: Vec<_> = there.iter().map(|t| (t.table, t.index_ids())).collect();
        let ids = |ids: &[u32]| ids.iter().copied().map(IndexId::new).collect::<Vec<_>>();
        let first = [
            (TableId::new(1), ids(&[1, 2])),
            (TableId::new(2), ids(&[3])),
        ];
        assert_eq!(there, first);
        let more = db.create_table(schema()).await.unwrap();
        assert_eq!(more.id(), TableId::new(3));
        assert_eq!(more.current_indexes()[0].0, IndexId::new(4));
        // They are tables like others.
        let own = Schema {
            indexes: vec![index(&[(0, false)], true)],
            ..schema()
        };
        let second = db.table(TableId::new(2), &own, &ids(&[3])).await.unwrap();
        let id = insert(&second, &row(1, "one", None)).await.unwrap();
        checked(&db).await.unwrap();
        drop((more, second));
        db.close().await.unwrap();

        for other in [&[2, 2][..], &[1, 1], &[3, 1], &[2, 1, 0], &[2, 0]] {
            let refused = open(other).await.err().unwrap();
            assert_eq!(refused, TableError::Damaged(SYSTEM_ROOT), "{other:?}");
        }
        let db = open(&[2, 1]).await.unwrap();
        let second = db.table(TableId::new(2), &own, &ids(&[3])).await.unwrap();
        assert_eq!(get(&second, id).await, Some(row(1, "one", None)));
        // One without its index is damaged.
        db.drop_index(&second, IndexId::new(3)).await.unwrap();
        drop(second);
        db.close().await.unwrap();
        let refused = open(&[2, 1]).await.err().unwrap();
        assert_eq!(refused, TableError::Damaged(SYSTEM_ROOT));
        open(&[]).await.unwrap().close().await.unwrap();
    });
}

/// A crash at any time in the first opening leaves all of the first tables or
/// none, and the next opening finds or makes them.
#[test]
fn a_crash_in_the_first_opening() {
    let mut found = [0, 0];
    for micros in (0..4000).step_by(100) {
        let env = SimEnv::new(micros, SimConfig::default());
        let e = env.clone();
        env.block_on(async move {
            let c = config();
            create(e.clone(), c.geometry, &c.budget).await.unwrap();
            let opening = e.clone();
            e.spawn(async move {
                let opened = Database::open_with(opening, config(), &[2, 1]).await;
                opened.map(drop)
            });
            e.sleep(std::time::Duration::from_micros(micros)).await;
        })
        .unwrap();
        env.crash();
        let e = env.clone();
        let made = env.block_on(async move {
            // This one is refused if there is anything, and else makes its own.
            if let Ok(db) = Database::open_with(e.clone(), config(), &[1]).await {
                assert_eq!(db.tables().await.unwrap().len(), 1);
                db.close().await.unwrap();
                return false;
            }
            let db = Database::open_with(e, config(), &[2, 1]).await.unwrap();
            assert_eq!(db.tables().await.unwrap().len(), 2);
            checked(&db).await.unwrap();
            db.close().await.unwrap();
            true
        });
        found[usize::from(made.unwrap())] += 1;
    }
    assert!(found[0] > 0 && found[1] > 0, "{found:?}");
}

/// Nothing of a dropped table stays in memory but what its clients hold, and
/// a handle takes no more index entries.
#[test]
fn a_dropped_table_is_forgotten() {
    run(|e| async move {
        let db = start(&e).await;
        let table = db.create_table(schema()).await.unwrap();
        insert(&table, &row(1, "a", None)).await.unwrap();
        assert_eq!(db.tables.borrow().len(), 1);
        db.drop_table(&table).await.unwrap();
        db.quiet().await;
        assert!(db.tables.borrow().is_empty());
        assert!(table.takes_no_entries());
        db.close().await.unwrap();
    });
}

/// Two tables, of which only the first one stays, with one row or none. The
/// pages of the second one are on the list of free pages. Then the last ID on
/// the first list page, which the next allocation takes, is `target`.
async fn setup_with_a_used_page_on_the_list(
    e: &SimEnv,
    with_row: bool,
    target: impl AsyncFnOnce(&Database<SimEnv>) -> PageId,
) {
    let plain = Schema {
        indexes: vec![],
        ..schema()
    };
    let db = start(e).await;
    let kept = db.create_table(plain.clone()).await.unwrap();
    if with_row {
        insert(&kept, &row(1, "kept", None)).await.unwrap();
    }
    let dropped = db.create_table(schema()).await.unwrap();
    insert(&dropped, &row(1, "gone", None)).await.unwrap();
    db.drop_table(&dropped).await.unwrap();
    drop(dropped);
    e.sleep(std::time::Duration::from_secs(5)).await;
    let target = target(&db).await;
    db.checkpoint().await.unwrap();
    let cluster_id = db.store().log().cluster_id;
    drop(kept);
    db.close().await.unwrap();
    tamper_page_where(
        e,
        cluster_id,
        |_, b| b[4] == 8,
        |b| {
            let last = (48..PAGE_SIZE - 8)
                .step_by(8)
                .take_while(|&at| b[at..at + 8] != [0; 8])
                .last()
                .expect("an empty list");
            b[last..last + 8].copy_from_slice(&target.get().to_le_bytes());
        },
    )
    .await;
}

/// Question 11: the free list names the root of a table's tree of rows. The
/// first row of that table needs a page while the same root is pinned. It
/// gets one from the end of the file (P2-A14).
#[test]
fn review_b1_free_list_that_names_a_pinned_page_must_not_panic() {
    run(|e| async move {
        let root = async |db: &Database<SimEnv>| db.tables().await.unwrap()[0].rows;
        setup_with_a_used_page_on_the_list(&e, false, root).await;
        let db = Database::open(e.clone(), config()).await.unwrap();
        let plain = Schema {
            indexes: vec![],
            ..schema()
        };
        let table = db.reopen(TableId::new(1), &plain).await.unwrap();
        insert(&table, &row(1, "one", None)).await.unwrap();
        assert_eq!(db.space().await.unwrap().distrusted, 1);
        checked(&db).await.unwrap();
        db.close().await.unwrap();
    });
}

/// A page with rows of the first table.
async fn page_of_rows(db: &Database<SimEnv>) -> PageId {
    let owner = Owner::table(TableId::new(1)).unwrap().raw();
    let permit = db.store().pool().permit(1).await.unwrap();
    for id in (2..64).map(PageId::new) {
        let pin = permit.page(id).await.unwrap();
        let is_it = |p: columnite_buffer::access::Page<'_>| {
            p.page_type() == Some(columnite_buffer::page::PageType::HotRow) && p.owner() == owner
        };
        if pin.read(is_it).unwrap() {
            return id;
        }
    }
    panic!("no page of rows");
}

/// Question 11: the free list names a page of rows of another table. The check
/// of the files finds it.
#[test]
fn review_b1_a_free_page_with_rows_is_found_by_the_check() {
    run(|e| async move {
        setup_with_a_used_page_on_the_list(&e, true, page_of_rows).await;
        let manifests = crate::manifests::Manifests::open(e.clone(), config().geometry)
            .await
            .unwrap();
        let (id, end) = (manifests.log().cluster_id, Lsn::new(u64::MAX));
        let found = crate::verify::verify(&e, id, end).await;
        let error = found.unwrap_err().to_string();
        assert!(error.contains("it is free, but used"), "{error}");
    });
}

/// Question 11: the system root says that the next index has the highest
/// number there is. A table without an index does not need one.
#[test]
fn review_b1_highest_next_index_must_not_panic() {
    run(|e| async move {
        let db = start(&e).await;
        db.checkpoint().await.unwrap();
        let cluster_id = db.store().log().cluster_id;
        db.close().await.unwrap();
        tamper_page_where(
            &e,
            cluster_id,
            |_, b| b[4] == 7,
            |b| b[36..40].copy_from_slice(&u32::MAX.to_le_bytes()),
        )
        .await;
        let error = match Database::open(e.clone(), config()).await {
            Err(error) => error.sqlstate(),
            Ok(db) => {
                let plain = Schema {
                    indexes: vec![],
                    ..schema()
                };
                match db.create_table(plain).await {
                    Err(error) => error.sqlstate(),
                    Ok(_) => return,
                }
            }
        };
        assert_eq!(error, SqlState::DATA_CORRUPTED);
    });
}

/// Question 13: a unique violation fails the transaction, what follows gets
/// `25P02`, and a savepoint brings it back with what was before.
#[test]
fn review_b1_a_unique_violation_leaves_what_a_savepoint_had() {
    run(|e| async move {
        let db = start(&e).await;
        let table = db.create_table(schema()).await.unwrap();
        let mut t = db.begin(Level::ReadCommitted);
        table.insert_in(&mut t, &row(1, "one", None)).await.unwrap();
        let savepoint = t.savepoint().unwrap();
        table.insert_in(&mut t, &row(2, "two", None)).await.unwrap();
        let error = table.insert_in(&mut t, &row(1, "x", None)).await;
        let error = error.unwrap_err().sqlstate();
        assert_eq!(error, SqlState::UNIQUE_VIOLATION);
        assert!(t.has_failed());
        let error = table.insert_in(&mut t, &row(3, "x", None)).await;
        assert_eq!(error.unwrap_err().sqlstate().as_str(), "25P02");
        t.rollback_to(savepoint).await.unwrap();
        table
            .insert_in(&mut t, &row(4, "four", None))
            .await
            .unwrap();
        t.commit().await.unwrap();
        let found: Vec<_> = rows(&table)
            .await
            .into_iter()
            .map(|r| r.1[0].clone())
            .collect();
        assert_eq!(found, [Datum::Int4(1), Datum::Int4(4)]);
        // The key of the row that was undone is free again.
        insert(&table, &row(2, "again", None)).await.unwrap();
        checked(&db).await.unwrap();
        drop(table);
        db.close().await.unwrap();
    });
}

/// Follow-up review B1F (Q11): the free list names a page of rows of the same
/// table, which nobody has pinned. An open transaction has deleted its rows, so
/// it still holds their bytes, when an insert gets the page as a new one.
async fn insert_into_a_page_that_undo_needs(e: SimEnv, deleted: u64) {
    let plain = || Schema {
        indexes: vec![],
        ..schema()
    };
    let long = "x".repeat(2000);
    let db = start(&e).await;
    let table = db.create_table(plain()).await.unwrap();
    for n in 1..20 {
        insert(&table, &row(n, &long, None)).await.unwrap();
    }
    let dropped = db.create_table(schema()).await.unwrap();
    db.drop_table(&dropped).await.unwrap();
    drop(dropped);
    e.sleep(std::time::Duration::from_secs(5)).await;
    let target = {
        let owner = Owner::table(TableId::new(1)).unwrap().raw();
        let permit = db.store().pool().permit(1).await.unwrap();
        let mut found = None;
        for id in (2..64).map(PageId::new) {
            let Ok(pin) = permit.page(id).await else {
                break;
            };
            let has_first = |page: columnite_buffer::access::Page<'_>| {
                let first = |hot: hot::HotPage<'_>| hot.base() == FIRST_ROW;
                page.owner() == owner && hot::HotPage::open(page).is_some_and(first)
            };
            if pin.read(has_first).unwrap() {
                found = Some(id);
            }
        }
        found.expect("no page of rows")
    };
    db.checkpoint().await.unwrap();
    let cluster_id = db.store().log().cluster_id;
    drop(table);
    db.close().await.unwrap();
    tamper_page_where(
        &e,
        cluster_id,
        |_, b| b[4] == 8,
        |b| {
            // The last one on the first list page goes first.
            let count = usize::from(u16::from_le_bytes([b[28], b[29]]));
            let at = 48 + 8 * (count - 1);
            b[at..at + 8].copy_from_slice(&target.get().to_le_bytes());
        },
    )
    .await;
    let db = Database::open(e.clone(), config()).await.unwrap();
    let table = db.reopen(TableId::new(1), &plain()).await.unwrap();
    let mut t = db.begin(Level::ReadCommitted);
    let statement = t.statement().unwrap();
    for id in 1..=deleted {
        let done = table.delete_in(&mut t, &statement, id.into()).await;
        done.unwrap();
    }
    for n in 100..120 {
        let done = table.insert_in(&mut t, &row(n, &long, None)).await;
        if let Err(error) = done {
            assert_eq!(error.sqlstate(), SqlState::DATA_CORRUPTED, "{error}");
            break;
        }
    }
    // The server must go on for others, and the next opening too.
    let wal = db.store().wal();
    wal.wait_durable(wal.last_group_end()).await.unwrap();
    let _ = t.rollback().await;
    let other = db.create_table(plain()).await.map(|_| ());
    drop((statement, table));
    let _ = db.close().await;
    let again = Database::open(e.clone(), config()).await.map(|_| ());
    assert_eq!((other, again), (Ok(()), Ok(())));
}

#[test]
fn review_b1f_a_free_page_that_undo_needs_must_not_panic() {
    run(|e| insert_into_a_page_that_undo_needs(e, 8));
}

/// The same with a little less to hold, so that only the rollback notices.
#[test]
fn review_b1f_a_free_page_that_undo_needs_must_not_stop_all() {
    run(|e| insert_into_a_page_that_undo_needs(e, 7));
}

/// Follow-up review B1F (Q11, Q13): all index IDs but one are given out. What
/// needs more is refused, and nothing gets onto the system root that the next
/// opening would refuse.
#[test]
fn review_b1f_the_last_index_id() {
    run(|e| async move {
        let db = start(&e).await;
        db.checkpoint().await.unwrap();
        let cluster_id = db.store().log().cluster_id;
        db.close().await.unwrap();
        let next = (1_u32 << 31) - 1;
        tamper_page_where(
            &e,
            cluster_id,
            |_, b| b[4] == 7,
            |b| b[36..40].copy_from_slice(&next.to_le_bytes()),
        )
        .await;
        let plain = Schema {
            indexes: vec![],
            ..schema()
        };
        let db = Database::open(e.clone(), config()).await.unwrap();
        let refused = db.create_table(schema()).await.map(|_| ());
        assert_eq!(refused, Err(TableError::TooManyTables));
        let table = db.create_table(plain.clone()).await.unwrap();
        insert(&table, &row(1, "one", None)).await.unwrap();
        let on = || index(&[(0, false)], true);
        assert_eq!(db.create_index(&table, on()).await, Ok(IndexId::new(next)));
        let refused = db.create_index(&table, on()).await;
        assert_eq!(refused, Err(TableError::TooManyTables));
        drop(table);
        db.checkpoint().await.unwrap();
        db.close().await.unwrap();
        let db = Database::open(e.clone(), config()).await.unwrap();
        // The next one is 2^31 now: all are given out, which is no damage.
        assert_eq!(db.tables().await.unwrap().len(), 1);
        db.create_table(plain).await.unwrap();
        db.close().await.unwrap();
    });
}

/// P2-A14: whoever allocates takes no page that is in use, whatever the list
/// says, and it goes on, also after an opening.
#[test]
fn a_listed_page_in_use_is_not_taken() {
    let plain = || Schema {
        indexes: vec![],
        ..schema()
    };
    run(move |e| async move {
        setup_with_a_used_page_on_the_list(&e, true, page_of_rows).await;
        let old = Some(row(1, "kept", None));
        for round in 1..3 {
            let db = Database::open(e.clone(), config()).await.unwrap();
            let first = db.reopen(TableId::new(1), &plain()).await.unwrap();
            // Somebody is about to drop that table, and does not in the end.
            let mut t = db.begin(Level::ReadCommitted);
            db.drop_table_in(&mut t, &first).await.unwrap();
            // Roots, pages of rows and splits of two indexes.
            let other = db.create_table(schema()).await.unwrap();
            let before = db.space().await.unwrap().distrusted;
            assert!(before > 0);
            let long = "x".repeat(500);
            for n in 0..200 {
                let text = format!("{n:03}{long}");
                insert(&other, &row(n, &text, None)).await.unwrap();
            }
            let now = db.space().await.unwrap();
            assert!(now.distrusted > before + 10 && now.free > 0, "{now:?}");
            t.rollback().await.unwrap();
            let seen = first.get(FIRST_ROW).await.unwrap();
            assert_eq!(seen.peek().clone(), old, "round {round}");
            assert_eq!(db.check_owners().await, Ok(None));
            assert_eq!(checked(&db).await.unwrap().rows, 1 + 200 * round);
            drop((first, other));
            db.close().await.unwrap();
        }
    });
}

/// P2-A14: the pool knows the owners of the first tables at once, and those
/// of everything that comes and goes.
#[test]
fn owners_begin_and_end() {
    run(|e| async move {
        create(e.clone(), config().geometry, &config().budget)
            .await
            .unwrap();
        let count = |db: &Database<SimEnv>| db.store().pool().owners().len();
        for _ in 0..2 {
            let db = Database::open_with(e.clone(), config(), &[2, 1]).await;
            let db = db.unwrap();
            assert_eq!(count(&db), 5);
            assert_eq!(db.check_owners().await, Ok(None));
            db.close().await.unwrap();
        }
        let db = Database::open_with(e, config(), &[2, 1]).await.unwrap();
        let table = db.create_table(schema()).await.unwrap();
        let trees = 1 + schema().indexes.len();
        assert_eq!(count(&db), 5 + trees);
        db.create_index(&table, index(&[(0, false)], false))
            .await
            .unwrap();
        assert_eq!(count(&db), 6 + trees);
        let mut t = db.begin(Level::ReadCommitted);
        db.drop_table_in(&mut t, &table).await.unwrap();
        assert_eq!(count(&db), 6 + trees, "it can come back");
        t.commit().await.unwrap();
        db.quiet().await;
        assert_eq!(count(&db), 5);
        assert_eq!(db.check_owners().await, Ok(None));
        db.close().await.unwrap();
    });
}

/// Follow-up review of P2-A14, lens B1 (Q11): the list is right, but the
/// mapping gives its last page the slot of a page of rows of the first table.
/// That slot holds an intact page of another ID, which redo refuses to
/// overwrite (`Pool::free_for`). An allocation must not overwrite it either.
async fn a_free_page_in_the_slot_of_rows(e: SimEnv, open: bool) {
    let plain = || Schema {
        indexes: vec![],
        ..schema()
    };
    let db = start(&e).await;
    let kept = db.create_table(plain()).await.unwrap();
    insert(&kept, &row(1, "kept", None)).await.unwrap();
    let dropped = db.create_table(schema()).await.unwrap();
    insert(&dropped, &row(1, "gone", None)).await.unwrap();
    db.drop_table(&dropped).await.unwrap();
    drop(dropped);
    db.quiet().await;
    let used = page_of_rows(&db).await;
    let permit = db.store().pool().permit(1).await.unwrap();
    let free = *permit.free_pages().await.unwrap().last().unwrap();
    drop(permit);
    db.checkpoint().await.unwrap();
    let cluster_id = db.store().log().cluster_id;
    drop(kept);
    db.close().await.unwrap();
    let leaf = PageId::new(1 << 63 | 1 << 56);
    tamper_page_where(
        &e,
        cluster_id,
        |h, _| h.page_id == leaf,
        |b| {
            let at = |id: PageId| 32 + 16 * usize::try_from(id.get()).unwrap();
            let slot = b[at(used)..at(used) + 4].to_vec();
            b[at(free)..at(free) + 4].copy_from_slice(&slot);
        },
    )
    .await;

    let db = Database::open(e.clone(), config()).await.unwrap();
    let first = db.reopen(TableId::new(1), &plain()).await.unwrap();
    assert_eq!(get(&first, FIRST_ROW).await, Some(row(1, "kept", None)));
    let mut t = db.begin(Level::ReadCommitted);
    if open {
        let statement = t.statement().unwrap();
        let done = first.delete_in(&mut t, &statement, FIRST_ROW).await;
        done.unwrap();
        // The simulated disk refuses two writes of one slot at a time.
        db.checkpoint().await.unwrap();
    }
    // Somebody else, who never touches the first table.
    let other = db.create_table(plain()).await.map(|_| ());
    let checkpoint = db.checkpoint().await;
    let distrusted = db.space().await.map(|s| s.distrusted);
    println!("other {other:?}, checkpoint {checkpoint:?}, distrusted {distrusted:?}");
    if open {
        // The server is killed with the transaction open.
        std::mem::forget((t, first, db));
        return;
    }
    drop((t, first));
    println!("close {:?}", db.close().await);
}

/// What the next opening finds.
async fn the_row_is_kept(e: SimEnv) {
    let plain = Schema {
        indexes: vec![],
        ..schema()
    };
    let opened = Database::open(e, config()).await;
    let db = opened.unwrap_or_else(|e| panic!("the opening: {} {e}", e.sqlstate()));
    let first = db.reopen(TableId::new(1), &plain).await;
    let first = first.unwrap_or_else(|e| panic!("the table: {} {e}", e.sqlstate()));
    assert_eq!(get(&first, FIRST_ROW).await, Some(row(1, "kept", None)));
    drop(first);
    db.close().await.unwrap();
}

#[test]
fn review_a14_a_free_page_in_the_slot_of_rows() {
    run(|e| async move {
        a_free_page_in_the_slot_of_rows(e.clone(), false).await;
        the_row_is_kept(e).await;
    });
}

#[test]
fn review_a14_a_free_page_in_the_slot_of_open_changes() {
    let env = SimEnv::new(1, SimConfig::default());
    let work = a_free_page_in_the_slot_of_rows(env.clone(), true);
    env.block_on(work).unwrap();
    env.crash();
    env.block_on(the_row_is_kept(env.clone())).unwrap();
}

/// Follow-up review of P2-A14, lens B1 (Q11, Q12): a damaged dropped tree gives
/// back a page of rows that an open transaction has changed. Others grow, the
/// transaction rolls back, and then the table is dropped, so that the page is
/// given back a second time.
#[test]
fn review_a14_a_page_in_use_that_is_given_back() {
    run(|e| async move {
        let plain = || Schema {
            indexes: vec![],
            ..schema()
        };
        let long = "x".repeat(2000);
        let db = start(&e).await;
        let table = db.create_table(plain()).await.unwrap();
        for n in 1..20 {
            insert(&table, &row(n, &long, None)).await.unwrap();
        }
        let gone = db.create_table(schema()).await.unwrap();
        db.drop_table(&gone).await.unwrap();
        drop(gone);
        db.quiet().await;
        let used = page_of_rows(&db).await;
        let mut t = db.begin(Level::ReadCommitted);
        let statement = t.statement().unwrap();
        for id in 1..=8 {
            let done = table.delete_in(&mut t, &statement, id.into()).await;
            done.unwrap();
        }
        let pool = db.store().pool();
        {
            let permit = pool.permit(columnite_buffer::pool::RELEASE_PINS).await;
            let release = permit.unwrap();
            let release = release.give_back(&[used]).await.unwrap();
            let credit = pool.credit_release(0, 0, &release).await.unwrap();
            let done = pool.with_release(&[], release, credit, |_| Ok::<_, ()>(()));
            done.unwrap().unwrap();
        }
        let other = db.create_table(schema()).await.unwrap();
        for n in 0..40 {
            insert(&other, &row(n, &long[..500], None)).await.unwrap();
        }
        for n in 100..110 {
            let done = table.insert_in(&mut t, &row(n, &long, None)).await;
            done.unwrap();
        }
        drop(statement);
        t.rollback().await.unwrap();
        db.quiet().await;
        for n in 1..20 {
            let seen = get(&table, RowId::new(n)).await;
            let n = i32::try_from(n).unwrap();
            assert_eq!(seen, Some(row(n, &long, None)), "{n}");
        }
        let distrusted = db.space().await.unwrap().distrusted;
        println!("distrusted {distrusted}");
        assert!(distrusted > 2);
        assert_eq!(db.check_owners().await, Ok(None));
        db.drop_table(&table).await.unwrap();
        drop(table);
        db.quiet().await;
        let last = db.create_table(schema()).await.unwrap();
        for n in 0..40 {
            insert(&last, &row(n, &long[..500], None)).await.unwrap();
        }
        for n in 0..40 {
            for table in [&other, &last] {
                let seen = get(table, RowId::new(u64::try_from(n).unwrap() + 1)).await;
                assert_eq!(seen, Some(row(n, &long[..500], None)));
            }
        }
        drop((other, last));
        db.checkpoint().await.unwrap();
        db.close().await.unwrap();
        Database::open(e, config())
            .await
            .unwrap()
            .close()
            .await
            .unwrap();
    });
}

/// Follow-up review of P2-A14, lens B1 (Q11): the mapping gives a free page the
/// first slot that is not given out yet. The end of the file gives it to
/// another page later.
#[test]
fn review_a14_a_free_page_in_a_slot_of_later() {
    run(|e| async move {
        let plain = || Schema {
            indexes: vec![],
            ..schema()
        };
        let long = "x".repeat(2000);
        let db = start(&e).await;
        let dropped = db.create_table(schema()).await.unwrap();
        db.drop_table(&dropped).await.unwrap();
        drop(dropped);
        db.quiet().await;
        let permit = db.store().pool().permit(1).await.unwrap();
        let free = *permit.free_pages().await.unwrap().last().unwrap();
        let (_, slot) = permit.counters().await.unwrap();
        drop(permit);
        db.checkpoint().await.unwrap();
        let cluster_id = db.store().log().cluster_id;
        db.close().await.unwrap();
        let leaf = PageId::new(1 << 63 | 1 << 56);
        tamper_page_where(
            &e,
            cluster_id,
            |h, _| h.page_id == leaf,
            |b| {
                let at = 32 + 16 * usize::try_from(free.get()).unwrap();
                b[at..at + 4].copy_from_slice(&u32::try_from(slot).unwrap().to_le_bytes());
            },
        )
        .await;
        let db = Database::open(e.clone(), config()).await.unwrap();
        let one = db.create_table(plain()).await.unwrap();
        let first = one.id();
        insert(&one, &row(1, "kept", None)).await.unwrap();
        db.checkpoint().await.unwrap();
        let two = db.create_table(plain()).await.unwrap();
        for n in 0..60 {
            insert(&two, &row(n, &long, None)).await.unwrap();
        }
        println!("checkpoint {:?}", db.checkpoint().await);
        println!("distrusted {}", db.space().await.unwrap().distrusted);
        drop((one, two));
        println!("close {:?}", db.close().await);
        let db = Database::open(e, config()).await.unwrap();
        let one = db.reopen(first, &plain()).await;
        let one = one.unwrap_or_else(|e| panic!("the table: {} {e}", e.sqlstate()));
        assert_eq!(get(&one, FIRST_ROW).await, Some(row(1, "kept", None)));
        drop(one);
        db.close().await.unwrap();
    });
}

/// Second follow-up review of P2-A14, lens B1 (Q11): the mapping gives two free
/// pages one slot, whose bytes are torn. A new table with an index takes both
/// in one allocation.
async fn a_table_on_two_free_pages_in_one_slot(e: SimEnv, checkpoint: bool) {
    let db = start(&e).await;
    let dropped = db.create_table(schema()).await.unwrap();
    db.drop_table(&dropped).await.unwrap();
    drop(dropped);
    db.quiet().await;
    let permit = db.store().pool().permit(1).await.unwrap();
    let free = permit.free_pages().await.unwrap();
    drop(permit);
    println!("free {free:?}, trees {}", 1 + schema().indexes.len());
    let [.., a, b] = free[..] else {
        panic!("{free:?}")
    };
    db.checkpoint().await.unwrap();
    let cluster_id = db.store().log().cluster_id;
    db.close().await.unwrap();
    let leaf = PageId::new(1 << 63 | 1 << 56);
    let mut slot = 0;
    tamper_page_where(
        &e,
        cluster_id,
        |h, _| h.page_id == leaf,
        |bytes| {
            let at = |id: PageId| 32 + 16 * usize::try_from(id.get()).unwrap();
            let entry: [u8; 4] = bytes[at(a)..at(a) + 4].try_into().unwrap();
            slot = u32::from_le_bytes(entry).into();
            bytes[at(b)..at(b) + 4].copy_from_slice(&entry);
        },
    )
    .await;
    {
        use columnite_buffer::page::slot_offset;
        use columnite_sys::buf::AlignedBuf;
        use columnite_sys::{Disk, Env};
        let disk = e.disk();
        let file = disk.open("pages/main.db").await.unwrap();
        let at = slot_offset(columnite_base::id::Slot::new(slot).unwrap());
        let torn = AlignedBuf::from_slice(&vec![7; PAGE_SIZE]);
        disk.write_at(file, at, torn).await.0.unwrap();
        disk.fsync(file).await.unwrap();
        disk.close(file).await.unwrap();
    }
    let db = Database::open(e, config()).await.unwrap();
    let table = db.create_table(schema()).await.unwrap();
    println!("table {:?}", table.id());
    insert(&table, &row(1, "kept", None)).await.unwrap();
    println!("distrusted {}", db.space().await.unwrap().distrusted);
    if checkpoint {
        println!("checkpoint {:?}", db.checkpoint().await);
    }
    // The server is killed; the insert was acknowledged.
    std::mem::forget((table, db));
}

fn an_acknowledged_row_on_two_free_pages(checkpoint: bool) {
    let env = SimEnv::new(1, SimConfig::default());
    let work = a_table_on_two_free_pages_in_one_slot(env.clone(), checkpoint);
    env.block_on(work).unwrap();
    env.crash();
    let e = env.clone();
    env.block_on(async move {
        let opened = Database::open(e, config()).await;
        let db = opened.unwrap_or_else(|e| panic!("the opening: {} {e}", e.sqlstate()));
        let table = db.reopen(TableId::new(2), &schema()).await;
        let table = table.unwrap_or_else(|e| panic!("the table: {} {e}", e.sqlstate()));
        assert_eq!(get(&table, FIRST_ROW).await, Some(row(1, "kept", None)));
        drop(table);
        db.close().await.unwrap();
    })
    .unwrap();
}

#[test]
fn review_slots_a_table_on_one_slot_twice_and_a_crash() {
    an_acknowledged_row_on_two_free_pages(false);
}

#[test]
fn review_slots_a_table_on_one_slot_twice_and_a_checkpoint() {
    an_acknowledged_row_on_two_free_pages(true);
}
