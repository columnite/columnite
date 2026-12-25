// SPDX-License-Identifier: AGPL-3.0-only

//! What an opening learns from the log before it changes a page (P2-A1).

use std::collections::{BTreeMap, BTreeSet};

use columnite_base::id::{Lsn, TxnId};
use columnite_base::memory::{MemoryBudget, MemoryReservation, OutOfBudget};
use columnite_buffer::pool::PoolError;
use columnite_hot::page::RM_HOT;
use columnite_txn::manager::TXN_SIZE;
use columnite_wal::error::WalError;
use columnite_wal::record::{MAX_TS, RM_TXN, Record, TxnFields};

use super::{StoreError, undo};
use crate::system::RM_SYSTEM;

/// The first value of the counter that gives transaction IDs and timestamps.
const FIRST: u64 = 1;
/// Memory for a transaction without a commit, and for the ID of one that has
/// committed, with what the trees need around them.
const SEEN: usize = 128;
const COMMITTED: usize = 24;
/// What undo keeps for a transaction: its place in the list, which can be half
/// empty, the transaction itself, and its space in the log, with what the maps
/// need around them.
pub(super) const UNFINISHED: usize = 2 * size_of::<Unfinished>() + 2 * TXN_SIZE + 256;
/// Memory is reserved in pieces of this size.
const PIECE: usize = 64 << 10;

/// A transaction that has to be undone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Unfinished {
    pub(super) id: TxnId,
    /// The start of its first group.
    pub(super) first: Lsn,
    /// The start of the record that undo reverses first.
    pub(super) undo: Lsn,
    /// How many changes undo has to reverse.
    pub(super) changes: u64,
}

/// What the log says.
#[derive(Debug)]
pub(super) struct Found {
    /// The next value of the counter.
    pub(super) next: u64,
    /// The last one to have changed something comes first.
    pub(super) unfinished: Vec<Unfinished>,
    /// All that undo needs for them, if there are any. It is reserved before
    /// the pool starts, which takes what it can get and gives nothing back.
    pub(super) memory: Option<MemoryReservation>,
}

/// The records of a transaction so far.
#[derive(Clone, Copy, Debug)]
struct Seen {
    /// The start of its first group. `None` if it had records before the
    /// first one that is read: then it must have ended, since the log is
    /// read from the first change of every transaction that had not.
    first: Option<Lsn>,
    /// The fields of its last record.
    last: TxnFields,
    /// Its undo position after that.
    undo: Lsn,
    /// Its changes that are not reversed, as far as they were seen.
    changes: u64,
}

#[derive(Debug)]
enum Problem {
    /// This record breaks a rule.
    Rule(Lsn),
    Memory(OutOfBudget),
}

/// Looks at every record from `undo_from` on, in their order.
///
/// The log's reader reports records before it knows that the log is intact,
/// so a problem is kept, and counts only if the reader has none.
#[derive(Debug)]
pub(super) struct Analysis {
    /// Above every value seen.
    next: u64,
    /// The start of the first record.
    from: Option<Lsn>,
    /// The start of the group that has not ended.
    group: Option<Lsn>,
    /// By ID, those without a commit.
    seen: BTreeMap<u64, Seen>,
    committed: BTreeSet<u64>,
    budget: MemoryBudget,
    memory: Option<MemoryReservation>,
    problem: Option<Problem>,
}

impl Analysis {
    /// # Arguments
    /// * `budget` - where memory for the transactions is reserved.
    pub(super) fn new(budget: &MemoryBudget) -> Self {
        Self {
            next: FIRST,
            from: None,
            group: None,
            seen: BTreeMap::new(),
            committed: BTreeSet::new(),
            budget: budget.clone(),
            memory: None,
            problem: None,
        }
    }

    /// Takes in the next record.
    pub(super) fn visit(&mut self, record: &Record<'_>) {
        if self.problem.is_some() {
            return;
        }
        if self.accept(record).is_none() {
            self.problem = Some(Problem::Rule(record.start()));
            return;
        }
        let needed = self.seen.len() * SEEN + self.committed.len() * COMMITTED;
        let size = self.memory.as_ref().map_or(0, MemoryReservation::size);
        if needed > size {
            let more = needed.next_multiple_of(PIECE);
            let grown = match &mut self.memory {
                Some(memory) => memory.try_resize(more),
                None => self.budget.try_reserve(more).map(|m| self.memory = Some(m)),
            };
            self.problem = grown.err().map(Problem::Memory);
        }
    }

