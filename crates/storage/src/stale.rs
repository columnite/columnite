// SPDX-License-Identifier: AGPL-3.0-only

//! Index entries that may be stale, until somebody looks at them (P2-A4).
//!
//! An entry is stale if no version of its row has its key. That happens only
//! when a version goes, so whoever takes one away puts its keys here. The
//! table looks at each once and removes the stale ones.
//!
//! To lose one is always safe: it stays in the index as after a crash, and
//! the next reader that meets it puts it here again.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::rc::Rc;

use columnite_base::id::{IndexId, RowId};

/// Bytes of all queues of a database together. Above it nothing more is
/// taken (P2-A9).
pub(crate) const LIMIT: usize = if cfg!(test) { 1 << 12 } else { 1 << 20 };
/// What an entry takes beside the bytes of its key: its part of a node with
/// room for 11, of which at least 5 are used, and which can have 12 children.
const OVERHEAD: usize =
    (11 * size_of::<(RowId, IndexKey)>() + 13 * size_of::<usize>() + 16).div_ceil(5);

/// An index, and a key without the row ID.
pub type IndexKey = (IndexId, Vec<u8>);

/// What the queues of all tables of a database have in common.
#[derive(Debug, Default)]
pub struct Queues {
    bytes: Cell<usize>,
    /// Tables that have entries and can remove them now. Each needs a task
    /// that does it and wakes those who wait: a table whose queue nobody
    /// works on any more must not be counted.
    working: Cell<usize>,
}

impl Queues {
    /// Whether those who can wait may go on: there is room, or nobody knows
    /// when there will be.
    #[must_use]
    pub const fn takes(&self) -> bool {
        self.bytes.get() < LIMIT || self.working.get() == 0
    }
}

/// The queue of one table. Each entry is in it only once.
#[derive(Debug, Default)]
pub struct Stale {
    entries: BTreeSet<(RowId, IndexKey)>,
    all: Rc<Queues>,
    /// Its part of [`Queues::bytes`].
    bytes: usize,
    missed: u64,
    stuck: bool,
    /// It is one of [`Queues::working`].
    working: bool,
    /// The table is gone, and nothing is noted any more.
    closed: bool,
}

impl Stale {
    /// An empty queue of one more table.
    #[must_use]
    pub fn new(all: Rc<Queues>) -> Self {
        let mut this = Self::default();
        this.all = all;
        this
    }

    /// Adds entries of one row, all of them unless the queues are full.
    pub fn add(&mut self, id: RowId, keys: Vec<IndexKey>) {
        if self.closed {
            return;
        }
        if self.all.bytes.get() >= LIMIT {
            let new = keys.into_iter().map(|key| (id, key));
            let new = new.filter(|entry| !self.entries.contains(entry));
            self.missed += new.count() as u64;
            return;
        }
        for key in keys {
            self.put_back(id, key);
        }
    }

    /// Adds an entry that was taken out, also if the queues are full.
    pub fn put_back(&mut self, id: RowId, mut key: IndexKey) {
        if self.closed {
            return;
        }
        // It was made by appending, and can have room for twice as much.
        key.1.shrink_to_fit();
        let bytes = key.1.capacity() + OVERHEAD;
        if self.entries.insert((id, key)) {
            self.bytes += bytes;
            self.all.bytes.set(self.all.bytes.get() + bytes);
        }
        self.tell();
    }

    /// Takes an entry out.
    pub fn take(&mut self) -> Option<(RowId, IndexKey)> {
        let (id, key) = self.entries.pop_first()?;
        if self.entries.is_empty() {
            // An empty set that had entries keeps a node.
            self.entries = BTreeSet::new();
        }
        let bytes = key.1.capacity() + OVERHEAD;
        self.bytes -= bytes;
        self.all.bytes.set(self.all.bytes.get() - bytes);
        self.tell();
        Some((id, key))
    }

    /// See [`Queues::takes`]. A closed one takes everything, and forgets it.
    #[must_use]
    pub fn takes(&self) -> bool {
        self.closed || self.all.takes()
    }

    /// Forgets all entries, and those to come: the indexes are gone. Whoever
    /// waits for room has to be woken.
    pub fn close(&mut self) {
        self.closed = true;
        self.entries = BTreeSet::new();
        self.tell();
        self.all.bytes.set(self.all.bytes.get() - self.bytes);
        self.bytes = 0;
    }

    /// Notes whether nothing can be removed from this table now, because the
    /// disk is full or memory is short. Others may still go on: an entry that
    /// is needed is only looked at.
    pub fn set_stuck(&mut self, stuck: bool) {
        self.stuck = stuck;
        self.tell();
    }

    /// Tells the others whether this table can make room.
    fn tell(&mut self) {
        let working = !self.stuck && !self.entries.is_empty();
        if working != self.working {
            self.working = working;
            let count = self.all.working.get();
            let count = if working { count + 1 } else { count - 1 };
            self.all.working.set(count);
        }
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
        self.entries.is_empty()
    }
}

impl Drop for Stale {
    fn drop(&mut self) {
        self.close();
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

    #[test]
    fn spare_room_of_a_key_is_not_kept() {
        let mut stale = Stale::default();
        let mut key = Vec::with_capacity(2000);
        key.extend([1; 1000]);
        stale.add(RowId::new(1), vec![(IndexId::new(1), key)]);
        let kept: usize = stale.entries.iter().map(|(_, key)| key.1.capacity()).sum();
        assert!(kept < 2000);
        assert_eq!(stale.bytes, kept + OVERHEAD);
        assert!(stale.take().is_some());
        assert_eq!((stale.bytes, stale.all.bytes.get()), (0, 0));
    }

    /// Fills a queue until all are full.
    fn fill(stale: &mut Stale) {
        let (mut n, missed) = (0, stale.missed());
        while stale.all.bytes.get() < LIMIT {
            n += 1;
            stale.add(RowId::new(n), vec![(IndexId::new(1), vec![1; 500])]);
        }
        assert_eq!(stale.missed(), missed);
    }

    #[test]
    fn tables_share_the_limit_but_not_the_reason_to_go_on() {
        let all = Rc::new(Queues::default());
        let (mut one, mut two) = (Stale::new(Rc::clone(&all)), Stale::new(Rc::clone(&all)));
        fill(&mut one);
        // Freeing waits, whichever table the next version is of.
        assert!(!one.takes() && !two.takes());
        two.add(RowId::new(1), vec![(IndexId::new(2), vec![2])]);
        assert_eq!((one.missed(), two.missed()), (0, 1));
        // If the only one with entries cannot go on, nobody waits for it.
        one.set_stuck(true);
        assert!(one.takes() && two.takes());
        // Another one that can make room is waited for.
        two.put_back(RowId::new(1), (IndexId::new(2), vec![2]));
        assert!(!one.takes() && !two.takes());
        // That it goes on does not mean that the first one does.
        assert!(two.take().is_some());
        two.set_stuck(false);
        assert!(one.takes() && two.takes());
        one.set_stuck(false);
        assert!(!one.takes() && !two.takes());
        // A table that goes gives back what it had.
        drop(one);
        assert!(two.takes());
        assert_eq!((all.bytes.get(), all.working.get()), (0, 0));
        fill(&mut two);
        assert!(!two.takes());
    }
}
