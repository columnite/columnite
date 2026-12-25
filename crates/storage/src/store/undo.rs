// SPDX-License-Identifier: AGPL-3.0-only

//! What an opening does with the transactions that a crash has ended: it
//! undoes them (P2-A3, "Recovery's undo").

use std::cell::RefCell;

use columnite_base::id::{Lsn, PageId, TxnId};
use columnite_base::memory::MemoryBudget;
use columnite_buffer::access::PageMut;
use columnite_buffer::change::{
    Apply, Change, IMAGE, MAX_RUN, Undo, change_len, decode_change, item_len, later_change_len,
};
use columnite_buffer::page::PAGE_SIZE;
use columnite_buffer::pool::{Pin, Pool, PoolError};
use columnite_sys::Env;
use columnite_txn::manager::{Manager, Txn};
use columnite_wal::reader::{READER, RecordReader};
use columnite_wal::writer::{Wal, WalCredit};

use super::StoreError;
use super::analysis::{Found, Unfinished};

/// How changes are made and reversed.
#[derive(Clone, Copy)]
pub(super) struct Rules {
    pub(super) apply: Apply,
    pub(super) undo: Undo,
}

/// Bytes of the buffers of [`undo_all`]: of its reader, the copy of a page, and
/// the bodies of a run, whose shortest records have some 60 bytes.
pub(super) const BUFFERS: usize = READER + PAGE_SIZE + 4 * MAX_RUN;

/// Reverses all changes of these transactions, one after the other. Nobody
/// else may write yet: the log has only the space that they had reserved
/// before the crash. After another crash the next opening goes on.
///
/// # Returns
/// The number of runs, which is not more than those transactions had paid
/// for (P2-A11).
///
/// # Errors
/// [`PoolError::Redo`] with the position of a record that cannot be
/// reversed; those of the log and the pool. The transactions stay active
/// then, and the database has to be closed.
pub(super) async fn undo_all<E: Env + Clone + 'static>(
    pool: &Pool<E>,
    wal: &Wal<E>,
    transactions: &Manager,
    found: Found,
    rules: Rules,
    budget: &MemoryBudget,
) -> Result<u64, StoreError> {
    let Found {
        unfinished, memory, ..
    } = found;
    // Without it there is nothing to undo.
    let Some(mut memory) = memory else {
        return Ok(0);
    };
    let mut runs = 0;
    // All of them before the first record is written, so that nothing could
    // take the log away that another one needs.
    let begin = |u: &Unfinished| {
        let txn = transactions.recovered(u.id, u.first, u.undo);
        (*u, txn, wal.undo_space(Some(u.first)))
    };
    let open: Vec<_> = unfinished.iter().map(begin).collect();
    // The reader reserves its part itself, in the same step.
    memory.shrink(READER);
    let mut reader = RecordReader::new(wal.clone(), budget)?;
    let copy = RefCell::new(vec![0; PAGE_SIZE]);
    let permit = pool.permit(1).await?;
    for (Unfinished { first, changes, .. }, txn, space) in open {
        let mut left = changes;
        // One that was read already and did not belong to the run before it.
        let mut next = None;
        while txn.undo_position() > Lsn::ZERO {
            let (mut run, mut size, mut at) = (Vec::new(), 0, txn.undo_position());
            // Those that paid had runs that were not longer (P2-A11).
            while at > Lsn::ZERO {
                let read = match next.take() {
                    Some(read) => read,
                    None => reversal(&mut reader, &txn, first, at, rules.undo).await?,
                };
                let page = run.first().map_or(read.page, |last: &Reversal| last.page);
                if read.page != page || size + read.size > MAX_RUN {
                    next = Some(read);
                    break;
                }
                size += read.size;
                at = read.prev;
                run.push(read);
            }
            let Some(last) = run.first() else {
                return Err(PoolError::Redo(at, None).into());
            };
            // It comes to the start with the last change, or a compensation in
            // the log has gone past one (P2-A13).
            left = left.saturating_sub(run.len() as u64);
            let oldest = run.last().unwrap_or(last);
            if (oldest.prev == Lsn::ZERO) != (left == 0) {
                return Err(PoolError::Redo(oldest.at, None).into());
            }
            runs += 1;
            let pin = permit.page(last.page).await?;
            let mut credit = pool.credit_undo(&space, size).await?;
            // From here on in one step.
            let mut image = IMAGE;
            for change in &run {
                let credit = credit.part(change.size + image);
                image = 0;
                let step = Step {
                    page: change.page,
                    reverse: Change {
                        rm: change.rm,
                        kind: change.kind,
                        body: &change.body,
                    },
                    at: change.at,
                    prev: change.prev,
                };
                reverse_one(pool, &pin, credit, &txn, step, rules.apply, &copy)?;
            }
        }
        txn.end();
        drop(space);
    }
    Ok(runs)
}

