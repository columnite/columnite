// SPDX-License-Identifier: AGPL-3.0-only

//! What the versions of rows take of their memory (P2-A5).
//!
//! Every entry of a chain is charged when it is made, and its charge is in
//! one of the sums here until it goes. When a transaction begins to be undone
//! or commits, all that it has moves from one sum to another. So the sums
//! tell what can be had back, and when.

use std::cell::Cell;

/// Charges of one kind, in bytes.
#[derive(Debug, Default)]
pub(super) struct Sum(Cell<usize>);

impl Sum {
    pub(super) const fn get(&self) -> usize {
        self.0.get()
    }

    pub(super) fn add(&self, bytes: usize) {
        self.0.set(self.0.get() + bytes);
    }

    /// # Panics
    /// If there is less.
    pub(super) fn sub(&self, bytes: usize) {
        let rest = self.0.get().checked_sub(bytes);
        assert!(rest.is_some(), "{bytes} bytes of versions of {self:?}");
        self.0.set(rest.unwrap_or(0));
    }

    /// # Panics
    /// If there is less.
    pub(super) fn move_to(&self, other: &Self, bytes: usize) {
        self.sub(bytes);
        other.add(bytes);
    }
}

/// The charges of all versions of a database.
#[derive(Debug, Default)]
pub(super) struct Room {
    /// Of transactions that are open, or have failed and wait for their
    /// client.
    pub(super) active: Sum,
    /// Of transactions with an undo under way.
    pub(super) undoing: Sum,
    /// Of transactions that have ended.
    pub(super) ended: Sum,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn charges_move_and_are_never_less_than_nothing() {
        let room = Room::default();
        room.active.add(5);
        room.active.move_to(&room.ended, 3);
        assert_eq!((room.active.get(), room.ended.get()), (2, 3));
        let too_much = std::panic::AssertUnwindSafe(|| room.ended.sub(4));
        assert!(std::panic::catch_unwind(too_much).is_err());
        assert_eq!(room.ended.get(), 3);
    }
}
