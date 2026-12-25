// SPDX-License-Identifier: AGPL-3.0-only

use std::future::poll_fn;
use std::pin::pin;
use std::rc::Rc;
use std::task::Poll;
use std::time::Duration;

use columnite_base::error::{SqlError, SqlState};
use columnite_base::memory::{Limit, MemoryBudget};
use columnite_storage::create::create;
use columnite_storage::database::{MIN_LOG_BUFFER, MIN_VERSIONS};
use columnite_storage::store::Checkpoints;
use columnite_storage::table::MAX_PINS;
use columnite_storage::transaction::TransactionError;
use columnite_sys::sim::{SimConfig, SimEnv};
use columnite_types::DataType;
use columnite_wal::segment::Geometry;

use super::*;
use crate::definition::NewColumn;

const RC: Level = Level::ReadCommitted;
const RR: Level = Level::RepeatableRead;
const PUBLIC: SchemaId = SchemaId::PUBLIC;

type Shared = Rc<Catalog<SimEnv>>;

fn config() -> Config {
    Config {
        geometry: Geometry::new(1 << 20).unwrap(),
        log_buffer: MIN_LOG_BUFFER,
        versions: 8 * MIN_VERSIONS,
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

/// Runs something with an open catalog, and checks what it leaves, also after
/// the next opening.
fn run<F: Future<Output = ()> + 'static>(f: impl FnOnce(SimEnv, Shared) -> F + 'static) {
    run_with(config(), f);
}

fn run_with<F: Future<Output = ()> + 'static>(
    c: Config,
    f: impl FnOnce(SimEnv, Shared) -> F + 'static,
) {
    let env = SimEnv::new(1, SimConfig::default());
    let e = env.clone();
    env.block_on(async move {
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        let catalog = Rc::new(Catalog::open(e.clone(), c).await.unwrap());
        f(e.clone(), Rc::clone(&catalog)).await;
        catalog.database().quiet().await;
        catalog.check().await.unwrap();
        catalog.database().check_versions().unwrap();
        let before = tables(&catalog).await;
        Rc::into_inner(catalog).unwrap().close().await.unwrap();
        let catalog = Catalog::open(e, config()).await.unwrap();
        catalog.check().await.unwrap();
        assert_eq!(tables(&catalog).await, before);
        catalog.close().await.unwrap();
    })
    .unwrap();
}

fn column(name: &str, data_type: DataType, nullable: bool) -> NewColumn {
    NewColumn {
        name: name.into(),
        data_type,
        nullable,
        default: None,
    }
}

fn index(name: &str, columns: &[(&str, bool)]) -> NewIndex {
    let columns = columns.iter();
    NewIndex {
        name: name.into(),
        unique: false,
        primary: false,
        columns: columns.map(|&(name, desc)| (name.into(), desc)).collect(),
    }
}

/// A table with a primary key.
fn table(name: &str) -> NewTable {
    NewTable {
        schema: PUBLIC,
        name: name.into(),
        columns: vec![
            column("id", DataType::Int4, false),
            NewColumn {
                default: Some("'none'".into()),
                ..column("text", DataType::Text, true)
            },
        ],
        indexes: vec![NewIndex {
            unique: true,
            primary: true,
            ..index(&format!("{name}_pkey"), &[("id", false)])
        }],
    }
}

/// All tables that are committed.
async fn tables(catalog: &Catalog<SimEnv>) -> Vec<TableDef> {
    let mut t = catalog.database().begin(RC);
    let s = t.statement().unwrap();
    let tables = catalog.tables(&s, PUBLIC).await.unwrap();
    for table in &tables {
        let found = catalog.table(&s, PUBLIC, &table.name).await.unwrap();
        assert_eq!(found.as_ref(), Some(table));
    }
    tables
}

async fn names(catalog: &Catalog<SimEnv>) -> Vec<String> {
    let tables = tables(catalog).await.into_iter();
    tables.map(|table| table.name).collect()
}

/// Creates a table in a transaction of its own.
async fn made(catalog: &Catalog<SimEnv>, name: &str) -> TableDef {
    let mut t = catalog.database().begin(RC);
    let made = catalog.create_table(&mut t, table(name)).await.unwrap();
    t.commit().await.unwrap();
    made
}