/// What reverses a change, as the log tells it.
struct Reversal {
    page: PageId,
    rm: u8,
    kind: u8,
    body: Vec<u8>,
    /// `item_len` of the change, as when it was made.
    size: usize,
    at: Lsn,
    prev: Lsn,
}

/// Reads a change that undo has to reverse.
///
/// # Arguments
/// * `first` - where the transaction begins.
/// * `at` - where the change is.
async fn reversal<E: Env + Clone + 'static>(
    reader: &mut RecordReader<E>,
    txn: &Txn,
    first: Lsn,
    at: Lsn,
    undo: Undo,
) -> Result<Reversal, StoreError> {
    let bad = PoolError::Redo(at, None);
    if at < first {
        return Err(bad.into());
    }
    let record = reader.read(at).await?;
    let ours = txn.id().ok().map(TxnId::get);
    let fields = record.header().txn;
    // The scan has not seen what lies inside of another record. So that this
    // ends, each has to go back (broad review B1 of milestone 2A).
    let fields = fields.filter(|t| !t.compensation && Some(t.txn) == ours && t.prev < at);
    let (Some(fields), Some((page, change))) = (fields, decode_change(&record)) else {
        return Err(bad.into());
    };
    let bad = PoolError::Redo(at, Some(page));
    let Some((kind, body)) = undo(change) else {
        return Err(bad.into());
    };
    let forward = change.body.len();
    let len = change_len(forward).or_else(|| later_change_len(forward));
    let Some(len) = len.filter(|_| body.len() <= forward) else {
        return Err(bad.into());
    };
    Ok(Reversal {
        page,
        rm: change.rm,
        kind,
        body,
        size: item_len(len),
        at,
        prev: fields.prev,
    })
}

/// A change to be reversed.
#[derive(Clone, Copy)]
pub(crate) struct Step<'a> {
    pub(crate) page: PageId,
    /// What reverses it.
    pub(crate) reverse: Change<'a>,
    /// Where its record starts, and the `prev` in it.
    pub(crate) at: Lsn,
    pub(crate) prev: Lsn,
}

/// Reverses a change, wherever its description is from: on its page, in the
/// log and for the transaction, without a wait.
///
/// # Arguments
/// * `pin` - its page.
/// * `credit` - the part of the run's credit for this change.
/// * `copy` - a page to try the change on.
///
/// # Errors
/// [`PoolError::Redo`] if the change does not fit to the page; those of the
/// log and the pool. This change has not been reversed then.
pub(crate) fn reverse_one<E: Env + Clone + 'static>(
    pool: &Pool<E>,
    pin: &Pin<E>,
    credit: WalCredit<E>,
    txn: &Txn,
    step: Step<'_>,
    apply: Apply,
    copy: &RefCell<Vec<u8>>,
) -> Result<(), StoreError> {
    let bad = PoolError::Redo(step.at, Some(step.page));
    let Ok(compensation) = txn.compensation(step.prev) else {
        return Err(bad.into());
    };
    let done = pool.with_transaction(&[pin], credit, |w| {
        // A change that does not fit would be a panic once it is logged.
        let mut copy = copy.borrow_mut();
        let page = PageMut::copy(w.page(0), &mut copy);
        let fits = page.is_some_and(|mut page| apply(step.reverse, &mut page));
        if !fits {
            return Err(());
        }
        w.change_in(0, step.reverse, compensation);
        Ok(())
    })?;
    done.map_err(|()| bad)?;
    txn.compensated(step.prev);
    Ok(())
}
