// SPDX-License-Identifier: AGPL-3.0-only

//! What a transaction reads and changes in a table (P2-A3, "Reading" and
//! "Changing a row").
//!
//! A page and the versions of its rows are looked at in one step, and change
//! in one step. An index only leads to rows that may have a key: every read
//! compares the entry with the row that it sees. No entry is removed when a
//! row is deleted or gets another key: that is done later, by `clean`.
//!
//! An error of anything that changes or locks fails the transaction, and so
//! does dropping the call before its end. Only [`TableError::NoTable`] does
//! not: the call has done nothing then. If its statement has changed or locked
//! something before, in any table, the caller has to fail the transaction
//! ([`Transaction::fail`]), since half a statement must not be committed.

use std::rc::Rc;

use columnite_base::id::{IndexId, PageId, RowId};
use columnite_btree::node::entry_space;
use columnite_btree::tree::write_log;
use columnite_buffer::change::{Change, TXN_LEN, change_len, later_change_len, undo_len};
use columnite_buffer::pool::{Permit, Pin};
use columnite_hot::page::{self as hot, COMPACT, DELETE, INSERT, RM_HOT, State, UPDATE};
use columnite_sys::Env;
use columnite_txn::manager::Writer;
use columnite_types::Datum;
use columnite_types::key::decode_row_id;

use super::whole::Entry;
use super::{FIRST_ROW, HotChange, Row, Rows, Table, TableError, pins, variable, with_row_id};
use crate::transaction::{Call, Changed, Level, Place, Statement, Transaction, TransactionError};
use crate::versions::{self, Index, LOCK_CHARGE, Verdict};

/// What has become of a change or a lock of a row.
#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    /// It is done. The row has this ID now: an update may have moved it.
    Done(RowId),
    /// Only in READ COMMITTED: somebody else has changed the row since the
    /// statement began. It is locked now. The statement has to look whether
    /// it still wants to change the row as it is now, and to ask again.
    Changed {
        /// Its ID now.
        id: RowId,
        /// Its values now.
        row: Row,
    },
    /// The statement itself has changed the row before.
    Passed,
    /// There is no such row any more.
    Gone,
}

/// Rows that were found by an index.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Found {
    /// The rows with their IDs, in the order of the index.
    pub rows: Vec<(RowId, Row)>,
    /// Where to continue; `None` at the end.
    pub next: Option<Vec<u8>>,
}

/// What a change has met at its row.
enum Met<E: Env> {
    /// The row as the statement saw it or has locked it.
    Row { pin: Pin<E>, slot: usize, row: Row },
    /// Nothing to be done here.
    Is(Outcome),
    /// Nothing before this one has ended.
    Wait(Writer),
    /// It is there now.
    At(RowId),
}

/// What an attempt to change something has led to.
pub(super) enum Attempt<T> {
    Done(T),
    Wait(Writer),
    At(RowId),
    /// It needs so many bytes for versions.
    Memory(usize),
    /// The table was dropped.
    NoTable,
}

impl<T> Attempt<T> {
    /// For a caller that does more after this: what it has, or what it has to
    /// return because this is not done.
    pub(super) fn or_return<U>(self) -> Result<T, Attempt<U>> {
        Err(match self {
            Self::Done(done) => return Ok(done),
            Self::Wait(other) => Attempt::Wait(other),
            Self::Memory(bytes) => Attempt::Memory(bytes),
            Self::NoTable => Attempt::NoTable,
            Self::At(id) => Attempt::At(id),
        })
    }
}

