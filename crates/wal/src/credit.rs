// SPDX-License-Identifier: AGPL-3.0-only

//! Space for records: in the log buffer and in the segments (P1-A17, Space).
//!
//! An operation asks for credit before it changes anything, so that it can
//! never fail for lack of log space halfway. A change that may have to be
//! undone also reserves the space for that, so that undo and commits, which
//! have a lane of their own, go on when the disk is full (P2-A3). No I/O happens here: the writer
//! tells [`Credit::settle`] what is free, and wakes whoever it decided on.

use std::collections::{BTreeMap, VecDeque};
use std::task::{Poll, Waker};

use columnite_base::id::Lsn;
use columnite_base::memory::OutOfBudget;

use crate::buffer::{BLOCK, MAX_PADDING};
use crate::error::WalError;
use crate::record::{MAX_CHECKPOINT, MAX_RECORD, RECORD_HEADER};
use crate::segment::Geometry;

/// Log space that only checkpoint records and openings may use: two
/// checkpoints that free space, 25 openings of one block, and one checkpoint
/// that was under way when the last ordinary request was granted.
pub(crate) const RESERVE: u64 = 144 << 10;
/// Smallest limit of the log buffer.
pub(crate) const MIN_LIMIT: u64 = 64 << 10;
/// Largest limit of the log buffer; far below what a record's durable claim
/// can express.
pub(crate) const MAX_LIMIT: u64 = 1 << 30;
/// Records of a checkpoint.
pub(crate) const CHECKPOINT_BYTES: usize = RECORD_HEADER + MAX_CHECKPOINT;

/// # Panics
/// If `limit` is not from [`MIN_LIMIT`] to [`MAX_LIMIT`].
pub(crate) fn check_limit(limit: u64) {
    assert!(
        (MIN_LIMIT..=MAX_LIMIT).contains(&limit),
        "invalid limit of the WAL buffer: {limit}"
    );
}

/// What a request for `bytes` of records is charged: the batch that takes
/// its group may add padding.
pub(crate) const fn charge(bytes: usize) -> u64 {
    (bytes as u64).saturating_add(MAX_PADDING as u64)
}

/// The most that groups being built can be granted at once: ordinary
/// requests keep within `limit`, and one checkpoint may go past it. The log
/// reserves it when it opens, so that it never asks the budget for memory
/// while it runs: the pool, which shares the budget and can evict, could
/// have taken it (broad review B2).
///
/// # Complexity
/// O(1).
pub(crate) const fn most_outstanding(limit: u64) -> u64 {
    limit.saturating_add(charge(CHECKPOINT_BYTES))
}

/// Capacity of each of the two record buffers of a log whose buffer limit
/// is `limit`: the most one batch can hold (review 3B). Ordinary requests
/// keep what is not durable within `limit`, and one checkpoint may go past
/// it. Neither counts the first batch's prefix, shorter than a block, nor
/// what a segment's end adds to a batch that crosses it: a filler shorter
/// than the largest record, and at most 24 bytes skipped.
///
/// # Complexity
/// O(1).
pub(crate) fn batch_capacity(geometry: Geometry, limit: u64) -> usize {
    let base = limit + charge(CHECKPOINT_BYTES) + BLOCK as u64;
    let crossings = base.div_ceil(usable(geometry)) + 1;
    let bytes = base + crossings * (MAX_RECORD as u64 + 32);
    usize::try_from(bytes.next_multiple_of(BLOCK as u64)).unwrap_or(usize::MAX)
}

/// Bytes of one segment that records can surely use: the filler at its end
/// is shorter than the largest record.
const fn usable(geometry: Geometry) -> u64 {
    geometry.data_len() - MAX_RECORD as u64
}

/// Log space that can surely be used from `cut_end` on.
///
/// # Arguments
/// * `cut_end` - where the log would continue if a batch were cut now.
/// * `ready` - number of the last segment that exists.
pub(crate) fn headroom(geometry: Geometry, cut_end: Lsn, ready: u64) -> u64 {
    let (segment, offset) = geometry.locate(cut_end);
    let Some(after) = ready.checked_sub(segment) else {
        return 0;
    };
    let left = (geometry.segment_size() - offset) as u64;
    after
        .saturating_mul(usable(geometry))
        .saturating_add(left.saturating_sub(MAX_RECORD as u64))
}

/// What is free when [`Credit::settle`] runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Space {
    /// See [`headroom`].
    pub(crate) headroom: u64,
    /// Bytes placed and not durable, with the padding.
    pub(crate) undurable: u64,
    /// An open transaction keeps checkpoints from freeing any segment.
    pub(crate) pinned: bool,
}

/// What of open transactions is in the way of all others on a full disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Blocked {
    /// The log from this group on, the first change of all of them. Without
    /// it a checkpoint could remove segments.
    Log(Lsn),
    /// The space that they have reserved for their undo.
    Reserved,
}

/// Names a request until [`Credit::poll`] returns its outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Ticket(u64);

#[derive(Debug)]
struct Waiting {
    ticket: Ticket,
    charge: u64,
    /// What it reserves for undo.
    undo: u64,
    /// What it takes out of a reservation.
    own: u64,
    waker: Option<Waker>,
}

/// The space granted and the requests that wait for some.
#[derive(Debug)]
pub(crate) struct Credit {
    geometry: Geometry,
    /// Limit of the log buffer.
    limit: u64,
    /// Charges granted and not yet released.
    outstanding: u64,
    /// Reserved for undo and commits, by all transactions.
    held: u64,
    queue: VecDeque<Waiting>,
    /// Undo steps and commits.
    lane: VecDeque<Waiting>,
    checkpoint: Option<Waiting>,
    /// Outcomes not yet fetched; a grant's charge is outstanding already.
    decided: BTreeMap<Ticket, Result<u64, WalError>>,
    next: u64,
    /// The last attempt to create a segment found the disk full.
    full: bool,
    /// As `full`, but a new request does not reset it: only a new segment or
    /// a removal does.
    tight: bool,
    /// What the last ordinary request that was refused would have reserved.
    refused: u64,
    /// The last request made before that attempt failed. Later ones are
    /// not refused before another attempt.
    failed_at: Ticket,
}

impl Credit {
    /// # Arguments
    /// * `limit` - limit of the log buffer in bytes.
    ///
    /// # Panics
    /// If `limit` is not from [`MIN_LIMIT`] to [`MAX_LIMIT`].
    pub(crate) fn new(geometry: Geometry, limit: u64) -> Self {
        check_limit(limit);
        Self {
            geometry,
            limit,
            outstanding: 0,
            held: 0,
            queue: VecDeque::new(),
            lane: VecDeque::new(),
            checkpoint: None,
            decided: BTreeMap::new(),
            next: 0,
            full: false,
            tight: false,
            refused: 0,
            failed_at: Ticket(0),
        }
    }

    /// Headroom that ordinary requests must leave untouched.
    const fn floor(&self) -> u64 {
        self.limit + RESERVE
    }

    /// Queues a request for `bytes` of records.
    ///
    /// # Arguments
    /// * `undo` - is reserved with the grant.
    ///
    /// # Errors
    /// [`WalError::TooLarge`] if it could never be granted.
    pub(crate) fn request(&mut self, bytes: usize, undo: u64) -> Result<Ticket, WalError> {
        self.check_size(bytes)?;
        let waiting = self.waiting(bytes, undo, 0);
        let ticket = waiting.ticket;
        self.queue.push_back(waiting);
        Ok(ticket)
    }

    /// Queues a request of an undo step or a commit, in the lane.
    ///
    /// # Arguments
    /// * `own` - what it takes out of the reservation of its transaction.
    ///   If that is enough for `bytes`, there is log space for it. A grant
    ///   takes no more than its charge, so that it can be put back; the rest
    ///   stays held until the caller gives it up.
    ///
    /// # Errors
    /// [`WalError::TooLarge`] if it could never be granted.
    pub(crate) fn request_lane(&mut self, bytes: usize, own: u64) -> Result<Ticket, WalError> {
        self.check_size(bytes)?;
        let waiting = self.waiting(bytes, 0, own.min(charge(bytes)));
        let ticket = waiting.ticket;
        self.lane.push_back(waiting);
        Ok(ticket)
    }

    fn check_size(&self, bytes: usize) -> Result<(), WalError> {
        if charge(bytes) > self.limit {
            return Err(WalError::TooLarge {
                bytes,
                limit: usize::try_from(self.limit).unwrap_or(usize::MAX) - MAX_PADDING,
            });
        }
        Ok(())
    }

    /// Adds to what is reserved for undo.
    pub(crate) const fn hold(&mut self, bytes: u64) {
        self.held += bytes;
    }

    /// Gives up what was reserved.
    ///
    /// # Panics
    /// If that is more than is held.
    pub(crate) fn unhold(&mut self, bytes: u64) {
        let Some(rest) = self.held.checked_sub(bytes) else {
            panic!("WAL space for undo returned twice");
        };
        self.held = rest;
    }

    /// Requests space for a checkpoint record, outside the queue.
    ///
    /// # Panics
    /// If another one waits: checkpoints run one at a time.
    pub(crate) fn request_checkpoint(&mut self) -> Ticket {
        assert!(self.checkpoint.is_none(), "two checkpoints at a time");
        let waiting = self.waiting(CHECKPOINT_BYTES, 0, 0);
        let ticket = waiting.ticket;
        self.checkpoint = Some(waiting);
        ticket
    }

    fn waiting(&mut self, bytes: usize, undo: u64, own: u64) -> Waiting {
        self.next += 1;
        Waiting {
            ticket: Ticket(self.next),
            charge: charge(bytes),
            undo,
            own,
            waker: None,
        }
    }

