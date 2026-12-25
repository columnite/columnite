// SPDX-License-Identifier: AGPL-3.0-only

//! What the versions of rows take of their memory (P2-A5).
//!
//! Every entry of a chain is charged when it is made, and its charge is in
//! one of the sums here until it goes. When a transaction begins to be undone
//! or commits, all that it has moves from one sum to another. So the sums
//! tell what can be had back, and when.
//!
//! A change asks for its memory before it is made. Who does not get it waits
//! in a queue, and only the first one of that makes room: else small changes
//! could take again and again what was freed for a large one.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::task::Waker;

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

/// What has happened because the memory for versions is bounded, for checks
/// and for the operator.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VersionCounts {
    /// Bytes that versions take now, or that were promised to changes.
    pub used: usize,
    /// Changes that had to wait for memory and got it.
    pub waited: u64,
    /// Changes that failed because open transactions need all of it.
    pub refused: u64,
    /// Changes that failed because their own old snapshot was in the way.
    pub own: u64,
    /// How often old snapshots have lost their protection.
    pub unprotected: u64,
    /// Reads without protection that found all that they needed.
    pub read_on: u64,
    /// Reads that found versions gone.
    pub too_old: u64,
}

/// The memory for all versions of a database, and who waits for it.
#[derive(Debug)]
pub(super) struct Room {
    limit: usize,
    /// Promised to calls that have not made their change yet.
    pub(super) granted: Sum,
    /// Of transactions that are open, or have failed and wait for their
    /// client.
    pub(super) active: Sum,
    /// Of transactions with an undo under way.
    pub(super) undoing: Sum,
    /// Of transactions that have ended.
    pub(super) ended: Sum,
    /// The part of the sums before that is no version, but for the
    /// transactions themselves (P2-A13): of those that have not ended, and of
    /// those that have.
    pub(super) bases: (Sum, Sum),
    /// Those who wait, in order. Only the first one looks for memory.
    queue: RefCell<VecDeque<(u64, Waker)>>,
    /// Ticket of the next one.
    next: Cell<u64>,
    counts: Cell<VersionCounts>,
}

impl Room {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            limit,
            granted: Sum::default(),
            active: Sum::default(),
            undoing: Sum::default(),
            ended: Sum::default(),
            bases: Default::default(),
            queue: RefCell::default(),
            next: Cell::new(0),
            counts: Cell::default(),
        }
    }

    pub(super) const fn limit(&self) -> usize {
        self.limit
    }

    const fn used(&self) -> usize {
        self.granted.get() + self.active.get() + self.undoing.get() + self.ended.get()
    }

    /// Promises so many bytes, if there are so many. Only the first of the
    /// queue may ask, or anybody if there is none.
    pub(super) fn grant(&self, bytes: usize) -> bool {
        let fits = bytes <= self.limit.saturating_sub(self.used());
        if fits {
            self.granted.add(bytes);
        }
        fits
    }

    /// Whether nobody waits.
    pub(super) fn is_quiet(&self) -> bool {
        self.queue.borrow().is_empty()
    }

    /// Lets the first of the queue look again. Has to be called when a sum
    /// has changed in a way that it may wait for.
    pub(super) fn wake(&self) {
        let first = self.queue.borrow().front().map(|(_, waker)| waker.clone());
        if let Some(waker) = first {
            waker.wake();
        }
    }

    /// Takes a place at the end of the queue.
    ///
    /// # Returns
    /// Its ticket, for [`Room::leave`].
    pub(super) fn queue(&self) -> u64 {
        let ticket = self.next.get();
        self.next.set(ticket + 1);
        let place = (ticket, Waker::noop().clone());
        self.queue.borrow_mut().push_back(place);
        ticket
    }

    /// Whether a place is the first one. It is woken when that may have
    /// changed, or when the first one should look again.
    pub(super) fn is_first(&self, ticket: u64, waker: &Waker) -> bool {
        let mut queue = self.queue.borrow_mut();
        if let Some(place) = queue.iter_mut().find(|place| place.0 == ticket) {
            place.1.clone_from(waker);
        }
        queue.front().is_some_and(|first| first.0 == ticket)
    }

    /// Gives up a place, and wakes the first one.
    pub(super) fn leave(&self, ticket: u64) {
        self.queue.borrow_mut().retain(|place| place.0 != ticket);
        self.wake();
    }

    pub(super) fn count(&self, what: impl FnOnce(&mut VersionCounts)) {
        let mut counts = self.counts.get();
        what(&mut counts);
        self.counts.set(counts);
    }

    pub(super) fn counts(&self) -> VersionCounts {
        VersionCounts {
            used: self.used(),
            ..self.counts.get()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn charges_move_and_are_never_less_than_nothing() {
        let room = Room::new(10);
        room.active.add(5);
        room.active.move_to(&room.ended, 3);
        assert_eq!((room.active.get(), room.ended.get()), (2, 3));
        let too_much = std::panic::AssertUnwindSafe(|| room.ended.sub(4));
        assert!(std::panic::catch_unwind(too_much).is_err());
        assert_eq!(room.ended.get(), 3);
    }

    #[test]
    fn the_queue_is_in_order_and_places_can_be_given_up() {
        let room = Room::new(10);
        assert!(room.grant(6) && !room.grant(5) && room.grant(4));
        assert_eq!(room.counts().used, 10);
        let waker = Waker::noop();
        let (a, b, c) = (room.queue(), room.queue(), room.queue());
        assert!(room.is_first(a, waker) && !room.is_first(b, waker) && !room.is_quiet());
        room.leave(b);
        assert!(!room.is_first(c, waker));
        room.leave(a);
        assert!(room.is_first(c, waker) && !room.is_first(a, waker));
        room.leave(c);
        assert!(room.is_quiet());
    }
}
