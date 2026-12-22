// SPDX-License-Identifier: AGPL-3.0-only

//! Index entries that may be stale, until somebody looks at them (P2-A4).
//!
//! An entry is stale if no version of its row has its key. That happens only
//! when a version goes, so whoever takes one away puts its keys here. The
//! table looks at each once and removes the stale ones.
//!
//! To lose one is always safe: it stays in the index as after a crash, and
//! the next reader that meets it puts it here again.

use std::collections::{BTreeMap, BTreeSet};

use columnite_base::id::{IndexId, RowId};

/// Bytes of a table's queue. Above it nothing more is taken.
const LIMIT: usize = if cfg!(test) { 1 << 12 } else { 1 << 20 };
/// What an entry takes beside its key, roughly.
const OVERHEAD: usize = 96;

/// An index, and a key without the row ID.
pub type IndexKey = (IndexId, Vec<u8>);

/// The queue of one table. Each entry is in it only once.
#[derive(Debug, Default)]
pub struct Stale {
    rows: BTreeMap<RowId, BTreeSet<IndexKey>>,
    bytes: usize,
    missed: u64,
    stuck: bool,
}

impl Stale {
    /// Adds entries of one row, all of them unless the queue is full.
    pub fn add(&mut self, id: RowId, keys: Vec<IndexKey>) {
        if self.bytes >= LIMIT {
            let there = self.rows.get(&id);
            let is_new = |key: &&IndexKey| there.is_none_or(|row| !row.contains(*key));
            self.miss(keys.iter().filter(is_new).count());
            return;
        }
        for key in keys {
            self.put_back(id, key);
        }
    }

    /// Adds an entry that was taken out, also if the queue is full.
    pub fn put_back(&mut self, id: RowId, key: IndexKey) {
        let bytes = key.1.len() + OVERHEAD;
        if self.rows.entry(id).or_default().insert(key) {
            self.bytes += bytes;
        }
    }

    /// Takes an entry out.
    pub fn take(&mut self) -> Option<(RowId, IndexKey)> {
        let mut row = self.rows.first_entry()?;
        let id = *row.key();
        let key = row.get_mut().pop_first();
        if row.get().is_empty() {
            row.remove();
        }
        let key = key?;
        self.bytes -= key.1.len() + OVERHEAD;
        Some((id, key))
    }

    /// Whether those who can wait may go on: there is room, or nobody knows
    /// when there will be.
    #[must_use]
    pub const fn takes(&self) -> bool {
        self.bytes < LIMIT || self.stuck
    }

    /// Notes whether nothing can be removed now, because the disk is full or
    /// memory is short.
    pub const fn set_stuck(&mut self, stuck: bool) {
        self.stuck = stuck;
    }

    /// Notes entries that could not be looked at.
    pub const fn miss(&mut self, count: usize) {
        self.missed += count as u64;
    }

    /// How many were not looked at.
    #[must_use]
    pub const fn missed(&self) -> u64 {
        self.missed
    }

    /// Whether there is nothing to do.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_are_there_once_and_the_queue_is_bounded() {
        let mut stale = Stale::default();
        let key = |n: u32| (IndexId::new(n % 3), n.to_be_bytes().to_vec());
        for _ in 0..2 {
            stale.add(RowId::new(7), vec![key(1), key(2)]);
        }
        assert_eq!(stale.take(), Some((RowId::new(7), key(1))));
        assert!(!stale.is_empty());
        assert_eq!(stale.take(), Some((RowId::new(7), key(2))));
        assert_eq!((stale.take(), stale.bytes), (None, 0));
        assert!(stale.is_empty());

        let mut n = 0;
        while stale.takes() {
            n += 1;
            stale.add(RowId::new(n), vec![(IndexId::new(1), vec![1; 1000])]);
        }
        assert_eq!(stale.missed(), 0);
        stale.add(RowId::new(n + 1), vec![key(1), key(2)]);
        assert_eq!(stale.missed(), 2);
        // It is in the queue.
        stale.add(RowId::new(n), vec![(IndexId::new(1), vec![1; 1000])]);
        assert_eq!(stale.missed(), 2);
        stale.set_stuck(true);
        assert!(stale.takes());
        stale.set_stuck(false);
        while stale.take().is_some() {
            n -= 1;
            assert!(stale.takes());
        }
        assert_eq!((n, stale.bytes), (0, 0));
    }
}