    /// Grants or refuses what can be decided now. To be called after every
    /// request, cancellation, release, completed batch, new or removed
    /// segment and failed creation. Afterwards [`Credit::wants_segment`] may
    /// have changed.
    ///
    /// On a full disk a request that finds too little log space is refused
    /// only if an attempt to create a segment has failed since it was made.
    /// Otherwise it waits, and causes that attempt.
    ///
    /// # Arguments
    /// * `space` - what is free now.
    /// * `reserve` - makes sure that memory for this many bytes is reserved:
    ///   the groups being built, their places in the buffer, and what is
    ///   already there.
    ///
    /// # Returns
    /// The tasks to wake, outside any borrow of the log's state.
    pub(crate) fn settle(
        &mut self,
        space: Space,
        reserve: &mut dyn FnMut(u64) -> Result<(), OutOfBudget>,
    ) -> Vec<Waker> {
        let mut wake = Vec::new();
        if let Some(c) = &self.checkpoint {
            // A checkpoint may go past the limit of the buffer, by itself
            // at most: what is still placed of an earlier one counts
            // (review 3B).
            let room = self.limit + charge(CHECKPOINT_BYTES);
            // On a full disk the reserve is for those that free space, and
            // for openings. Without a transaction that keeps the log, every
            // checkpoint brings the next segment closer to its removal.
            let kept = if self.tight && space.pinned {
                self.held + RESERVE
            } else {
                self.held
            };
            let fits = space.headroom >= self.outstanding + kept + c.charge
                && space.undurable + self.outstanding + c.charge <= room;
            // Charges that are placed may still make room for it; a disk
            // that stays full will not.
            let hopeless = self.full && space.headroom < kept + c.charge;
            if hopeless && c.ticket > self.failed_at {
                self.full = false;
            } else if (fits || hopeless)
                && let Some(c) = self.checkpoint.take()
            {
                let outcome = if fits {
                    self.grant(&c, reserve)
                } else {
                    Err(WalError::DiskFull)
                };
                self.decide(c, outcome, &mut wake);
            }
        }
        self.settle_lane(space, reserve, &mut wake);
        // While a step of the lane waits, small requests must not take the
        // room in the buffer again and again.
        while self.lane.is_empty()
            && let Some(head) = self.queue.front()
        {
            // What is outstanding is within the limit, so within the floor.
            let enough_log = space.headroom >= self.floor() + self.held + head.undo;
            let fits = enough_log && head.charge + self.outstanding + space.undurable <= self.limit;
            if !fits {
                if enough_log || !self.full {
                    break;
                }
                if head.ticket > self.failed_at {
                    self.full = false;
                    break;
                }
            }
            let Some(head) = self.queue.pop_front() else {
                break;
            };
            let outcome = if fits {
                self.grant(&head, reserve)
            } else {
                self.refused = head.undo;
                Err(WalError::DiskFull)
            };
            self.decide(head, outcome, &mut wake);
        }
        wake
    }

    /// Decides undo steps and commits. One that pays from its reservation
    /// finds log space always; recovery's have none and nobody beside them.
    fn settle_lane(
        &mut self,
        space: Space,
        reserve: &mut dyn FnMut(u64) -> Result<(), OutOfBudget>,
        wake: &mut Vec<Waker>,
    ) {
        while let Some(head) = self.lane.front() {
            // `own` is part of what is held.
            let others = self.held - head.own;
            let enough_log = space.headroom >= self.outstanding + others + head.charge;
            let buffer = head.charge + self.outstanding + space.undurable;
            let fits = enough_log && buffer <= self.limit;
            // What is outstanding may still leave room.
            let hopeless = self.full && space.headroom < others + head.charge;
            if hopeless && head.ticket > self.failed_at {
                self.full = false;
                return;
            }
            if !fits && !hopeless {
                return;
            }
            let Some(head) = self.lane.pop_front() else {
                return;
            };
            let outcome = if fits {
                self.grant(&head, reserve)
            } else {
                Err(WalError::DiskFull)
            };
            self.decide(head, outcome, wake);
        }
    }

    fn grant(
        &mut self,
        w: &Waiting,
        reserve: &mut dyn FnMut(u64) -> Result<(), OutOfBudget>,
    ) -> Result<u64, WalError> {
        let outstanding = self.outstanding + w.charge;
        // The groups being built; their places in the log buffer were
        // reserved when the log opened (`batch_capacity`).
        reserve(outstanding).map_err(WalError::OutOfMemory)?;
        self.outstanding = outstanding;
        self.unhold(w.own);
        self.hold(w.undo);
        Ok(w.charge)
    }

    fn decide(&mut self, w: Waiting, outcome: Result<u64, WalError>, wake: &mut Vec<Waker>) {
        self.decided.insert(w.ticket, outcome);
        wake.extend(w.waker);
    }

    /// Fetches the outcome of a request, or waits for it.
    ///
    /// # Returns
    /// The charge granted, which the caller must [`Credit::release`].
    ///
    /// # Panics
    /// If the outcome was fetched before.
    pub(crate) fn poll(&mut self, ticket: Ticket, waker: &Waker) -> Poll<Result<u64, WalError>> {
        if let Some(outcome) = self.decided.remove(&ticket) {
            return Poll::Ready(outcome);
        }
        let waiting = self.queue.iter_mut().chain(&mut self.lane);
        let waiting = waiting.chain(&mut self.checkpoint);
        let Some(w) = waiting.into_iter().find(|w| w.ticket == ticket) else {
            panic!("the outcome of {ticket:?} was fetched before");
        };
        w.waker = Some(waker.clone());
        Poll::Pending
    }

    /// Withdraws a request whose outcome was not fetched. The charge it was
    /// granted is returned.
    ///
    /// # Returns
    /// Whether it was granted. The caller settles what it has reserved, or
    /// taken out of a reservation, then.
    pub(crate) fn cancel(&mut self, ticket: Ticket) -> bool {
        if let Some(outcome) = self.decided.remove(&ticket) {
            if let Ok(charge) = outcome {
                self.release(charge);
                return true;
            }
            return false;
        }
        self.lane.retain(|w| w.ticket != ticket);
        self.queue.retain(|w| w.ticket != ticket);
        self.checkpoint.take_if(|w| w.ticket == ticket);
        false
    }

    /// Returns a charge: its group was placed, or will not be written.
    ///
    /// # Panics
    /// If more is returned than was granted.
    pub(crate) fn release(&mut self, charge: u64) {
        let Some(rest) = self.outstanding.checked_sub(charge) else {
            panic!("WAL credit returned twice");
        };
        self.outstanding = rest;
    }

    /// Refuses every waiting request, because the log stops or closes.
    ///
    /// # Returns
    /// The tasks to wake.
    pub(crate) fn refuse_all(&mut self, error: &WalError) -> Vec<Waker> {
        let mut wake = Vec::new();
        for w in std::mem::take(&mut self.queue)
            .into_iter()
            .chain(std::mem::take(&mut self.lane))
            .chain(self.checkpoint.take())
        {
            self.decide(w, Err(error.clone()), &mut wake);
        }
        wake
    }

    /// Reserved for undo and commits.
    #[cfg(test)]
    pub(crate) const fn held(&self) -> u64 {
        self.held
    }

    /// Charges granted and not yet released.
    #[cfg(test)]
    pub(crate) const fn outstanding(&self) -> u64 {
        self.outstanding
    }

    /// The disk was full when a segment was to be created, or no segment
    /// number is left. Must be called in both cases: otherwise
    /// [`Credit::wants_segment`] stays `true` and the attempts never end.
    pub(crate) const fn creation_failed(&mut self) {
        self.full = true;
        self.tight = true;
        self.failed_at = Ticket(self.next);
    }

    /// The last attempt to create a segment found the disk full.
    pub(crate) const fn is_full(&self) -> bool {
        self.full
    }

    /// Segments were removed: another attempt may succeed.
    pub(crate) const fn space_freed(&mut self) {
        self.full = false;
        self.tight = false;
    }

    /// A segment was created: the disk has room again.
    pub(crate) const fn segment_created(&mut self) {
        self.tight = false;
    }

    /// `true` if another segment should be created now: enough must exist
    /// that the headroom suffices even when the current one is used up.
    pub(crate) fn wants_segment(&self, cut_end: Lsn, ready: u64) -> bool {
        // The first that waits may need more for its undo than is there. The
        // floor is enough for any step of the lane.
        let undo = self.queue.front().map_or(0, |head| head.undo);
        let need = self.floor() + self.held + undo;
        let spares = need.div_ceil(usable(self.geometry));
        !self.full && ready < self.geometry.locate(cut_end).0.saturating_add(spares)
    }

    /// `true` if there is a segment that checkpoints make unnecessary: one
    /// wholly below the current one (the last segment that exists always
    /// stays) and below the first change of every open transaction.
    ///
    /// # Arguments
    /// * `undo_from` - the least position that undo may need, or `cut_end`.
    pub(crate) fn can_free(&self, cut_end: Lsn, undo_from: Lsn, oldest: u64, ready: u64) -> bool {
        oldest < self.geometry.locate(cut_end.min(undo_from)).0.min(ready)
    }

    /// `true` if a checkpoint should be taken to free space: the disk is
    /// full, [`Credit::can_free`], and the checkpoint fits. Otherwise a
    /// checkpoint frees nothing, and asking for one again and again would
    /// only retry the creation of a segment (review 3B).
    pub(crate) fn space_short(
        &self,
        cut_end: Lsn,
        undo_from: Lsn,
        oldest: u64,
        ready: u64,
    ) -> bool {
        self.full
            && self.can_free(cut_end, undo_from, oldest, ready)
            && headroom(self.geometry, cut_end, ready) >= self.held + charge(CHECKPOINT_BYTES)
    }

