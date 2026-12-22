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

async fn commit(txn: Txn, wal: &Wal<SimEnv>) -> Committed {
    let credit = wal.credit(COMMIT_LEN).await.unwrap();
    txn.commit(wal, credit).unwrap()
}

#[test]
fn a_snapshot_shows_what_was_committed_before_it() {
    let found = with_log(|wal| async move {
        let all = Manager::new(1, wal.insert_position());
        let (a, b) = (all.begin(), all.begin());
        let empty = all.snapshot();
        assert_eq!((empty.ts(), all.next()), (Ts::ZERO, 1));
        // IDs come with the first use, not with the beginning.
        let writer = b.writer().unwrap();
        assert_eq!((b.id().unwrap().get(), a.id().unwrap().get()), (1, 2));
        assert!(b.is(&writer) && !a.is(&writer));
        assert_eq!(writer.status(), Status::Active);
        let before = all.snapshot();
        let done = commit(b, &wal).await;
        assert_eq!(done.ts, Ts::new(3));
        let Committed { ts, end } = done;
        assert_eq!(writer.status(), Status::Committed { ts, end });
        // Visible at once, and to be told once it is durable.
        let after = all.snapshot();
        assert!(!empty.sees(&writer) && !before.sees(&writer) && after.sees(&writer));
        assert_eq!(after.depends_on(), end);
        assert!(before.depends_on() < end && wal.durable() < end);
        wal.wait_durable(end).await.unwrap();
        // One without changes ends without a record, and nobody sees it.
        let other = a.writer().unwrap();
        assert!(!a.has_logged());
        a.end();
        assert_eq!(other.status(), Status::Gone);
        assert!(!all.snapshot().sees(&other));
        assert_eq!(all.next(), 4);
    });
    assert_eq!(found, [(1, 3)]);
}

#[test]
fn a_commit_that_fails_leaves_the_transaction_active() {
    with_log(|wal| async move {
        // One value is left, and the ID takes it.
        let all = Manager::new(MAX_TS - 1, Lsn::ZERO);
        let txn = all.begin();
        assert_eq!(txn.id().unwrap().get(), MAX_TS - 1);
        let credit = wal.credit(COMMIT_LEN).await.unwrap();
        let (txn, error) = txn.commit(&wal, credit).unwrap_err();
        assert_eq!(error, TxnError::Exhausted);
        assert_eq!(error.sqlstate(), SqlState::PROGRAM_LIMIT_EXCEEDED);
        assert_eq!(all.begin().id(), Err(TxnError::Exhausted));
        assert_eq!(all.next(), MAX_TS);
        let writer = txn.writer().unwrap();
        assert_eq!(writer.status(), Status::Active);
        txn.end();
        // The log stops between the credit and the commit.
        let all = Manager::new(1, Lsn::ZERO);
        let txn = all.begin();
        let credit = wal.credit(COMMIT_LEN).await.unwrap();
        wal.stop("write", "f", columnite_sys::SysError::Os(5));
        let (txn, error) = txn.commit(&wal, credit).unwrap_err();
        assert!(matches!(error, TxnError::Log(_)), "{error}");
        assert!(std::error::Error::source(&error).is_some());
        // No timestamp was drawn for it.
        assert_eq!((txn.id().unwrap().get(), all.next()), (1, 2));
    });
}

#[test]
fn undo_from_is_the_first_group_of_whoever_is_active() {
    let all = Manager::new(1, Lsn::ZERO);
    let (a, b, c) = (all.begin(), all.begin(), all.begin());
    // The older ID comes second into the log.
    let (at_a, at_b) = (Lsn::new(800), Lsn::new(400));
    a.id().unwrap();
    assert_eq!(b.forward().unwrap().prev, Lsn::ZERO);
    b.logged(at_b, Lsn::new(440));
    a.logged(at_a, at_a);
    assert_eq!(all.undo_from(Lsn::new(900)), at_b);
    assert_eq!(all.undo_from(Lsn::new(300)), Lsn::new(300));
    assert!(b.has_logged() && !c.has_logged());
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
    // Forgotten with changes, it stays: the changes are still there.
    let writer = a.writer().unwrap();
    drop(a);
    assert_eq!(writer.status(), Status::Active);
    assert_eq!(all.undo_from(Lsn::new(1300)), at_a);
    let writer = c.writer().unwrap();
    drop(c);
    assert_eq!(writer.status(), Status::Gone);
}

#[test]
#[should_panic(expected = "neither committed nor undone")]
fn changes_cannot_be_forgotten() {
    let all = Manager::new(1, Lsn::ZERO);
    let txn = all.begin();
    txn.logged(Lsn::new(8), Lsn::new(8));
    txn.end();
}

#[test]
fn the_youngest_in_a_circle_gives_way() {
    let all = Manager::new(1, Lsn::ZERO);
    let (a, b, c) = (all.begin(), all.begin(), all.begin());
    let name = |txn: &Txn| [txn.writer().unwrap()];
    let counts: [Arc<Count>; 3] = Default::default();
    let mut wait_c = c.wait(&name(&a));
    let mut wait_b = b.wait(&name(&c));
    assert!(poll(&mut wait_c, &counts[2]).is_pending());
    assert!(poll(&mut wait_b, &counts[1]).is_pending());
    // `a` closes the circle, and `c` is told.
    let mut wait_a = a.wait(&name(&b));
    assert!(poll(&mut wait_a, &counts[0]).is_pending());
    assert_eq!(counts[2].0.load(Ordering::Relaxed), 1);
    let error = poll(&mut wait_c, &counts[2]);
    assert_eq!(error, Poll::Ready(Err(TxnError::Deadlock)));
    assert_eq!(TxnError::Deadlock.sqlstate(), SqlState::DEADLOCK_DETECTED);
    drop(wait_c);
    // The others wait on until it has been rolled back.
    assert!(poll(&mut wait_b, &counts[1]).is_pending());
    c.end();
    assert_eq!(counts[1].0.load(Ordering::Relaxed), 1);
    assert_eq!(poll(&mut wait_b, &counts[1]), Poll::Ready(Ok(())));
    drop(wait_b);
    b.end();
    assert_eq!(poll(&mut wait_a, &counts[0]), Poll::Ready(Ok(())));
    // The one that closes the circle may be the youngest itself.
    drop(wait_a);
    let d = all.begin();
    let mut wait_a = a.wait(&name(&d));
    assert!(poll(&mut wait_a, &counts[0]).is_pending());
    let mut wait_d = d.wait(&name(&a));
    let error = poll(&mut wait_d, &counts[2]);
    assert_eq!(error, Poll::Ready(Err(TxnError::Deadlock)));
}

