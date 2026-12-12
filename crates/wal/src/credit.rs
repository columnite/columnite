// SPDX-License-Identifier: AGPL-3.0-only

//! Space for records: in the log buffer and in the segments (P1-A17, Space).
//!
//! An operation asks for credit before it changes anything, so that it can
//! never fail for lack of log space halfway. No I/O happens here: the writer
//! tells [`Credit::settle`] what is free, and wakes whoever it decided on.

use std::collections::{BTreeMap, VecDeque};
use std::task::{Poll, Waker};

use columnite_base::id::Lsn;
use columnite_base::memory::OutOfBudget;

use crate::buffer::MAX_PADDING;
use crate::error::WalError;
use crate::record::{MAX_CHECKPOINT, MAX_RECORD, RECORD_HEADER};
use crate::segment::Geometry;

/// Log space that only checkpoint records and openings may use.
pub(crate) const RESERVE: u64 = 128 << 10;
/// Smallest limit of the log buffer.
pub(crate) const MIN_LIMIT: u64 = 64 << 10;
/// Records of a checkpoint.
pub(crate) const CHECKPOINT_BYTES: usize = RECORD_HEADER + MAX_CHECKPOINT;

/// What a request for `bytes` of records is charged: the batch that takes
/// its group may add padding.
const fn charge(bytes: usize) -> u64 {
    bytes as u64 + MAX_PADDING as u64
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
}

/// Names a request until [`Credit::poll`] returns its outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Ticket(u64);

#[derive(Debug)]
struct Waiting {
    ticket: Ticket,
    charge: u64,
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
    queue: VecDeque<Waiting>,
    checkpoint: Option<Waiting>,
    /// Outcomes not yet fetched; a grant's charge is outstanding already.
    decided: BTreeMap<Ticket, Result<u64, WalError>>,
    next: u64,
    /// The last attempt to create a segment found the disk full.
    full: bool,
}

impl Credit {
    /// # Arguments
    /// * `limit` - limit of the log buffer in bytes.
    ///
    /// # Panics
    /// If `limit` is below [`MIN_LIMIT`].
    pub(crate) fn new(geometry: Geometry, limit: u64) -> Self {
        assert!(limit >= MIN_LIMIT, "the WAL buffer is too small");
        Self {
            geometry,
            limit,
            outstanding: 0,
            queue: VecDeque::new(),
            checkpoint: None,
            decided: BTreeMap::new(),
            next: 0,
            full: false,
        }
    }

    /// Headroom that ordinary requests must leave untouched.
    const fn floor(&self) -> u64 {
        self.limit + RESERVE
    }

    /// Queues a request for `bytes` of records.
    ///
    /// # Arguments
    /// * `headroom` - the space now: a request that finds too little on a
    ///   full disk causes one new attempt to create a segment.
    ///
    /// # Errors
    /// [`WalError::TooLarge`] if it could never be granted.
    pub(crate) fn request(&mut self, bytes: usize, headroom: u64) -> Result<Ticket, WalError> {
        if charge(bytes) > self.limit {
            return Err(WalError::TooLarge {
                bytes,
                limit: usize::try_from(self.limit).unwrap_or(usize::MAX) - MAX_PADDING,
            });
        }
        if headroom < self.floor() {
            self.full = false;
        }
        let waiting = self.waiting(bytes);
        let ticket = waiting.ticket;
        self.queue.push_back(waiting);
        Ok(ticket)
    }

    /// Requests space for a checkpoint record, outside the queue.
    ///
    /// # Panics
    /// If another one waits: checkpoints run one at a time.
    pub(crate) fn request_checkpoint(&mut self, headroom: u64) -> Ticket {
        assert!(self.checkpoint.is_none(), "two checkpoints at a time");
        if headroom < self.outstanding + charge(CHECKPOINT_BYTES) {
            self.full = false;
        }
        let waiting = self.waiting(CHECKPOINT_BYTES);
        let ticket = waiting.ticket;
        self.checkpoint = Some(waiting);
        ticket
    }