    /// Why ordinary requests are refused, if no checkpoint can change that
    /// and the end of an open transaction can.
    ///
    /// A new request makes the log try again to create a segment, and until
    /// that has failed the disk does not count as full. The answer stays the
    /// same then.
    ///
    /// # Arguments
    /// * `first` - the first change of all open transactions.
    pub(crate) fn blocked(
        &self,
        cut_end: Lsn,
        first: Lsn,
        oldest: u64,
        ready: u64,
    ) -> Option<Blocked> {
        let headroom = headroom(self.geometry, cut_end, ready);
        let need = self.floor() + self.refused;
        // The space may have come back since the refusal.
        if !self.tight || headroom >= need + self.held {
            return None;
        }
        let could_free = self.can_free(cut_end, cut_end, oldest, ready);
        if could_free && !self.can_free(cut_end, first, oldest, ready) {
            return Some(Blocked::Log(first));
        }
        let reserved = if could_free {
            headroom < self.held + charge(CHECKPOINT_BYTES)
        } else {
            headroom >= need
        };
        reserved.then_some(Blocked::Reserved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::{Batch, Group, LogBuffer};
    use crate::record::RecordHeader;
    use crate::testlog::{LOG, SMALL, TestLog};
    use proptest::prelude::*;

    const PLENTY: Space = Space {
        headroom: u64::MAX / 2,
        undurable: 0,
        pinned: false,
    };

    const SHORT: Space = Space {
        headroom: MIN_LIMIT + RESERVE - 1,
        undurable: 0,
        pinned: false,
    };

    fn credit() -> Credit {
        Credit::new(SMALL, MIN_LIMIT)
    }

    fn settle(c: &mut Credit, space: Space) -> usize {
        c.settle(space, &mut |_| Ok(())).len()
    }

    fn poll(c: &mut Credit, t: Ticket) -> Poll<Result<u64, WalError>> {
        c.poll(t, Waker::noop())
    }

    const FULL: Poll<Result<u64, WalError>> = Poll::Ready(Err(WalError::DiskFull));

    #[test]
    fn headroom_counts_only_what_exists() {
        let data = SMALL.data_len();
        let start = |n| SMALL.segment_start(n).unwrap();
        let record = MAX_RECORD as u64;
        assert_eq!(headroom(SMALL, start(2), 1), 0, "the segment is missing");
        assert_eq!(headroom(SMALL, start(2), 2), data - record);
        assert_eq!(headroom(SMALL, start(2), 4), 3 * (data - record));
        let late = Lsn::new(start(3).get() - 4096);
        assert_eq!(headroom(SMALL, late, 2), 0);
        assert_eq!(headroom(SMALL, late, 3), data - record);
        assert_eq!(headroom(SMALL, late, u64::MAX), u64::MAX, "no overflow");
    }

    #[test]
    fn first_in_first_out() {
        let mut c = credit();
        let half = 30_000;
        let a = c.request(half, 0).unwrap();
        let big = c.request(half, 0).unwrap();
        let small = c.request(0, 0).unwrap();
        for t in [a, big, small] {
            assert!(poll(&mut c, t).is_pending());
        }
        assert_eq!(settle(&mut c, PLENTY), 1);
        let Poll::Ready(Ok(granted)) = poll(&mut c, a) else {
            panic!("the first request fits");
        };
        assert_eq!(granted, half as u64 + 4112);
        // The small one would fit, but does not overtake.
        assert!(poll(&mut c, small).is_pending());
        c.release(granted);
        let busy = Space {
            undurable: granted,
            ..PLENTY
        };
        assert_eq!(settle(&mut c, busy), 0);
        assert_eq!(settle(&mut c, PLENTY), 2);
        assert!(poll(&mut c, big).is_ready() && poll(&mut c, small).is_ready());
    }

    #[test]
    fn the_largest_request() {
        let mut c = credit();
        let limit = usize::try_from(MIN_LIMIT).unwrap() - MAX_PADDING;
        assert_eq!(
            c.request(limit + 1, 0),
            Err(WalError::TooLarge {
                bytes: limit + 1,
                limit
            })
        );
        let t = c.request(limit, 0).unwrap();
        settle(&mut c, PLENTY);
        assert_eq!(poll(&mut c, t), Poll::Ready(Ok(MIN_LIMIT)));
    }

    /// A full disk refuses what waits, once; the next request tries again.
    #[test]
    fn disk_full() {
        let mut c = credit();
        let end = TestLog::start();
        let t = c.request(100, 0).unwrap();
        assert_eq!(settle(&mut c, SHORT), 0);
        assert!(c.wants_segment(end, 1) && !c.space_short(end, end, 1, 1));
        c.creation_failed();
        assert!(!c.wants_segment(end, 1), "no attempt without a reason");
        settle(&mut c, SHORT);
        assert_eq!(poll(&mut c, t), FULL);
        // Enough headroom: nothing is refused and no attempt is caused.
        let t = c.request(100, 0).unwrap();
        settle(&mut c, PLENTY);
        assert!(matches!(poll(&mut c, t), Poll::Ready(Ok(_))));
        assert!(!c.wants_segment(end, 1));
        let t = c.request(100, 0).unwrap();
        settle(&mut c, SHORT);
        assert!(c.wants_segment(end, 1));
        assert!(poll(&mut c, t).is_pending());
        c.creation_failed();
        // Nothing to free in the first segment, but from the second one on.
        assert!(!c.space_short(end, end, 1, 1));
        let later = SMALL.segment_start(2).unwrap();
        assert!(c.space_short(later, later, 1, 2) && !c.space_short(later, later, 2, 2));
        // The last segment that exists stays: nothing to free (review 3B).
        assert!(!c.space_short(later, later, 1, 1));
        c.space_freed();
        assert!(c.wants_segment(end, 1) && !c.space_short(later, later, 1, 2));
    }

    /// A transaction has to go only if that helps, and nothing else does.
    #[test]
    fn who_is_in_the_way() {
        let mut c = credit();
        let start = TestLog::start();
        let later = SMALL.segment_start(2).unwrap();
        let far = SMALL.segment_start(3).unwrap();
        let log = Some(Blocked::Log(start));
        assert_eq!(c.blocked(later, start, 1, 2), None, "there is room");
        c.creation_failed();
        assert_eq!(c.blocked(later, start, 1, 2), log);
        assert_eq!(c.blocked(later, later, 1, 2), None, "a checkpoint helps");
        assert_eq!(c.blocked(later, later, 2, 2), None, "nothing helps");
        // Also while the log tries again.
        let t = c.request(100, 77).unwrap();
        settle(&mut c, SHORT);
        assert!(!c.is_full());
        assert_eq!(c.blocked(later, start, 1, 2), log);
        c.creation_failed();
        settle(&mut c, SHORT);
        assert_eq!((poll(&mut c, t), c.refused), (FULL, 77));
        c.refused = 0;
        // What is reserved is in the way, of others or of a checkpoint.
        let ready = 3 + c.floor().div_ceil(usable(SMALL));
        let room = headroom(SMALL, far, ready);
        assert_eq!(c.blocked(far, start, 1, ready), None, "it came back");
        let all = Some(Blocked::Reserved);
        c.hold(room);
        assert_eq!(c.blocked(far, far, 3, ready), all);
        assert_eq!(c.blocked(far, far, 1, ready), all, "no checkpoint fits");
        // The request was too large, whatever they do.
        c.refused = room;
        assert_eq!(c.blocked(far, far, 3, ready), None);
        // It was refused only for what it would have reserved itself.
        c.unhold(room - 1);
        c.refused = room - c.floor();
        assert_eq!(c.blocked(far, far, 3, ready), all);
        c.refused -= 1;
        assert_eq!(c.blocked(far, far, 3, ready), None);
        c.segment_created();
        assert_eq!(c.blocked(later, start, 1, 2), None);
    }

    #[test]
    fn a_checkpoint_uses_the_reserve() {
        let mut c = credit();
        let need = charge(CHECKPOINT_BYTES);
        assert_eq!(need, 12_328);
        let space = |headroom| Space {
            headroom,
            undurable: 0,
            pinned: false,
        };
        let t = c.request(1000, 0).unwrap();
        settle(&mut c, PLENTY);
        let Poll::Ready(Ok(ordinary)) = poll(&mut c, t) else {
            panic!("there is plenty");
        };
        // Past waiting requests, but not at the cost of what is granted.
        let queued = c.request(100, 0).unwrap();
        let cp = c.request_checkpoint();
        c.creation_failed();
        settle(&mut c, space(need + ordinary - 1));
        assert_eq!(poll(&mut c, queued), FULL);
        assert!(poll(&mut c, cp).is_pending(), "a release may make room");
        c.release(ordinary);
        settle(&mut c, space(need));
        assert_eq!(poll(&mut c, cp), Poll::Ready(Ok(need)));
        c.release(need);
        // Too little even alone: one attempt, then refused.
        c.creation_failed();
        let cp = c.request_checkpoint();
        settle(&mut c, space(need - 1));
        assert!(c.wants_segment(TestLog::start(), 1));
        assert!(poll(&mut c, cp).is_pending());
        c.creation_failed();
        settle(&mut c, space(need - 1));
        assert_eq!(poll(&mut c, cp), FULL);
        assert_eq!(c.outstanding(), 0);
    }

    #[test]
    fn extreme_parameters() {
        let mut c = Credit::new(Geometry::new(1 << 30).unwrap(), MAX_LIMIT);
        assert!(matches!(
            c.request(usize::MAX, 0),
            Err(WalError::TooLarge { .. })
        ));
        let t = c.request(1 << 29, 0).unwrap();
        settle(&mut c, PLENTY);
        assert!(matches!(poll(&mut c, t), Poll::Ready(Ok(_))));
        for bad in [0, MIN_LIMIT - 1, MAX_LIMIT + 1, u64::MAX] {
            assert!(std::panic::catch_unwind(|| Credit::new(SMALL, bad)).is_err());
        }
    }

    #[test]
    #[should_panic(expected = "two checkpoints")]
    fn one_checkpoint_at_a_time() {
        let mut c = credit();
        c.request_checkpoint();
        c.request_checkpoint();
    }

    #[test]
    fn cancelled_requests_return_everything() {
        let mut c = credit();
        let waiting = c.request(100, 0).unwrap();
        c.cancel(waiting);
        let granted = c.request(100, 0).unwrap();
        let cp = c.request_checkpoint();
        settle(&mut c, PLENTY);
        assert_eq!(c.outstanding(), charge(100) + charge(CHECKPOINT_BYTES));
        c.cancel(granted);
        c.cancel(cp);
        assert_eq!(c.outstanding(), 0);
        let cp = c.request_checkpoint();
        c.cancel(cp);
        let refused = c.request(100, 0).unwrap();
        c.creation_failed();
        settle(&mut c, SHORT);
        c.cancel(refused);
        assert_eq!((c.outstanding(), c.decided.len()), (0, 0));
        assert!(c.queue.is_empty() && c.checkpoint.is_none());
    }

    #[test]
    #[should_panic(expected = "returned twice")]
    fn credit_is_returned_once() {
        credit().release(1);
    }

    #[test]
    #[should_panic(expected = "was fetched before")]
    fn an_outcome_is_fetched_once() {
        let mut c = credit();
        let t = c.request(1, 0).unwrap();
        settle(&mut c, PLENTY);
        let _ = poll(&mut c, t);
        let _ = poll(&mut c, t);
    }

    #[test]
    fn refusing_all_and_running_out_of_memory() {
        let mut c = credit();
        let a = c.request(1, 0).unwrap();
        let b = c.request_checkpoint();
        assert!(poll(&mut c, a).is_pending() && poll(&mut c, b).is_pending());
        assert_eq!(c.refuse_all(&WalError::Closed).len(), 2);
        for t in [a, b] {
            assert_eq!(poll(&mut c, t), Poll::Ready(Err(WalError::Closed)));
        }
        // Only the request without memory fails.
        let error = OutOfBudget {
            budget: "wal",
            requested: 1,
            limit: 1,
            used: 1,
        };
        let a = c.request(20_000, 0).unwrap();
        let b = c.request(100, 0).unwrap();
        let mut asked = Vec::new();
        let space = Space {
            undurable: 7,
            ..PLENTY
        };
        c.settle(space, &mut |n| {
            asked.push(n);
            if n > 20_000 {
                Err(error.clone())
            } else {
                Ok(())
            }
        });
        // Only the groups: their places in the buffer were reserved at open.
        assert_eq!(asked, [charge(20_000), charge(100)]);
        assert_eq!(
            poll(&mut c, a),
            Poll::Ready(Err(WalError::OutOfMemory(error)))
        );
        assert_eq!(poll(&mut c, b), Poll::Ready(Ok(charge(100))));
        assert_eq!(c.outstanding(), charge(100));
    }

    /// The real buffer, the credit and a disk that holds a number of
    /// segments.
    struct Model {
        credit: Credit,
        buffer: LogBuffer,
        batch: Option<Batch>,
        oldest: u64,
        ready: u64,
        /// Segments that fit on the disk.
        capacity: u64,
        waiting: Vec<(Ticket, usize)>,
        granted: Vec<(u64, usize)>,
        refused: usize,
    }

    impl Model {
        fn new(capacity: u64) -> Self {
            Self {
                credit: credit(),
                buffer: LogBuffer::new(&LOG, TestLog::start(), 0, &[]),
                batch: None,
                oldest: 1,
                ready: 1,
                capacity,
                waiting: Vec::new(),
                granted: Vec::new(),
                refused: 0,
            }
        }

        fn headroom(&self) -> u64 {
            headroom(SMALL, self.buffer.cut_end(), self.ready)
        }

        /// Settles, fetches every outcome, and checks the invariant.
        fn settle(&mut self) {
            let space = Space {
                headroom: self.headroom(),
                undurable: self.buffer.undurable(),
                pinned: false,
            };
            settle(&mut self.credit, space);
            let mut waiting = std::mem::take(&mut self.waiting);
            waiting.retain(|&(t, n)| match poll(&mut self.credit, t) {
                Poll::Ready(Ok(charge)) => {
                    self.granted.push((charge, n));
                    false
                }
                Poll::Ready(Err(e)) => {
                    assert_eq!(e, WalError::DiskFull);
                    self.refused += 1;
                    false
                }
                Poll::Pending => true,
            });
            self.waiting = waiting;
            assert!(
                self.headroom() >= self.credit.outstanding(),
                "granted more than surely fits"
            );
        }

        fn request(&mut self, n: usize) {
            let t = self.credit.request(n, 0).unwrap();
            self.waiting.push((t, n));
        }

        /// Uses a grant for records of random sizes, at most what was asked.
        fn place(&mut self, index: usize, mut sizes: u64) {
            if self.granted.is_empty() {
                return;
            }
            let (charge, n) = self.granted.remove(index % self.granted.len());
            if n == CHECKPOINT_BYTES {
                let group = Group::checkpoint(&[1; MAX_CHECKPOINT]).unwrap();
                self.buffer.place(group);
            } else {
                let header = RecordHeader {
                    rm: 1,
                    ..RecordHeader::OPEN
                };
                let mut group = Group::new(n);
                let mut left = n;
                while left >= RECORD_HEADER {
                    let most = (left.min(MAX_RECORD) - RECORD_HEADER) & !7;
                    let body = match sizes % 4 {
                        0 => most,
                        k => most / 4 * usize::try_from(k).unwrap(),
                    };
                    sizes = sizes.rotate_right(2);
                    group.append(&header, &vec![1; body]).unwrap();
                    left -= header.record_len(body).unwrap();
                }
                if left < n {
                    self.buffer.place(group);
                }
            }
            self.credit.release(charge);
        }

        fn cut(&mut self) {
            if self.batch.is_none() {
                self.batch = self.buffer.cut();
            }
        }

        fn write(&mut self) {
            let Some(mut batch) = self.batch.take() else {
                return;
            };
            while let Some(piece) = batch.next_piece() {
                assert!(
                    (self.oldest..=self.ready).contains(&piece.segment),
                    "segment {} does not exist",
                    piece.segment
                );
            }
            self.buffer.complete(batch);
        }

        /// One step of the segment task.
        fn create(&mut self) -> bool {
            if !self.credit.wants_segment(self.buffer.cut_end(), self.ready) {
                return false;
            }
            if self.ready - self.oldest + 1 < self.capacity {
                self.ready += 1;
            } else {
                self.credit.creation_failed();
            }
            true
        }

        /// Removes all segments but the one the durable log ends in, as
        /// after two checkpoints.
        fn remove(&mut self) {
            let durable = SMALL.locate(self.buffer.durable()).0;
            if durable.min(self.ready) > self.oldest {
                self.oldest = durable.min(self.ready);
                self.credit.space_freed();
            }
        }

        /// Runs both tasks and all operations until nothing moves.
        fn drain(&mut self) {
            loop {
                self.settle();
                let moved =
                    self.create() || !self.granted.is_empty() || self.buffer.undurable() > 0;
                self.place(0, 0);
                self.write();
                self.cut();
                if !moved {
                    return;
                }
            }
        }

        fn checkpoint(&mut self) {
            let t = self.credit.request_checkpoint();
            self.waiting.push((t, CHECKPOINT_BYTES));
        }
    }

    /// When ordinary requests are refused, two checkpoints and 25 openings
    /// of one block still fit, and writing works again after removal.
    #[test]
    fn the_reserve_is_enough_to_free_space() {
        for size in [100, 5000, 30_000, 61_000] {
            let mut m = Model::new(5);
            while m.refused == 0 {
                m.request(size);
                m.drain();
            }
            assert!(m.credit.space_short(
                m.buffer.cut_end(),
                m.buffer.cut_end(),
                m.oldest,
                m.ready
            ));
            for _ in 0..2 {
                m.checkpoint();
                m.drain();
            }
            assert_eq!(m.refused, 1, "a checkpoint was refused");
            let left = m.headroom();
            assert!(
                left >= 25 * 4096,
                "{left} bytes left with requests of {size}"
            );
            m.remove();
            m.request(size);
            m.drain();
            assert_eq!((m.refused, m.waiting.len()), (1, 0));
        }
    }

    proptest! {
        /// Whatever is granted fits into segments that exist, in any order
        /// of requests, groups, batches, creations and removals; and nobody
        /// waits for ever.
        #[test]
        fn granted_space_exists(
            capacity in 1u64..8,
            steps in proptest::collection::vec((0u8..20, any::<u64>()), 1..300),
        ) {
            let mut m = Model::new(capacity);
            for (what, n) in steps {
                let small = usize::try_from(n % 61_425).unwrap();
                match what {
                    0..=5 => m.request(small),
                    6 => m.request(small % 500),
                    7..=11 => m.place(small, n),
                    12 | 13 => m.cut(),
                    14 | 15 => m.write(),
                    16 | 17 => { m.create(); }
                    18 if !m.waiting.iter().any(|w| w.1 == CHECKPOINT_BYTES) => m.checkpoint(),
                    18 => m.remove(),
                    _ if m.waiting.is_empty() => m.remove(),
                    _ => {
                        let (t, _) = m.waiting.swap_remove(small % m.waiting.len());
                        m.credit.cancel(t);
                    }
                }
                m.settle();
            }
            m.drain();
            prop_assert_eq!(m.waiting.len(), 0);
            prop_assert_eq!(m.credit.outstanding(), 0);
        }
    }

    /// [`Model`] with transactions: what each change has reserved for undo.
    struct Undoing {
        m: Model,
        /// Reserved by the changes that are placed.
        items: Vec<u64>,
        /// Changes that wait, and steps, with what they reserve or own.
        changes: Vec<(Ticket, usize, u64)>,
        steps: Vec<(Ticket, u64)>,
        /// The next step that is granted is dropped.
        drops: bool,
        refused: usize,
    }

    /// What a change with a record of `n` bytes needs at most to be undone.
    fn undo_of(n: usize) -> u64 {
        charge((n + 16_320).min(MAX_RECORD))
    }

    impl Undoing {
        fn new(capacity: u64) -> Self {
            Self {
                m: Model::new(capacity),
                items: Vec::new(),
                changes: Vec::new(),
                steps: Vec::new(),
                drops: false,
                refused: 0,
            }
        }

        fn change(&mut self, n: usize) {
            let undo = undo_of(n);
            let t = self.m.credit.request(n, undo).unwrap();
            self.changes.push((t, n, undo));
        }

        /// Undoes the last change, or commits with what it has.
        fn step(&mut self, commits: bool) {
            if let Some(own) = self.items.pop() {
                let bytes = if commits {
                    48
                } else {
                    usize::try_from(own).unwrap() - MAX_PADDING
                };
                let t = self.m.credit.request_lane(bytes, own).unwrap();
                self.steps.push((t, own));
            }
        }

        /// Settles; whatever is granted is placed as large as it may be.
        fn settle(&mut self) {
            self.m.settle();
            let credit = &mut self.m.credit;
            let mut placed = Vec::new();
            let mut dropped = false;
            self.changes.retain(|&(t, n, undo)| match poll(credit, t) {
                Poll::Ready(Ok(charge)) => {
                    placed.push(charge);
                    assert_eq!(charge, super::charge(n));
                    self.items.push(undo);
                    false
                }
                Poll::Ready(Err(e)) => {
                    assert_eq!(e, WalError::DiskFull);
                    self.refused += 1;
                    false
                }
                Poll::Pending => true,
            });
            self.steps.retain(|&(t, own)| match poll(credit, t) {
                Poll::Ready(Ok(charge)) => {
                    let moved = own.min(charge);
                    if std::mem::take(&mut self.drops) {
                        credit.release(charge);
                        credit.hold(moved);
                        self.items.push(own);
                        dropped = true;
                    } else {
                        credit.unhold(own - moved);
                        placed.push(charge);
                    }
                    false
                }
                Poll::Ready(Err(e)) => panic!("a step was refused: {e}"),
                Poll::Pending => true,
            });
            self.check();
            for charge in placed {
                let n = usize::try_from(charge).unwrap() - MAX_PADDING;
                self.m.granted.push((charge, n & !7));
                self.m.place(self.m.granted.len() - 1, 0);
                self.check();
            }
            // The log decides again after every return of space.
            if dropped {
                self.settle();
            }
        }

        fn check(&self) {
            let c = &self.m.credit;
            let waiting: u64 = self.steps.iter().map(|&(_, own)| own).sum();
            assert_eq!(c.held, self.items.iter().sum::<u64>() + waiting);
            assert!(self.m.headroom() >= c.outstanding + c.held, "overcommitted");
        }

        fn drain(&mut self) {
            loop {
                self.settle();
                let moved =
                    self.m.create() || !self.m.granted.is_empty() || self.m.buffer.undurable() > 0;
                self.m.place(0, 0);
                self.m.write();
                self.m.cut();
                if !moved {
                    break;
                }
            }
            self.settle();
            assert!(self.changes.is_empty() && self.steps.is_empty(), "waits");
        }
    }

    /// On a full disk everything can be undone, whatever checkpoints try, and
    /// a commit goes through as well.
    #[test]
    fn a_full_disk_does_not_stop_undo() {
        for (capacity, size) in [(5, 56), (6, 2000), (8, 16_000), (9, 32_000)] {
            let mut u = Undoing::new(capacity);
            while u.refused == 0 {
                u.change(size);
                u.drain();
            }
            assert!(!u.items.is_empty(), "nothing fits on {capacity} segments");
            // Those that free nothing may use the reserve and no more.
            while u.m.refused == 0 {
                u.m.checkpoint();
                u.drain();
            }
            u.step(true);
            u.drain();
            while !u.items.is_empty() {
                u.step(false);
                u.drain();
            }
            assert_eq!(u.m.credit.held, 0);
        }
    }

    /// One that needs more for its undo than there will ever be is refused,
    /// and those after it go on.
    #[test]
    fn a_change_that_could_not_be_undone_is_refused() {
        let mut u = Undoing::new(4);
        let t = u.m.credit.request(100, 1 << 30).unwrap();
        u.changes.push((t, 100, 1 << 30));
        u.m.request(100);
        u.drain();
        assert_eq!((u.refused, u.m.refused), (1, 0));
        // Not for ever: nobody waits, so nothing is created.
        assert!(!u.m.create());
    }

    /// Recovery's steps have reserved nothing, and nobody is beside them.
    #[test]
    fn a_step_without_a_reservation_uses_what_is_there() {
        let mut c = credit();
        let t = c.request_lane(36_880 - MAX_PADDING, 0).unwrap();
        let space = |headroom| Space {
            headroom,
            undurable: 0,
            pinned: false,
        };
        assert_eq!(settle(&mut c, space(36_879)), 0);
        assert!(poll(&mut c, t).is_pending());
        // Refused only after an attempt to create a segment.
        c.creation_failed();
        settle(&mut c, space(36_879));
        assert_eq!(poll(&mut c, t), FULL);
        let t = c.request_lane(36_880 - MAX_PADDING, 0).unwrap();
        settle(&mut c, space(36_879));
        assert!(poll(&mut c, t).is_pending() && !c.is_full());
        settle(&mut c, space(36_880));
        assert_eq!(poll(&mut c, t), Poll::Ready(Ok(36_880)));
    }

    /// Small requests that fit must not pass a step that waits for the
    /// buffer.
    #[test]
    fn the_lane_goes_first() {
        let mut c = credit();
        let a = c.request(30_000, 0).unwrap();
        settle(&mut c, PLENTY);
        let Poll::Ready(Ok(first)) = poll(&mut c, a) else {
            panic!("it fits");
        };
        c.hold(40_000);
        let step = c.request_lane(30_000, 40_000).unwrap();
        let small = c.request(0, 0).unwrap();
        settle(&mut c, PLENTY);
        assert!(poll(&mut c, step).is_pending() && poll(&mut c, small).is_pending());
        c.release(first);
        settle(&mut c, PLENTY);
        assert!(poll(&mut c, step).is_ready() && poll(&mut c, small).is_ready());
        // What it did not need is the caller's to give up.
        assert_eq!(c.held, 40_000 - charge(30_000));
    }

    /// Log that an open transaction needs is nothing to free.
    #[test]
    fn space_is_judged_by_undo_from() {
        let mut c = credit();
        c.creation_failed();
        let start = |n| SMALL.segment_start(n).unwrap();
        assert!(c.space_short(start(3), start(3), 1, 5));
        assert!(!c.space_short(start(3), Lsn::new(start(2).get() - 8), 1, 5));
        assert!(c.space_short(start(3), start(2), 1, 5));
        // The checkpoint must not take what undo was promised.
        let room = headroom(SMALL, start(3), 5) - charge(CHECKPOINT_BYTES);
        c.hold(room);
        assert!(c.space_short(start(3), start(3), 1, 5));
        c.hold(1);
        assert!(!c.space_short(start(3), start(3), 1, 5));
    }

    /// While the disk is full the reserve is only for checkpoints that free
    /// something, also after another request has asked for a segment.
    #[test]
    fn a_checkpoint_leaves_the_reserve_of_a_pinned_log() {
        let mut c = credit();
        c.hold(50_000);
        c.creation_failed();
        let need = 50_000 + charge(CHECKPOINT_BYTES);
        let space = |headroom, pinned| Space {
            headroom,
            undurable: 0,
            pinned,
        };
        let t = c.request_checkpoint();
        settle(&mut c, space(need + RESERVE - 1, true));
        assert!(poll(&mut c, t).is_pending() && !c.is_full(), "one attempt");
        settle(&mut c, space(need + RESERVE - 1, true));
        assert!(poll(&mut c, t).is_pending());
        c.creation_failed();
        settle(&mut c, space(need + RESERVE - 1, true));
        assert_eq!(poll(&mut c, t), FULL);
        for (headroom, pinned) in [(need + RESERVE, true), (need, false)] {
            let t = c.request_checkpoint();
            settle(&mut c, space(headroom, pinned));
            let granted = poll(&mut c, t);
            assert_eq!(granted, Poll::Ready(Ok(charge(CHECKPOINT_BYTES))));
            c.release(charge(CHECKPOINT_BYTES));
        }
        c.segment_created();
        let t = c.request_checkpoint();
        settle(&mut c, space(need, true));
        assert!(poll(&mut c, t).is_ready());
    }

    proptest! {
        /// Everything that was changed can be undone at any time, in any
        /// order of requests, batches, segments, checkpoints and removals.
        #[test]
        fn undo_always_finds_space(
            capacity in 2_u64..12,
            steps in proptest::collection::vec((0_u8..20, any::<u64>()), 1..200),
        ) {
            let mut u = Undoing::new(capacity);
            for (what, n) in steps {
                let small = usize::try_from(n % 30_000).unwrap() & !7;
                match what {
                    0..=5 => u.change(56 + small),
                    6 | 7 => u.change(56 + small % 512),
                    8 => u.m.request(small),
                    9..=11 => u.step(n % 4 == 0),
                    12 => u.m.place(small, n),
                    13 => u.m.cut(),
                    14 => u.m.write(),
                    15 | 16 => { u.m.create(); }
                    17 if !u.m.waiting.iter().any(|w| w.1 == CHECKPOINT_BYTES) => u.m.checkpoint(),
                    17 | 18 if u.items.is_empty() && u.steps.is_empty() => u.m.remove(),
                    _ if n % 3 == 0 => u.drops = true,
                    _ if n % 2 == 0 => {
                        if let Some((t, _, _)) = u.changes.pop() {
                            prop_assert!(!u.m.credit.cancel(t));
                        }
                    }
                    _ => {
                        if let Some((t, own)) = u.steps.pop() {
                            prop_assert!(!u.m.credit.cancel(t));
                            u.items.push(own);
                        }
                    }
                }
                u.settle();
            }
            u.drain();
            while !u.items.is_empty() {
                u.step(false);
                u.drain();
            }
            prop_assert_eq!((u.m.credit.held, u.m.credit.outstanding()), (0, 0));
        }
    }

    /// A disk whose room changes for reasons outside the log.
    struct S4Model {
        g: Geometry,
        limit: u64,
        credit: Credit,
        buffer: LogBuffer,
        batch: Option<Batch>,
        ready: u64,
        room: u64,
        waiting: Vec<(Ticket, usize)>,
        granted: Vec<(u64, usize)>,
        refused: usize,
        /// Failed attempts to create a segment.
        failed: usize,
    }

    impl S4Model {
        fn new(g: Geometry, limit: u64, room: u64) -> Self {
            let log = crate::segment::LogId { geometry: g, ..LOG };
            Self {
                g,
                limit,
                credit: Credit::new(g, limit),
                buffer: LogBuffer::new(&log, g.segment_start(1).unwrap(), 0, &[]),
                batch: None,
                ready: 1,
                room,
                waiting: Vec::new(),
                granted: Vec::new(),
                refused: 0,
                failed: 0,
            }
        }
        fn headroom(&self) -> u64 {
            headroom(self.g, self.buffer.cut_end(), self.ready)
        }
        fn settle(&mut self) {
            let space = Space {
                headroom: self.headroom(),
                undurable: self.buffer.undurable(),
                pinned: false,
            };
            settle(&mut self.credit, space);
            for (t, n) in std::mem::take(&mut self.waiting) {
                match poll(&mut self.credit, t) {
                    Poll::Ready(Ok(c)) => self.granted.push((c, n)),
                    Poll::Ready(Err(_)) => self.refused += 1,
                    Poll::Pending => self.waiting.push((t, n)),
                }
            }
            assert!(
                self.headroom() >= self.credit.outstanding(),
                "overcommitted"
            );
        }
        fn request(&mut self, n: usize) {
            let t = if n == CHECKPOINT_BYTES {
                self.credit.request_checkpoint()
            } else {
                self.credit.request(n, 0).unwrap()
            };
            self.waiting.push((t, n));
            self.settle();
        }
        /// Records that waste as much as possible at a segment's end.
        fn place(&mut self, i: usize, mut seed: u64) {
            if self.granted.is_empty() {
                return;
            }
            let (c, n) = self.granted.swap_remove(i % self.granted.len());
            if n == CHECKPOINT_BYTES {
                self.buffer
                    .place(Group::checkpoint(&[1; MAX_CHECKPOINT]).unwrap());
            } else if n >= RECORD_HEADER {
                let header = RecordHeader {
                    rm: 1,
                    ..RecordHeader::OPEN
                };
                let mut group = Group::new(n);
                let mut left = n & !7;
                while left >= RECORD_HEADER {
                    let most = left.min(MAX_RECORD) - RECORD_HEADER;
                    let body = if seed.trailing_zeros() >= 2 {
                        usize::try_from(seed >> 8).unwrap() % (most + 1)
                    } else {
                        most
                    };
                    seed = seed.rotate_right(7);
                    let before = left;
                    group.append(&header, &vec![1; body]).unwrap();
                    left = before - header.record_len(body).unwrap();
                }
                self.buffer.place(group);
            }
            self.credit.release(c);
            self.settle();
        }
        fn cut(&mut self) {
            if self.batch.is_none() {
                self.batch = self.buffer.cut();
            }
            self.settle();
        }
        fn write(&mut self) {
            if let Some(mut b) = self.batch.take() {
                while let Some(p) = b.next_piece() {
                    assert!(p.segment <= self.ready, "segment {} is missing", p.segment);
                }
                self.buffer.complete(b);
            }
            self.settle();
        }
        fn create(&mut self) -> bool {
            let wants = self.credit.wants_segment(self.buffer.cut_end(), self.ready);
            if wants && self.room > 0 {
                self.room -= 1;
                self.ready += 1;
            } else if wants {
                self.failed += 1;
                self.credit.creation_failed();
            }
            self.settle();
            wants
        }
        /// The process dies; the log ends at `at`, and an open record and its
        /// padding are written there without credit.
        fn reopen(&mut self) -> bool {
            let log = crate::segment::LogId {
                geometry: self.g,
                ..LOG
            };
            let (segment, offset) = self.g.locate(self.buffer.position());
            if segment > self.ready {
                return false;
            }
            let end = offset + 32;
            let gap = end.next_multiple_of(4096) - end;
            let end = end + gap + if gap > 0 && gap < 24 { 4096 } else { 0 };
            let start = self.g.segment_start(segment).unwrap().get();
            let at = self.g.normalize(Lsn::new(start + end as u64 - 4096));
            self.buffer = LogBuffer::new(&log, at, 0, &[]);
            self.credit = Credit::new(self.g, self.limit);
            self.batch = None;
            self.waiting.clear();
            self.granted.clear();
            self.settle();
            true
        }
        fn drain(&mut self) {
            loop {
                let moved =
                    self.create() || !self.granted.is_empty() || self.buffer.undurable() > 0;
                self.place(0, u64::MAX);
                self.write();
                self.cut();
                if !moved {
                    return;
                }
            }
        }
    }

    fn s4_geometry(kib: u32) -> Geometry {
        Geometry::new(kib << 10).unwrap()
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(300))]

        #[test]
        fn s4_granted_space_exists(
            kib in prop_oneof![Just(128u32), Just(132), Just(160), Just(256), Just(1024), Just(3072)],
            limit in prop_oneof![Just(64u64 << 10), Just((64 << 10) + 1), Just(200 << 10), Just(1 << 20)],
            room in 0u64..40,
            steps in proptest::collection::vec((0u8..24, any::<u64>()), 1..100),
            hold in any::<u8>(),
        ) {
            let mut m = S4Model::new(s4_geometry(kib), limit, room);
            let most = usize::try_from(limit).unwrap() - MAX_PADDING;
            for (what, n) in steps {
                let i = usize::try_from(n % 1_000_003).unwrap();
                match what {
                    0..=5 => m.request(match i % (most + 1) { CHECKPOINT_BYTES => 1, k => k }),
                    6 => m.request(most),
                    7..=12 => m.place(i, n),
                    13..=15 => m.cut(),
                    16 | 17 => m.write(),
                    18..=20 => { m.create(); }
                    21 => if !m.waiting.iter().any(|w| w.1 == CHECKPOINT_BYTES) { m.request(CHECKPOINT_BYTES) },
                    22 => if n % 8 == 0 { m.reopen(); },
                    _ => if let Some(&(t, _)) = m.waiting.get(i % m.waiting.len().max(1)) {
                        m.waiting.retain(|w| w.0 != t);
                        m.credit.cancel(t);
                        m.settle();
                    },
                }
            }
            // The disk is full. Use everything down to the floor, keep the last
            // grants, and let checkpoints use up the reserve under them.
            m.room = 0;
            m.drain();
            m.refused = 0;
            let part = most / (1 + usize::from(hold % 4));
            while m.refused == 0 {
                for _ in 0..=hold % 4 {
                    m.request(part - part % 8);
                }
                m.create();
                if m.headroom() >= m.credit.floor() + limit {
                    m.drain();
                    continue;
                }
                let held = std::mem::take(&mut m.granted);
                loop {
                    m.request(CHECKPOINT_BYTES);
                    m.create();
                    if m.granted.is_empty() {
                        break;
                    }
                    m.place(0, 1);
                    m.cut();
                    m.write();
                }
                m.granted = held;
                while !m.granted.is_empty() {
                    m.place(0, if hold & 64 == 0 { u64::MAX } else { u64::from(hold) << 5 });
                    m.cut();
                    m.write();
                }
                break;
            }
            m.drain();
            prop_assert_eq!((m.waiting.len(), m.credit.outstanding()), (0, 0));
        }
    }