/// A wait that ends by a timeout closes no circle any more.
#[test]
fn a_dropped_wait_is_forgotten() {
    let all = Manager::new(1, Lsn::ZERO);
    let (a, b) = (all.begin(), all.begin());
    let count = Arc::new(Count::default());
    let mut wait = a.wait(&[b.writer().unwrap()]);
    assert!(poll(&mut wait, &count).is_pending());
    drop(wait);
    let mut wait = b.wait(&[a.writer().unwrap()]);
    assert!(poll(&mut wait, &count).is_pending());
    a.end();
    assert_eq!(count.0.load(Ordering::Relaxed), 1);
    assert_eq!(poll(&mut wait, &count), Poll::Ready(Ok(())));
}

/// Whether some of these wait for each other in a circle: take away, again
/// and again, everybody who waits for one that is not left.
fn has_circle(waits: &[Option<Vec<usize>>]) -> bool {
    let mut left: Vec<bool> = waits.iter().map(Option::is_some).collect();
    loop {
        let free = (0..waits.len()).find(|&at| {
            left[at]
                && waits[at]
                    .as_ref()
                    .is_some_and(|on| on.iter().all(|&o| !left[o]))
        });
        match free {
            Some(at) => left[at] = false,
            None => return left.contains(&true),
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

    /// Whoever waits is woken when an owner ends; one gives way exactly when
    /// there is a circle; and in the end everybody gets through.
    #[test]
    fn nobody_waits_for_ever(
        ops in proptest::collection::vec((0..6_usize, 0..64_u8, any::<bool>()), 1..80),
    ) {
        let all = Manager::new(1, Lsn::ZERO);
        let txns: Vec<_> = (0..6).map(|_| all.begin()).collect();
        let writers: Vec<_> = txns.iter().map(|txn| txn.writer().unwrap()).collect();
        let counts: Vec<_> = (0..6).map(|_| Arc::new(Count::default())).collect();
        let woken = |at: usize| counts[at].0.swap(0, Ordering::Relaxed) > 0;
        let mut waits: Vec<Option<Wait<'_>>> = (0..6).map(|_| None).collect();
        let mut on: Vec<Option<Vec<usize>>> = vec![None; 6];
        let active = |at: usize| writers[at].status() == Status::Active;
        // Ends one that does not wait, and polls the others.
        let end = |at: usize, waits: &mut Vec<Option<Wait<'_>>>, on: &mut Vec<Option<Vec<usize>>>| {
            all.end(&txns[at].shared, Status::Gone);
            for other in 0..6 {
                let waited = on[other].as_ref().is_some_and(|on| on.contains(&at));
                assert_eq!(woken(other), waited, "{other} waits for {at}");
                if waited {
                    let mut wait = waits[other].take().unwrap();
                    assert_eq!(poll(&mut wait, &counts[other]), Poll::Ready(Ok(())));
                    on[other] = None;
                }
            }
        };
        let rest = (0..6).map(|at| (at, 0, true));
        for (at, mask, ends) in ops.into_iter().chain(rest.clone()).chain(rest.clone())
            .chain(rest.clone()).chain(rest.clone()).chain(rest.clone()).chain(rest)
        {
            if !active(at) || on[at].is_some() {
                continue;
            }
            if ends {
                end(at, &mut waits, &mut on);
                continue;
            }
            let owners: Vec<_> = (0..6)
                .filter(|&o| o != at && mask >> o & 1 == 1 && active(o))
                .collect();
            if owners.is_empty() {
                continue;
            }
            let names: Vec<_> = owners.iter().map(|&o| writers[o].clone()).collect();
            let mut wait = txns[at].wait(&names);
            let answer = poll(&mut wait, &counts[at]);
            on[at] = Some(owners);
            waits[at] = Some(wait);
            let circle = has_circle(&on);
            let mut gave_way = Vec::new();
            if answer.is_ready() {
                prop_assert_eq!(answer, Poll::Ready(Err(TxnError::Deadlock)));
                gave_way.push(at);
            }
            gave_way.extend((0..6).filter(|&o| woken(o)));
            prop_assert_eq!(!gave_way.is_empty(), circle);
            for &victim in &gave_way {
                let mut wait = waits[victim].take().unwrap();
                if victim != at {
                    let told = poll(&mut wait, &counts[victim]);
                    prop_assert_eq!(told, Poll::Ready(Err(TxnError::Deadlock)));
                }
                on[victim] = None;
            }
            prop_assert!(!has_circle(&on));
            // A victim is rolled back.
            for victim in gave_way {
                if active(victim) {
                    end(victim, &mut waits, &mut on);
                }
            }
        }
        prop_assert!((0..6).all(|at| !active(at)), "{:?}", on);
    }
}