fn row(id: i32) -> Row {
    vec![Datum::Int4(id), Datum::Text("text".into())]
}

fn state<T: std::fmt::Debug>(done: Result<T, CatalogError>) -> SqlState {
    done.unwrap_err().sqlstate()
}

/// Polls a future so many times at most, and drops it then.
async fn cut<T>(polls: u32, future: impl Future<Output = T>) -> Option<T> {
    let mut future = pin!(future);
    let mut left = polls;
    poll_fn(|cx| match future.as_mut().poll(cx) {
        Poll::Ready(done) => Poll::Ready(Some(done)),
        Poll::Pending if left == 0 => Poll::Ready(None),
        Poll::Pending => {
            left -= 1;
            Poll::Pending
        }
    })
    .await
}

#[test]
fn tables_have_names() {
    run(|_, c| async move {
        assert_eq!(names(&c).await, [""; 0]);
        let mut a = c.database().begin(RC);
        let old = a.statement().unwrap();
        let new = c.create_table(&mut a, table("one")).await.unwrap();
        assert_eq!((new.id.get(), new.storage.get(), new.version), (3, 3, 1));
        assert_eq!(new.columns[1].default.as_deref(), Some("'none'"));
        assert_eq!(new.indexes[0].id.get(), 4);
        // Only the transaction itself sees it, from its next statement on.
        let s = a.statement().unwrap();
        assert_eq!(c.table(&s, PUBLIC, "one").await.unwrap(), Some(new.clone()));
        assert_eq!(c.table(&old, PUBLIC, "one").await.unwrap(), None);
        assert_eq!(names(&c).await, [""; 0]);
        // An index of its own table, with a direction.
        let one = c.open_table(&s, &new).await.unwrap();
        one.insert_in(&mut a, &row(1)).await.unwrap();
        let more = index("one_text", &[("text", true), ("id", false)]);
        let new = c.create_index(&mut a, PUBLIC, "one", more).await.unwrap();
        assert_eq!(new.version, 2);
        assert_eq!(new.indexes[1].columns, [(2, true), (1, false)]);
        a.commit().await.unwrap();
        assert_eq!(tables(&c).await, std::slice::from_ref(&new));

        let mut a = c.database().begin(RC);
        let s = a.statement().unwrap();
        assert_eq!(c.table(&s, PUBLIC, "on").await.unwrap(), None);
        assert_eq!(c.table(&s, PUBLIC, "One").await.unwrap(), None);
        assert_eq!(c.table(&s, PUBLIC, &"x".repeat(5000)).await.unwrap(), None);
        let index = c.table(&s, PUBLIC, "one_text").await;
        assert_eq!(state(index), SqlState::WRONG_OBJECT_TYPE);
        let one = c.open_table(&s, &new).await.unwrap();
        assert_eq!(all(&one, &s).await.unwrap().len(), 1);
        let new = c.drop_index(&mut a, PUBLIC, "one_text").await.unwrap();
        assert_eq!((new.version, new.indexes.len()), (3, 1));
        let gone = c.drop_index(&mut a, PUBLIC, "one_text").await;
        assert_eq!(gone, Err(CatalogError::NoIndex("one_text".into())));
        // The name is free, for a table too.
        c.create_table(&mut a, table("one_text")).await.unwrap();
        let gone = c.drop_table(&mut a, PUBLIC, "one").await.unwrap();
        assert_eq!(gone, new);
        let again = c.create_table(&mut a, table("one")).await.unwrap();
        assert!(again.id > new.id);
        a.commit().await.unwrap();
        assert_eq!(names(&c).await, ["one_text", "one"]);
    });
}