    /// Question 6: a spare could not be created, but there was plenty of
    /// headroom. Then the disk gets room. A request that comes after that
    /// must not be refused without an attempt.
    #[test]
    fn s4_a_request_is_not_refused_without_an_attempt() {
        for (kib, limit, room) in [(1024, 1 << 20, 2), (64 << 10, 16 << 20, 1)] {
            let big = limit / 10 * 6;
            let mut m = S4Model::new(s4_geometry(kib), limit as u64, room);
            let floor = m.credit.floor();
            while m.failed == 0 || m.headroom() >= floor + limit as u64 / 5 {
                m.request(30_000);
                m.place(0, 1);
                m.cut();
                m.write();
                m.create();
            }
            m.drain();
            assert!(m.headroom() >= floor && m.refused == 0 && m.failed == 1);
            m.room = 100; // somebody frees the disk
            m.request(big);
            m.request(big); // waits for the buffer, not for the disk
            assert_eq!((m.granted.len(), m.waiting.len()), (1, 1));
            m.drain();
            assert_eq!(
                m.refused,
                0,
                "{kib} KiB: refused; attempts since it came: {}",
                100 - m.room + m.failed as u64 - 1
            );
        }
    }

    /// Question 8: after ordinary requests are refused, two checkpoints and
    /// 25 openings must fit, also in a log that never got a second segment
    /// (one opening fewer there with the smallest segments).
    #[test]
    fn s4_the_reserve_exists_in_a_new_log() {
        for kib in [1024, 164, 160, 132, 128] {
            for room in 0..8 {
                let mut m = S4Model::new(s4_geometry(kib), MIN_LIMIT, room);
                assert!(m.reopen(), "the creation's open record");
                while m.refused == 0 {
                    m.request(5000);
                    m.drain();
                }
                for _ in 0..2 {
                    m.request(CHECKPOINT_BYTES);
                    m.drain();
                }
                assert_eq!(m.refused, 1, "{kib} KiB, room {room}: no checkpoint");
                let opened = (0..25).take_while(|_| m.reopen()).count();
                // The smallest first segment is itself below limit and reserve.
                let want = if (kib, room) == (128, 0) { 24 } else { 25 };
                assert_eq!(opened, want, "{kib} KiB, room {room}: openings");
            }
        }
    }

