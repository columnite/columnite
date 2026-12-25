// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::task::Wake;

use columnite_base::memory::{Limit, MemoryBudget};
use columnite_sys::Disk;
use columnite_sys::sim::{SimConfig, SimEnv};
use columnite_wal::open::{Config, Opening, create};
use columnite_wal::record::Record;
use columnite_wal::scan::Anchor;
use columnite_wal::segment::{DIRECTORY, Geometry, LogId};
use proptest::prelude::*;

use super::*;

thread_local! {
    /// How many transactions were asked whether they wait for one that ends.
    pub(super) static LOOKED: Cell<usize> = const { Cell::new(0) };
}

/// Many open transactions cost those nothing for which nobody waits (P2-A13).
#[test]
fn only_an_end_that_somebody_waits_for_looks_at_the_others() {
    let manager = Manager::new(1, Lsn::ZERO);
    let _idle: Vec<_> = (0..100).map(|_| manager.begin()).collect();
    LOOKED.set(0);
    let (a, b) = (manager.begin(), manager.begin());
    manager.begin().end();
    let writer = a.writer().unwrap();
    let mut cx = Context::from_waker(std::task::Waker::noop());
    {
        // One that gives up is not counted any more.
        let mut wait = std::pin::pin!(b.wait(&writer));
        assert!(wait.as_mut().poll(&mut cx).is_pending());
        assert_eq!(a.shared.waited_for.get(), 1);
    }
    a.released();
    assert_eq!((a.shared.waited_for.get(), LOOKED.get()), (0, 0));
    let mut wait = std::pin::pin!(b.wait(&writer));
    assert!(wait.as_mut().poll(&mut cx).is_pending());
    a.end();
    assert_eq!(LOOKED.get(), 101);
    assert!(wait.as_mut().poll(&mut cx).is_ready());
}

#[derive(Default)]
struct Count(AtomicU32);

impl Wake for Count {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

fn poll(wait: &mut Wait<'_>, count: &Arc<Count>) -> Poll<Result<(), TxnError>> {
    let waker = Waker::from(Arc::clone(count));
    Pin::new(wait).poll(&mut Context::from_waker(&waker))
}

fn log() -> LogId {
    LogId {
        cluster_id: [7; 16],
        timeline: 1,
        geometry: Geometry::new(128 << 10).unwrap(),
    }
}

/// Runs `f` with a new log, and returns the commits that a reader finds in it.
fn with_log<F: Future<Output = ()> + 'static>(
    f: impl FnOnce(Wal<SimEnv>) -> F + 'static,
) -> Vec<(u64, u64)> {
    let env = SimEnv::new(1, SimConfig::default());
    let e = env.clone();
    let run = env.block_on(async move {
        let config = || Config {
            log: log(),
            buffer_limit: 64 << 10,
            budget: MemoryBudget::root("wal", Limit::Unlimited),
        };
        let anchor = Anchor::new_log(log().geometry.segment_start(1).unwrap());
        e.disk().create_dir(DIRECTORY).await.unwrap();
        create(&e, &log(), &config().budget).await.unwrap();
        let mut skip = |_: &Record<'_>| {};
        let start = Opening::start(e.clone(), config(), anchor, anchor.redo, &mut skip);
        let wal = start.await.unwrap().into_wal();
        f(wal.clone()).await;
        let _ = wal.close().await;
        let mut found = Vec::new();
        let mut visit = |r: &Record<'_>| {
            if let (Some(ts), Some(txn)) = (r.commit(), r.header().txn) {
                found.push((txn.txn, ts));
            }
        };
        let again = Opening::start(e, config(), anchor, anchor.redo, &mut visit);
        again.await.unwrap().close().await;
        found
    });
    run.unwrap()
}

/// Logs a change of a transaction, as the pool will.
async fn change(txn: &Txn, wal: &Wal<SimEnv>) -> Lsn {
    let header = RecordHeader {
        rm: 3,
        kind: 2,
        txn: Some(txn.forward().unwrap()),
        ..RecordHeader::OPEN
    };
    let credit = wal.credit(64).await.unwrap();
    let mut group = wal.begin(credit).unwrap();
    group.append(&header, &[0; 24]).unwrap();
    let placed = group.finish();
    txn.logged(placed.start(), placed.start_of(0));
    placed.end()
}