/// The catalog can be read like other tables, but not be changed by name.
#[test]
fn the_catalog_describes_itself() {
    run(|_, c| async move {
        made(&c, "one").await;
        let mut a = c.database().begin(RC);
        let s = a.statement().unwrap();
        let sys = SchemaId::from_name("sys").unwrap();
        assert_eq!(SchemaId::from_name("public"), Some(PUBLIC));
        assert_eq!(SchemaId::from_name("other"), None);
        assert_eq!(c.tables(&s, sys).await.unwrap().len(), 2);
        assert_eq!(c.table(&s, sys, "one").await.unwrap(), None);
        for (name, rows) in [("relations", 2), ("columns", 2)] {
            assert_eq!(c.table(&s, PUBLIC, name).await.unwrap(), None);
            let table = c.table(&s, sys, name).await.unwrap().unwrap();
            assert_eq!(table.schema, sys);
            let table = c.open_table(&s, &table).await.unwrap();
            assert_eq!(all(&table, &s).await.unwrap().len(), rows);
            let done = c.drop_table(&mut a, sys, name).await;
            assert_eq!(state(done), SqlState::INSUFFICIENT_PRIVILEGE);
        }
        let mut new = table("two");
        new.schema = sys;
        let done = c.create_table(&mut a, new).await;
        assert_eq!(done, Err(CatalogError::System));
        let new = index("two", &[("name", false)]);
        let done = c.create_index(&mut a, sys, "columns", new).await;
        assert_eq!(done, Err(CatalogError::System));
        let done = c.drop_index(&mut a, sys, "columns_pkey").await;
        assert_eq!(done, Err(CatalogError::System));
        assert!(!a.has_failed());
    });
}

#[test]
fn what_is_refused() {
    type Wrong = (fn(&mut NewTable), SqlState);
    let wrong: [Wrong; 15] = [
        (|t| t.name = String::new(), SqlState::INVALID_NAME),
        (|t| t.name = "x".repeat(64), SqlState::INVALID_NAME),
        (|t| t.name = "a\0b".into(), SqlState::INVALID_NAME),
        (|t| t.columns[1].name.clear(), SqlState::INVALID_NAME),
        (|t| t.indexes[0].name.clear(), SqlState::INVALID_NAME),
        (
            |t| t.columns[1].name = "id".into(),
            SqlState::DUPLICATE_COLUMN,
        ),
        (|t| t.columns.clear(), SqlState::PROGRAM_LIMIT_EXCEEDED),
        (
            |t| t.columns[1].default = Some("x".repeat(2049)),
            SqlState::PROGRAM_LIMIT_EXCEEDED,
        ),
        (
            |t| t.indexes = vec![t.indexes[0].clone(); 17],
            SqlState::PROGRAM_LIMIT_EXCEEDED,
        ),
        (
            |t| t.indexes[0].columns = vec![("id".into(), false); 33],
            SqlState::PROGRAM_LIMIT_EXCEEDED,
        ),
        (
            |t| t.indexes[0].columns[0].0 = "no".into(),
            SqlState::UNDEFINED_COLUMN,
        ),
        (
            |t| t.indexes[0].columns[0].0 = "text".into(),
            SqlState::INVALID_TABLE_DEFINITION,
        ),
        (
            |t| t.indexes[0].unique = false,
            SqlState::INVALID_TABLE_DEFINITION,
        ),
        (
            |t| {
                let mut second = t.indexes[0].clone();
                second.name = "second".into();
                t.indexes.push(second);
            },
            SqlState::INVALID_TABLE_DEFINITION,
        ),
        (
            |t| t.indexes[0].name.clone_from(&t.name),
            SqlState::DUPLICATE_TABLE,
        ),
    ];
    run(move |_, c| async move {
        let mut a = c.database().begin(RC);
        for (n, (change, expected)) in wrong.into_iter().enumerate() {
            let mut new = table("one");
            change(&mut new);
            let error = c.create_table(&mut a, new).await.unwrap_err();
            assert_eq!(error.sqlstate(), expected, "{n}: {error}");
            assert!(!a.has_failed(), "{n}");
        }
        // The largest that is allowed.
        let mut new = table(&"x".repeat(58));
        new.columns[1].default = Some("x".repeat(2048));
        c.create_table(&mut a, new).await.unwrap();
        c.create_table(&mut a, table("one")).await.unwrap();
        let text = |name: &str| index(name, &[("text", false)]);
        for name in ["one", "one_pkey"] {
            let done = c.create_table(&mut a, table(name)).await;
            assert_eq!(state(done), SqlState::DUPLICATE_TABLE);
            let done = c.create_index(&mut a, PUBLIC, "one", text(name)).await;
            assert_eq!(state(done), SqlState::DUPLICATE_TABLE);
        }
        let done = c.create_index(&mut a, PUBLIC, "no", text("new")).await;
        assert_eq!(state(done), SqlState::UNDEFINED_TABLE);
        let done = c.drop_table(&mut a, PUBLIC, "no").await;
        assert_eq!(state(done), SqlState::UNDEFINED_TABLE);
        let done = c.drop_index(&mut a, PUBLIC, "no").await;
        assert_eq!(state(done), SqlState::UNDEFINED_OBJECT);
        let mut primary = index("new", &[("id", false)]);
        (primary.unique, primary.primary) = (true, true);
        let done = c.create_index(&mut a, PUBLIC, "one", primary).await;
        assert_eq!(state(done), SqlState::INVALID_TABLE_DEFINITION);
        // Nothing to do, or nothing done yet.
        assert!(!a.has_failed());
        a.commit().await.unwrap();

        // The rest is an error for the client in any case.
        let mut a = c.database().begin(RC);
        let done = c.drop_table(&mut a, PUBLIC, "one_pkey").await;
        assert_eq!(state(done), SqlState::WRONG_OBJECT_TYPE);
        let done = c.drop_index(&mut a, PUBLIC, "one").await;
        assert_eq!(state(done), SqlState::WRONG_OBJECT_TYPE);
        let error = c.drop_index(&mut a, PUBLIC, "one_pkey").await.unwrap_err();
        assert_eq!(error.sqlstate(), SqlState::DEPENDENT_OBJECTS_STILL_EXIST);
        assert!(error.hint().is_some());
        // It had locked the table.
        assert!(a.has_failed());
        let done = c.drop_table(&mut a, PUBLIC, "one").await;
        assert_eq!(done, Err(TransactionError::Failed.into()));
    });
}

