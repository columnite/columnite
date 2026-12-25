// SPDX-License-Identifier: AGPL-3.0-only

//! Indexes that come and go while a table is in use (P2-A7).
//!
//! A new index is filled while nobody else can change the table, and only
//! then is it there: its tree is *dropped* on the system root until the last
//! step. So whatever ends the filling early leaves nothing to undo.

use std::rc::Rc;

use columnite_base::id::{IndexId, RowId, Ts};
use columnite_buffer::pool::Pin;
use columnite_hot::page::State;
use columnite_sys::Env;

use super::within::Attempt;
use super::{FIRST_ROW, IndexSchema, Row, Table, TableError, pins, with_row_id};
use crate::store::yield_now;
use crate::system::{DROP, MAX_INDEXES, RESTORE, TreeId};
use crate::transaction::{Call, Filling, Statement, Transaction};
use crate::versions::{self, Index, LOCK_CHARGE};

/// Rows that are handled without letting others run, if nothing waits.
const PORTION: usize = 32;

impl<E: Env + Clone + 'static> Table<E> {
    /// The indexes that a statement can use, in the order in which they were
    /// created. That does not change while the statement goes on.
    ///
    /// # Errors
    /// Those of [`Statement::view`]; [`TableError::NoTable`].
    pub fn indexes(
        &self,
        statement: &Statement<E>,
    ) -> Result<Vec<(IndexId, IndexSchema)>, TableError> {
        let ids: Vec<_> = {
            let versions = self.0.versions.borrow();
            versions.indexes().iter().map(|index| index.id).collect()
        };
        let mut usable = Vec::new();
        for id in ids {
            match self.index_for(statement, id) {
                Ok(schema) => usable.push((id, (*schema).clone())),
                Err(TableError::NoIndex(_)) => {}
                Err(e) => return Err(e),
            }
        }
        // Also if there is no index to ask for.
        self.view(statement, &self.0.versions.borrow())?;
        Ok(usable)
    }

    /// An index for a statement.
    ///
    /// # Errors
    /// Those of [`Statement::view`]; [`TableError::NoTable`];
    /// [`TableError::NoIndex`].
    pub(super) fn index_for(
        &self,
        statement: &Statement<E>,
        id: IndexId,
    ) -> Result<Rc<IndexSchema>, TableError> {
        let versions = self.0.versions.borrow();
        let view = self.view(statement, &versions)?;
        let changes = || statement.has_changed(&self.0.versions);
        let index = versions.index_for(view, id, changes);
        let index = index.ok_or(TableError::NoIndex(id))?;
        Ok(Rc::clone(&index.schema))
    }

    fn index_id(&self, id: IndexId) -> TreeId {
        TreeId {
            table: self.0.id,
            index: Some(id),
        }
    }

    /// Locks the table for a new index: from now on nobody else can change
    /// it, and nobody has changed something that is not committed.
    ///
    /// # Returns
    /// [`Index::since`] of the new index.
    ///
    /// # Errors
    /// [`TableError::NoTable`], [`TableError::TooManyIndexes`], after which
    /// nothing has happened; those of [`Call::check`].
    pub(crate) async fn lock_for_index(&self, call: &mut Call<'_, E>) -> Result<Ts, TableError> {
        loop {
            let look = |versions: &versions::Versions| {
                let there = versions.indexes().iter().filter(|index| !index.dropped);
                let free = there.count() < MAX_INDEXES;
                free.then_some(()).ok_or(TableError::TooManyIndexes)
            };
            match self.try_lock(call, 0, look).await? {
                Attempt::Done(_turn) => {
                    // The turn has shown that no change is under way.
                    let since = self.0.versions.borrow().last_change(call.txn());
                    call.txn().met_commits();
                    // Filling may last, and others can use it.
                    call.return_memory();
                    return Ok(since);
                }
                Attempt::Wait(other) => Self::wait(call, &other).await?,
                Attempt::Memory(bytes) => call.wait_for_memory(bytes).await?,
                Attempt::NoTable => return Err(TableError::NoTable(self.0.id)),
                Attempt::At(_) => {}
            }
        }
    }

    /// Puts the keys of all rows into the tree of a new index, see
    /// [`Table::add_tree`], as they are on
    /// the pages. The table is locked, so each is committed or of this
    /// transaction.
    ///
    /// # Errors
    /// [`TableError::Unique`], [`TableError::TooLong`]; [`TableError::Store`],
    /// [`TableError::Damaged`]; those of [`Call::check`].
    ///
    /// # Panics
    /// If somebody else has changed a row in spite of the lock.
    ///
    /// # Complexity
    /// O(n log n) for n rows.
    pub(crate) async fn fill(&self, call: &Call<'_, E>, index: &Index) -> Result<(), TableError> {
        let mut next = Some(FIRST_ROW);
        let mut handled = 0;
        while let Some(from) = next {
            let rows;
            (rows, next) = self.newest_from(from).await?;
            if !rows.is_empty() {
                let permit = self.0.pool.permit(pins(1)).await?;
                // Rolled back meanwhile, the table may be gone.
                call.check()?;
                let tree = self.tree(&permit, index.id)?;
                for (id, row) in &rows {
                    let key = self.0.schema.index_key(&index.schema, row)?;
                    let other = self.probe(call, &permit, index, row, &key).await?;
                    // If it was rolled back meanwhile, others may change rows.
                    call.check()?;
                    assert!(other.is_none(), "row {id} of a locked table was changed");
                    let entry = with_row_id(key, *id);
                    tree.put(&permit, &entry, &[]).await?;
                }
                handled += rows.len();
                drop(permit);
                if handled >= PORTION {
                    handled = 0;
                    yield_now().await;
                }
            }
            // Pages without rows take time too.
            handled += 1;
            if handled >= PORTION {
                handled = 0;
                yield_now().await;
            }
            call.check()?;
        }
        Ok(())
    }

    /// The next rows of a page as they are on it now, at most [`PORTION`].
    ///
    /// # Returns
    /// Also where to go on, if there may be more.
    async fn newest_from(
        &self,
        from: RowId,
    ) -> Result<(Vec<(RowId, Row)>, Option<RowId>), TableError> {
        let permit = self.0.pool.permit(1).await?;
        let mut before = None;
        loop {
            let Some((base, pin)) = self.page_of(&permit, from).await? else {
                return Ok((Vec::new(), None));
            };
            let (rows, next, page) = self.newest_rows(&pin, base, from)?;
            if next != Some(from) {
                return Ok((rows, next));
            }
            // As in `scan_in`.
            if before.replace(page) == Some(page) {
                return Err(TableError::Damaged(page));
            }
        }
    }

    #[allow(clippy::type_complexity)]
    fn newest_rows(
        &self,
        pin: &Pin<E>,
        base: RowId,
        from: RowId,
    ) -> Result<(Vec<(RowId, Row)>, Option<RowId>, super::PageId), TableError> {
        let last = self.0.last.get().map(|last| last.page);
        self.read(pin, |hot, page| {
            let first = usize::try_from(from.get() - base.get()).ok()?;
            let id = |slot: usize| RowId::new(base.get() + slot as u64);
            let mut rows = Vec::new();
            for slot in first..hot.count() {
                if rows.len() == PORTION {
                    return Some((rows, Some(id(slot)), page));
                }
                if hot.state(slot)? == Some(State::Live) {
                    rows.push((id(slot), hot.row(slot)?));
                }
            }
            let next = (last != Some(page)).then(|| id(hot.count()).max(from));
            Some((rows, next, page))
        })
    }

    /// Lets a filled index be there, for this transaction and, when it has
    /// committed, for others.
    ///
    /// # Errors
    /// [`TableError::Transaction`], [`TableError::Store`],
    /// [`TableError::Damaged`].
    pub(crate) async fn switch_on(
        &self,
        call: &mut Call<'_, E>,
        index: Index,
        filling: Filling<E>,
    ) -> Result<(), TableError> {
        while !call.has_memory(LOCK_CHARGE) {
            call.wait_for_memory(LOCK_CHARGE).await?;
        }
        let id = self.index_id(index.id);
        let created = versions::Change::Created(id);
        // No wait since the record was placed.
        if self.log_whole(call, RESTORE, id, created).await? {
            self.0.versions.borrow_mut().add_index(index);
            filling.done();
        }
        Ok(())
    }

    /// Drops an index, when no other transaction uses the table any more.
    ///
    /// # Errors
    /// [`TableError::NoIndex`], [`TableError::NoTable`], which do not fail
    /// the transaction; [`TableError::Serialization`] if somebody else has
    /// dropped it and the snapshot of the transaction still has it;
    /// [`TableError::Transaction`], [`TableError::Store`],
    /// [`TableError::Damaged`].
    pub(crate) async fn drop_index_in(
        &self,
        transaction: &mut Transaction<E>,
        id: IndexId,
    ) -> Result<(), TableError> {
        let mut call = transaction.call()?;
        loop {
            let done = self.try_drop_index(&mut call, id).await;
            match self.heed(done, &call) {
                Ok(Attempt::Done(())) => {
                    call.done();
                    return Ok(());
                }
                Ok(Attempt::Wait(other)) => Self::wait(&mut call, &other).await?,
                Ok(Attempt::Memory(bytes)) => call.wait_for_memory(bytes).await?,
                Ok(Attempt::NoTable) => return Err(self.no_table(call)),
                Ok(Attempt::At(_)) => {}
                Err(TableError::NoIndex(_)) => return Err(self.no_index(call, id)),
                Err(e) => return Err(e),
            }
        }
    }

    async fn try_drop_index(
        &self,
        call: &mut Call<'_, E>,
        id: IndexId,
    ) -> Result<Attempt<()>, TableError> {
        let look = |versions: &versions::Versions| {
            let there = versions.index(id).is_some_and(|index| !index.dropped);
            there.then_some(()).ok_or(TableError::NoIndex(id))
        };
        let locked = self.try_lock(call, LOCK_CHARGE, look).await?;
        let _turn = match locked.or_return() {
            Ok(turn) => turn,
            Err(other) => return Ok(other),
        };
        let id = self.index_id(id);
        let dropped = versions::Change::Dropped(id);
        self.log_whole(call, DROP, id, dropped).await?;
        Ok(Attempt::Done(()))
    }

    /// The error of a call that has found no index, like
    /// [`Table::no_table`].
    fn no_index(&self, call: Call<'_, E>, id: IndexId) -> TableError {
        call.txn().met_commits();
        if call.keeps_index(&self.0.versions, id) {
            // Dropped, the call fails the transaction.
            return TableError::Serialization;
        }
        call.done();
        TableError::NoIndex(id)
    }
}

#[cfg(test)]
mod tests;
