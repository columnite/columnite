// SPDX-License-Identifier: AGPL-3.0-only

//! Compares every compensation in a log with the change that it has to
//! reverse (P2-A13). Recovery counts only: it does not see a rollback to a
//! savepoint that skips a change and is followed by a commit.

use std::collections::BTreeMap;

use columnite_base::id::Lsn;
use columnite_sys::sim::SimEnv;
use columnite_wal::record::{Record, Seed, TxnFields};
use columnite_wal::segment::{LogId, SEGMENT_HEADER, file_name};

/// Segments that are looked for. No scenario writes so many.
const MOST: u64 = 4096;

/// The changes of each transaction that are not reversed, as far as they are
/// known: the start of each record, and where undo goes on after it.
#[derive(Debug, Default)]
struct Chains {
    /// `None` if the log does not have its first change any more.
    open: BTreeMap<u64, Option<Vec<(Lsn, Lsn)>>>,
    compared: u32,
}

impl Chains {
    /// Takes in the next record of a transaction.
    ///
    /// # Errors
    /// A compensation that does not reverse the last change.
    fn visit(&mut self, at: Lsn, t: TxnFields, commits: bool) -> Result<(), String> {
        if commits {
            self.open.remove(&t.txn);
            return Ok(());
        }
        let begins = t.prev == Lsn::ZERO && !t.compensation;
        let open = self.open.entry(t.txn);
        let Some(changes) = open.or_insert_with(|| begins.then(Vec::new)) else {
            return Ok(());
        };
        if !t.compensation {
            changes.push((at, t.prev));
            return Ok(());
        }
        let last = changes.pop();
        if last.is_none_or(|(_, prev)| prev != t.prev) {
            return Err(format!(
                "the compensation at {at:?} of transaction {} goes on at {:?}, but has to reverse {last:?}",
                t.txn, t.prev
            ));
        }
        self.compared += 1;
        Ok(())
    }
}

/// Reads the log as it is on the disk, from its oldest segment to the first
/// record that is not intact.
///
/// # Returns
/// The number of compensations that were compared.
///
/// # Errors
/// One that reverses another change than the last one of its transaction.
pub(crate) fn check(env: &SimEnv, log: &LogId) -> Result<u32, String> {
    let (disk, geometry, seed) = (env.sim_disk(), log.geometry, Seed::new(log));
    let contents = |number| disk.contents(&format!("wal/{}", file_name(number)));
    let mut chains = Chains::default();
    let Some(first) = (1..MOST).find(|&number| contents(number).is_some()) else {
        return Ok(0);
    };
    let mut before = None;
    'segments: for number in first..MOST {
        let (Some(file), Some(start)) = (contents(number), geometry.segment_start(number)) else {
            break;
        };
        let mut at = start;
        while geometry.locate(at).0 == number {
            let offset = geometry.locate(at).1.max(SEGMENT_HEADER);
            let record = file.get(offset..).and_then(|b| Record::decode(seed, b, at));
            let Some(record) = record.filter(|r| before.is_none_or(|crc| crc == r.prev_crc()))
            else {
                break 'segments;
            };
            before = Some(record.crc());
            if let Some(t) = record.header().txn {
                chains.visit(at, t, record.commit().is_some())?;
            }
            at = geometry.normalize(record.end());
        }
    }
    Ok(chains.compared)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Records of transaction 7: where each goes on, and whether it is a
    /// compensation. They start at 8, 16 and so on.
    fn visit(records: &[(u64, bool)]) -> Result<u32, String> {
        let mut chains = Chains::default();
        for (n, &(prev, compensation)) in (1..).zip(records) {
            let t = TxnFields {
                txn: 7,
                prev: Lsn::new(prev * 8),
                compensation,
            };
            chains.visit(Lsn::new(n * 8), t, false)?;
        }
        Ok(chains.compared)
    }

    #[test]
    fn a_skipped_change_is_found() {
        let (f, c) = (false, true);
        let whole = [(0, f), (1, f), (2, f), (2, c), (1, c), (0, c), (0, f)];
        assert_eq!(visit(&whole), Ok(3));
        // To a savepoint after the first change, past the second.
        assert!(visit(&[(0, f), (1, f), (2, f), (3, f), (3, c), (1, c)]).is_err());
        assert!(visit(&[(0, f), (0, c), (0, c)]).is_err());
        // Its beginning is not there.
        assert_eq!(visit(&[(9, f), (3, c)]), Ok(0));
    }
}