    fn waiting(&mut self, bytes: usize) -> Waiting {
        self.next += 1;
        Waiting {
            ticket: Ticket(self.next),
            charge: charge(bytes),
            waker: None,
        }
    }

    /// Grants or refuses what can be decided now. To be called after every
    /// request, release, completed batch, new or removed segment and failed
    /// creation.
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
            let fits = space.headroom >= self.outstanding + c.charge;
            // Charges that are placed may still make room for it; a disk
            // that stays full will not.
            let hopeless = self.full && space.headroom < c.charge;
            if (fits || hopeless)
                && let Some(c) = self.checkpoint.take()
            {
                let outcome = if fits {
                    self.grant(c.charge, space, reserve)
                } else {
                    Err(WalError::DiskFull)
                };
                self.decide(c, outcome, &mut wake);
            }
        }
        let enough_log = space.headroom >= self.floor();
        while let Some(head) = self.queue.front() {
            let fits = enough_log && head.charge + self.outstanding + space.undurable <= self.limit;
            if !fits && (enough_log || !self.full) {
                break;
            }
            let Some(head) = self.queue.pop_front() else {
                break;
            };
            let outcome = if fits {
                self.grant(head.charge, space, reserve)
            } else {
                Err(WalError::DiskFull)
            };
            self.decide(head, outcome, &mut wake);
        }
        wake
    }

    fn grant(
        &mut self,
        charge: u64,
        space: Space,
        reserve: &mut dyn FnMut(u64) -> Result<(), OutOfBudget>,
    ) -> Result<u64, WalError> {
        let outstanding = self.outstanding + charge;
        reserve(space.undurable + 2 * outstanding).map_err(WalError::OutOfMemory)?;
        self.outstanding = outstanding;
        Ok(charge)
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
        let waiting = self.queue.iter_mut().chain(&mut self.checkpoint);
        let Some(w) = waiting.into_iter().find(|w| w.ticket == ticket) else {
            panic!("the outcome of {ticket:?} was fetched before");
        };
        w.waker = Some(waker.clone());
        Poll::Pending
    }

    /// Withdraws a request whose outcome was not fetched. The space it was
    /// granted is returned.
    pub(crate) fn cancel(&mut self, ticket: Ticket) {
        if let Some(outcome) = self.decided.remove(&ticket) {
            if let Ok(charge) = outcome {
                self.release(charge);
            }
            return;
        }
        self.queue.retain(|w| w.ticket != ticket);
        self.checkpoint.take_if(|w| w.ticket == ticket);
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
            .chain(self.checkpoint.take())
        {
            self.decide(w, Err(error.clone()), &mut wake);
        }
        wake
    }

    /// Charges granted and not yet released.
    pub(crate) const fn outstanding(&self) -> u64 {
        self.outstanding
    }

    /// The disk was full when a segment was to be created.
    pub(crate) const fn creation_failed(&mut self) {
        self.full = true;
    }

    /// Segments were removed: another attempt may succeed.
    pub(crate) const fn space_freed(&mut self) {
        self.full = false;
    }

    /// `true` if another segment should be created now: enough must exist
    /// that the headroom suffices even when the current one is used up.
    pub(crate) fn wants_segment(&self, cut_end: Lsn, ready: u64) -> bool {
        let spares = self.floor().div_ceil(usable(self.geometry));
        !self.full && ready < self.geometry.locate(cut_end).0.saturating_add(spares)
    }

    /// `true` if a checkpoint should be taken to free space: the disk is
    /// full, and there is a segment wholly below the current one.
    pub(crate) fn space_short(&self, cut_end: Lsn, oldest: u64) -> bool {
        self.full && oldest < self.geometry.locate(cut_end).0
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
    };

    const SHORT: Space = Space {
        headroom: MIN_LIMIT + RESERVE - 1,
        undurable: 0,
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
        let a = c.request(half, u64::MAX).unwrap();
        let big = c.request(half, u64::MAX).unwrap();
        let small = c.request(0, u64::MAX).unwrap();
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
        let t = c.request(100, SHORT.headroom).unwrap();
        assert_eq!(settle(&mut c, SHORT), 0);
        assert!(c.wants_segment(end, 1) && !c.space_short(end, 1));
        c.creation_failed();
        assert!(!c.wants_segment(end, 1), "no attempt without a reason");
        settle(&mut c, SHORT);
        assert_eq!(poll(&mut c, t), FULL);
        // Enough headroom: nothing is refused and no attempt is caused.
        let t = c.request(100, PLENTY.headroom).unwrap();
        settle(&mut c, PLENTY);
        assert!(matches!(poll(&mut c, t), Poll::Ready(Ok(_))));
        assert!(!c.wants_segment(end, 1));
        let t = c.request(100, SHORT.headroom).unwrap();
        assert!(c.wants_segment(end, 1));
        settle(&mut c, SHORT);
        assert!(poll(&mut c, t).is_pending());
        c.creation_failed();
        // Nothing to free in the first segment, but from the second one on.
        assert!(!c.space_short(end, 1));
        let later = SMALL.segment_start(2).unwrap();
        assert!(c.space_short(later, 1) && !c.space_short(later, 2));
        c.space_freed();
        assert!(c.wants_segment(end, 1) && !c.space_short(later, 1));
    }

    #[test]
    fn a_checkpoint_uses_the_reserve() {
        let mut c = credit();
        let need = charge(CHECKPOINT_BYTES);
        assert_eq!(need, 12_328);
        let space = |headroom| Space {
            headroom,
            undurable: 0,
        };
        let t = c.request(1000, PLENTY.headroom).unwrap();
        settle(&mut c, PLENTY);
        let Poll::Ready(Ok(ordinary)) = poll(&mut c, t) else {
            panic!("there is plenty");
        };
        // Past waiting requests, but not at the cost of what is granted.
        let queued = c.request(100, 0).unwrap();
        let cp = c.request_checkpoint(need);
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
        let cp = c.request_checkpoint(need - 1);
        assert!(c.wants_segment(TestLog::start(), 1));
        settle(&mut c, space(need - 1));
        assert!(poll(&mut c, cp).is_pending());
        c.creation_failed();
        settle(&mut c, space(need - 1));
        assert_eq!(poll(&mut c, cp), FULL);
        assert_eq!(c.outstanding(), 0);
    }

    #[test]
    #[should_panic(expected = "two checkpoints")]
    fn one_checkpoint_at_a_time() {
        let mut c = credit();
        c.request_checkpoint(0);
        c.request_checkpoint(0);
    }

    #[test]
    fn cancelled_requests_return_everything() {
        let mut c = credit();
        let waiting = c.request(100, u64::MAX).unwrap();
        c.cancel(waiting);
        let granted = c.request(100, u64::MAX).unwrap();
        let cp = c.request_checkpoint(u64::MAX);
        settle(&mut c, PLENTY);
        assert_eq!(c.outstanding(), charge(100) + charge(CHECKPOINT_BYTES));
        c.cancel(granted);
        c.cancel(cp);
        assert_eq!(c.outstanding(), 0);
        let cp = c.request_checkpoint(0);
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
        let t = c.request(1, u64::MAX).unwrap();
        settle(&mut c, PLENTY);
        let _ = poll(&mut c, t);
        let _ = poll(&mut c, t);
    }

    #[test]
    fn refusing_all_and_running_out_of_memory() {
        let mut c = credit();
        let a = c.request(1, 0).unwrap();
        let b = c.request_checkpoint(0);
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
        assert_eq!(asked, [7 + 2 * charge(20_000), 7 + 2 * charge(100)]);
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
                buffer: LogBuffer::new(&LOG, TestLog::start(), 0),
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
            let t = self.credit.request(n, self.headroom()).unwrap();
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
            let t = self.credit.request_checkpoint(self.headroom());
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
            assert!(m.credit.space_short(m.buffer.cut_end(), m.oldest));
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
}