async fn commit(txn: Txn, wal: &Wal<SimEnv>) -> Committed {
    let credit = wal.credit(COMMIT_LEN).await.unwrap();
    txn.commit(wal, Some(credit)).unwrap()
}

#[test]
fn a_snapshot_shows_what_was_committed_before_it() {
    let found = with_log(|wal| async move {
        let all = Manager::new(1, wal.insert_position());
        let (a, b, reader) = (all.begin(), all.begin(), all.begin());
        let empty = reader.snapshot();
        assert_eq!(
            (empty.ts(), all.last(), all.next()),
            (Ts::ZERO, Ts::ZERO, 1)
        );
        // IDs come with the first use, not with the beginning.
        let writer = b.writer().unwrap();
        assert_eq!((b.id().unwrap().get(), a.id().unwrap().get()), (1, 2));
        assert!(b.is(&writer) && !a.is(&writer));
        change(&b, &wal).await;
        change(&b, &wal).await;
        assert_eq!(writer.status(), Status::Active);
        let before = reader.snapshot();
        let depends = reader.depends_on();
        let Committed { ts, end } = commit(b, &wal).await;
        let ts = ts.unwrap();
        assert_eq!(ts, Ts::new(3));
        assert_eq!(writer.status(), Status::Committed { ts });
        // Visible at once, and to be told once it is durable.
        assert_eq!(reader.depends_on(), depends);
        let after = reader.snapshot();
        assert!(!empty.sees(&writer) && !before.sees(&writer) && after.sees(&writer));
        assert_eq!(reader.depends_on(), end);
        assert!(depends < end && wal.durable() < end);
        wal.wait_durable(end).await.unwrap();
        // One without changes commits without a record, and nobody sees it.
        // What it has seen counts all the same.
        let _ = a.snapshot();
        let other = a.writer().unwrap();
        assert_eq!(a.commit(&wal, None).unwrap(), Committed { ts: None, end });
        assert_eq!(other.status(), Status::Gone);
        assert!(!reader.snapshot().sees(&other));
        assert_eq!(all.next(), 4);
        reader.end();
    });
    assert_eq!(found, [(1, 3)]);
}

/// Who fails because of a commit that is not in its snapshot reveals it.
#[test]
fn a_commit_that_is_met_counts() {
    with_log(|wal| async move {
        let all = Manager::new(1, Lsn::ZERO);
        let (a, b) = (all.begin(), all.begin());
        let snapshot = a.snapshot();
        change(&b, &wal).await;
        let writer = b.writer().unwrap();
        let count = Arc::new(Count::default());
        let mut wait = a.wait(&writer);
        assert!(poll(&mut wait, &count).is_pending());
        let Committed { ts, end } = commit(b, &wal).await;
        // Who has waited for it finds it committed.
        assert_eq!(count.0.load(Ordering::Relaxed), 1);
        assert_eq!(poll(&mut wait, &count), Poll::Ready(Ok(())));
        drop(wait);
        let ts = ts.unwrap();
        assert_eq!(writer.status(), Status::Committed { ts });
        assert!(snapshot.ts() < ts && a.depends_on() < end);
        a.met_commits();
        assert_eq!(a.end(), end);
    });
}

#[test]
fn the_horizon_is_the_oldest_snapshot_held() {
    let all = Manager::new(5, Lsn::ZERO);
    let txn = all.begin();
    assert_eq!((all.horizon(), all.last()), (Ts::new(4), Ts::new(4)));
    let (old, same) = (txn.snapshot(), txn.snapshot());
    all.begin().id().unwrap();
    let new = txn.snapshot();
    assert_eq!((old.ts(), new.ts()), (Ts::new(4), Ts::new(5)));
    drop(old);
    assert_eq!(all.horizon(), Ts::new(4));
    drop(same);
    assert_eq!(all.horizon(), Ts::new(5));
    all.begin().id().unwrap();
    assert_eq!(all.horizon(), Ts::new(5));
    drop(new);
    assert_eq!(all.horizon(), Ts::new(6));
}

