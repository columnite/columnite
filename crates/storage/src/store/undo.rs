// SPDX-License-Identifier: AGPL-3.0-only

//! What an opening does with the transactions that a crash has ended: it
//! undoes them (P2-A3, "Recovery's undo").

use std::cell::RefCell;

use columnite_base::id::{Lsn, PageId, TxnId};
use columnite_base::memory::MemoryBudget;
use columnite_buffer::access::PageMut;
use columnite_buffer::change::{Apply, Change, Undo, change_len, decode_change, later_change_len};
use columnite_buffer::page::PAGE_SIZE;
use columnite_buffer::pool::{Permit, Pool, PoolError};
use columnite_sys::Env;
use columnite_txn::manager::{Manager, Txn};
use columnite_wal::reader::RecordReader;
use columnite_wal::writer::{UndoSpace, Wal};

use super::StoreError;
use super::analysis::Unfinished;

/// How changes are made and reversed.
#[derive(Clone, Copy)]
pub(super) struct Rules {
    pub(super) apply: Apply,
    pub(super) undo: Undo,
}

/// Reverses all changes of these transactions, one after the other. Nobody
/// else may write yet: the log has only the space that they had reserved
/// before the crash. After another crash the next opening goes on.
///
/// # Errors
/// [`PoolError::Redo`] with the position of a record that cannot be
/// reversed; those of the log and the pool. The transactions stay active
/// then, and the database has to be closed.
pub(super) async fn undo_all<E: Env + Clone + 'static>(
    pool: &Pool<E>,
    wal: &Wal<E>,
    transactions: &Manager,
    unfinished: &[Unfinished],
    rules: Rules,
    budget: &MemoryBudget,
) -> Result<(), StoreError> {
    if unfinished.is_empty() {
        return Ok(());
    }
    // All of them before the first record is written, so that nothing could
    // take the log away that another one needs.
    let begin = |u: &Unfinished| {
        let txn = transactions.recovered(u.id, u.first, u.undo);
        (u.first, txn, wal.undo_space(Some(u.first)))
    };
    let open: Vec<_> = unfinished.iter().map(begin).collect();
    let mut reader = RecordReader::new(wal.clone(), budget)?;
    let page = budget.try_reserve(PAGE_SIZE);
    let _page = page.map_err(PoolError::OutOfMemory)?;
    let copy = RefCell::new(vec![0; PAGE_SIZE]);
    let permit = pool.permit(1).await?;
    for (first, txn, space) in open {
        while txn.undo_position() > Lsn::ZERO {
            let to = (&txn, &space, first);
            step(pool, &permit, &mut reader, to, rules, &copy).await?;
        }
        txn.end();
        drop(space);
    }
    Ok(())
}

/// Finds the last change that is left in the log, and reverses it.
async fn step<E: Env + Clone + 'static>(
    pool: &Pool<E>,
    permit: &Permit<E>,
    reader: &mut RecordReader<E>,
    (txn, space, first): (&Txn, &UndoSpace<E>, Lsn),
    rules: Rules,
    copy: &RefCell<Vec<u8>>,
) -> Result<(), StoreError> {
    let at = txn.undo_position();
    let bad = PoolError::Redo(at, None);
    if at < first {
        return Err(bad.into());
    }
    let record = reader.read(at).await?;
    let ours = txn.id().ok().map(TxnId::get);
    let fields = record.header().txn;
    let fields = fields.filter(|t| !t.compensation && Some(t.txn) == ours);
    let (Some(fields), Some((id, change))) = (fields, decode_change(&record)) else {
        return Err(bad.into());
    };
    let bad = PoolError::Redo(at, Some(id));
    let Some((kind, body)) = (rules.undo)(change) else {
        return Err(bad.into());
    };
    // What it reserved, whatever its undo needs of that.
    let forward = change.body.len();
    let reserved = change_len(forward).or_else(|| later_change_len(forward));
    let Some(reserved) = reserved.filter(|_| body.len() <= forward) else {
        return Err(bad.into());
    };
    let reverse = Change {
        rm: change.rm,
        kind,
        body: &body,
    };
    let to = Step {
        page: id,
        reverse,
        reserved,
        at,
        prev: fields.prev,
    };
    reverse_one(pool, permit, (txn, space), to, rules.apply, copy).await
}

/// A change to be reversed.
pub(crate) struct Step<'a> {
    pub(crate) page: PageId,
    /// What reverses it.
    pub(crate) reverse: Change<'a>,
    /// `change_len` or `later_change_len` of the change itself.
    pub(crate) reserved: usize,
    /// Where its record starts, and the `prev` in it.
    pub(crate) at: Lsn,
    pub(crate) prev: Lsn,
}

/// Reverses a change, wherever its description is from. The page, the log
/// and the transaction change in the last step: a caller that goes on
/// without a wait does so in the same one.
///
/// # Arguments
/// * `copy` - a page to try the change on, used only within a step.
///
/// # Errors
/// [`PoolError::Redo`] if the change does not fit to the page; those of the
/// log and the pool. Nothing has happened then.
pub(crate) async fn reverse_one<E: Env + Clone + 'static>(
    pool: &Pool<E>,
    permit: &Permit<E>,
    (txn, space): (&Txn, &UndoSpace<E>),
    step: Step<'_>,
    apply: Apply,
    copy: &RefCell<Vec<u8>>,
) -> Result<(), StoreError> {
    let bad = PoolError::Redo(step.at, Some(step.page));
    let Ok(compensation) = txn.compensation(step.prev) else {
        return Err(bad.into());
    };
    let pin = permit.page(step.page).await?;
    let credit = pool.credit_undo(space, step.reserved).await?;
    let done = pool.with_transaction(&[&pin], credit, |w| {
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