    /// Checks reserve adequacy across extreme segment sizes (128 KiB to 1 GiB)
    /// and buffer limits (from 64 KiB, including unaligned limits and large
    /// buffer / small segment and vice versa), in both orders of checkpoints
    /// and 25 one-block openings, plus every ticket cancellation lifecycle.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn s4_extremes_and_cancellation_accounting() {
        for seg_size in [128 << 10, 256 << 10, 3 << 20, 64 << 20, 1 << 30] {
            let geom = Geometry::new(seg_size).unwrap();
            let data_len = geom.data_len();
            let usable_len = usable(geom);
            for limit in [MIN_LIMIT, MIN_LIMIT + 7, 1 << 20, 16 << 20] {
                let mut c = Credit::new(geom, limit);
                // Place `cut_end` at the worst valid point where `headroom`
                // equals `floor = limit + RESERVE` (or the nearest block
                // boundary at or above `floor`).
                let floor = limit + RESERVE;
                let spares = floor.div_ceil(usable_len);
                let ready = 1 + spares;
                // `headroom(start(1), ready) = ready * usable_len >= floor`.
                // Advance `cut_end` in 4 KiB blocks until one more block
                // would drop `headroom` below `floor`, or use exact block
                // offset so `headroom` is in `floor .. floor + 4096`.
                let max_h = ready * usable_len;
                let excess_blocks = (max_h - floor) / 4096;
                let full_segs = excess_blocks / (usable_len / 4096);
                let rem_blocks = excess_blocks % (usable_len / 4096);
                let cur_seg = 1 + full_segs;
                let cut_end = Lsn::new(cur_seg * data_len + rem_blocks * 4096);
                let h0 = headroom(geom, cut_end, ready);
                assert!(h0 >= floor && h0 < floor + 4096);

                // Grant the largest possible ordinary batch (`charge <= limit`),
                // landing 16 bytes before a block boundary so padding takes the
                // worst-case 4,112 bytes (`MAX_PADDING`) when aligned.
                let max_req = usize::try_from(limit).unwrap() - MAX_PADDING;
                let req_bytes = max_req / 8 * 8;
                let t = c.request(req_bytes, 0).unwrap();
                settle(
                    &mut c,
                    Space {
                        headroom: h0,
                        undurable: 0,
                        pinned: false,
                    },
                );
                let Poll::Ready(Ok(granted)) = poll(&mut c, t) else {
                    panic!("ordinary request at floor must be granted");
                };

                // Simulate worst-case LSN consumption for `req_bytes` + batch cut.
                let advance_blocks = |mut at: Lsn, bytes: usize| -> Lsn {
                    let (_, off) = geom.locate(at);
                    let left = geom.segment_size() - off;
                    if bytes > left {
                        // Crosses segment boundary (at most in chunks <= MAX_RECORD).
                        let mut rem = bytes;
                        while rem > 0 {
                            let step = rem.min(MAX_RECORD);
                            let (_, o) = geom.locate(at);
                            let l = geom.segment_size() - o;
                            if step > l {
                                at = geom.normalize(Lsn::new(at.get() + l as u64));
                            }
                            at = geom.normalize(Lsn::new(at.get() + step as u64));
                            rem -= step;
                        }
                    } else {
                        at = geom.normalize(Lsn::new(at.get() + bytes as u64));
                    }
                    let (_, o) = geom.locate(at);
                    let pad = match o.next_multiple_of(4096) - o {
                        0 => 0,
                        n if n < RECORD_HEADER => n + 4096,
                        n => n,
                    };
                    geom.normalize(Lsn::new(at.get() + pad as u64))
                };

                let after_ordinary = advance_blocks(cut_end, req_bytes);
                c.release(granted);
                c.creation_failed();

                // Next ordinary request must now be refused with DiskFull.
                let h1 = headroom(geom, after_ordinary, ready);
                let refused = c.request(0, 0).unwrap();
                c.creation_failed();
                settle(
                    &mut c,
                    Space {
                        headroom: h1,
                        undurable: 0,
                        pinned: false,
                    },
                );
                assert_eq!(poll(&mut c, refused), FULL);

                // Both orders must fit in existing `<= ready` segments:
                // Order 1: 2 checkpoints, then 25 one-block openings.
                // Order 2: 25 one-block openings, then 2 checkpoints.
                for checkpoints_first in [true, false] {
                    let mut c_ord = Credit::new(geom, limit);
                    c_ord.creation_failed();
                    let mut pos = after_ordinary;
                    let run_openings = |pos: &mut Lsn| {
                        for _ in 0..25 {
                            let (seg, _) = geom.locate(*pos);
                            assert!(seg <= ready, "opening spilled past ready segments");
                            *pos = advance_blocks(*pos, 32);
                        }
                    };
                    let run_checkpoints = |c_ord: &mut Credit, pos: &mut Lsn| {
                        for _ in 0..2 {
                            let h = headroom(geom, *pos, ready);
                            let cp = c_ord.request_checkpoint();
                            c_ord.creation_failed();
                            settle(
                                c_ord,
                                Space {
                                    headroom: h,
                                    undurable: 0,
                                    pinned: false,
                                },
                            );
                            let Poll::Ready(Ok(ch)) = poll(c_ord, cp) else {
                                panic!(
                                    "checkpoint refused at seg_size={seg_size}, limit={limit}, first={checkpoints_first}, h={h}"
                                );
                            };
                            *pos = advance_blocks(*pos, CHECKPOINT_BYTES);
                            let (seg, off) = geom.locate(*pos);
                            // If normalized to `ready + 1` at exact end of `ready`, no write touched `ready + 1`;
                            // verify the checkpoint's last written byte was in `<= ready`.
                            assert!(
                                seg < ready || (seg == ready && off <= geom.segment_size()),
                                "checkpoint spilled past ready segments"
                            );
                            c_ord.release(ch);
                        }
                    };
                    if checkpoints_first {
                        run_checkpoints(&mut c_ord, &mut pos);
                        run_openings(&mut pos);
                    } else {
                        run_openings(&mut pos);
                        run_checkpoints(&mut c_ord, &mut pos);
                    }
                }
            }
        }