/// Without protection a snapshot does not count, and dropping it changes
/// nothing for those who hold one of the same timestamp as others.
#[test]
fn a_snapshot_can_lose_its_protection_or_be_given_up() {
    let all = Manager::new(5, Lsn::ZERO);
    let (a, b) = (all.begin(), all.begin());
    let old = a.snapshot();
    all.begin().id().unwrap();
    let (mine, others) = ([a.snapshot(), a.snapshot()], b.snapshot());
    all.unprotect(Ts::new(5));
    assert!(!old.is_protected() && others.is_protected());
    assert_eq!(all.horizon(), Ts::new(5));
    // It never comes back.
    all.unprotect(Ts::new(2));
    assert!(!old.is_protected());
    drop(old);
    all.begin().id().unwrap();
    a.give_up_snapshots();
    drop(mine);
    assert_eq!(all.horizon(), Ts::new(5));
    b.give_up_snapshots();
    assert_eq!(all.horizon(), Ts::new(6));
    drop(others);
    assert_eq!(all.horizon(), Ts::new(6));
}

#[test]
fn a_commit_that_fails_leaves_the_transaction_active() {
    with_log(|wal| async move {
        // One value is left, and the ID takes it.
        let all = Manager::new(MAX_TS - 1, Lsn::ZERO);
        let txn = all.begin();
        assert_eq!(txn.id().unwrap().get(), MAX_TS - 1);
        change(&txn, &wal).await;
        let credit = wal.credit(COMMIT_LEN).await.unwrap();
        let error = txn.commit(&wal, Some(credit)).unwrap_err();
        assert_eq!(error, TxnError::Exhausted);
        assert_eq!(error.sqlstate(), SqlState::PROGRAM_LIMIT_EXCEEDED);
        assert_eq!(all.begin().id(), Err(TxnError::Exhausted));
        assert_eq!(all.next(), MAX_TS);
        assert_eq!(txn.writer().unwrap().status(), Status::Active);
        // The log stops between the credit and the commit.
        let all = Manager::new(1, Lsn::ZERO);
        let txn = all.begin();
        change(&txn, &wal).await;
        let credit = wal.credit(COMMIT_LEN).await.unwrap();
        wal.stop("write", "f", columnite_sys::SysError::Io);
        let error = txn.commit(&wal, Some(credit)).unwrap_err();
        assert!(matches!(error, TxnError::Log(_)), "{error}");
        assert!(std::error::Error::source(&error).is_some());
        // No timestamp was drawn for it.
        assert_eq!((txn.id().unwrap().get(), all.next()), (1, 2));
        assert_eq!(txn.writer().unwrap().status(), Status::Active);
    });
}

#[test]
fn undo_from_is_the_first_group_of_whoever_is_active() {
    let all = Manager::new(1, Lsn::ZERO);
    let (a, b) = (all.begin(), all.begin());
    // The older ID comes second into the log.
    let (at_a, at_b) = (Lsn::new(800), Lsn::new(400));
    a.id().unwrap();
    assert_eq!(b.forward().unwrap().prev, Lsn::ZERO);
    b.logged(at_b, Lsn::new(440));
    a.logged(at_a, at_a);
    assert_eq!(all.undo_from(Lsn::new(900)), at_b);
    assert_eq!(all.undo_from(Lsn::new(300)), Lsn::new(300));
    // Work, a savepoint, more work, back to the savepoint, and back whole.
    let savepoint = b.undo_position();
    assert_eq!(b.forward().unwrap().prev, savepoint);
    b.logged(Lsn::new(1000), Lsn::new(1000));
    let fields = b.compensation(savepoint).unwrap();
    assert!(fields.compensation && fields.prev == savepoint);
    b.compensated(savepoint);
    assert_eq!(b.forward().unwrap().prev, savepoint);
    b.compensated(Lsn::ZERO);
    // Back at its start it goes on, and still holds the log.
    b.logged(Lsn::new(1200), Lsn::new(1200));
    assert_eq!(all.undo_from(Lsn::new(1300)), at_b);
    b.compensated(Lsn::ZERO);
    b.end();
    assert_eq!(all.undo_from(Lsn::new(1300)), at_a);
    // Dropped, it stays: its changes are still there.
    let writer = a.writer().unwrap();
    drop(a);
    assert_eq!(writer.status(), Status::Active);
    assert_eq!(all.undo_from(Lsn::new(1300)), at_a);
}