/// Two transactions create something with the same name at the same time.
#[test]
fn one_of_two_creators_wins() {
    run(|e, c| async move {
        made(&c, "base").await;
        for (n, commits) in [(0, true), (1, false), (2, true), (3, false)] {
            let name = format!("same{n}");
            let mut first = c.database().begin(RC);
            c.create_table(&mut first, table(&name)).await.unwrap();
            let second = e.spawn({
                let (c, name) = (Rc::clone(&c), name.clone());
                async move {
                    let mut t = c.database().begin(RC);
                    // As a table, and as an index of another one.
                    let done = if n < 2 {
                        c.create_table(&mut t, table(&name)).await.map(drop)
                    } else {
                        let new = index(&name, &[("text", false)]);
                        let done = c.create_index(&mut t, PUBLIC, "base", new).await;
                        done.map(drop)
                    };
                    assert_eq!(t.has_failed(), done.is_err());
                    if done.is_ok() {
                        t.commit().await.unwrap();
                    }
                    done
                }
            });
            e.sleep(Duration::from_millis(5)).await;
            assert!(!second.is_finished());
            if commits {
                first.commit().await.unwrap();
                let done = second.await;
                assert_eq!(done, Err(CatalogError::Duplicate(name)));
            } else {
                first.rollback().await.unwrap();
                assert_eq!(second.await, Ok(()));
            }
            c.database().quiet().await;
            c.check().await.unwrap();
        }
        assert_eq!(names(&c).await, ["base", "same0", "same1", "same2"]);
        assert_eq!(tables(&c).await[0].indexes.len(), 2);
    });
}

/// A name that somebody has taken while a CREATE INDEX waited for its table is
/// found before the index is filled, and is nothing to do.
#[test]
fn a_name_taken_during_the_wait() {
    run(|e, c| async move {
        made(&c, "one").await;
        let text = |name: &str| index(name, &[("text", false)]);
        let mut first = c.database().begin(RC);
        let done = c.create_index(&mut first, PUBLIC, "one", text("other"));
        done.await.unwrap();
        let second = e.spawn({
            let (c, new) = (Rc::clone(&c), text("same"));
            async move {
                let mut t = c.database().begin(RC);
                let done = c.create_index(&mut t, PUBLIC, "one", new).await;
                (done, t.has_failed())
            }
        });
        e.sleep(Duration::from_millis(5)).await;
        assert!(!second.is_finished());
        made(&c, "same").await;
        first.rollback().await.unwrap();
        let duplicate = Err(CatalogError::Duplicate("same".into()));
        assert_eq!(second.await, (duplicate, false));
    });
}

