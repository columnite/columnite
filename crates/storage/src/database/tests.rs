// SPDX-License-Identifier: AGPL-3.0-only

//! Directed tests. The scenario `table` of `testing/sim` covers concurrent
//! operations and crashes.

use std::future::Future;

use columnite_base::error::{SqlError, SqlState};
use columnite_base::id::RowId;
use columnite_base::memory::{Limit, MemoryBudget};
use columnite_btree::check::Stopped;
use columnite_btree::tree::{SPLIT_PINS, Tree};
use columnite_buffer::page::PAGE_SIZE;
use columnite_hot::page::Column;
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
        budget: MemoryBudget::root("test", Limit::Unlimited),
        max_frames: MAX_PINS,
        grow_by: 1 << 18,
        apply: |_, _| false,
        checkpoints: crate::store::Checkpoints::DEFAULT,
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
        columns: vec![
            column(DataType::Int4, false),
            column(DataType::Text, true),
            column(DataType::Float8, true),
        ],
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
        assert_eq!(refused, Err(TableError::Unique { index: 0 }));
        let refused = update(
            &table,
            2.into(),
            &[(1, one[1].clone()), (2, one[2].clone())],
        )
        .await;
        assert_eq!(refused, Err(TableError::Unique { index: 1 }));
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
        let first = table.scan_index(0, &[]).await.unwrap();
        assert_eq!(first.peek().entries.len(), 3);
        let summary = checked(&db).await.unwrap();
        assert_eq!((summary.tables, summary.indexes, summary.rows), (1, 3, 3));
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
        assert_eq!(refused, Err(TableError::Unique { index: 0 }));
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
        let table = db.table(id, &schema()).await.unwrap();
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
            columns: vec![column(DataType::Text, true); 7],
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
        ] {
            let error = Database::open(e.clone(), wrong).await.err().unwrap();
            assert_eq!(error, TableError::Limits);
            assert!(error.hint().is_some());
        }
        let db = Database::open(e.clone(), c).await.unwrap();
        let none = db.table(1.into(), &schema()).await.err();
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
        ];
        for schema in wrong {
            assert_eq!(
                db.create_table(schema).await.err(),
                Some(TableError::Schema)
            );
        }
        let table = db.create_table(schema()).await.unwrap();
        let id = TableId::new(1);
        assert!(db.table(id, &schema()).await.is_ok());
        let other = Schema {
            version: 2,
            ..schema()
        };
        assert_eq!(db.table(id, &other).await.err(), Some(TableError::Schema));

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
        assert_eq!(db.table(id, &other).await.err(), Some(TableError::Schema));
        other.indexes.pop();
        assert_eq!(db.table(id, &other).await.err(), Some(TableError::Schema));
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
        let key = table.scan_index(0, &[]).await.unwrap().peek().entries[7]
            .0
            .clone();
        drop(permit);
        let pool = db.store().pool();
        let (id, root) = roots.indexes[0];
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
        // The operation that meets it changes nothing.
        let answer = table.delete(8.into()).await;
        assert!(matches!(answer, Err(TableError::Damaged(_))));
        assert!(get(&table, 8.into()).await.is_some());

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
        (TableError::Unique { index: 7 }, "23505"),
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
        let (id, root) = roots.indexes[2];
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