#[test]
fn a_recovered_transaction_is_undone_under_its_own_id() {
    let all = Manager::new(78, Lsn::new(1000));
    let (id, first) = (TxnId::new(77).unwrap(), Lsn::new(200));
    let old = all.recovered(id, first, Lsn::new(240));
    assert_eq!(all.undo_from(Lsn::new(1300)), first);
    assert_eq!(old.undo_position(), Lsn::new(240));
    let fields = old.compensation(Lsn::ZERO).unwrap();
    assert_eq!((fields.txn, all.next()), (77, 78));
    old.compensated(Lsn::ZERO);
    old.end();
    assert_eq!(all.undo_from(Lsn::new(1300)), Lsn::new(1300));
}

/// Those they wait for may never end.
#[test]
fn a_stop_ends_all_waits() {
    let all = Manager::new(1, Lsn::ZERO);
    let (a, b) = (all.begin(), all.begin());
    let count = Arc::new(Count::default());
    let mut wait = a.wait(&b.writer().unwrap());
    assert!(poll(&mut wait, &count).is_pending());
    all.stop(&WalError::Closed);
    assert_eq!(count.0.load(Ordering::Relaxed), 1);
    let closed = Poll::Ready(Err(TxnError::Log(WalError::Closed)));
    assert_eq!(poll(&mut wait, &count), closed);
    drop(wait);
    all.stop(&WalError::DiskFull);
    assert_eq!(poll(&mut a.wait(&b.writer().unwrap()), &count), closed);
}

#[test]
#[should_panic(expected = "neither committed nor undone")]
fn changes_cannot_be_forgotten() {
    let all = Manager::new(1, Lsn::ZERO);
    let txn = all.begin();
    txn.logged(Lsn::new(8), Lsn::new(8));
    txn.end();
}

/// A rollback to a savepoint frees a row, and before the one that waited for
/// it runs, its wait must not close a circle.
#[test]
fn a_wait_whose_reason_is_gone_closes_no_circle() {
    let all = Manager::new(1, Lsn::ZERO);
    let (a, b) = (all.begin(), all.begin());
    let count = Arc::new(Count::default());
    let mut wait_b = b.wait(&a.writer().unwrap());
    assert!(poll(&mut wait_b, &count).is_pending());
    a.released();
    assert_eq!(count.0.load(Ordering::Relaxed), 1);
    let mut wait_a = a.wait(&b.writer().unwrap());
    assert!(poll(&mut wait_a, &count).is_pending());
    assert_eq!(poll(&mut wait_b, &count), Poll::Ready(Ok(())));
    drop(wait_b);
    // If it has to wait again, there is a circle.
    let mut wait_b = b.wait(&a.writer().unwrap());
    let error = poll(&mut wait_b, &count);
    assert_eq!(error, Poll::Ready(Err(TxnError::Deadlock)));
    assert_eq!(TxnError::Deadlock.sqlstate(), SqlState::DEADLOCK_DETECTED);
}

/// A wait that ends by a timeout closes no circle any more, also if it was
/// chosen to give way and not told yet.
#[test]
fn a_dropped_wait_is_forgotten() {
    let all = Manager::new(1, Lsn::ZERO);
    let (a, b) = (all.begin(), all.begin());
    let count = Arc::new(Count::default());
    let (name_a, name_b) = (a.writer().unwrap(), b.writer().unwrap());
    for _ in 0..2 {
        let mut wait_b = b.wait(&name_a);
        assert!(poll(&mut wait_b, &count).is_pending());
        let mut wait_a = a.wait(&name_b);
        assert!(poll(&mut wait_a, &count).is_pending());
        assert_eq!(count.0.swap(0, Ordering::Relaxed), 1);
    }
    let mut wait = b.wait(&name_a);
    assert!(poll(&mut wait, &count).is_pending());
    a.end();
    assert_eq!(poll(&mut wait, &count), Poll::Ready(Ok(())));
    drop(wait);
    assert_eq!(poll(&mut b.wait(&name_a), &count), Poll::Ready(Ok(())));
}

/// What the model expects of one that waits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Expect {
    Wait(usize),
    Again,
    Deadlock,
}

