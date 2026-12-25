// SPDX-License-Identifier: AGPL-3.0-only

//! A table as a whole in a transaction: whether it is there, who may change
//! it, and dropping it (P2-A6).
//!
//! The table is the row [`TABLE`] of its own versions. Who changes something
//! looks at that row with the turn of the table, and keeps the turn until the
//! change is logged. So whoever has the turn knows that no change is under
//! way.

use std::rc::Rc;

use columnite_buffer::change::{Change, TXN_LEN, change_len};
use columnite_sys::Env;
use columnite_txn::manager::Writer;

use super::within::Attempt;
use super::{Table, TableError};
use crate::system::{DROP, RESTORE, RM_SYSTEM, SYSTEM_ROOT, System, TreeId};
use crate::transaction::{Call, Changed, Place, Statement, Transaction};
use crate::turn::Turn;
use crate::versions::{self, LOCK_CHARGE, TABLE, Versions, View};

/// What a change finds before it looks at any row.
pub(super) enum Entry {
    Table,
    /// Nothing before this one has ended or gives up the table.
    Wait(Writer),
    NoTable,
}

impl<E: Env + Clone + 'static> Table<E> {
    /// Whether there is this table for a statement.
    ///
    /// # Errors
    /// Those of [`Statement::view`].
    pub(crate) fn is_there(&self, statement: &Statement<E>) -> Result<bool, TableError> {
        let versions = self.0.versions.borrow();
        Ok(versions.has_table(statement.view(&versions)?))
    }

    /// Whether nobody can see it any more.
    pub(crate) fn is_gone(&self) -> bool {
        self.0.versions.borrow().is_gone()
    }

    /// What a statement sees of the table. Has to be asked in the step in
    /// which something is read.
    ///
    /// # Errors
    /// Those of [`Statement::view`]; [`TableError::NoTable`]. Its snapshot
    /// has the commit of which that tells.
    pub(super) fn view<'a>(
        &self,
        statement: &'a Statement<E>,
        versions: &Versions,
    ) -> Result<View<'a>, TableError> {
        let view = statement.view(versions)?;
        if versions.has_table(view) {
            Ok(view)
        } else {
            Err(TableError::NoTable(self.0.id))
        }
    }

    /// Looks whether a transaction may change something in the table. It
    /// stays so while it is the caller's turn.
    ///
    /// # Errors
    /// Why the transaction has failed in the meantime.
    ///
    /// # Panics
    /// If the table was dropped although the transaction uses it.
    pub(super) fn enter(&self, call: &Call<'_, E>) -> Result<Entry, TableError> {
        call.check()?;
        let versions = &self.0.versions;
        let found = versions.borrow().table_for(call.txn());
        Ok(match found {
            Ok(true) => Entry::Table,
            Ok(false) => Entry::NoTable,
            // Whoever wants to drop the table waits for this one.
            Err(_) if call.uses(versions) => {
                assert!(!versions.borrow().is_dropped(), "a table in use is dropped");
                Entry::Table
            }
            Err(other) => Entry::Wait(other),
        })
    }

    /// The error of a call that has found no table. It has done nothing, so
    /// the transaction can go on, unless its snapshot would find the same
    /// table again.
    pub(crate) fn no_table(&self, call: Call<'_, E>) -> TableError {
        call.txn().met_commits();
        if call.keeps_table(&self.0.versions.borrow()) {
            // Dropped, the call fails the transaction.
            return TableError::Serialization;
        }
        call.done();
        TableError::NoTable(self.0.id)
    }

    /// Drops the table, when no other transaction uses it any more. New ones
    /// wait from the beginning on.
    ///
    /// # Errors
    /// [`TableError::NoTable`], which does not fail the transaction;
    /// [`TableError::Serialization`] if somebody else has dropped it and the
    /// snapshot of the transaction still has it; [`TableError::Transaction`], for example after a deadlock;
    /// [`TableError::Store`], [`TableError::Damaged`].
    pub(crate) async fn drop_in(&self, transaction: &mut Transaction<E>) -> Result<(), TableError> {
        let mut call = transaction.call()?;
        loop {
            match self.heed(self.try_drop(&mut call).await, &call)? {
                Attempt::Done(()) => {
                    call.done();
                    return Ok(());
                }
                Attempt::Wait(other) => Self::wait(&mut call, &other).await?,
                Attempt::Memory(bytes) => call.wait_for_memory(bytes).await?,
                Attempt::NoTable => return Err(self.no_table(call)),
                Attempt::At(_) => {}
            }
        }
    }

    async fn try_drop(&self, call: &mut Call<'_, E>) -> Result<Attempt<()>, TableError> {
        let locked = self.try_lock(call, LOCK_CHARGE, |_| Ok(())).await?;
        let _turn = match locked.or_return() {
            Ok(turn) => turn,
            Err(other) => return Ok(other),
        };
        let rows = TreeId {
            table: self.0.id,
            index: None,
        };
        let dropped = versions::Change::Dropped(rows);
        self.log_whole(call, DROP, rows, dropped).await?;
        Ok(Attempt::Done(()))
    }

    /// Locks the table, unless this transaction has done that, and looks
    /// whether another one still uses it.
    ///
    /// # Arguments
    /// * `more` - memory that the caller needs besides the lock.
    /// * `look` - asked before anything is locked. If it refuses, nothing has
    ///   happened.
    ///
    /// # Returns
    /// The turn, if this transaction is alone: no change is under way then,
    /// and nobody can begin one until the lock ends.
    pub(super) async fn try_lock(
        &self,
        call: &mut Call<'_, E>,
        more: usize,
        look: impl FnOnce(&Versions) -> Result<(), TableError>,
    ) -> Result<Attempt<Turn<'_>>, TableError> {
        let t = &*self.0;
        // Nobody may wait for memory with the turn: another one may have a
        // grant and wait for the turn.
        let owns = t.versions.borrow().is_locked_by(TABLE, call.txn());
        let memory = if owns { more } else { LOCK_CHARGE + more };
        if !call.has_memory(memory) {
            return Ok(Attempt::Memory(memory));
        }
        let turn = t.turns.take().await;
        call.check()?;
        // Unlike a change, this one waits also if it uses the table.
        let found = t.versions.borrow().table_for(call.txn());
        match found {
            Ok(true) => {}
            Ok(false) => return Ok(Attempt::NoTable),
            Err(other) => return Ok(Attempt::Wait(other)),
        }
        look(&t.versions.borrow())?;
        if !owns {
            call.locked_table(Rc::clone(&t.versions));
        }
        let user = t.versions.borrow().user(call.txn());
        Ok(user.map_or(Attempt::Done(turn), Attempt::Wait))
    }

    /// Logs that a tree of the locked table is dropped, or not any more, and
    /// notes it in the transaction. The caller has the memory for that.
    ///
    /// # Arguments
    /// * `kind` - [`DROP`] or [`RESTORE`].
    ///
    /// # Returns
    /// Whether that was noted, in this step.
    pub(super) async fn log_whole(
        &self,
        call: &mut Call<'_, E>,
        kind: u8,
        tree: TreeId,
        change: versions::Change,
    ) -> Result<bool, TableError> {
        let t = &*self.0;
        let permit = t.pool.permit(1).await?;
        let pin = permit.page(SYSTEM_ROOT).await?;
        let body = tree.encode();
        let len = change_len(body.len()).ok_or(TableError::TooLong)?;
        let undo = call.undo_need(&[(SYSTEM_ROOT, len)]);
        let credit = t.pool.credit_in(call.space(), len + TXN_LEN, 1, undo);
        let credit = credit.await?;
        // From here on in one step.
        call.check()?;
        let fields = call.txn().forward()?;
        let done = t.pool.with_transaction(&[&pin], credit, |w| {
            // A record that does not fit would stop the server.
            let system = System::read(w.page(0));
            let roots = system.as_ref().and_then(|system| system.table(t.id));
            let dropped = roots.filter(|roots| !roots.dropped).and_then(|roots| {
                let index = |id| roots.indexes.iter().find(|index| index.id == id);
                let index = tree.index.map(index);
                index.map_or(Some(false), |index| Some(index?.dropped))
            });
            if dropped != Some(kind == RESTORE) {
                return Err(TableError::Damaged(SYSTEM_ROOT));
            }
            let change = Change {
                rm: RM_SYSTEM,
                kind,
                body: &body,
            };
            Ok(w.change_in(0, change, fields))
        })?;
        let (record, Some(placed)) = done? else {
            return Ok(false);
        };
        call.changed(&placed, vec![self.whole(change, record, len)]);
        Ok(true)
    }

    /// A change of the table itself, for [`Call::changed`].
    ///
    /// # Arguments
    /// * `record` - its number in the group.
    /// * `reserved` - `change_len` of it.
    pub(crate) fn whole(
        &self,
        change: versions::Change,
        record: usize,
        reserved: usize,
    ) -> Changed {
        Changed {
            versions: Rc::clone(&self.0.versions),
            row: TABLE,
            change,
            at: Place {
                page: SYSTEM_ROOT,
                slot: 0,
                record,
                reserved,
                // Undo never changes the length of the page.
                hold: 0,
            },
        }
    }
}

#[cfg(test)]
mod tests;