        // Ticket lifecycle & cancellation accounting: no leak, no double return.
        let mut c = credit();
        let oom = OutOfBudget {
            budget: "wal",
            requested: 1,
            limit: 0,
            used: 0,
        };
        // 1. Granted but unfetched (ordinary + checkpoint), then cancelled twice.
        let t_grant = c.request(1000, 0).unwrap();
        let cp_grant = c.request_checkpoint();
        settle(&mut c, PLENTY);
        assert_eq!(c.outstanding(), charge(1000) + charge(CHECKPOINT_BYTES));
        c.cancel(t_grant);
        c.cancel(t_grant); // idempotent second cancel
        c.cancel(cp_grant);
        c.cancel(cp_grant);
        assert_eq!(c.outstanding(), 0);

        // 2. OOM-refused but unfetched, then cancelled.
        let t_oom = c.request(500, 0).unwrap();
        let cp_oom = c.request_checkpoint();
        c.settle(PLENTY, &mut |_| Err(oom.clone()));
        assert_eq!(c.outstanding(), 0);
        c.cancel(t_oom);
        c.cancel(cp_oom);

        // 3. `refuse_all` while waiting, unfetched, then cancelled.
        let t_ref = c.request(500, 0).unwrap();
        let cp_ref = c.request_checkpoint();
        c.refuse_all(&WalError::Closed);
        c.cancel(t_ref);
        c.cancel(cp_ref);