impl<E: Env + Clone + 'static> Table<E> {
    /// Reads a row.
    ///
    /// # Returns
    /// `None` if the statement sees none with this ID.
    ///
    /// # Errors
    /// [`TableError::NoTable`] if the statement does not see the table;
    /// [`TableError::Transaction`], [`TableError::Store`],
    /// [`TableError::Damaged`]. The transaction has not failed by it, except
    /// for [`TransactionError::TooOld`](crate::transaction::TransactionError).
    pub async fn get_in(
        &self,
        statement: &Statement<E>,
        id: RowId,
    ) -> Result<Option<Row>, TableError> {
        let permit = self.0.pool.permit(1).await?;
        self.see(&permit, statement, id).await
    }

    async fn see(
        &self,
        permit: &Permit<E>,
        statement: &Statement<E>,
        id: RowId,
    ) -> Result<Option<Row>, TableError> {
        let found = self.page_of(permit, id).await;
        let versions = self.0.versions.borrow();
        // First: it knows why there is no table.
        let view = self.view(statement, &versions)?;
        let Some((base, pin)) = found? else {
            return Ok(None);
        };
        let (_, row) = self.newest(&pin, base, id)?;
        Ok(versions.see(id, view, row))
    }

    /// Reads rows in the order of their IDs: those of one page.
    ///
    /// # Arguments
    /// * `from` - [`FIRST_ROW`], or [`Rows::next`] of the last call.
    ///
    /// # Errors
    /// Those of [`Table::get_in`].
    pub async fn scan_in(&self, statement: &Statement<E>, from: RowId) -> Result<Rows, TableError> {
        let permit = self.0.pool.permit(1).await?;
        let from = from.max(FIRST_ROW);
        let mut before = None;
        loop {
            let found = self.page_of(&permit, from).await;
            // First: it knows why there is no table.
            self.view(statement, &self.0.versions.borrow())?;
            let Some((base, pin)) = found? else {
                return Ok(Rows::default());
            };
            let (rows, page) = self.rows_from(&pin, base, from, statement)?;
            if rows.next != Some(from) {
                return Ok(rows);
            }
            // The next page was added after the search, so now it is found.
            if before.replace(page) == Some(page) {
                return Err(TableError::Damaged(page));
            }
        }
    }

    /// Reads the rows of a page, as [`Table::scan_in`] returns them.
    fn rows_from(
        &self,
        pin: &Pin<E>,
        base: RowId,
        from: RowId,
        statement: &Statement<E>,
    ) -> Result<(Rows, PageId), TableError> {
        let versions = self.0.versions.borrow();
        let view = self.view(statement, &versions)?;
        let last = self.0.last.get().map(|last| last.page);
        self.read(pin, |hot, page| {
            let first = usize::try_from(from.get() - base.get()).ok()?;
            let id = |slot: usize| RowId::new(base.get() + slot as u64);
            let changed = versions.any(base..id(hot.count()));
            let mut rows = Vec::new();
            for slot in first..hot.count() {
                let live = hot.state(slot)? == Some(State::Live);
                let mut row = if live { Some(hot.row(slot)?) } else { None };
                if changed {
                    row = versions.see(id(slot), view, row);
                }
                rows.extend(row.map(|row| (id(slot), row)));
            }
            let next = (last != Some(page)).then(|| id(hot.count()).max(from));
            Some((Rows { rows, next }, page))
        })
    }

    /// Reads the rows whose keys are in a range, some at a time. Each row
    /// that the statement sees comes once, by the key that it sees.
    ///
    /// # Arguments
    /// * `index` - one of [`Table::indexes`] for this statement.
    /// * `from` - the first key of `docs/format/key.md`, or [`Found::next`]
    ///   of the last call.
    /// * `to` - the first key that is not wanted any more; `None` for all.
    ///
    /// # Returns
    /// The rows. There can be none although there is more to come: only
    /// [`Found::next`] tells the end.
    ///
    /// # Errors
    /// Those of [`Table::get_in`]; [`TableError::NoIndex`], which does not
    /// fail the transaction.
    pub async fn scan_index_in(
        &self,
        statement: &Statement<E>,
        id: IndexId,
        from: &[u8],
        to: Option<&[u8]>,
    ) -> Result<Found, TableError> {
        let permit = self.0.pool.permit(1).await?;
        let index = self.index_for(statement, id)?;
        let tree = self.tree(&permit, id)?;
        let batch = tree.scan(&permit, from).await?;
        let wanted = |key: &[u8]| to.is_none_or(|to| key < to);
        let mut found = Found {
            rows: Vec::new(),
            next: batch.next.filter(|next| wanted(next)),
        };
        for (entry, _) in batch.entries {
            if !wanted(&entry) {
                found.next = None;
                break;
            }
            let split = entry.split_last_chunk::<8>();
            let split = split.and_then(|(key, id)| Some((key, decode_row_id(id)?)));
            let Some((key, row_id)) = split else {
                return Err(TableError::Damaged(tree.root()));
            };
            let row = self.see(&permit, statement, row_id).await?;
            let is_same = |row: &Row| self.0.schema.index_key(&index, row).is_ok_and(|k| k == key);
            match row {
                Some(row) if is_same(&row) => found.rows.push((row_id, row)),
                // In the step in which it was seen.
                _ => self.0.versions.borrow_mut().met(row_id, id, key),
            }
        }
        // Also if there was nothing to look at, and if an entry was removed
        // before it could be met.
        self.view(statement, &self.0.versions.borrow())?;
        Ok(found)
    }

    /// Adds a row.
    ///
    /// # Returns
    /// Its ID.
    ///
    /// # Errors
    /// [`TableError::Columns`], [`TableError::Null`], [`TableError::TooLong`];
    /// [`TableError::Unique`]; [`TableError::Transaction`];
    /// [`TableError::Store`], [`TableError::Damaged`];
    /// [`TableError::Serialization`] if the table was dropped and the
    /// snapshot of the transaction still has it. The transaction has failed
    /// then.
    ///
    /// [`TableError::NoTable`] if there is no such table any more. The call
    /// has done nothing then, and the transaction has not failed.
    pub async fn insert_in(
        &self,
        transaction: &mut Transaction<E>,
        row: &[Datum<'_>],
    ) -> Result<RowId, TableError> {
        let mut call = transaction.call()?;
        let schema = &self.0.schema;
        if row.len() != schema.columns.len() {
            return Err(TableError::Columns);
        }
        for (column, value) in row.iter().enumerate() {
            schema.value(column, value)?;
        }
        schema.fits(variable(row))?;
        loop {
            match self.heed(self.try_insert(&mut call, row).await, &call)? {
                Attempt::Done(id) => {
                    call.done();
                    return Ok(id);
                }
                Attempt::Wait(other) => Self::wait(&mut call, &other).await?,
                Attempt::Memory(bytes) => call.wait_for_memory(bytes).await?,
                Attempt::NoTable => return Err(self.no_table(call)),
                Attempt::At(_) => {}
            }
        }
    }

    async fn try_insert(
        &self,
        call: &mut Call<'_, E>,
        row: &[Datum<'_>],
    ) -> Result<Attempt<RowId>, TableError> {
        let t = &*self.0;
        let _turn = t.turns.take().await;
        match self.enter(call)? {
            Entry::Table => {}
            Entry::Wait(other) => return Ok(Attempt::Wait(other)),
            Entry::NoTable => return Ok(Attempt::NoTable),
        }
        // Now: before its turn somebody could have created another one.
        let indexes = t.versions.borrow().current_indexes();
        // A key that is too long for one tells of the commit that created it.
        call.txn().met_commits();
        let permit = t.pool.permit(pins(indexes.len())).await?;
        let mut keys = Vec::new();
        for index in &indexes {
            keys.push(t.schema.index_key(&index.schema, row)?);
        }
        for (index, key) in indexes.iter().zip(&keys) {
            if let Some(other) = self.probe(call, &permit, index, row, key).await? {
                return Ok(Attempt::Wait(other));
            }
        }
        let (id, change) = self.place(&permit, row, None).await?;
        let entries = indexes.iter().zip(keys);
        let entries = entries.map(|(index, key)| (index.id, with_row_id(key, id)));
        let done = self.write(call, &permit, vec![change], entries.collect());
        if let Attempt::Memory(bytes) = done.await? {
            return Ok(Attempt::Memory(bytes));
        }
        self.used_slot();
        Ok(Attempt::Done(id))
    }

    /// Changes some columns of a row that the statement has seen.
    ///
    /// # Arguments
    /// * `values` - the columns, each at most once, with their new values.
    ///
    /// # Errors
    /// Those of [`Table::insert_in`]; [`TableError::Serialization`] in
    /// REPEATABLE READ if somebody else has changed the row. The transaction
    /// has failed then.
    ///
    /// # Panics
    /// If a column is there twice, or the statement is not one of the
    /// transaction.
    pub async fn update_in(
        &self,
        transaction: &mut Transaction<E>,
        statement: &Statement<E>,
        id: RowId,
        values: &[(usize, Datum<'_>)],
    ) -> Result<Outcome, TableError> {
        let mut call = transaction.call()?;
        assert!(call.has(statement), "a statement of another transaction");
        for (at, (column, value)) in values.iter().enumerate() {
            self.0.schema.value(*column, value)?;
            let twice = values[..at].iter().any(|(other, _)| other == column);
            assert!(!twice, "column {column} is updated twice");
        }
        let mut id = id;
        loop {
            match self.heed(
                self.try_update(&mut call, statement, id, values).await,
                &call,
            )? {
                Attempt::Done(outcome) => {
                    call.done();
                    return Ok(outcome);
                }
                Attempt::Wait(other) => Self::wait(&mut call, &other).await?,
                Attempt::Memory(bytes) => call.wait_for_memory(bytes).await?,
                Attempt::NoTable => return Err(self.no_table(call)),
                Attempt::At(now) => id = now,
            }
        }
    }

    async fn try_update(
        &self,
        call: &mut Call<'_, E>,
        statement: &Statement<E>,
        id: RowId,
        values: &[(usize, Datum<'_>)],
    ) -> Result<Attempt<Outcome>, TableError> {
        // What it meets may be a lock at once.
        if !call.has_memory(LOCK_CHARGE) {
            return Ok(Attempt::Memory(LOCK_CHARGE));
        }
        let t = &*self.0;
        let _turn = t.turns.take().await;
        match self.enter(call)? {
            Entry::Table => {}
            Entry::Wait(other) => return Ok(Attempt::Wait(other)),
            Entry::NoTable => return Ok(Attempt::NoTable),
        }
        let indexes = t.versions.borrow().current_indexes();
        // As in `try_insert`.
        call.txn().met_commits();
        let permit = t.pool.permit(pins(indexes.len())).await?;
        let (pin, slot, old) = match self.meet(call, statement, &permit, id).await? {
            Met::Row { pin, slot, row } => (pin, slot, row),
            Met::Is(outcome) => return Ok(Attempt::Done(outcome)),
            Met::Wait(other) => return Ok(Attempt::Wait(other)),
            Met::At(now) => return Ok(Attempt::At(now)),
        };
        let mut new: Vec<Datum<'_>> = old.clone();
        for (column, value) in values {
            new[*column] = value.clone();
        }
        t.schema.fits(variable(&new))?;
        let (mut keys, mut replaced) = (Vec::new(), Vec::new());
        for index in &indexes {
            let before = t.schema.index_key(&index.schema, &old)?;
            let after = t.schema.index_key(&index.schema, &new)?;
            // The keys count, not the values: 0.0 and -0.0 have the same.
            let changes = before != after;
            if changes && let Some(other) = self.probe(call, &permit, index, &new, &after).await? {
                return Ok(Attempt::Wait(other));
            }
            if changes {
                replaced.push((index.id, before));
            }
            keys.push((changes, after));
        }
        // The pool checked the whole page when it read it (broad review
        // B1), which an update in place needs (review 10B).
        let (fits, page) = self.read(&pin, |hot, page| {
            let need = hot.update_space(slot, values)?;
            Some((need <= self.available(&hot, page), page))
        })?;
        let (new_id, changes) = if fits {
            let body = hot::update_body(slot, values, &old);
            let before = values.iter().map(|&(c, _)| (c, old[c].clone()));
            let change = HotChange {
                pin,
                row: id,
                slot,
                // Too long beside an image of the page, which a group's
                // first record of a page carries: that is the other one then.
                compact: change_len(body.len()).is_none(),
                kind: UPDATE,
                body,
                hold: variable(&old).saturating_sub(variable(&new)),
                change: versions::Change::Updated {
                    old: before.collect(),
                    keys: replaced,
                },
            };
            (id, vec![change])
        } else {
            // A group names each page once, so never the same page again.
            let (new_id, insertion) = self.place(&permit, &new, Some(page)).await?;
            let deletion = Self::deletion(pin, id, slot, old, Some(new_id));
            (new_id, vec![deletion, insertion])
        };
        let entries = indexes.iter().zip(keys);
        let entries = entries.filter(|(_, (changes, _))| new_id != id || *changes);
        let entries = entries.map(|(index, (_, key))| (index.id, with_row_id(key, new_id)));
        let done = self.write(call, &permit, changes, entries.collect());
        if let Attempt::Memory(bytes) = done.await? {
            return Ok(Attempt::Memory(bytes));
        }
        if new_id != id {
            self.used_slot();
        }
        Ok(Attempt::Done(Outcome::Done(new_id)))
    }

    /// Deletes a row that the statement has seen.
    ///
    /// # Errors
    /// Those of [`Table::update_in`].
    ///
    /// # Panics
    /// If the statement is not one of the transaction.
    pub async fn delete_in(
        &self,
        transaction: &mut Transaction<E>,
        statement: &Statement<E>,
        id: RowId,
    ) -> Result<Outcome, TableError> {
        self.on_row(transaction, statement, id, true).await
    }

    /// Locks a row that the statement has seen, until the transaction ends.
    ///
    /// # Errors
    /// Those of [`Table::update_in`].
    ///
    /// # Panics
    /// If the statement is not one of the transaction.
    pub async fn lock_in(
        &self,
        transaction: &mut Transaction<E>,
        statement: &Statement<E>,
        id: RowId,
    ) -> Result<Outcome, TableError> {
        self.on_row(transaction, statement, id, false).await
    }

    /// Deletes a row or only locks it.
    async fn on_row(
        &self,
        transaction: &mut Transaction<E>,
        statement: &Statement<E>,
        id: RowId,
        deletes: bool,
    ) -> Result<Outcome, TableError> {
        let mut call = transaction.call()?;
        assert!(call.has(statement), "a statement of another transaction");
        let mut id = id;
        loop {
            match self.heed(
                self.try_on_row(&mut call, statement, id, deletes).await,
                &call,
            )? {
                Attempt::Done(outcome) => {
                    call.done();
                    return Ok(outcome);
                }
                Attempt::Wait(other) => Self::wait(&mut call, &other).await?,
                Attempt::Memory(bytes) => call.wait_for_memory(bytes).await?,
                Attempt::NoTable => return Err(self.no_table(call)),
                Attempt::At(now) => id = now,
            }
        }
    }

    async fn try_on_row(
        &self,
        call: &mut Call<'_, E>,
        statement: &Statement<E>,
        id: RowId,
        deletes: bool,
    ) -> Result<Attempt<Outcome>, TableError> {
        // What it meets may be a lock at once.
        if !call.has_memory(LOCK_CHARGE) {
            return Ok(Attempt::Memory(LOCK_CHARGE));
        }
        let t = &*self.0;
        let _turn = t.turns.take().await;
        match self.enter(call)? {
            Entry::Table => {}
            Entry::Wait(other) => return Ok(Attempt::Wait(other)),
            Entry::NoTable => return Ok(Attempt::NoTable),
        }
        let permit = t.pool.permit(1).await?;
        let (pin, slot, row) = match self.meet(call, statement, &permit, id).await? {
            Met::Row { pin, slot, row } => (pin, slot, row),
            Met::Is(outcome) => return Ok(Attempt::Done(outcome)),
            Met::Wait(other) => return Ok(Attempt::Wait(other)),
            Met::At(now) => return Ok(Attempt::At(now)),
        };
        if deletes {
            let deletion = Self::deletion(pin, id, slot, row, None);
            let done = self.write(call, &permit, vec![deletion], Vec::new());
            if let Attempt::Memory(bytes) = done.await? {
                return Ok(Attempt::Memory(bytes));
            }
        } else if !t.versions.borrow().is_locked_by(id, call.txn()) {
            call.locked(statement, Rc::clone(&t.versions), id);
        }
        Ok(Attempt::Done(Outcome::Done(id)))
    }

    fn deletion(
        pin: Pin<E>,
        id: RowId,
        slot: usize,
        row: Row,
        moved: Option<RowId>,
    ) -> HotChange<E> {
        HotChange {
            pin,
            row: id,
            slot,
            compact: false,
            kind: DELETE,
            body: hot::delete_body(slot, &row),
            hold: variable(&row),
            change: versions::Change::Deleted { row, moved },
        }
    }

    /// Passes on what became of a change. If the disk was full, somebody may
    /// have to make room for the next one.
    pub(crate) fn heed<T>(
        &self,
        done: Result<T, TableError>,
        call: &Call<'_, E>,
    ) -> Result<T, TableError> {
        done.or_else(|e| {
            // This one has failed the transaction itself.
            if e == TableError::Transaction(TransactionError::TooOld) {
                return Err(e);
            }
            // Rolled back in the meantime, it may have seen anything.
            call.check()?;
            if e.is_disk_full() {
                self.0.transactions.make_room();
            }
            Err(e)
        })
    }

    /// Waits until another transaction has ended, or gives up locks. The
    /// caller has neither the turn nor a permit.
    pub(super) async fn wait(call: &mut Call<'_, E>, other: &Writer) -> Result<(), TableError> {
        // That may last, and others can use it.
        call.return_memory();
        // One that was rolled back in the meantime must not begin to wait.
        call.check()?;
        let waited = call.txn().wait(other).await;
        call.check()?;
        waited?;
        // What it finds now may rest on that one's commit.
        call.txn().met_commits();
        Ok(())
    }

    /// Goes to a row that is to be changed or locked, and finds out whether
    /// that is possible: rules 1 to 3 of P2-A3. It stays so while it is the
    /// caller's turn, since only an active transaction can change the row
    /// otherwise, and then the answer is to wait for it.
    async fn meet(
        &self,
        call: &mut Call<'_, E>,
        statement: &Statement<E>,
        permit: &Permit<E>,
        id: RowId,
    ) -> Result<Met<E>, TableError> {
        let found = self.page_of(permit, id).await?;
        let view = statement.view(&self.0.versions.borrow())?;
        let Some((base, pin)) = found else {
            return Ok(Met::Is(Outcome::Gone));
        };
        let (slot, row) = self.newest(&pin, base, id)?;
        let versions = &self.0.versions;
        let verdict = versions.borrow().judge(id, view);
        if matches!(
            verdict,
            Verdict::Changed | Verdict::Moved(_) | Verdict::Gone { unseen: true }
        ) {
            call.txn().met_commits();
            if statement.level() == Level::RepeatableRead {
                return Err(TableError::Serialization);
            }
        }
        Ok(match (verdict, row) {
            (Verdict::Locked(other), _) => Met::Wait(other),
            (Verdict::Moved(to), _) => Met::At(to),
            (Verdict::Done, _) => Met::Is(Outcome::Passed),
            (Verdict::Gone { .. }, _) | (_, None) => Met::Is(Outcome::Gone),
            (Verdict::Changed, Some(row)) => {
                call.locked(statement, Rc::clone(versions), id);
                Met::Is(Outcome::Changed { id, row })
            }
            (Verdict::Free, Some(row)) => Met::Row { pin, slot, row },
        })
    }

    /// Looks whether a unique index allows a key (P2-D7): whether a row has
    /// it now, or may have it when another transaction ends. All entries with
    /// the key count, since most of them may be stale.
    ///
    /// # Returns
    /// Whom to wait for before this can be said.
    ///
    /// # Errors
    /// [`TableError::Unique`]. What it rests on is noted in the transaction.
    ///
    /// # Complexity
    /// O(entries with the key), each with a look at its row.
    pub(super) async fn probe(
        &self,
        call: &Call<'_, E>,
        permit: &Permit<E>,
        index: &Index,
        row: &[Datum<'_>],
        key: &[u8],
    ) -> Result<Option<Writer>, TableError> {
        let schema = &index.schema;
        if !schema.unique || schema.columns.iter().any(|&(c, _)| row[c].is_null()) {
            return Ok(None);
        }
        let tree = self.tree(permit, index.id)?;
        let mut from = key.to_vec();
        loop {
            let (found, _) = tree.ceiling(permit, &from).await?;
            // No key is the beginning of another one.
            let Some((mut entry, _)) = found.filter(|(entry, _)| entry.starts_with(key)) else {
                // Entries that are gone may have told of a commit.
                call.txn().met_commits();
                return Ok(None);
            };
            let id = decode_row_id(&entry[key.len()..]);
            let id = id.ok_or(TableError::Damaged(tree.root()))?;
            let found = self.page_of(permit, id).await?;
            let (base, pin) = found.ok_or(TableError::Damaged(tree.root()))?;
            let changing = self.0.versions.borrow().changing(id, call.txn());
            if changing.is_some() {
                return Ok(changing);
            }
            if let (_, Some(other)) = self.newest(&pin, base, id)?
                && self.0.schema.index_key(schema, &other)? == key
            {
                call.txn().met_commits();
                return Err(TableError::Unique { index: index.id });
            }
            self.0.versions.borrow_mut().met(id, index.id, key);
            // The next entry after this one.
            entry.push(0);
            from = entry;
        }
    }

    /// Makes the changes of a call in one group, with their versions.
    ///
    /// It is this one's turn, so the pages are as they were read, except for
    /// what others have undone. That is checked again before the first
    /// change.
    ///
    /// # Arguments
    /// * `changes` - of different pages.
    /// * `entries` - for the indexes, by their IDs, all of one row. One
    ///   that is there already stays, unless the row is new: then it is damage.
    ///
    /// # Returns
    /// Nothing has happened if it says that memory is missing.
    async fn write(
        &self,
        call: &mut Call<'_, E>,
        permit: &Permit<E>,
        changes: Vec<HotChange<E>>,
        entries: Vec<(IndexId, Vec<u8>)>,
    ) -> Result<Attempt<()>, TableError> {
        let t = &*self.0;
        let versions = changes.iter().map(|change| change.change.charge()).sum();
        if !call.has_memory(versions) {
            return Ok(Attempt::Memory(versions));
        }
        let (mut bytes, mut undo) = (0, 0);
        let mut needs = Vec::new();
        for change in &changes {
            let page = change.pin.read(|page| page.page_id())?;
            // Only a page's first record can carry its image.
            let len = if change.compact {
                bytes += change_len(0).unwrap_or(0);
                later_change_len(change.body.len())
            } else {
                change_len(change.body.len())
            };
            let len = len.ok_or(TableError::TooLong)?;
            bytes += len + TXN_LEN;
            undo += undo_len(len);
            needs.push((page, len));
        }
        let (mut leaves, mut keys) = (Vec::new(), Vec::new());
        for (index, key) in entries {
            let tree = self.tree(permit, index)?;
            leaves.push(tree.leaf_with_room(permit, &key, 0).await?);
            bytes += write_log(key.len(), 0);
            keys.push((tree, key));
        }
        let mut pins: Vec<&Pin<E>> = changes.iter().map(|change| &change.pin).collect();
        let first_leaf = pins.len();
        pins.extend(&leaves);
        let credit = t.pool.credit_in(call.space(), bytes, pins.len(), undo);
        let credit = credit.await?;
        let new = changes.iter().any(|change| change.kind == INSERT);
        // From here on in one step.
        call.check()?;
        let fields = call.txn().forward()?;
        let done = t.pool.with_transaction(&pins, credit, |w| {
            // A record that the page refuses would stop the server after the
            // others were logged: the page is damaged, and nothing is logged.
            for (at, change) in changes.iter().enumerate() {
                if !hot::accepts_all(&change.records(), w.page(at)) {
                    return Err(TableError::Damaged(w.page(at).page_id()));
                }
            }
            let mut places = Vec::new();
            for (at, (tree, key)) in (first_leaf..).zip(&keys) {
                let space = entry_space(key.len(), 0);
                let place = tree.place(w.page(at), key, space)?;
                if new && place.found() {
                    return Err(TableError::Damaged(w.page(at).page_id()));
                }
                places.push(place);
            }
            let mut records = Vec::new();
            for (at, change) in changes.iter().enumerate() {
                if change.compact {
                    w.change(at, RM_HOT, COMPACT, &[]);
                }
                let record = Change {
                    rm: RM_HOT,
                    kind: change.kind,
                    body: &change.body,
                };
                records.push(w.change_in(at, record, fields));
            }
            for ((at, (tree, key)), place) in (first_leaf..).zip(&keys).zip(places) {
                if !place.found() {
                    tree.write(w, at, place, key, &[]);
                }
            }
            Ok(records)
        })?;
        let (records, Some(placed)) = done? else {
            return Ok(Attempt::Done(()));
        };
        // Nothing may fail before the transaction knows of them.
        let mut noted = Vec::new();
        let mut pages = Vec::new();
        for ((change, record), (page, reserved)) in changes.into_iter().zip(records).zip(needs) {
            noted.push(Changed {
                versions: Rc::clone(&t.versions),
                row: change.row,
                change: change.change,
                at: Place {
                    page,
                    slot: change.slot,
                    record,
                    reserved,
                    hold: change.hold,
                },
            });
            pages.push(change.pin);
        }
        call.changed(&placed, noted);
        for pin in pages {
            let (held, room) = self.read(&pin, |hot, page| {
                Some((t.versions.borrow().held(page), hot.room()))
            })?;
            // Else a rollback could fail, also after a crash.
            assert!(held <= room, "undo needs {held} bytes of {room}");
        }
        Ok(Attempt::Done(()))
    }
}

#[cfg(test)]
mod tests;
