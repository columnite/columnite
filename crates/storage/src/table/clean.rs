// SPDX-License-Identifier: AGPL-3.0-only

//! Removes index entries that no version of a row needs (P2-A4).
//!
//! A task takes them from the queue of the table's versions. Whether one is
//! stale is decided in the step in which it is removed, so nobody has to be
//! kept away: a writer finds the place of its entry in the step in which its
//! version appears.

use std::rc::Rc;
use std::time::Duration;

use columnite_base::id::IndexId;
use columnite_btree::tree::{Refused, write_log};
use columnite_buffer::pool::Pin;
use columnite_sys::Env;

use super::{Table, TableError, with_row_id};
use crate::store::{passing, yield_now};
use crate::transaction::Cleaning;

/// Until the next attempt on a full disk. Each may try to create a segment.
const RETRY: Duration = Duration::from_secs(1);
/// Entries that are handled without letting others run, if nothing waits.
const PORTION: usize = 32;

impl<E: Env + Clone + 'static> Table<E> {
    /// Lets the task run when there is something to do.
    pub(super) fn watch(&self) {
        let table = Rc::downgrade(&self.0);
        let wake = move || {
            if let Some(table) = table.upgrade() {
                Self(table).begin_cleaning();
            }
        };
        let schema = Rc::clone(&self.0.schema);
        self.0.versions.borrow_mut().watch(schema, Box::new(wake));
    }

    /// Index entries that may be stale and were not looked at since the table
    /// was opened: the queue was full, or a page could not be read. They stay
    /// until a reader meets them.
    #[must_use]
    pub fn missed_entries(&self) -> u64 {
        self.0.versions.borrow_mut().stale().missed()
    }

    fn begin_cleaning(&self) {
        if self.0.cleaning.get() {
            return;
        }
        if let Some(cleaning) = self.0.transactions.clean() {
            self.0.cleaning.set(true);
            // Dropped, the handle leaves the task alone.
            drop(
                self.0
                    .transactions
                    .env()
                    .spawn(self.clone().clean(cleaning)),
            );
        }
    }

    async fn clean(self, cleaning: Cleaning<E>) {
        let mut handled = 0;
        while !cleaning.is_over() {
            let next = self.0.versions.borrow_mut().stale().take();
            let Some((id, (index, key))) = next else {
                break;
            };
            // It changes something only in its last step, so it can be dropped.
            let done = self.remove_entry(id, index, &key);
            let Some(done) = cleaning.unless_over(done).await else {
                break;
            };
            // Nothing is held here: undo may need all of it.
            let passes = matches!(&done, Err(TableError::Store(e)) if passing(e));
            let stopped = self.0.wal.check().is_err();
            {
                let mut versions = self.0.versions.borrow_mut();
                let stale = versions.stale();
                // Nobody may wait for a task that ends.
                stale.set_stuck(passes || stopped);
                if passes {
                    stale.put_back(id, (index, key));
                } else if done.is_err() {
                    stale.miss(1);
                }
            }
            cleaning.wake();
            if stopped {
                break;
            }
            if passes {
                let pause = self.0.transactions.env().sleep(RETRY);
                cleaning.unless_over(pause).await;
            }
            handled += 1;
            if handled % PORTION == 0 {
                yield_now().await;
            }
        }
        // In the step in which the queue was empty.
        self.0.cleaning.set(false);
    }

    /// Removes an entry if it is stale.
    async fn remove_entry(
        &self,
        id: super::RowId,
        index: IndexId,
        key: &[u8],
    ) -> Result<(), TableError> {
        let pool = &self.0.pool;
        let entry = with_row_id(key.to_vec(), id);
        let permit = pool.permit(2).await?;
        // Of one that is gone nothing is needed.
        let Ok(tree) = self.tree(&permit, index) else {
            return Ok(());
        };
        let Some((base, pin)) = self.page_of(&permit, id).await? else {
            return Ok(());
        };
        loop {
            if self.is_needed(&pin, base, id, (index, key))? {
                return Ok(());
            }
            let leaf = tree.leaf(&permit, &entry).await?;
            let credit = pool.credit(write_log(entry.len(), 0), 1).await?;
            // From here on in one step.
            if self.is_needed(&pin, base, id, (index, key))? {
                return Ok(());
            }
            let done = pool.with_write(&[&leaf], credit, |w| {
                let place = tree.place(w.page(0), &entry, 0)?;
                if place.found() {
                    tree.erase(w, 0, place);
                }
                Ok(())
            })?;
            match done {
                Ok(_) => return Ok(()),
                Err(Refused::Restart) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Whether a version of a row has a key, or the index is gone: then
    /// nobody has to look at it.
    fn is_needed(
        &self,
        pin: &Pin<E>,
        base: super::RowId,
        id: super::RowId,
        (index, key): (IndexId, &[u8]),
    ) -> Result<bool, TableError> {
        let (_, row) = self.newest(pin, base, id)?;
        let versions = self.0.versions.borrow();
        let Some(index) = versions.index(index) else {
            return Ok(true);
        };
        let schema = &self.0.schema;
        let key_of = |row: &super::Row| schema.index_key(&index.schema, row);
        Ok(versions.has_version(id, row, |row| key_of(row).is_ok_and(|k| k == key)))
    }
}