/// In REPEATABLE READ a name is taken as long as the snapshot has it, or the
/// transaction would see two tables with it.
#[test]
fn a_name_that_only_the_snapshot_has() {
    run(|_, c| async move {
        let one = made(&c, "one").await;
        let mut old = c.database().begin(RR);
        let s = old.statement().unwrap();
        let mut t = c.database().begin(RC);
        c.drop_table(&mut t, PUBLIC, "one").await.unwrap();
        t.commit().await.unwrap();
        let done = c.create_table(&mut old, table("one")).await;
        assert_eq!(done, Err(CatalogError::Duplicate("one".into())));
        assert!(!old.has_failed());
        assert_eq!(c.table(&s, PUBLIC, "one").await.unwrap(), Some(one));
        drop((s, old));
        made(&c, "one").await;
    });
}

/// A DDL that takes long does not keep its snapshot: others need the memory
/// for versions, and it would be too old at the end.
#[test]
fn a_long_ddl_is_not_too_old() {
    let mut small = config();
    small.versions = MIN_VERSIONS;
    run_with(small, |e, c| async move {
        let mut stores = Vec::new();
        for name in ["large", "busy"] {
            let new = made(&c, name).await;
            let mut t = c.database().begin(RC);
            let s = t.statement().unwrap();
            stores.push(c.open_table(&s, &new).await.unwrap());
        }
        let (busy, large) = (stores.pop().unwrap(), stores.pop().unwrap());
        for id in 0..i32::try_from(8 * MAX_PINS).unwrap() {
            let text = Datum::Text("x".repeat(2000).into());
            let _ = large.insert(&[Datum::Int4(id), text]).await.unwrap();
        }
        let id = *busy.insert(&row(1)).await.unwrap().peek();
        for what in 0..3 {
            // Each waits for a user of the table.
            let mut user = c.database().begin(RC);
            large.insert_in(&mut user, &row(-1)).await.unwrap();
            let ddl = e.spawn({
                let c = Rc::clone(&c);
                async move {
                    let mut t = c.database().begin(RC);
                    let new = index("more", &[("id", true)]);
                    let done = match what {
                        0 => c.create_index(&mut t, PUBLIC, "large", new).await,
                        1 => c.drop_index(&mut t, PUBLIC, "more").await,
                        _ => c.drop_table(&mut t, PUBLIC, "large").await,
                    };
                    assert!(done.is_ok(), "{what}: {done:?}");
                    t.commit().await.unwrap();
                }
            });
            // Its lookup is over then, but not the rest.
            e.sleep(Duration::from_millis(3)).await;
            assert!(!ddl.is_finished());
            made(&c, &format!("other{what}")).await;
            for _ in 0..400 {
                let text = [(1, Datum::Text("y".repeat(1000).into()))];
                let _ = busy.update(id, &text).await.unwrap();
            }
            user.rollback().await.unwrap();
            ddl.await;
        }
        assert_eq!(names(&c).await, ["busy", "other0", "other1", "other2"]);
    });
}

/// What somebody else does with a table before a DROP TABLE gets it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Other {
    Drop,
    Replace,
    Index,
    Rollback,
}