/// Those that wait for each other in a circle: take away, again and again,
/// everybody who waits for one that is not left, or for whom nobody waits.
fn in_circle(waits: &[Option<Expect>]) -> Vec<usize> {
    let mut left: Vec<usize> = (0..waits.len()).collect();
    loop {
        let before = left.clone();
        let on = |at: usize| match waits[at] {
            Some(Expect::Wait(on)) => Some(on),
            _ => None,
        };
        left.retain(|&at| {
            on(at).is_some_and(|on| before.contains(&on))
                && before.iter().any(|&other| on(other) == Some(at))
        });
        if left == before {
            return left;
        }
    }
}

const N: usize = 6;

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

    /// Against a model, with those that wait running late: who is woken and
    /// when, who gives way (the youngest in a circle, and nobody without
    /// one), and that everybody gets through in the end.
    #[test]
    fn nobody_waits_for_ever(
        ops in proptest::collection::vec((0..N, 0..N, 0..8_u8), 1..120),
    ) {
        let all = Manager::new(1, Lsn::ZERO);
        let txns: Vec<_> = (0..N).map(|_| all.begin()).collect();
        // IDs against the order of beginning: that one counts.
        let mut writers: Vec<_> = txns.iter().rev().map(|txn| txn.writer().unwrap()).collect();
        writers.reverse();
        let counts: Vec<_> = (0..N).map(|_| Arc::new(Count::default())).collect();
        let mut waits: Vec<Option<Wait<'_>>> = (0..N).map(|_| None).collect();
        let mut model: Vec<Option<Expect>> = vec![None; N];
        let active = |at: usize| writers[at].status() == Status::Active;
        // In the end everybody ends as soon as it can: one that waits needs
        // a turn to see that it may go on, and another one to end.
        let rest = (0..2 * N * N).map(|n| (n % N, 0, 7));
        for (at, on, op) in ops.into_iter().chain(rest) {
            if !active(at) {
                continue;
            }
            let mut woken = Vec::new();
            if let Some(expect) = model[at] {
                // It runs, late or in vain, or its wait is dropped.
                let mut wait = waits[at].take().unwrap();
                let answer = poll(&mut wait, &counts[at]);
                match expect {
                    Expect::Wait(_) => {
                        prop_assert!(answer.is_pending());
                        if op != 0 {
                            waits[at] = Some(wait);
                            continue;
                        }
                    }
                    Expect::Again => prop_assert_eq!(answer, Poll::Ready(Ok(()))),
                    Expect::Deadlock => {
                        prop_assert_eq!(answer, Poll::Ready(Err(TxnError::Deadlock)));
                    }
                }
                drop(wait);
                model[at] = None;
                if expect != Expect::Deadlock {
                    continue;
                }
            }
            // Also a victim that was told: it may end, or give up locks.
            if op >= 5 {
                if op == 5 {
                    txns[at].released();
                } else {
                    all.end(&txns[at].shared, Status::Gone);
                }
                woken.extend((0..N).filter(|&o| model[o] == Some(Expect::Wait(at))));
                for &o in &woken {
                    model[o] = Some(Expect::Again);
                }
            } else if on != at {
                let mut wait = txns[at].wait(&writers[on]);
                let answer = poll(&mut wait, &counts[at]);
                if !active(on) {
                    prop_assert_eq!(answer, Poll::Ready(Ok(())));
                    continue;
                }
                model[at] = Some(Expect::Wait(on));
                let youngest = in_circle(&model).into_iter().max();
                if youngest == Some(at) {
                    prop_assert_eq!(answer, Poll::Ready(Err(TxnError::Deadlock)));
                    model[at] = None;
                    continue;
                }
                prop_assert!(answer.is_pending());
                waits[at] = Some(wait);
                if let Some(victim) = youngest {
                    model[victim] = Some(Expect::Deadlock);
                    woken.push(victim);
                }
                prop_assert!(in_circle(&model).is_empty());
            }
            for (o, count) in counts.iter().enumerate() {
                let times = count.0.swap(0, Ordering::Relaxed);
                prop_assert_eq!(times, u32::from(woken.contains(&o)), "{}", o);
            }
        }
        prop_assert!((0..N).all(|at| !active(at)), "{:?}", model);
    }
}
