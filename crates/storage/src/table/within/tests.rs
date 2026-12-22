// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::Duration;

use columnite_base::error::{SqlError, SqlState};
use columnite_base::id::Ts;
use columnite_base::memory::{Limit, MemoryBudget};
use columnite_buffer::page::PAGE_SIZE;
use columnite_hot::page::Column;
use columnite_sys::rng::Rng;
use columnite_sys::sim::{SimConfig, SimEnv};
use columnite_sys::{Env, SysError};
use columnite_types::DataType;
use columnite_wal::segment::Geometry;

use super::*;
use crate::check::check;
use crate::create::create;
use crate::database::{Database, MIN_LOG_BUFFER};
use crate::store::{Checkpoints, Config, yield_now};
use crate::table::{IndexSchema, MAX_PINS, Schema};
use crate::transaction::TransactionError;

fn config() -> Config {
    Config {
        geometry: Geometry::new(1 << 20).unwrap(),
        log_buffer: MIN_LOG_BUFFER,
        budget: MemoryBudget::root("test", Limit::Unlimited),
        max_frames: MAX_PINS,
        grow_by: 1 << 18,
        apply: |_, _| false,
        check: |_| None,
        undo: |_| None,
        checkpoints: Checkpoints::DEFAULT,
    }
}

/// A key that is unique, a number, and a text that may fill the page.
fn schema() -> Schema {
    let column = |data_type, nullable| Column {
        data_type,
        nullable,
    };
    let index = |column, unique| IndexSchema {
        columns: vec![(column, false)],
        unique,
    };
    Schema {
        version: 1,
        columns: vec![
            column(DataType::Int4, true),
            column(DataType::Int4, false),
            column(DataType::Text, false),
        ],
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
    let env = SimEnv::new(1, SimConfig::default());
    let e = env.clone();
    env.block_on(async move {
        let c = config();
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        let db = Rc::new(Database::open(e.clone(), c).await.unwrap());
        let table = db.create_table(schema()).await.unwrap();
        f(e.clone(), Rc::clone(&db), table.clone()).await;
        look(&db).await;
        // Nothing is left when nobody needs it.
        e.sleep(Duration::from_secs(1)).await;
        let left = format!("{:?}", table.0.versions.borrow());
        assert!(table.0.versions.borrow().is_empty(), "{left}");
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
            let part = table.scan_index_in(statement, index, &first, None).await?;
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
        let part = table.scan_index_in(&statement, 0, &from, Some(&to)).await;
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
            let refused = Err(TableError::Unique { index: 0 });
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
        assert_eq!(refused.unwrap_err(), TableError::Unique { index: 0 });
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
        assert_eq!(twice, Err(TableError::Unique { index: 0 }));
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
        let ts = statement.view().unwrap().snapshot.ts();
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
        let len = [3, 300, 1200, 1900][self.below(4)];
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
    for seed in 0..40 {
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
            (world.latest(), world.counts.get())
        });
        let (expected, count) = run.unwrap();
        (0..7).for_each(|n| counts[n] += count[n]);
        env.crash();
        let e = env.clone();
        env.block_on(async move {
            let db = Database::open(e.clone(), config()).await.unwrap();
            let roots = db.tables().await.unwrap().remove(0);
            let table = db.table(roots.table, &schema()).await.unwrap();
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