/// A DROP TABLE that waits for somebody else sees what that one has done.
#[test]
fn a_drop_after_somebody_else() {
    run(|e, c| async move {
        for level in [RC, RR] {
            for other in [Other::Drop, Other::Replace, Other::Index, Other::Rollback] {
                let old = made(&c, "one").await;
                let mut first = c.database().begin(RC);
                let new = match other {
                    Other::Drop | Other::Rollback | Other::Replace => {
                        c.drop_table(&mut first, PUBLIC, "one").await.unwrap();
                        if other == Other::Replace {
                            let new = c.create_table(&mut first, table("one")).await;
                            Some(new.unwrap())
                        } else {
                            (other == Other::Rollback).then(|| old.clone())
                        }
                    }
                    Other::Index => {
                        let new = index("more", &[("text", false)]);
                        let new = c.create_index(&mut first, PUBLIC, "one", new).await;
                        Some(new.unwrap())
                    }
                };
                let second = e.spawn({
                    let c = Rc::clone(&c);
                    async move {
                        let mut t = c.database().begin(level);
                        let done = c.drop_table(&mut t, PUBLIC, "one").await;
                        (done, t)
                    }
                });
                e.sleep(Duration::from_millis(5)).await;
                assert!(!second.is_finished());
                if other == Other::Rollback {
                    first.rollback().await.unwrap();
                } else {
                    first.commit().await.unwrap();
                }
                let (done, t) = second.await;
                let changed = other != Other::Rollback;
                if level == RR && changed {
                    assert_eq!(state(done), SqlState::SERIALIZATION_FAILURE, "{other:?}");
                    assert!(t.has_failed());
                } else if let Some(new) = new {
                    // It begins again, and finds what the name means now.
                    assert_eq!(done, Ok(new), "{other:?}");
                    t.commit().await.unwrap();
                } else {
                    // For IF EXISTS: nothing to do.
                    assert_eq!(done, Err(CatalogError::NoTable("one".into())));
                    assert!(!t.has_failed());
                    t.commit().await.unwrap();
                }
                c.database().quiet().await;
                c.check().await.unwrap();
                let mut t = c.database().begin(RC);
                let left = c.drop_table(&mut t, PUBLIC, "one").await;
                assert_eq!(left.is_ok(), level == RR && changed && other != Other::Drop);
                t.commit().await.unwrap();
            }
        }
        assert_eq!(names(&c).await, [""; 0]);
    });
}

/// A DDL that nobody waits for any more leaves nothing half done, also if the
/// transaction is committed.
#[test]
fn a_ddl_that_is_dropped() {
    run(|_, c| async move {
        // More pages than there is memory for: reading them drives those of
        // the catalog out, so that a DDL waits at many places.
        let large = made(&c, "large").await;
        let mut t = c.database().begin(RC);
        let rows = c.open_table(&t.statement().unwrap(), &large).await.unwrap();
        t.commit().await.unwrap();
        for id in 0..i32::try_from(8 * MAX_PINS).unwrap() {
            let text = Datum::Text("x".repeat(2000).into());
            let _ = rows.insert(&[Datum::Int4(id), text]).await.unwrap();
        }
        for what in 0..4 {
            let (mut polls, mut half) = (0, 0);
            loop {
                let mut old = made(&c, "one").await;
                let mut t = c.database().begin(RC);
                let more = index("more", &[("text", false)]);
                if what == 3 {
                    let new = c.create_index(&mut t, PUBLIC, "one", more.clone()).await;
                    old = new.unwrap();
                }
                all(&rows, &t.statement().unwrap()).await.unwrap();
                t.commit().await.unwrap();
                let mut t = c.database().begin(RC);
                let done = match what {
                    0 => cut(polls, c.create_table(&mut t, table("two"))).await,
                    1 => cut(polls, c.drop_table(&mut t, PUBLIC, "one")).await,
                    2 => cut(polls, c.create_index(&mut t, PUBLIC, "one", more)).await,
                    _ => cut(polls, c.drop_index(&mut t, PUBLIC, "more")).await,
                };
                let done = done.map(Result::unwrap);
                let failed = t.has_failed();
                half += u32::from(failed);
                assert!(done.is_none() || !failed);
                let committed = t.commit().await.is_ok();
                assert_eq!(committed, !failed);
                c.database().quiet().await;
                c.check().await.unwrap();
                let mut there = tables(&c).await;
                assert_eq!(there.remove(0), large);
                match (what, &done) {
                    (0, Some(new)) => assert_eq!(there, [old, new.clone()]),
                    (1, Some(_)) => assert_eq!(there, []),
                    (2 | 3, Some(new)) => assert_eq!(there, std::slice::from_ref(new)),
                    _ => assert_eq!(there, [old]),
                }
                let mut t = c.database().begin(RC);
                for table in there {
                    c.drop_table(&mut t, PUBLIC, &table.name).await.unwrap();
                }
                t.commit().await.unwrap();
                if done.is_some() {
                    break;
                }
                polls += 1;
            }
            // Some were dropped after they had changed something.
            assert!(half > 0, "{what}: {polls}");
        }
    });
}