        // 4. Granted, fetched via `poll`, then `cancel` (no-op) + `release`.
        let t_ok = c.request(200, 0).unwrap();
        settle(&mut c, PLENTY);
        let Poll::Ready(Ok(ch)) = poll(&mut c, t_ok) else {
            panic!("must grant");
        };
        c.cancel(t_ok); // must NOT release after poll already fetched it
        assert_eq!(c.outstanding(), ch);
        c.release(ch);
        assert_eq!((c.outstanding(), c.decided.len(), c.queue.len()), (0, 0, 0));
        assert!(c.checkpoint.is_none());
    }

    /// A periodic checkpoint whose redo position still lies in segment 1 is
    /// granted together with the last ordinary request. It frees nothing, and
    /// afterwards two more checkpoints and 25 openings must fit.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn s4_an_overlapping_checkpoint_leaves_the_reserve_usable() {
        let geom = Geometry::new(224 << 10).unwrap();
        let log_id = crate::segment::LogId {
            geometry: geom,
            ..LOG
        };
        let mut c = Credit::new(geom, MIN_LIMIT);
        let mut buf = LogBuffer::new(&log_id, geom.segment_start(1).unwrap(), 0, &[]);
        let ready = 2u64;
        // Advance in segment 1 until exactly limit and reserve are left.
        let h_start = headroom(geom, buf.cut_end(), ready);
        let drop_by = usize::try_from(h_start - (MIN_LIMIT + RESERVE)).unwrap();
        let hdr = RecordHeader {
            rm: 1,
            ..RecordHeader::OPEN
        };
        let mut g0 = Group::new(drop_by);
        let mut rem = drop_by;
        while rem > 0 {
            let step = rem.min(MAX_RECORD);
            g0.append(&hdr, &vec![0u8; step - RECORD_HEADER]).unwrap();
            rem -= step;
        }
        buf.place(g0);
        let mut b0 = buf.cut().unwrap();
        while b0.next_piece().is_some() {}
        buf.complete(b0);
        assert_eq!(geom.locate(buf.position()).0, 1);
        assert_eq!(headroom(geom, buf.cut_end(), ready), MIN_LIMIT + RESERVE);

        // Periodic checkpoint captures `R` in Segment 1, while ordinary request
        // of 61,424 bytes (`charge == MIN_LIMIT`) is granted at `H == floor`.
        let r_periodic = buf.position();
        assert_eq!(geom.locate(r_periodic).0, 1);
        let h_floor = headroom(geom, buf.cut_end(), ready);
        let t_ord = c.request(61_424, 0).unwrap();
        settle(
            &mut c,
            Space {
                headroom: h_floor,
                undurable: 0,
                pinned: false,
            },
        );
        let Poll::Ready(Ok(ch_ord)) = poll(&mut c, t_ord) else {
            panic!("ordinary request fits");
        };

        // Before `t_ord` places its group, the periodic checkpoint requests
        // credit and is granted alongside `ch_ord` (`credit.rs:184`).
        let t_periodic = c.request_checkpoint();
        settle(
            &mut c,
            Space {
                headroom: h_floor,
                undurable: 0,
                pinned: false,
            },
        );
        let Poll::Ready(Ok(ch_periodic)) = poll(&mut c, t_periodic) else {
            panic!("periodic checkpoint granted alongside ordinary grant");
        };

        // The ordinary group leaves 32,760 bytes of segment 1, which the
        // next record does not fit in: the longest possible filler. It
        // flushes, then the periodic checkpoint does.
        let left = geom.segment_size() - geom.locate(buf.position()).1;
        let first = left - MAX_RECORD + 8;
        let mut g_ord = Group::new(61_424);
        g_ord
            .append(&hdr, &vec![2u8; first - RECORD_HEADER])
            .unwrap();
        g_ord
            .append(&hdr, &vec![2u8; MAX_RECORD - RECORD_HEADER])
            .unwrap();
        g_ord
            .append(
                &hdr,
                &vec![2u8; 61_424 - first - MAX_RECORD - RECORD_HEADER],
            )
            .unwrap();
        buf.place(g_ord);
        c.release(ch_ord);
        let mut b_ord = buf.cut().unwrap();
        while b_ord.next_piece().is_some() {}
        buf.complete(b_ord);

        buf.place(Group::checkpoint(&[7u8; MAX_CHECKPOINT]).unwrap());
        c.release(ch_periodic);
        let mut b_cp0 = buf.cut().unwrap();
        while b_cp0.next_piece().is_some() {}
        buf.complete(b_cp0);
        assert_eq!(geom.locate(buf.cut_end()).0, 2);

        // Disk is full: the first subsequent ordinary request is now refused.
        c.creation_failed();
        let h_refused = headroom(geom, buf.cut_end(), ready);
        let t_ref = c.request(100, 0).unwrap();
        c.creation_failed();
        settle(
            &mut c,
            Space {
                headroom: h_refused,
                undurable: 0,
                pinned: false,
            },
        );
        assert_eq!(poll(&mut c, t_ref), FULL);
        assert!(c.space_short(buf.cut_end(), buf.cut_end(), 1, ready));

        // 25 one-block openings occur, followed by the 2 checkpoints needed to
        // advance both manifest copies from Segment 1 (`r_periodic`) to Segment 2.
        for _ in 0..25 {
            let mut g_open = Group::new(32);
            g_open.append(&hdr, &[9u8; 8]).unwrap();
            buf.place(g_open);
            let mut b = buf.cut().unwrap();
            while b.next_piece().is_some() {}
            buf.complete(b);
        }
        for round in 1..=2 {
            let h = headroom(geom, buf.cut_end(), ready);
            let cp = c.request_checkpoint();
            c.creation_failed();
            settle(
                &mut c,
                Space {
                    headroom: h,
                    undurable: 0,
                    pinned: false,
                },
            );
            let res = poll(&mut c, cp);
            assert!(
                matches!(res, Poll::Ready(Ok(_))),
                "space-recovery checkpoint {round} refused after 25 openings: {res:?} (headroom {h})"
            );
            let Poll::Ready(Ok(ch)) = res else {
                unreachable!()
            };
            buf.place(Group::checkpoint(&[8u8; MAX_CHECKPOINT]).unwrap());
            c.release(ch);
            let mut b = buf.cut().unwrap();
            while b.next_piece().is_some() {}
            buf.complete(b);
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2000))]

        /// A shadow of the rule for a full disk: a refusal needs a failed
        /// attempt since the request, and when both sides have done their
        /// work nobody waits.
        #[test]
        fn s4_refusals_follow_attempts(
            steps in proptest::collection::vec((0u8..9, 0usize..61_425), 1..120),
        ) {
            let mut c = credit();
            let start = SMALL.segment_start(1).unwrap().get();
            let (mut at, mut ready, mut room) = (start, 1u64, 2u64);
            let mut attempts = 0u32; // failed ones
            let mut open: Vec<(Ticket, u32, bool)> = Vec::new();
            let mut held: Vec<u64> = Vec::new();
            let tail = std::iter::repeat_n([(6u8, 0usize), (4, 0)], 200).flatten();
            for (what, n) in steps.into_iter().chain(tail) {
                match what {
                    0..=2 => open.push((c.request(n, 0).unwrap(), attempts, false)),
                    3 if !open.iter().any(|o| o.2) =>
                        open.push((c.request_checkpoint(), attempts, true)),
                    // A group is placed, at its worst.
                    4 | 5 => if let Some(charge) = held.pop() {
                        at = SMALL.normalize(Lsn::new(at + charge / 8 * 8)).get();
                        c.release(charge);
                    },
                    6 => if c.wants_segment(Lsn::new(at), ready) {
                        if room > 0 { room -= 1; ready += 1; }
                        else { attempts += 1; c.creation_failed(); }
                    },
                    7 => room = (n % 3) as u64,
                    8 if !open.is_empty() => {
                        let (t, ..) = open.swap_remove(n % open.len());
                        c.cancel(t);
                    }
                    _ => {}
                }
                let h = headroom(SMALL, Lsn::new(at), ready);
                settle(&mut c, Space { headroom: h, undurable: 0, pinned: false });
                let mut still = Vec::new();
                for (t, since, cp) in open {
                    match poll(&mut c, t) {
                        Poll::Pending => still.push((t, since, cp)),
                        Poll::Ready(Ok(charge)) => held.push(charge),
                        Poll::Ready(Err(_)) => prop_assert!(attempts > since, "refused without an attempt"),
                    }
                }
                open = still;
                prop_assert!(h >= c.outstanding());
            }
            prop_assert!(open.is_empty(), "waits for ever: {open:?}");
        }

        /// The last ordinary grant at exactly the floor, a checkpoint granted
        /// beside it, then 25 openings and two checkpoints in any order, with
        /// the real buffer and the smallest segments that allow it.
        #[test]
        fn s4_the_reserve_in_any_order(
            blocks in 32u32..80,
            sizes in proptest::collection::vec(0usize..=32_744, 8),
            order in any::<[u8; 27]>(),
            skew in 0u64..8,
        ) {
            let g = Geometry::new(blocks * 4096).unwrap();
            let log = crate::segment::LogId { geometry: g, ..LOG };
            let floor = MIN_LIMIT + RESERVE;
            let ready = 1 + floor.div_ceil(usable(g));
            let start = g.segment_start(1).unwrap();
            // The last block boundary with enough headroom, or a few before.
            let mut at = start;
            let mut p = start;
            while g.locate(p).0 <= ready {
                if headroom(g, p, ready) >= floor { at = p; }
                p = g.normalize(Lsn::new(p.get() + 4096));
            }
            let at = Lsn::new(at.get().saturating_sub(skew * 4096).max(start.get()));
            let mut buf = LogBuffer::new(&log, at, 0, &[]);
            let mut c = Credit::new(g, MIN_LIMIT);
            let write = |buf: &mut LogBuffer| {
                let mut b = buf.cut().unwrap();
                while let Some(p) = b.next_piece() {
                    assert!(p.segment <= ready, "segment {} is missing", p.segment);
                }
                buf.complete(b);
            };
            let grant = |c: &mut Credit, buf: &LogBuffer, t: Ticket| {
                let space = Space { headroom: headroom(g, buf.cut_end(), ready), undurable: buf.undurable(), pinned: false };
                settle(c, space);
                match poll(c, t) {
                    Poll::Ready(Ok(n)) => n,
                    other => panic!("not granted: {other:?}, {space:?}"),
                }
            };
            let header = RecordHeader { rm: 1, ..RecordHeader::OPEN };
            let t = c.request(61_424, 0).unwrap();
            let ordinary = grant(&mut c, &buf, t);
            let t = c.request_checkpoint();
            let beside = grant(&mut c, &buf, t);
            let mut group = Group::new(61_424);
            let mut left = 61_424;
            for s in sizes.iter().chain(std::iter::repeat(&32_744)) {
                if left < RECORD_HEADER { break; }
                let body = (*s).min(left - RECORD_HEADER) / 8 * 8;
                group.append(&header, &vec![1; body]).unwrap();
                left -= RECORD_HEADER + body;
            }
            buf.place(group);
            c.release(ordinary);
            write(&mut buf);
            buf.place(Group::checkpoint(&[1; MAX_CHECKPOINT]).unwrap());
            c.release(beside);
            write(&mut buf);
            let mut order: Vec<(u8, usize)> = order.into_iter().zip(0..).collect();
            order.sort_unstable();
            for (_, i) in order {
                if i < 2 {
                    let t = c.request_checkpoint();
                    let n = grant(&mut c, &buf, t);
                    buf.place(Group::checkpoint(&[1; MAX_CHECKPOINT]).unwrap());
                    c.release(n);
                } else {
                    let mut open = Group::new(32);
                    open.append(&header, &[0; 8]).unwrap();
                    buf.place(open);
                }
                write(&mut buf);
            }
        }
    }

    /// P1-A17: in a log that never got a second segment, the openings may
    /// leave too little for the two checkpoints, if the segments are smaller
    /// than 168 KiB. They would free nothing.
    #[test]
    fn s4_a_new_log_with_openings_first() {
        let mut bad = Vec::new();
        for room in 0..6 {
            for kib in (128..=240).step_by(4) {
                let mut m = S4Model::new(s4_geometry(kib), MIN_LIMIT, room);
                assert!(m.reopen());
                while m.refused == 0 {
                    m.request(5000);
                    m.drain();
                }
                let want = if (kib, room) == (128, 0) { 24 } else { 25 };
                let opened = (0..want).take_while(|_| m.reopen()).count();
                m.refused = 0;
                for _ in 0..2 {
                    m.request(CHECKPOINT_BYTES);
                    m.drain();
                }
                let nothing_to_free = room == 0 && kib < 168;
                assert!(
                    !m.credit
                        .space_short(m.buffer.cut_end(), m.buffer.cut_end(), 1, m.ready)
                        || !nothing_to_free
                );
                if opened < want || (m.refused > 0) != nothing_to_free {
                    bad.push((kib, room, opened, m.refused));
                }
            }
        }
        assert!(
            bad.is_empty(),
            "(KiB, room, openings, checkpoints refused): {bad:?}"
        );
    }

    /// Openings come before the checkpoints that free space (P1-A17), in a
    /// log that never got a second segment.
    #[test]
    fn s4_openings_before_the_checkpoints_in_a_new_log() {
        let mut bad = Vec::new();
        for kib in (128..=256).step_by(4) {
            let most = |checkpoints: usize| {
                (0..=25).rev().find(|&openings| {
                    let mut m = S4Model::new(s4_geometry(kib), MIN_LIMIT, 0);
                    assert!(m.reopen());
                    while m.refused == 0 {
                        m.request(5000);
                        m.drain();
                    }
                    for _ in 0..openings {
                        if !m.reopen() {
                            return false;
                        }
                    }
                    m.refused = 0;
                    for _ in 0..checkpoints {
                        m.request(CHECKPOINT_BYTES);
                        m.drain();
                    }
                    m.refused == 0
                })
            };
            let n = most(2);
            let want = (15 + (kib as usize - 128) / 4).min(25);
            if n != Some(want) {
                bad.push((kib, n));
            }
        }
        assert!(
            bad.is_empty(),
            "(KiB, openings before 2 checkpoints): {bad:?}"
        );
    }

    /// Writes a checkpoint or an open record as a batch, if all its
    /// segments exist.
    fn s4_batch(buf: &mut LogBuffer, checkpoint: bool, ready: u64) {
        let group = if checkpoint {
            Group::checkpoint(&[1; MAX_CHECKPOINT]).unwrap()
        } else {
            let mut g = Group::new(32);
            let header = RecordHeader {
                rm: 1,
                ..RecordHeader::OPEN
            };
            g.append(&header, &[0; 8]).unwrap();
            g
        };
        buf.place(group);
        let mut b = buf.cut().unwrap();
        while let Some(p) = b.next_piece() {
            assert!(p.segment <= ready, "segment {} is missing", p.segment);
        }
        buf.complete(b);
    }

    /// The numbers of P1-A17 with the real buffer: from exactly the reserve,
    /// `beside` checkpoints that free nothing, crash rounds, openings, then
    /// the two checkpoints.
    fn s4_covers(kib: u32, beside: usize, rounds: usize, openings: usize) -> bool {
        let g = s4_geometry(kib);
        let log = crate::segment::LogId { geometry: g, ..LOG };
        // The last position with exactly the reserve, if there is one.
        let ready = 1 + RESERVE.div_ceil(usable(g));
        let mut at = g.segment_start(1).unwrap();
        while headroom(g, at, ready) > RESERVE {
            at = g.normalize(Lsn::new(at.get() + 4096));
        }
        assert_eq!(headroom(g, at, ready), RESERVE);
        let mut buf = LogBuffer::new(&log, at, 0, &[]);
        let checkpoint = |buf: &mut LogBuffer| {
            let mut c = Credit::new(g, MIN_LIMIT);
            let t = c.request_checkpoint();
            c.creation_failed();
            let space = Space {
                headroom: headroom(g, buf.cut_end(), ready),
                undurable: 0,
                pinned: false,
            };
            settle(&mut c, space);
            let ok = matches!(poll(&mut c, t), Poll::Ready(Ok(_)));
            if ok {
                s4_batch(buf, true, ready);
            }
            ok
        };
        (0..beside).all(|_| checkpoint(&mut buf))
            && (0..rounds).all(|_| {
                s4_batch(&mut buf, false, ready);
                checkpoint(&mut buf)
            })
            && {
                (0..openings).for_each(|_| s4_batch(&mut buf, false, ready));
                (0..2).all(|_| checkpoint(&mut buf))
            }
    }

    #[test]
    fn s4_the_reserve_in_rounds() {
        for kib in [128, 132, 160, 224, 1024, 64 << 10] {
            // After the last crash the log is opened once more.
            assert!(s4_covers(kib, 0, 7, 1), "{kib}: 7 rounds");
            assert!(s4_covers(kib, 0, 0, 29), "{kib}: 29 openings");
            // In one segment that is all. With several, openings can also use
            // the 32 KiB at each end that the headroom leaves out.
            if usable(s4_geometry(kib)) >= RESERVE {
                assert!(!s4_covers(kib, 0, 8, 1) && !s4_covers(kib, 0, 0, 30));
            }
            // With a checkpoint beside the last ordinary request.
            assert!(s4_covers(kib, 1, 6, 1) && s4_covers(kib, 1, 0, 26), "{kib}");
        }
    }

    /// The reserve with limits up to the largest. The ordinary group is only
    /// computed, with records that waste as much as possible.
    #[test]
    fn s4_the_reserve_with_large_limits() {
        for kib in [128, 132, 224, 1024, 64 << 10, 1 << 20] {
            for limit in [64 << 20, (256 << 20) + 5, MAX_LIMIT] {
                for len in [MAX_RECORD as u64, MAX_RECORD as u64 - 8, 24_576, 16_392] {
                    let g = s4_geometry(kib);
                    let mut c = Credit::new(g, limit);
                    let start = g.segment_start(1).unwrap();
                    let ready = 1 + c.floor().div_ceil(usable(g));
                    assert!(!c.wants_segment(start, ready) && c.wants_segment(start, ready - 1));
                    let mut at = start;
                    loop {
                        let next = g.normalize(Lsn::new(at.get() + 4096));
                        if headroom(g, next, ready) < c.floor() {
                            break;
                        }
                        at = next;
                    }
                    let most = usize::try_from(limit).unwrap() - MAX_PADDING;
                    let t = c.request(most, 0).unwrap();
                    let space = Space {
                        headroom: headroom(g, at, ready),
                        undurable: 0,
                        pinned: false,
                    };
                    settle(&mut c, space);
                    assert_eq!(poll(&mut c, t), Poll::Ready(Ok(limit)));
                    let mut left = most as u64 / 8 * 8;
                    while left >= 24 {
                        let n = if left < len + 24 && left > MAX_RECORD as u64 {
                            left / 16 * 8
                        } else {
                            left.min(len)
                        };
                        let room = g.data_len() - at.get() % g.data_len();
                        let skip = if n > room { room } else { 0 };
                        at = g.normalize(Lsn::new(at.get() + skip + n));
                        left -= n;
                    }
                    let used = at.get() % g.data_len() % 4096;
                    if used > 0 {
                        let pad = 4096 - used;
                        let pad = if pad < 24 { pad + 4096 } else { pad };
                        at = g.normalize(Lsn::new(at.get() + pad));
                    }
                    let h = headroom(g, at, ready);
                    assert!(h >= RESERVE, "{kib} KiB, limit {limit}, records {len}: {h}");
                }
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(400))]

        /// Any limit and size, a disk with any room: once ordinary requests
        /// are refused, 25 openings and then two checkpoints fit, except in
        /// a log below 168 KiB that has only its first segment.
        #[test]
        fn s4_the_one_exception(
            blocks in 32u32..300,
            limit in prop_oneof![MIN_LIMIT..(400 << 10), Just(4u64 << 20), Just(MAX_LIMIT)],
            room in 0u64..9,
            // The sizes are requested again and again until the log is full, so
            // one of them has to write something.
            sizes in proptest::collection::vec(0usize..61_425, 1..6).prop_filter(
                "only requests too small for a record",
                |s| s.iter().any(|&n| n >= RECORD_HEADER && n != CHECKPOINT_BYTES),
            ),
            before in 0usize..26,
        ) {
            let mut m = S4Model::new(Geometry::new(blocks * 4096).unwrap(), limit, room);
            prop_assert!(m.reopen());
            for n in sizes.iter().cycle() {
                if m.refused > 0 { break; }
                if *n != CHECKPOINT_BYTES { m.request(*n); m.drain(); }
            }
            let only_first = m.ready == 1 && blocks < 42;
            if only_first && before > usize::try_from(blocks).unwrap() - 17 { return Ok(()); }
            m.refused = 0;
            for _ in 0..before { prop_assert!(m.reopen()); }
            for _ in 0..2 { m.request(CHECKPOINT_BYTES); m.drain(); }
            prop_assert_eq!(m.refused, 0);
            if !only_first { for _ in before..25 { prop_assert!(m.reopen()); } }
        }
    }
}