    /// # Returns
    /// `None` if the record breaks a rule.
    fn accept(&mut self, record: &Record<'_>) -> Option<()> {
        let from = *self.from.get_or_insert(record.start());
        let group = *self.group.get_or_insert(record.start());
        let header = record.header();
        if header.group_end {
            self.group = None;
        }
        if record.is_checkpoint() {
            let next = u64::from_le_bytes(record.body().try_into().ok()?);
            // It covers everything that was drawn before it.
            if !(self.next..=MAX_TS).contains(&next) {
                return None;
            }
            self.next = next;
        }
        if let Some(t) = header.txn {
            // Only what can be undone, and commits.
            matches!(header.rm, RM_HOT | RM_SYSTEM | RM_TXN).then_some(())?;
            // The counter stops below its last value.
            (t.txn < MAX_TS).then_some(())?;
            self.next = self.next.max(t.txn + 1);
            self.follow(t, record.start(), group, from)?;
        }
        if let Some(ts) = record.commit() {
            // Drawn when the record was placed, so above everything before it.
            if !(self.next..MAX_TS).contains(&ts) {
                return None;
            }
            self.next = ts + 1;
            let txn = header.txn?.txn;
            self.seen.remove(&txn);
            self.committed.insert(txn);
        }
        Some(())
    }

    /// Checks that a record continues its transaction (P2-A1, "What the
    /// reader checks").
    fn follow(&mut self, t: TxnFields, at: Lsn, group: Lsn, from: Lsn) -> Option<()> {
        if self.committed.contains(&t.txn) {
            return None;
        }
        let (first, before) = if let Some(seen) = self.seen.get(&t.txn) {
            let follows = match (t.compensation, seen.last.compensation) {
                (false, _) => t.prev == seen.undo,
                (true, false) => t.prev == seen.last.prev,
                (true, true) => t.prev < seen.last.prev,
            };
            follows.then_some((seen.first, seen.changes))?
        } else {
            // What it goes back to would have been seen.
            (t.prev < from).then_some(())?;
            let begins = t.prev == Lsn::ZERO && !t.compensation;
            (begins.then_some(group), 0)
        };
        let undo = if t.compensation { t.prev } else { at };
        let changes = if t.compensation {
            before.saturating_sub(1)
        } else {
            before + 1
        };
        // Else a compensation has gone past a change (P2-A13).
        let fits = (undo == Lsn::ZERO) == (changes == 0);
        (first.is_none() || fits).then_some(())?;
        let seen = Seen {
            first,
            last: t,
            undo,
            changes,
        };
        self.seen.insert(t.txn, seen);
        Some(())
    }

    /// # Errors
    /// [`PoolError::Redo`] with the position of the first record that breaks
    /// a rule; [`WalError::OutOfMemory`].
    pub(super) fn finish(mut self) -> Result<Found, StoreError> {
        match self.problem {
            Some(Problem::Rule(at)) => return Err(PoolError::Redo(at, None).into()),
            Some(Problem::Memory(e)) => return Err(WalError::OutOfMemory(e).into()),
            None => {}
        }
        let mut unfinished = Vec::new();
        for (&id, seen) in &self.seen {
            if seen.undo == Lsn::ZERO {
                continue; // rolled back
            }
            // A compensation may have gone back to before its first change.
            let first = seen.first.filter(|&first| first <= seen.undo);
            let (Some(id), Some(first)) = (TxnId::new(id), first) else {
                return Err(PoolError::Redo(seen.undo, None).into());
            };
            unfinished.push(Unfinished {
                id,
                first,
                undo: seen.undo,
                changes: seen.changes,
            });
        }
        unfinished.sort_by_key(|u| std::cmp::Reverse(u.undo));
        let memory = if unfinished.is_empty() {
            None
        } else {
            let needed = unfinished.len() * UNFINISHED + undo::BUFFERS;
            match &mut self.memory {
                Some(memory) => memory.try_resize(needed),
                None => (self.budget.try_reserve(needed)).map(|m| self.memory = Some(m)),
            }
            .map_err(WalError::OutOfMemory)?;
            self.memory.take()
        };
        Ok(Found {
            next: self.next,
            unfinished,
            memory,
        })
    }
}

#[cfg(test)]
mod tests {
    use columnite_base::memory::Limit;
    use columnite_wal::record::{KIND_COMMIT, RecordHeader, Seed, stamp};
    use columnite_wal::segment::{Geometry, LogId};

    use super::*;

    /// Analyses these records, each at its number times 4096.
    ///
    /// # Returns
    /// What was found, or the number of the record that is refused.
    fn find(records: &[(RecordHeader, Vec<u8>)]) -> Result<Found, u64> {
        let seed = Seed::new(&LogId {
            cluster_id: [1; 16],
            timeline: 1,
            geometry: Geometry::DEFAULT,
        });
        let budget = MemoryBudget::root("test", Limit::Unlimited);
        let mut analysis = Analysis::new(&budget);
        for (n, (header, body)) in (1..).zip(records) {
            let (at, mut bytes) = (Lsn::new(n * 4096), Vec::new());
            header.append_to(body, &mut bytes).unwrap();
            stamp(seed, &mut bytes, at, 0, at);
            analysis.visit(&Record::decode(seed, &bytes, at).unwrap());
        }
        analysis.finish().map_err(|e| match e {
            StoreError::Pages(PoolError::Redo(at, None)) => at.get() / 4096,
            e => panic!("{e}"),
        })
    }