#[test]
fn a_savepoint_brings_definitions_back() {
    run(|_, c| async move {
        let one = made(&c, "one").await;
        for level in [RC, RR] {
            let mut t = c.database().begin(level);
            let savepoint = t.savepoint().unwrap();
            c.drop_table(&mut t, PUBLIC, "one").await.unwrap();
            let two = c.create_table(&mut t, table("two")).await.unwrap();
            let closed = t.statement().unwrap();
            let found = c.table(&closed, PUBLIC, "two").await.unwrap();
            assert_eq!(found, Some(two.clone()));
            t.rollback_to(savepoint).await.unwrap();
            // What the statement has seen is not there any more.
            let done = c.open_table(&closed, &two).await.err();
            assert_eq!(done, Some(TransactionError::Closed.into()));
            let s = t.statement().unwrap();
            assert_eq!(c.table(&s, PUBLIC, "two").await.unwrap(), None);
            let found = c.table(&s, PUBLIC, "one").await.unwrap();
            assert_eq!(found.as_ref(), Some(&one));
            t.commit().await.unwrap();
        }
    });
}

/// A snapshot that is older than a DROP TABLE still finds the table, until
/// it has lost its protection.
#[test]
fn an_old_snapshot_finds_a_dropped_table() {
    run(|_, c| async move {
        let busy = made(&c, "busy").await;
        for level in [RC, RR] {
            let one = made(&c, "one").await;
            let mut old = c.database().begin(level);
            let s = old.statement().unwrap();
            let mut t = c.database().begin(RC);
            c.drop_table(&mut t, PUBLIC, "one").await.unwrap();
            t.commit().await.unwrap();
            let found = c.table(&s, PUBLIC, "one").await.unwrap().unwrap();
            assert_eq!(found, one);
            let table = c.open_table(&s, &found).await.unwrap();
            assert_eq!(all(&table, &s).await.unwrap(), []);
            // Others need the memory of the old versions.
            let mut t = c.database().begin(RC);
            let busy = c.open_table(&t.statement().unwrap(), &busy).await.unwrap();
            t.commit().await.unwrap();
            let id = *busy.insert(&row(1)).await.unwrap().peek();
            let before = c.database().version_counts().unprotected;
            while c.database().version_counts().unprotected == before {
                let text = [(1, Datum::Text("x".repeat(1000).into()))];
                let _ = busy.update(id, &text).await.unwrap();
            }
            let _ = busy.delete(id).await.unwrap();
            c.database().quiet().await;
            let error = c.open_table(&s, &found).await.err().unwrap();
            assert_eq!(error.sqlstate(), SqlState::SNAPSHOT_TOO_OLD);
            assert!(old.has_failed());
        }
    });
}

