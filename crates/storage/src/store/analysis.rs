// SPDX-License-Identifier: AGPL-3.0-only

//! What an opening learns from the log before it changes a page (P2-A1).

use columnite_base::id::Lsn;
use columnite_wal::record::{MAX_TS, Record};

/// The first value of the counter that gives transaction IDs and timestamps.
const FIRST: u64 = 1;

/// Looks at every record from `undo_from` on, in their order.
///
/// The log's reader reports records before it knows that the log is intact,
/// so a problem is kept, and counts only if the reader has none.
#[derive(Debug)]
pub(super) struct Analysis {
    /// Above every value seen.
    next: u64,
    /// The last commit's timestamp.
    committed: u64,
    /// The first record that breaks a rule.
    problem: Option<Lsn>,
}

impl Analysis {
    pub(super) const fn new() -> Self {
        Self {
            next: FIRST,
            committed: 0,
            problem: None,
        }
    }

    /// Takes in the next record.
    pub(super) fn visit(&mut self, record: &Record<'_>) {
        if self.problem.is_none() && self.accept(record).is_none() {
            self.problem = Some(record.start());
        }
    }

    /// # Returns
    /// `None` if the record breaks a rule.
    fn accept(&mut self, record: &Record<'_>) -> Option<()> {
        if record.is_checkpoint() {
            let next = u64::from_le_bytes(record.body().try_into().ok()?);
            // It covers everything that was drawn before it.
            if !(self.next..=MAX_TS).contains(&next) {
                return None;
            }
            self.next = next;
        }
        if let Some(t) = record.header().txn {
            self.next = self.next.max(t.txn + 1);
        }
        if let Some(ts) = record.commit() {
            if ts <= self.committed {
                return None;
            }
            self.committed = ts;
            self.next = self.next.max(ts + 1);
        }
        Some(())
    }

    /// # Returns
    /// The next value of the counter.
    ///
    /// # Errors
    /// The position of the first record that breaks a rule.
    pub(super) const fn finish(&self) -> Result<u64, Lsn> {
        match self.problem {
            Some(at) => Err(at),
            None => Ok(self.next),
        }
    }
}

/// The body of a checkpoint record.
///
/// # Arguments
/// * `next` - the next value of the counter when the record is appended.
pub(super) fn checkpoint_body(next: u64) -> Vec<u8> {
    // At the end of the counter nothing can be drawn any more.
    next.min(MAX_TS).to_le_bytes().to_vec()
}

#[cfg(test)]
mod tests {
    use columnite_wal::record::{KIND_COMMIT, RM_TXN, RecordHeader, Seed, TxnFields, stamp};
    use columnite_wal::segment::{Geometry, LogId};

    use super::*;

    /// Analyses these records, each at its number times 4096.
    fn analyse(records: &[(RecordHeader, Vec<u8>)]) -> Result<u64, u64> {
        let seed = Seed::new(&LogId {
            cluster_id: [1; 16],
            timeline: 1,
            geometry: Geometry::DEFAULT,
        });
        let mut analysis = Analysis::new();
        for (n, (header, body)) in (1..).zip(records) {
            let (at, mut bytes) = (Lsn::new(n * 4096), Vec::new());
            header.append_to(body, &mut bytes).unwrap();
            stamp(seed, &mut bytes, at, 0, at);
            analysis.visit(&Record::decode(seed, &bytes, at).unwrap());
        }
        analysis.finish().map_err(|at| at.get() / 4096)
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
        assert_eq!(analyse(&[of(3, 3, vec![]), commit(3, 7)]), Ok(8));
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
            // Commits in the order of the log.
            (vec![commit(1, 5), commit(2, 5)], 2),
        ] {
            assert_eq!(analyse(&log), Err(at));
        }
    }

    #[test]
    fn the_body_stays_in_range_at_the_end_of_the_counter() {
        assert_eq!(checkpoint_body(258), [2, 1, 0, 0, 0, 0, 0, 0]);
        assert_eq!(checkpoint_body(MAX_TS + 1), MAX_TS.to_le_bytes());
    }
}