    fn analyse(records: &[(RecordHeader, Vec<u8>)]) -> Result<u64, u64> {
        find(records).map(|found| found.next)
    }

    /// Records of transaction 7 and others: the number of the record that
    /// each goes back to, and whether it is a compensation or a commit.
    #[derive(Clone, Copy)]
    enum R {
        F(u64, u64),
        C(u64, u64),
        End(u64, u64),
        /// Without a transaction, and the group goes on.
        Part,
    }
    use R::*;

    fn chain(records: &[R]) -> Result<Vec<(u64, u64, u64)>, u64> {
        let record = |(n, r): (u64, &R)| {
            let (txn, prev, rm) = match *r {
                F(txn, prev) | C(txn, prev) => (txn, prev, RM_HOT),
                End(txn, prev) => (txn, prev, RM_TXN),
                Part => {
                    return (
                        RecordHeader {
                            rm: 2,
                            group_end: false,
                            ..RecordHeader::OPEN
                        },
                        vec![],
                    );
                }
            };
            let (mut header, body) = of(txn, rm, (1000 + n).to_le_bytes().to_vec());
            header.txn = Some(TxnFields {
                txn,
                prev: Lsn::new(prev * 4096),
                compensation: matches!(r, C(..)),
            });
            (header, body)
        };
        let records: Vec<_> = (1..).zip(records).map(record).collect();
        let found = find(&records)?.unfinished;
        let numbers = |u: &Unfinished| (u.id.get(), u.first.get() / 4096, u.undo.get() / 4096);
        Ok(found.iter().map(numbers).collect())
    }

    #[test]
    fn unfinished_transactions_are_found() {
        for (log, found) in [
            (vec![], vec![]),
            (vec![F(7, 0), End(7, 1)], vec![]),
            // The group of the first change starts before it.
            (vec![Part, F(7, 0), F(7, 2)], vec![(7, 1, 3)]),
            // The last one first.
            (
                vec![F(7, 0), F(8, 0), F(9, 0), End(9, 3), F(7, 1)],
                vec![(7, 1, 5), (8, 2, 2)],
            ),
            // Undo was under way: 3 and 2 are reversed.
            (
                vec![F(7, 0), F(7, 1), F(7, 2), C(7, 2), C(7, 1)],
                vec![(7, 1, 1)],
            ),
            (vec![F(7, 0), F(7, 1), C(7, 1), C(7, 0)], vec![]),
            // Back to a savepoint, new work, and undo of that.
            (vec![F(7, 0), F(7, 1), C(7, 1), F(7, 1)], vec![(7, 1, 4)]),
            (
                vec![F(7, 0), F(7, 1), C(7, 1), F(7, 1), C(7, 1)],
                vec![(7, 1, 1)],
            ),
            // Back to the start (P2-A1), and new work.
            (vec![F(7, 0), C(7, 0), F(7, 0)], vec![(7, 1, 3)]),
            (vec![F(7, 0), C(7, 0), F(7, 0), C(7, 0)], vec![]),
            (vec![F(7, 0), C(7, 0), End(7, 0)], vec![]),
        ] {
            assert_eq!(chain(&log), Ok(found));
        }
    }

    #[test]
    fn broken_chains_are_refused() {
        for (log, at) in [
            (vec![F(7, 0), End(7, 1), F(7, 0)], 3),
            (vec![F(7, 0), End(7, 1), C(7, 0)], 3),
            (vec![F(7, 0), F(7, 0)], 2),
            (vec![F(7, 0), End(7, 0)], 2),
            (vec![F(7, 0), F(8, 0), F(7, 2)], 3),
            // A step too far, and one that is repeated.
            (vec![F(7, 0), F(7, 1), C(7, 0)], 3),
            (vec![F(7, 0), F(7, 1), C(7, 1), C(7, 1)], 4),
            (vec![F(7, 0), C(7, 0), C(7, 0)], 3),
            // A second step too far, to the start and not so far.
            (vec![F(7, 0), F(7, 1), F(7, 2), C(7, 2), C(7, 0)], 5),
            // To a compensation.
            (vec![F(7, 0), F(7, 1), C(7, 1), F(7, 3)], 4),
            // The first one seen goes back to one that is not its own.
            (vec![F(8, 0), F(7, 1)], 2),
        ] {
            assert_eq!(chain(&log), Err(at));
        }
    }