/// Rows that nobody can have written are told, and nothing is guessed.
#[test]
fn damaged_rows() {
    run(|_, c| async move {
        let one = made(&c, "one").await;
        let head = || rows::table_row(&one);
        let pkey = || rows::index_row(&one, &one.indexes[0]);
        let first = || rows::column_row(one.id, &one.columns[0]);
        let with = |mut row: Row, place: usize, value: Datum<'static>| {
            row[place] = value;
            row
        };
        let bytes = |bytes: &[u8]| Datum::Bytea(bytes.to_vec().into());
        let name = |name: &str| Datum::Text(name.to_owned().into());
        // The place of the row that is replaced in its table, and the new one.
        let wrong = [
            (0, None),
            (0, Some(with(head(), 0, Datum::Int4(-1)))),
            (0, Some(with(head(), 2, Datum::Int4(0)))),
            (0, Some(with(head(), 2, Datum::Int4(77)))),
            (0, Some(with(head(), 5, Datum::Null))),
            (0, Some(with(head(), 6, Datum::Bool(true)))),
            (1, None),
            (1, Some(with(pkey(), 0, Datum::Int4(9)))),
            (1, Some(with(pkey(), 2, Datum::Int4(9)))),
            (1, Some(with(pkey(), 3, Datum::Int4(1)))),
            (1, Some(with(pkey(), 5, Datum::Int4(1)))),
            (1, Some(with(pkey(), 8, bytes(&[])))),
            (1, Some(with(pkey(), 8, bytes(&[1, 0])))),
            (1, Some(with(pkey(), 8, bytes(&[1, 0, 2])))),
            (1, Some(with(pkey(), 8, bytes(&[3, 0, 0])))),
            (2, None),
            (2, Some(with(first(), 1, Datum::Int4(0)))),
            (2, Some(with(first(), 1, Datum::Int4(3)))),
            (2, Some(with(first(), 1, Datum::Int4(1 << 16)))),
            (2, Some(with(first(), 3, Datum::Int4(1)))),
            (2, Some(with(first(), 3, Datum::Int4(20)))),
            (2, Some(with(first(), 4, Datum::Bool(true)))),
        ];
        let mut a = c.database().begin(RC);
        let stored = {
            // Its pages have to tell the types.
            let s = a.statement().unwrap();
            c.open_table(&s, &one).await.unwrap()
        };
        stored.insert_in(&mut a, &row(1)).await.unwrap();
        a.commit().await.unwrap();
        for (n, (place, new)) in wrong.into_iter().enumerate() {
            let own = if place < 2 { &c.relations } else { &c.columns };
            let mut a = c.database().begin(RC);
            let s = a.statement().unwrap();
            let there = all(own, &s).await.unwrap();
            let (id, old) = there[place % 2].clone();
            own.delete_in(&mut a, &s, id).await.unwrap();
            if let Some(new) = &new {
                own.insert_in(&mut a, new).await.unwrap();
            }
            a.commit().await.unwrap();
            let done = c.check().await;
            assert_eq!(state(done), SqlState::DATA_CORRUPTED, "{n}: {new:?}");
            // As it was.
            let mut a = c.database().begin(RC);
            let s = a.statement().unwrap();
            for (id, row) in all(own, &s).await.unwrap() {
                if !there.iter().any(|(_, old)| *old == row) {
                    own.delete_in(&mut a, &s, id).await.unwrap();
                }
            }
            own.insert_in(&mut a, &old).await.unwrap();
            if place == 0 || place == 2 {
                // The first one in the table again.
                let s = a.statement().unwrap();
                let (id, second) = all(own, &s).await.unwrap()[0].clone();
                own.delete_in(&mut a, &s, id).await.unwrap();
                own.insert_in(&mut a, &second).await.unwrap();
            }
            a.commit().await.unwrap();
            c.check().await.unwrap();
        }
        // Two tables of one storage; storage without a name.
        let mut a = c.database().begin(RC);
        let two = with(with(head(), 0, Datum::Int4(50)), 4, name("two"));
        c.relations.insert_in(&mut a, &two).await.unwrap();
        let s = a.statement().unwrap();
        let done = c.table(&s, PUBLIC, "two").await;
        assert_eq!(state(done), SqlState::DATA_CORRUPTED);
        a.rollback().await.unwrap();
        // Two names of one index.
        let mut a = c.database().begin(RC);
        let twice = with(with(pkey(), 1, Datum::Int4(50)), 4, name("two"));
        let id = c.relations.insert_in(&mut a, &twice).await.unwrap();
        a.commit().await.unwrap();
        assert_eq!(state(c.check().await), SqlState::DATA_CORRUPTED);
        let _ = c.relations.delete(id).await.unwrap();
        let schema = one.storage_schema().unwrap().0;
        let more = c.database().create_table(schema).await.unwrap();
        assert_eq!(state(c.check().await), SqlState::DATA_CORRUPTED);
        c.database().drop_table(&more).await.unwrap();
    });
}

#[test]
fn a_database_without_a_catalog_is_refused() {
    let env = SimEnv::new(1, SimConfig::default());
    let e = env.clone();
    env.block_on(async move {
        let c = config();
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        let db = Database::open(e.clone(), c).await.unwrap();
        db.close().await.unwrap();
        let refused = Catalog::open(e, config()).await.err().unwrap();
        assert_eq!(refused.sqlstate(), SqlState::DATA_CORRUPTED);
    })
    .unwrap();
}