    /// A transaction whose first records are not read has to have ended.
    #[test]
    fn what_began_before_the_log_that_is_read() {
        let log = |last: &[(RecordHeader, Vec<u8>)]| {
            let (mut header, body) = of(7, RM_HOT, vec![]);
            header.txn = header.txn.map(|t| TxnFields {
                prev: Lsn::new(8),
                ..t
            });
            let mut log = vec![(header, body)];
            log.extend_from_slice(last);
            find(&log).map(|found| found.unfinished.len())
        };
        let (mut end, body) = commit(7, 9);
        end.txn = end.txn.map(|t| TxnFields {
            prev: Lsn::new(4096),
            ..t
        });
        assert_eq!(log(&[(end, body)]), Ok(0));
        assert_eq!(log(&[]), Err(1));
    }

    #[test]
    fn only_changes_that_can_be_undone_belong_to_transactions() {
        for rm in [2, 6, 9] {
            assert_eq!(analyse(&[of(7, rm, vec![])]), Err(1));
        }
        assert_eq!(analyse(&[of(7, RM_SYSTEM, vec![])]), Ok(8));
    }

    #[test]
    fn its_memory_comes_from_the_budget() {
        let budget = MemoryBudget::root("test", Limit::Bytes(PIECE + 100));
        let mut analysis = Analysis::new(&budget);
        let seed = Seed::new(&LogId {
            cluster_id: [1; 16],
            timeline: 1,
            geometry: Geometry::DEFAULT,
        });
        for n in 1..=600 {
            let (at, mut bytes) = (Lsn::new(n * 4096), Vec::new());
            let (header, body) = of(n, RM_HOT, vec![]);
            header.append_to(&body, &mut bytes).unwrap();
            stamp(seed, &mut bytes, at, 0, at);
            analysis.visit(&Record::decode(seed, &bytes, at).unwrap());
            assert_eq!(budget.used(), PIECE);
        }
        let error = analysis.finish().unwrap_err();
        assert!(matches!(error, StoreError::Log(WalError::OutOfMemory(_))));
        assert_eq!(budget.used(), 0);
    }

    fn checkpoint(next: u64) -> (RecordHeader, Vec<u8>) {
        (RecordHeader::CHECKPOINT, next.to_le_bytes().to_vec())
    }

    fn of(txn: u64, rm: u8, body: Vec<u8>) -> (RecordHeader, Vec<u8>) {
        let txn = Some(TxnFields {
            txn,
            prev: Lsn::ZERO,
            compensation: false,
        });
        let header = RecordHeader {
            rm,
            kind: KIND_COMMIT,
            txn,
            ..RecordHeader::OPEN
        };
        (header, body)
    }

    fn commit(txn: u64, ts: u64) -> (RecordHeader, Vec<u8>) {
        of(txn, RM_TXN, ts.to_le_bytes().to_vec())
    }

    #[test]
    fn the_counter_goes_on_above_everything_in_the_log() {
        assert_eq!(analyse(&[]), Ok(1));
        assert_eq!(analyse(&[checkpoint(1)]), Ok(1));
        assert_eq!(analyse(&[checkpoint(9)]), Ok(9));
        assert_eq!(analyse(&[checkpoint(9), of(20, 3, vec![])]), Ok(21));
        assert_eq!(analyse(&[of(3, 3, vec![]), commit(4, 7)]), Ok(8));
        // An older transaction commits later; a checkpoint may follow.
        let log = [commit(5, 6), commit(2, 7), checkpoint(8), checkpoint(8)];
        assert_eq!(analyse(&log), Ok(8));
        assert_eq!(analyse(&[checkpoint(MAX_TS)]), Ok(MAX_TS));
    }

    #[test]
    fn what_cannot_be_is_reported_with_its_position() {
        for (log, at) in [
            (vec![checkpoint(0)], 1),
            (vec![checkpoint(MAX_TS + 1)], 1),
            (vec![(RecordHeader::CHECKPOINT, vec![])], 1),
            (vec![(RecordHeader::CHECKPOINT, vec![1; 16])], 1),
            // Below what was drawn before it.
            (vec![commit(5, 9), checkpoint(9), checkpoint(0)], 2),
            (vec![checkpoint(9), checkpoint(8)], 2),
            // Commits in the order of the log, above all that was drawn.
            (vec![commit(1, 5), commit(2, 5)], 2),
            (vec![checkpoint(9), commit(2, 7)], 2),
            // The last value is never drawn.
            (vec![of(MAX_TS, 3, vec![])], 1),
            (vec![commit(1, MAX_TS)], 1),
        ] {
            assert_eq!(analyse(&log), Err(at));
        }
    }
}
