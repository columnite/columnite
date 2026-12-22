// SPDX-License-Identifier: AGPL-3.0-only

//! The log buffer: from records to blocks (P1-A17, Groups and Flusher).
//!
//! No I/O happens here. An operation builds a [`Group`]; [`LogBuffer::place`]
//! gives its records their positions; [`LogBuffer::cut`] takes everything
//! placed as a [`Batch`], which the flusher stamps and writes piece by piece.
//! [`LogBuffer::complete`] ends the batch once it is durable.

use columnite_base::id::Lsn;

use crate::error::WalError;
use crate::record::{
    MAX_CHECKPOINT, RECORD_HEADER, RM_TXN, Record, RecordHeader, RuleError, Seed, TxnFields,
    append_filler, flags, stamp,
};
use crate::segment::{Geometry, LogId, SEGMENT_HEADER};
use crate::{u32_at, u64_at};

/// Batches start and end at multiples of this.
pub(crate) const BLOCK: usize = 4096;
/// Largest piece of a batch that is stamped and written at once.
pub(crate) const PIECE: usize = 1 << 20;
/// Most bytes that cutting a batch adds: the padding to a block boundary
/// when fewer than 24 bytes are left before it.
pub(crate) const MAX_PADDING: usize = BLOCK + RECORD_HEADER - 8;

/// Offset of the flags in a record.
const FLAGS_AT: usize = 18;
/// Offset of `prev` in a record that has transaction fields.
const PREV_AT: usize = RECORD_HEADER + 8;

/// The records of one atomic group, not yet in the log.
#[derive(Debug)]
pub(crate) struct Group {
    bytes: Vec<u8>,
    /// Start of the last record in `bytes`, and the number of records.
    last: usize,
    records: usize,
    limit: usize,
    /// The transaction fields of its last record that has some.
    txn: Option<TxnFields>,
    /// It is a commit, to which nothing can be added.
    commit: bool,
}

impl Group {
    /// An empty group that may hold `limit` bytes of records.
    pub(crate) const fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            last: 0,
            records: 0,
            limit,
            txn: None,
            commit: false,
        }
    }

    /// Like [`Group::new`], with the memory for all `limit` bytes, which the
    /// caller has reserved: appending never reallocates (review 3B).
    pub(crate) fn sized(limit: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(limit),
            ..Self::new(limit)
        }
    }

    /// The group of a checkpoint record.
    ///
    /// # Errors
    /// [`WalError::InvalidRecord`] if the body is longer than
    /// [`MAX_CHECKPOINT`].
    pub(crate) fn checkpoint(body: &[u8]) -> Result<Self, WalError> {
        if body.len() > MAX_CHECKPOINT {
            return Err(WalError::InvalidRecord(RuleError::BadCheckpoint));
        }
        let mut group = Self::new(RECORD_HEADER + MAX_CHECKPOINT);
        group.push(&RecordHeader::CHECKPOINT, body)?;
        // The record ends its group, so nothing may follow it.
        group.limit = group.bytes.len();
        Ok(group)
    }

    /// The group of the open record, with which every opening continues the
    /// log. The nonce makes it differ from those of earlier openings.
    pub(crate) fn open(nonce: u64) -> Self {
        let mut group = Self::new(RECORD_HEADER + 8);
        let pushed = group.push(&RecordHeader::OPEN, &nonce.to_le_bytes());
        debug_assert!(pushed.is_ok(), "the open record follows the format");
        group
    }

    /// Adds a record.
    ///
    /// # Arguments
    /// * `header` - its fields; `group_end` is ignored, because
    ///   [`LogBuffer::place`] sets it on the last record. The first record
    ///   with transaction fields says in `prev` where undo goes on; in later
    ///   ones it is ignored, because each follows the one before, whose
    ///   position only [`LogBuffer::place`] knows.
    ///
    /// # Returns
    /// The record's index in the group.
    ///
    /// # Errors
    /// [`WalError`] for a record that the log's reader would refuse, alone or
    /// in this group: one of another transaction, a compensation beside
    /// another record to undo, a commit that is not alone. The group is
    /// unchanged.
    ///
    /// # Panics
    /// If the group would exceed its limit: space for it was not reserved.
    pub(crate) fn append(&mut self, header: &RecordHeader, body: &[u8]) -> Result<usize, WalError> {
        if header.rm == crate::record::RM_LOG {
            return Err(WalError::ReservedManager);
        }
        let commit = header.rm == RM_TXN;
        if self.commit || commit && self.records > 0 {
            return Err(WalError::InvalidRecord(RuleError::CommitInGroup));
        }
        let mut txn = header.txn;
        if let (Some(this), Some(before)) = (&mut txn, self.txn) {
            if this.txn != before.txn || this.compensation || before.compensation {
                return Err(WalError::InvalidRecord(RuleError::TxnInGroup));
            }
            this.prev = Lsn::ZERO;
        }
        let index = self.push(
            &RecordHeader {
                // A rule of commits; `place` sets it on the others.
                group_end: commit,
                txn,
                ..*header
            },
            body,
        )?;
        self.txn = txn.or(self.txn);
        self.commit = commit;
        Ok(index)
    }

    fn push(&mut self, header: &RecordHeader, body: &[u8]) -> Result<usize, WalError> {
        let at = self.bytes.len();
        header
            .append_to(body, &mut self.bytes)
            .ok_or(WalError::RecordTooLong(body.len()))?;
        let rule = Record::from_decoded(&self.bytes[at..], Lsn::ZERO).check();
        if let Err(rule) = rule {
            self.bytes.truncate(at);
            return Err(WalError::InvalidRecord(rule));
        }
        assert!(
            self.bytes.len() <= self.limit,
            "a WAL group of {} bytes exceeds its credit of {}",
            self.bytes.len(),
            self.limit
        );
        self.last = at;
        self.records += 1;
        Ok(self.records - 1)
    }
}

/// Where the records of a group are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Placement {
    /// The start of each record.
    pub(crate) starts: Vec<Lsn>,
    /// The normal end of each record. The last one is the end of the group.
    pub(crate) ends: Vec<Lsn>,
}

/// Where a checkpoint record ended, for the manifest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CheckpointEnd {
    /// Position after the record.
    pub end: Lsn,
    /// The record's own checksum.
    pub crc: u32,
}

/// Records that have positions but are not yet written.
///
/// The buffer holds the log's data from [`LogBuffer::start`] on without a
/// gap: the index of a byte is its LSN minus that of the start, because the
/// data of one segment continues at the LSN where the one before it ends.
#[derive(Debug)]
pub(crate) struct LogBuffer {
    geometry: Geometry,
    seed: Seed,
    /// Position of `bytes[0]`, a block boundary.
    start: Lsn,
    /// Position of the next record; normal, and `start` + `bytes.len()`.
    at: Lsn,
    bytes: Vec<u8>,
    /// Bytes at the front that are durable already: they share the first
    /// block with the first record. Not 0 only before the first cut.
    prefix: usize,
    /// Everything below is durable.
    durable: Lsn,
    /// Checksum of the last record before `start`. Not known while a batch
    /// is in flight.
    prev_crc: Option<u32>,
    /// An empty buffer whose memory the next batch will use.
    spare: Vec<u8>,
    /// The capacity of both buffers, once fixed: placing never grows them
    /// then, so the budget knows their memory exactly (review 3B).
    fixed: usize,
    /// Normal end of the last group placed, or `at` at the start. Fillers do
    /// not move it.
    placed: Lsn,
}

impl LogBuffer {
    /// An empty buffer that continues a log.
    ///
    /// # Arguments
    /// * `at` - end of the log; everything below is durable.
    /// * `prev_crc` - checksum of the record before `at`.
    /// * `prefix` - the bytes from the start of the block to `at`, which the
    ///   first batch writes again as they are. Not empty only if the last
    ///   batch of the run before was cut short.
    ///
    /// # Panics
    /// If `at` is not normal or lies in no possible segment, or `prefix` does
    /// not start at a block boundary: the first batch would write other bytes
    /// over durable ones.
    pub(crate) fn new(log: &LogId, at: Lsn, prev_crc: u32, prefix: &[u8]) -> Self {
        let (segment, offset) = log.geometry.locate(at);
        assert!(
            log.geometry.segment_start(segment).is_some()
                && log.geometry.normalize(at) == at
                && offset % BLOCK == prefix.len(),
            "a batch cannot start at {at:?}"
        );
        Self {
            geometry: log.geometry,
            seed: Seed::new(log),
            start: Lsn::new(at.get() - prefix.len() as u64),
            at,
            bytes: prefix.to_vec(),
            prefix: prefix.len(),
            durable: at,
            prev_crc: Some(prev_crc),
            spare: Vec::new(),
            fixed: 0,
            placed: at,
        }
    }

    /// Gives both buffers `capacity` bytes for good. Placing must never
    /// need more; in debug builds it is checked.
    ///
    /// # Complexity
    /// Allocates twice; the pages are touched only when written.
    pub(crate) fn fix_capacity(&mut self, capacity: usize) {
        self.bytes
            .reserve_exact(capacity.saturating_sub(self.bytes.len()));
        self.spare = Vec::with_capacity(capacity);
        self.fixed = capacity;
    }

    /// The capacity of each buffer, if fixed; else 0.
    pub(crate) const fn fixed(&self) -> usize {
        self.fixed
    }

    /// Checks that the buffer in use has not grown past its fixed capacity.
    /// Holds for groups the credit admitted; tests that place directly may
    /// go past it.
    pub(crate) fn check_fixed(&self) {
        // Both buffers have at least `fixed` bytes of capacity: within it,
        // nothing was reallocated.
        debug_assert!(
            self.fixed == 0 || self.bytes.len() <= self.fixed,
            "the WAL buffer outgrew its reservation: {} > {}",
            self.bytes.len(),
            self.fixed
        );
    }

    /// Checksum of the last durable record; `None` while a batch is in
    /// flight.
    pub(crate) const fn prev_crc(&self) -> Option<u32> {
        self.prev_crc
    }

    /// Position of the next record.
    pub(crate) const fn position(&self) -> Lsn {
        self.at
    }

    /// Normal end of the last group placed; the padding of a batch does not
    /// move it.
    pub(crate) const fn placed(&self) -> Lsn {
        self.placed
    }

    /// Everything below this position is durable.
    pub(crate) const fn durable(&self) -> Lsn {
        self.durable
    }

    /// `true` if [`LogBuffer::cut`] would return a batch.
    pub(crate) const fn can_cut(&self) -> bool {
        self.bytes.len() > self.prefix && !self.in_flight()
    }

    /// `true` if a batch was cut and is not complete.
    pub(crate) const fn in_flight(&self) -> bool {
        self.prev_crc.is_none()
    }

    /// The position at which the log would continue if a batch were cut now.
    pub(crate) fn cut_end(&self) -> Lsn {
        self.geometry
            .normalize(Lsn::new(self.at.get() + self.padding() as u64))
    }

    /// Bytes of log that are not durable yet, with the padding.
    pub(crate) fn undurable(&self) -> u64 {
        self.cut_end().get() - self.durable.get()
    }

    /// Gives the records of a group their positions, in one step, and links
    /// those with transaction fields to each other.
    ///
    /// # Panics
    /// If the group has no records, or its first `prev` is not below its
    /// record: the reader would call that corrupt.
    ///
    /// # Complexity
    /// O(bytes of the group).
    pub(crate) fn place(&mut self, mut group: Group) -> Placement {
        assert!(group.records > 0, "a WAL group without records");
        group.bytes[group.last + FLAGS_AT] |= flags::GROUP_END.to_le_bytes()[0];
        let mut starts = Vec::with_capacity(group.records);
        let mut ends = Vec::with_capacity(group.records);
        let mut linked: Option<Lsn> = None;
        let mut rest = &mut group.bytes[..];
        while !rest.is_empty() {
            let (record, after) = rest.split_at_mut(u32_at(rest, 0) as usize);
            rest = after;
            let left = self.geometry.segment_size() - self.geometry.locate(self.at).1;
            if record.len() > left {
                self.filler(left);
            }
            if record[FLAGS_AT] & flags::TXN.to_le_bytes()[0] != 0 {
                let prev = &mut record[PREV_AT..PREV_AT + 8];
                if let Some(before) = linked {
                    prev.copy_from_slice(&before.get().to_le_bytes());
                }
                // The first one's was given.
                let below = u64_at(prev, 0) < self.at.get();
                assert!(below, "undo would not go backwards at {:?}", self.at);
                linked = Some(self.at);
            }
            starts.push(self.at);
            self.bytes.extend_from_slice(record);
            self.advance(record.len());
            ends.push(self.at);
        }
        self.placed = self.at;
        Placement { starts, ends }
    }

    /// Takes everything placed as a batch, padded to a block boundary.
    ///
    /// # Returns
    /// `None` if there is nothing to write, or a batch is in flight: the
    /// records of the next one claim that this one is durable.
    pub(crate) fn cut(&mut self) -> Option<Batch> {
        if self.bytes.len() == self.prefix {
            return None;
        }
        let prev_crc = self.prev_crc.take()?;
        let padding = self.padding();
        if padding > 0 {
            self.filler(padding);
        }
        let bytes = std::mem::replace(&mut self.bytes, std::mem::take(&mut self.spare));
        debug_assert!(bytes.len().is_multiple_of(BLOCK));
        let start = std::mem::replace(&mut self.start, self.at);
        Some(Batch {
            geometry: self.geometry,
            seed: self.seed,
            start,
            durable: self.durable,
            bytes,
            stamped: std::mem::take(&mut self.prefix),
            taken: 0,
            prev_crc,
            checkpoints: Vec::new(),
        })
    }

    /// Ends the batch in flight: every segment it touched has been fsynced.
    ///
    /// # Returns
    /// The checkpoint records in the batch.
    ///
    /// # Panics
    /// If pieces of the batch were not taken, or it is not this buffer's
    /// batch in flight.
    pub(crate) fn complete(&mut self, batch: Batch) -> Vec<CheckpointEnd> {
        assert!(
            self.in_flight() && batch.end() == self.start && batch.taken == batch.bytes.len(),
            "the WAL batch at {:?} is not complete",
            batch.start
        );
        self.durable = batch.end();
        self.prev_crc = Some(batch.prev_crc);
        self.spare = batch.bytes;
        self.spare.clear();
        batch.checkpoints
    }

    /// Frees the memory of a closed log. A group that is placed afterwards,
    /// against the rules, is never cut.
    pub(crate) fn release(&mut self) {
        (self.bytes, self.spare, self.prefix) = (Vec::new(), Vec::new(), 0);
    }

    /// Length of the filler that cutting a batch now would add.
    fn padding(&self) -> usize {
        let offset = self.geometry.locate(self.at).1;
        match offset.next_multiple_of(BLOCK) - offset {
            0 => 0,
            // Never in a segment's last block: there the position is normal.
            n if n < RECORD_HEADER => n + BLOCK,
            n => n,
        }
    }

    fn filler(&mut self, len: usize) {
        append_filler(len, &mut self.bytes);
        self.advance(len);
    }

    /// Moves the position over `len` bytes just appended, and over the bytes
    /// at a segment's end that stay unused.
    fn advance(&mut self, len: usize) {
        self.at = self
            .geometry
            .normalize(Lsn::new(self.at.get() + len as u64));
        #[allow(clippy::cast_possible_truncation)] // the buffer is in memory
        self.bytes
            .resize((self.at.get() - self.start.get()) as usize, 0);
    }
}

/// A part of a batch, to be written at `offset` of a segment's file.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Piece<'a> {
    /// Number of the segment.
    pub(crate) segment: u64,
    /// Offset in its file, a multiple of [`BLOCK`].
    pub(crate) offset: u64,
    /// Whole blocks, at most [`PIECE`] bytes.
    pub(crate) bytes: &'a [u8],
}

/// Records on their way to the disk.
#[derive(Debug)]
pub(crate) struct Batch {
    geometry: Geometry,
    seed: Seed,
    start: Lsn,
    /// What every record of the batch claims to be durable.
    durable: Lsn,
    bytes: Vec<u8>,
    /// Records before this index are stamped.
    stamped: usize,
    /// Pieces before this index were returned.
    taken: usize,
    /// Checksum of the last record stamped.
    prev_crc: u32,
    checkpoints: Vec<CheckpointEnd>,
}

impl Batch {
    /// Position after the batch.
    pub(crate) fn end(&self) -> Lsn {
        Lsn::new(self.start.get() + self.bytes.len() as u64)
    }

    /// Stamps and returns the next piece; `None` after the last one.
    ///
    /// # Complexity
    /// O([`PIECE`]): the worker runs other tasks between pieces.
    pub(crate) fn next_piece(&mut self) -> Option<Piece<'_>> {
        let from = self.taken;
        if from == self.bytes.len() {
            return None;
        }
        let (segment, offset) = self
            .geometry
            .locate(Lsn::new(self.start.get() + from as u64));
        let to = self
            .bytes
            .len()
            .min(from + PIECE)
            .min(from + self.geometry.segment_size() - offset);
        // Records that start in the piece: whole, because the checksum
        // covers bytes that follow in the next piece.
        while self.stamped < to {
            self.stamp_next();
        }
        self.taken = to;
        Some(Piece {
            segment,
            offset: offset as u64,
            bytes: &self.bytes[from..to],
        })
    }

    /// Stamps the record at `stamped` and moves to the next one.
    fn stamp_next(&mut self) {
        let from = self.stamped;
        let at = Lsn::new(self.start.get() + from as u64);
        let len = u32_at(&self.bytes, from) as usize;
        let record = &mut self.bytes[from..from + len];
        self.prev_crc = stamp(self.seed, record, at, self.prev_crc, self.durable);
        let record = Record::from_decoded(record, at);
        let end = self.geometry.normalize(record.end());
        if record.is_checkpoint() {
            self.checkpoints.push(CheckpointEnd {
                end,
                crc: self.prev_crc,
            });
        }
        #[allow(clippy::cast_possible_truncation)] // the batch is in memory
        {
            self.stamped = (end.get() - self.start.get()) as usize;
        }
    }
}

const _: () = assert!(SEGMENT_HEADER.is_multiple_of(BLOCK) && PIECE.is_multiple_of(BLOCK));

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{MAX_RECORD, TxnFields};
    use crate::testlog::{LOG, SMALL, TestLog, scan};
    use proptest::prelude::*;

    impl Group {
        pub(crate) fn bytes_capacity_for_test(&self) -> usize {
            self.bytes.capacity()
        }
    }

    impl LogBuffer {
        pub(crate) fn bytes_capacity_for_test(&self) -> usize {
            self.bytes.capacity()
        }

        pub(crate) fn spare_capacity_for_test(&self) -> usize {
            self.spare.capacity()
        }
    }

    const HEADER: RecordHeader = RecordHeader {
        rm: 9,
        kind: 1,
        group_end: false,
        page_images: false,
        space: 0,
        txn: None,
    };

    fn group(bodies: &[&[u8]]) -> Group {
        let mut g = Group::new(usize::MAX);
        for (i, b) in bodies.iter().enumerate() {
            assert_eq!(g.append(&HEADER, b), Ok(i));
        }
        g
    }

    fn new_buffer() -> LogBuffer {
        LogBuffer::new(&LOG, TestLog::start(), 0, &[])
    }

    /// Writes a whole batch into `log`'s files.
    fn write(batch: &mut Batch, log: &mut TestLog) {
        while let Some(p) = batch.next_piece() {
            assert!(p.offset.is_multiple_of(4096) && p.bytes.len().is_multiple_of(4096));
            assert!(!p.bytes.is_empty() && p.bytes.len() <= PIECE);
            let at = SMALL.segment_start(p.segment).unwrap().get() + p.offset - 4096;
            log.write(at, p.bytes);
        }
    }

    fn flush(buffer: &mut LogBuffer, log: &mut TestLog) -> Vec<CheckpointEnd> {
        let mut batch = buffer.cut().unwrap();
        write(&mut batch, log);
        buffer.complete(batch)
    }

    fn assert_same_files(a: &TestLog, b: &TestLog) {
        assert_eq!(a.segments(), b.segments());
        for i in 0..a.segments() {
            assert!(a.file(i) == b.file(i), "segment {} differs", i + 1);
        }
    }

    #[test]
    fn a_group_is_placed_whole_and_marked() {
        let mut buffer = new_buffer();
        let start = TestLog::start().get();
        assert!(buffer.cut().is_none());
        assert_eq!(
            (buffer.undurable(), buffer.cut_end()),
            (0, TestLog::start())
        );
        let Placement { starts, ends } = buffer.place(group(&[b"one", b"two"]));
        assert_eq!(starts, [TestLog::start(), ends[0]]);
        assert_eq!(ends, [Lsn::new(start + 32), Lsn::new(start + 64)]);
        assert_eq!(buffer.position(), ends[1]);
        assert_eq!(buffer.undurable(), 4096);
        let mut batch = buffer.cut().unwrap();
        assert!(buffer.in_flight());
        assert_eq!(batch.end(), Lsn::new(start + 4096));
        let piece = batch.next_piece().unwrap();
        assert_eq!((piece.segment, piece.offset), (1, 4096));
        assert_eq!((piece.bytes[18], piece.bytes[32 + 18]), (0, 1));
        assert_eq!(batch.next_piece(), None);
        // What is placed meanwhile waits for the batch, and claims it.
        buffer.place(group(&[b"three"]));
        assert!(buffer.cut().is_none());
        assert_eq!(buffer.durable(), TestLog::start());
        assert_eq!(buffer.undurable(), 8192);
        assert_eq!(buffer.complete(batch), []);
        assert_eq!(buffer.durable(), Lsn::new(start + 4096));
        let mut batch = buffer.cut().unwrap();
        let piece = batch.next_piece().unwrap();
        let r = Record::decode(Seed::new(&LOG), piece.bytes, Lsn::new(start + 4096)).unwrap();
        assert_eq!(r.durable_claim(), Lsn::new(start + 4096));
    }

    /// Everything the reader would call corrupt is refused when it is built.
    #[test]
    fn refuses_records_that_the_reader_refuses() {
        let mut g = group(&[b"ok"]);
        let before = g.bytes.clone();
        let txn = TxnFields {
            txn: 1,
            prev: Lsn::ZERO,
            compensation: false,
        };
        for (header, body, want) in [
            (RecordHeader::OPEN, 8, WalError::ReservedManager),
            (RecordHeader::CHECKPOINT, 8, WalError::ReservedManager),
            (
                RecordHeader { space: 2, ..HEADER },
                8,
                WalError::InvalidRecord(RuleError::UnknownSpace(2)),
            ),
            (
                RecordHeader {
                    txn: Some(TxnFields { txn: 0, ..txn }),
                    ..HEADER
                },
                8,
                WalError::InvalidRecord(RuleError::BadTxn),
            ),
            (
                commit(txn),
                8,
                WalError::InvalidRecord(RuleError::CommitInGroup),
            ),
            (HEADER, MAX_RECORD, WalError::RecordTooLong(MAX_RECORD)),
        ] {
            assert_eq!(g.append(&header, &vec![0; body]), Err(want));
        }
        assert_eq!((&g.bytes, g.records), (&before, 1));
        assert_eq!(
            Group::checkpoint(&[0; MAX_CHECKPOINT + 1]).unwrap_err(),
            WalError::InvalidRecord(RuleError::BadCheckpoint)
        );
        // `group_end` is the buffer's to set.
        let h = RecordHeader {
            group_end: true,
            ..HEADER
        };
        g.append(&h, b"").unwrap();
        assert_eq!(g.bytes[g.last + FLAGS_AT], 0);
    }

    const fn commit(txn: TxnFields) -> RecordHeader {
        RecordHeader {
            rm: RM_TXN,
            kind: crate::record::KIND_COMMIT,
            txn: Some(txn),
            ..HEADER
        }
    }

    /// One transaction per group, a compensation without another record to
    /// undo, and a commit alone; records without the fields go with both of
    /// the first two.
    #[test]
    fn what_a_group_of_a_transaction_may_hold() {
        let with = |txn, compensation| RecordHeader {
            txn: Some(TxnFields {
                txn,
                prev: Lsn::ZERO,
                compensation,
            }),
            ..HEADER
        };
        let end = commit(with(5, false).txn.unwrap());
        let refuse = |rule| Err(WalError::InvalidRecord(rule));
        let mut g = Group::new(4096);
        assert_eq!(g.append(&HEADER, b"a"), Ok(0));
        assert_eq!(g.append(&with(5, false), b"b"), Ok(1));
        let other = refuse(RuleError::TxnInGroup);
        assert_eq!(g.append(&with(6, false), b"c"), other);
        assert_eq!(g.append(&with(5, true), b"c"), other);
        assert_eq!(g.append(&HEADER, b"c"), Ok(2));
        assert_eq!(g.append(&with(5, false), b"d"), Ok(3));
        let mut g = Group::new(4096);
        assert_eq!(g.append(&with(5, true), b"a"), Ok(0));
        assert_eq!(g.append(&with(5, false), b"b"), other);
        assert_eq!(g.append(&HEADER, b"b"), Ok(1));
        let mut g = Group::new(4096);
        let ts = 6_u64.to_le_bytes();
        // A timestamp that is not above the transaction's ID leaves no trace.
        assert_eq!(
            g.append(&end, &5_u64.to_le_bytes()),
            refuse(RuleError::BadCommit)
        );
        assert_eq!(g.append(&end, &ts), Ok(0));
        for header in [HEADER, with(5, false), end] {
            assert_eq!(g.append(&header, &ts), refuse(RuleError::CommitInGroup));
        }
    }

    /// Each record of a transaction names the one before it, over fillers
    /// and segments, and the reader finds what [`Placement`] says.
    #[test]
    fn records_of_a_transaction_are_linked_when_placed() {
        let (mut buffer, mut log) = (new_buffer(), TestLog::new());
        let mut position = Lsn::ZERO;
        let mut want = Vec::new();
        for round in 0..12_u8 {
            // Long ones, so that groups reach across the end of a segment.
            let mut g = Group::new(1 << 20);
            let mut linked = Vec::new();
            for n in 0..5_u8 {
                let txn = Some(TxnFields {
                    txn: 7,
                    // Only the first one's counts.
                    prev: if linked.is_empty() {
                        position
                    } else {
                        Lsn::new(8)
                    },
                    compensation: false,
                });
                let flagged = n % 2 == round % 2;
                if flagged {
                    linked.push(usize::from(n));
                }
                let txn = txn.filter(|_| flagged);
                let body = vec![round; 9000 + usize::from(n) * 5000];
                g.append(&RecordHeader { txn, ..HEADER }, &body).unwrap();
            }
            let placed = buffer.place(g);
            assert_eq!(placed.starts.len(), 5);
            assert_eq!(*placed.ends.last().unwrap(), buffer.placed());
            for at in linked {
                want.push((placed.starts[at], position));
                position = placed.starts[at];
            }
            if round % 3 == 2 {
                flush(&mut buffer, &mut log);
            }
        }
        let anchor = crate::scan::Anchor::new_log(TestLog::start());
        let mut s = crate::scan::LogScanner::new(LOG, anchor).unwrap();
        let mut found = Vec::new();
        for number in 1..=SMALL.locate(Lsn::new(buffer.durable().get() - 1)).0 {
            let mut visit = |r: &Record<'_>| {
                if let Some(t) = r.header().txn {
                    found.push((r.start(), t.prev));
                }
            };
            let at = usize::try_from(number - 1).unwrap();
            s.segment(number, log.file(at), &mut visit).unwrap();
        }
        assert_eq!(s.finish().unwrap().end, buffer.durable());
        assert_eq!(found, want);
        assert!(SMALL.locate(position).0 > 2);
    }

    #[test]
    #[should_panic(expected = "undo would not go backwards")]
    fn undo_goes_on_below_the_group() {
        let mut buffer = new_buffer();
        let mut g = Group::new(100);
        let txn = Some(TxnFields {
            txn: 1,
            prev: buffer.position(),
            compensation: false,
        });
        g.append(&RecordHeader { txn, ..HEADER }, b"").unwrap();
        buffer.place(g);
    }

    #[test]
    #[should_panic(expected = "exceeds its credit of 63")]
    fn a_group_cannot_exceed_its_credit() {
        let mut g = Group::new(63);
        g.append(&HEADER, &[0; 8]).unwrap();
        let _ = g.append(&HEADER, &[0; 8]);
    }

    #[test]
    #[should_panic(expected = "exceeds its credit of 32")]
    fn nothing_follows_a_checkpoint() {
        let mut g = Group::checkpoint(&[0; 8]).unwrap();
        let _ = g.append(&HEADER, b"");
    }

    #[test]
    #[should_panic(expected = "without records")]
    fn an_empty_group_cannot_be_placed() {
        new_buffer().place(Group::new(100));
    }

    #[test]
    #[should_panic(expected = "is not complete")]
    fn an_unwritten_batch_cannot_be_completed() {
        let mut buffer = new_buffer();
        buffer.place(group(&[b"x"]));
        let batch = buffer.cut().unwrap();
        buffer.complete(batch);
    }

    #[test]
    #[should_panic(expected = "a batch cannot start at")]
    fn a_log_continues_at_a_block_boundary() {
        LogBuffer::new(&LOG, Lsn::new(TestLog::start().get() + 8), 0, &[]);
    }

    /// The checksum handed to the manifest is the record's own, not that of
    /// the last record of the batch, and the reader accepts it.
    #[test]
    fn a_checkpoint_reports_its_own_checksum() {
        let mut buffer = new_buffer();
        let mut log = TestLog::new();
        buffer.place(group(&[b"before"]));
        let redo = buffer.position();
        let end = buffer
            .place(Group::checkpoint(&[7; MAX_CHECKPOINT]).unwrap())
            .ends[0];
        buffer.place(group(&[b"after"]));
        let found = flush(&mut buffer, &mut log);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].end, end);
        let mut s = crate::scan::LogScanner::new(
            LOG,
            crate::scan::Anchor {
                undo_from: redo,
                redo,
                end,
                crc: found[0].crc,
            },
        )
        .unwrap();
        let mut seen = 0;
        s.segment(1, log.file(0), &mut |_| seen += 1).unwrap();
        assert_eq!(seen, 2);
        assert_eq!(s.finish().unwrap().end, buffer.durable());
    }

    /// Groups and batches that end 0 to 40 bytes before a segment's end.
    #[test]
    fn batches_at_the_end_of_a_segment() {
        for left in (0..=40usize).step_by(8) {
            let mut buffer = new_buffer();
            let mut log = TestLog::new();
            let mut model = TestLog::new();
            let mut todo = SMALL.segment_size() - 4096 - left;
            while todo > 0 {
                let n = if todo > MAX_RECORD + 100 {
                    MAX_RECORD
                } else {
                    todo.min(MAX_RECORD - 200)
                };
                let n = if todo - n > 0 && todo - n < 24 {
                    n - 24
                } else {
                    n
                };
                buffer.place(group(&[&vec![3; n - 24]]));
                model.group(&[&vec![3; n - 24]]);
                todo -= n;
            }
            let next = SMALL.segment_start(2).unwrap();
            let want = if left < 32 {
                next
            } else {
                Lsn::new(next.get() - left as u64)
            };
            assert_eq!(buffer.position(), want, "{left}");
            assert_eq!(buffer.cut_end(), next, "{left}");
            flush(&mut buffer, &mut log);
            model.flush();
            assert_eq!(buffer.durable(), next, "{left}");
            buffer.place(group(&[b"next"]));
            model.group(&[b"next"]);
            flush(&mut buffer, &mut log);
            model.flush();
            assert_same_files(&log, &model);
            scan(&model, TestLog::start(), model.position()).unwrap();
        }
    }

    /// Batches that end 0 to 40 bytes before a block boundary: a filler of
    /// 24 bytes fits, a shorter gap costs another block.
    #[test]
    fn batches_at_the_end_of_a_block() {
        for left in (0..=40usize).step_by(8) {
            let mut buffer = new_buffer();
            let mut log = TestLog::new();
            let mut model = TestLog::new();
            let body = vec![3; 4096 - RECORD_HEADER - left];
            buffer.place(group(&[&body]));
            model.group(&[&body]);
            flush(&mut buffer, &mut log);
            model.flush();
            let blocks = if (8..24).contains(&left) { 2 } else { 1 };
            let want = Lsn::new(TestLog::start().get() + blocks * 4096);
            assert_eq!(buffer.durable(), want, "{left}");
            assert_same_files(&log, &model);
        }
    }

    /// The manifest may hold normal positions only, also when the checkpoint
    /// record ends in the last bytes of a segment.
    #[test]
    fn a_checkpoint_at_the_end_of_a_segment() {
        let next = SMALL.segment_start(2).unwrap();
        for left in [0u64, 8, 16, 24, 32] {
            let mut buffer = new_buffer();
            let mut log = TestLog::new();
            let checkpoint = Group::checkpoint(&[7; 8]).unwrap();
            let target = next.get() - left - checkpoint.bytes.len() as u64;
            while buffer.position().get() < target {
                let room = usize::try_from(target - buffer.position().get()).unwrap();
                let n = if room > MAX_RECORD {
                    room.min(2 * MAX_RECORD) / 2
                } else {
                    room
                };
                let n = n.next_multiple_of(8);
                buffer.place(group(&[&vec![3; n - RECORD_HEADER]]));
            }
            assert_eq!(buffer.position().get(), target);
            let end = buffer.place(checkpoint).ends[0];
            assert_eq!(end.get(), next.get() - if left < 32 { 0 } else { left });
            let found = flush(&mut buffer, &mut log);
            assert_eq!(found[0].end, end, "{left}");
        }
    }

    /// Records that cross pieces, in segments larger than a piece.
    #[test]
    fn pieces_of_a_large_batch() {
        let log = LogId {
            geometry: Geometry::new(3 << 20).unwrap(),
            ..LOG
        };
        let start = log.geometry.segment_start(1).unwrap();
        let mut buffer = LogBuffer::new(&log, start, 0, &[]);
        for i in 0..150u8 {
            buffer.place(group(&[&vec![i; 30_000]]));
        }
        let mut batch = buffer.cut().unwrap();
        let mut sizes = Vec::new();
        let mut data = Vec::new();
        while let Some(p) = batch.next_piece() {
            sizes.push((p.segment, p.offset, p.bytes.len()));
            data.extend_from_slice(p.bytes);
        }
        let mib = 1 << 20;
        assert_eq!(
            sizes[..4],
            [
                (1, 4096, mib),
                (1, 4096 + mib as u64, mib),
                (1, 4096 + 2 * mib as u64, mib - 4096),
                (2, 4096, mib)
            ]
        );
        // Every record is stamped, also where a piece ends inside it.
        let (mut at, mut prev, mut seen) = (0usize, 0, 0);
        while at < data.len() {
            let lsn = Lsn::new(start.get() + at as u64);
            let r = Record::decode(Seed::new(&log), &data[at..], lsn).expect("a stamped record");
            assert_eq!((r.prev_crc(), r.durable_claim()), (prev, start));
            prev = r.crc();
            seen += usize::from(!r.is_filler());
            let end = log.geometry.normalize(r.end());
            at = usize::try_from(end.get() - start.get()).unwrap();
        }
        assert_eq!(seen, 150);
    }

    proptest! {
        /// The same groups and flushes give the same files as the model
        /// writer, which shares no code with this one above single records,
        /// and no cut adds more than is accounted for.
        #[test]
        fn writes_what_the_model_writes(
            batches in proptest::collection::vec(
                proptest::collection::vec(
                    proptest::collection::vec(
                        prop_oneof![0usize..200, 0usize..=MAX_RECORD - 24], 1..5),
                    1..5),
                1..8),
            early in any::<u8>(),
        ) {
            let mut buffer = new_buffer();
            let mut log = TestLog::new();
            let mut model = TestLog::new();
            let mut in_flight: Option<Batch> = None;
            for (i, groups) in batches.iter().enumerate() {
                for bodies in groups {
                    let bodies: Vec<Vec<u8>> = bodies.iter().map(|&n| vec![5; n]).collect();
                    let bodies: Vec<&[u8]> = bodies.iter().map(Vec::as_slice).collect();
                    let before = buffer.cut_end();
                    let g = group(&bodies);
                    let bytes = g.bytes.len() as u64;
                    let end = *buffer.place(g).ends.last().unwrap();
                    model.group(&bodies);
                    prop_assert_eq!(end, model.position());
                    // Besides one filler below 32 KiB for each segment left.
                    let left = SMALL.locate(buffer.cut_end()).0 - SMALL.locate(before).0;
                    let moved = buffer.cut_end().get() - before.get();
                    prop_assert!(moved <= bytes + MAX_PADDING as u64 + left * MAX_RECORD as u64);
                }
                // Half of the batches stay in flight while groups are placed.
                if let Some(mut b) = in_flight.take() {
                    write(&mut b, &mut log);
                    buffer.complete(b);
                }
                let want = buffer.cut_end();
                let mut batch = buffer.cut().unwrap();
                prop_assert_eq!(batch.end(), want);
                prop_assert_eq!(model.flush(), want);
                if early >> (i % 8) & 1 == 1 {
                    write(&mut batch, &mut log);
                    buffer.complete(batch);
                } else {
                    in_flight = Some(batch);
                }
            }
            if let Some(mut b) = in_flight.take() {
                write(&mut b, &mut log);
                buffer.complete(b);
            }
            prop_assert_eq!(buffer.durable(), model.position());
            assert_same_files(&log, &model);
            prop_assert!(scan(&model, TestLog::start(), model.position()).is_ok());
        }
    }

    /// CRC32C, bit by bit.
    fn s4_crc(parts: &[&[u8]]) -> u32 {
        let mut c = !0u32;
        for b in parts.iter().copied().flatten() {
            c ^= u32::from(*b);
            for _ in 0..8 {
                c = (c >> 1) ^ (0x82F6_3B78 & (c & 1).wrapping_neg());
            }
        }
        !c
    }

    /// A writer made from `docs/format/wal.md` alone.
    struct S4Writer {
        data: u64,
        at: u64,
        durable: u64,
        prev: u32,
        out: Vec<u8>,
        first: u64,
    }

    impl S4Writer {
        fn left(&self) -> u64 {
            self.data - self.at % self.data
        }
        fn raw(&mut self, rm: u8, kind: u8, flag: u8, body: &[u8], len: u64) -> u32 {
            let mut r = vec![0u8; usize::try_from(len).unwrap()];
            r[..4].copy_from_slice(&u32::try_from(len).unwrap().to_le_bytes());
            r[8..12].copy_from_slice(&self.prev.to_le_bytes());
            let back = u32::try_from((self.at - self.durable) / 8).unwrap();
            r[12..16].copy_from_slice(&back.to_le_bytes());
            r[16..19].copy_from_slice(&[rm, kind, flag]);
            r[24..24 + body.len()].copy_from_slice(body);
            let crc = s4_crc(&[
                &LOG.cluster_id,
                &1u64.to_le_bytes(),
                &self.at.to_le_bytes(),
                &r[..4],
                &r[8..],
            ]);
            r[4..8].copy_from_slice(&crc.to_le_bytes());
            self.out.extend_from_slice(&r);
            self.at += len;
            if self.left() < 32 {
                self.at += self.left();
            }
            self.out
                .resize(usize::try_from(self.at - self.first).unwrap(), 0);
            self.prev = crc;
            crc
        }
        fn record(&mut self, rm: u8, kind: u8, flag: u8, body: &[u8]) -> (u64, u32) {
            let len = (24 + body.len() as u64).div_ceil(8) * 8;
            if len > self.left() {
                self.raw(0, 0, 0, &[], self.left());
            }
            let crc = self.raw(rm, kind, flag, body, len);
            (self.at, crc)
        }
        fn flush(&mut self) {
            // Segment data starts at a block boundary of the file.
            let used = self.at % self.data % 4096;
            if used != 0 {
                let gap = 4096 - used;
                self.raw(0, 0, 0, &[], if gap < 24 { gap + 4096 } else { gap });
            }
            self.durable = self.at;
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(150))]

        /// Byte equality with a writer made from the specification, for
        /// several segment sizes, sizes that aim at block and segment ends,
        /// and any interleaving of place, cut, pieces and complete. Then the
        /// reader accepts the log from a checkpoint's R on.
        #[test]
        fn s4_bytes_follow_the_specification(
            size in prop_oneof![Just(128u32 << 10), Just(132 << 10), Just((1 << 20) + 4096), Just((1 << 20) + 8192)],
            steps in proptest::collection::vec((0u8..12, 0usize..6, 0usize..=32_744), 1..70),
        ) {
            let log = LogId { geometry: Geometry::new(size).unwrap(), ..LOG };
            let first = log.geometry.segment_start(1).unwrap();
            let data = log.geometry.data_len();
            let mut buffer = LogBuffer::new(&log, first, 0, &[]);
            let mut spec = S4Writer {
                data, at: first.get(), durable: first.get(), prev: 0, out: Vec::new(), first: first.get(),
            };
            let mut disk: Vec<u8> = Vec::new();
            let mut batch: Option<Batch> = None;
            let mut last_cut = first;
            // The specification's writer runs a batch at its cut.
            let mut pending: Vec<Vec<(u8, Vec<u8>)>> = Vec::new();
            let mut ends: Vec<Lsn> = Vec::new();
            let mut anchors: Vec<(Lsn, CheckpointEnd)> = Vec::new();
            let mut redos: Vec<Lsn> = Vec::new();
            let mut want: Vec<CheckpointEnd> = Vec::new();
            let mut tail = steps.clone();
            tail.extend([(9, 0, 0), (8, 0, 0), (9, 0, 0)]);
            for (what, many, n) in tail {
                match what {
                    0..=5 => {
                        let mut g = Group::new(usize::MAX);
                        let mut bodies = Vec::new();
                        for k in 0..=many % 4 {
                            // Aim: leave 0 to 40 bytes before a block's or a segment's end.
                            let pos = buffer.position().get() % data;
                            let gap = if what < 2 { 4096 - pos % 4096 } else { data - pos };
                            let aim = usize::try_from(gap).unwrap().checked_sub(24 + n % 6 * 8);
                            let len = match aim {
                                Some(a) if what < 4 && k == 0 && a <= 32_744 => a,
                                // Leave room for a checkpoint that ends there.
                                Some(a) if what == 4 && k == 0 && (8000..39_000).contains(&a) => a - 7000,
                                _ if what == 5 => n,
                                _ => n % 300,
                            };
                            let body = vec![0xA0 | what; len];
                            g.append(&HEADER, &body).unwrap();
                            bodies.push((1u8, body));
                        }
                        ends.extend(buffer.place(g).ends);
                        pending.push(bodies);
                    }
                    6 | 7 => {
                        redos.push(buffer.position());
                        let left = usize::try_from(data - buffer.position().get() % data).unwrap();
                        let aim = left.checked_sub(24 + many * 8);
                        let body = vec![0xCC; aim.filter(|a| *a <= 8192).unwrap_or(n % 8193)];
                        ends.extend(buffer.place(Group::checkpoint(&body).unwrap()).ends);
                        pending.push(vec![(2, body)]);
                    }
                    8 | 10 => {
                        let flying = batch.is_some();
                        if let Some(b) = buffer.cut() {
                            prop_assert!(!flying);
                            last_cut = buffer.durable();
                            batch = Some(b);
                            for g in pending.drain(..) {
                                let last = g.len() - 1;
                                for (i, (kind, body)) in g.iter().enumerate() {
                                    let rm = if *kind == 2 { 0 } else { 9 };
                                    let (end, crc) = spec.record(rm, *kind, u8::from(i == last), body);
                                    prop_assert_eq!(ends.remove(0).get(), end);
                                    if *kind == 2 {
                                        want.push(CheckpointEnd { end: Lsn::new(end), crc });
                                    }
                                }
                            }
                            spec.flush();
                        }
                    }
                    _ => {
                        if let Some(b) = &mut batch {
                            if let Some(p) = b.next_piece() {
                                let at = (p.segment - 1) * data + p.offset - 4096;
                                prop_assert_eq!(at, disk.len() as u64, "a gap or a block written twice");
                                disk.extend_from_slice(p.bytes);
                                if what == 11 { continue; }
                            }
                            while let Some(p) = b.next_piece() {
                                let at = (p.segment - 1) * data + p.offset - 4096;
                                prop_assert_eq!(at, disk.len() as u64);
                                disk.extend_from_slice(p.bytes);
                            }
                            let found = buffer.complete(batch.take().unwrap());
                            prop_assert_eq!(&found, &want);
                            want.clear();
                            for f in found { anchors.push((redos.remove(0), f)); }
                            prop_assert_eq!(buffer.durable().get(), spec.durable);
                            prop_assert!(disk == spec.out, "bytes differ");
                        }
                    }
                }
            }
            prop_assert_eq!(disk.len(), spec.out.len());
            prop_assert_eq!(buffer.durable(), buffer.position());
            if disk.is_empty() { return Ok(()); }
            // Every checkpoint is an anchor that the reader accepts.
            let data = usize::try_from(data).unwrap();
            let files: Vec<Vec<u8>> = disk.chunks(data).enumerate().map(|(i, c)| {
                let mut f = crate::segment::SegmentHeader::new(log, i as u64 + 1).unwrap().encode();
                f.extend_from_slice(c);
                f.resize(size as usize, 0);
                f
            }).collect();
            let all = anchors.iter().map(|(redo, e)| crate::scan::Anchor { undo_from: *redo, redo: *redo, end: e.end, crc: e.crc })
                .chain([crate::scan::Anchor::new_log(first)]);
            for anchor in all {
                let mut s = crate::scan::LogScanner::new(log, anchor).unwrap();
                let mut before = s.progress();
                while let Some(f) = usize::try_from(s.next_segment() - 1).ok().and_then(|i| files.get(i)) {
                    s.segment(s.next_segment(), f, &mut |_| {}).unwrap();
                    let now = s.progress();
                    prop_assert!(now.end >= before.end && now.durable >= before.durable);
                    prop_assert!(now.durable <= now.end);
                    before = now;
                }
                let end = s.finish().unwrap();
                prop_assert_eq!(end.end, buffer.durable());
                prop_assert_eq!((before.end, before.prev_crc, before.durable.max(anchor.end)),
                                (end.end, end.prev_crc, end.durable));
                prop_assert_eq!(end.prev_crc, spec.prev);
                // Exactly what was durable when the last batch was cut.
                prop_assert_eq!(end.durable, last_cut.max(anchor.end));
            }
        }
    }

    /// `LogBuffer::new` must reject `Lsn::ZERO` (segment 0 does
    /// not exist) and block-aligned LSNs in the unaddressable tail segment
    /// `u64::MAX / data_len` (where `place` overflows `u64`).
    #[test]
    fn s4_rejects_zero_and_unaddressable_start_lsns() {
        let zero_ok = std::panic::catch_unwind(|| LogBuffer::new(&LOG, Lsn::ZERO, 0, &[])).is_ok();
        let unaddr_seg = u64::MAX / SMALL.data_len();
        assert!(SMALL.segment_start(unaddr_seg).is_none());
        let near_max = Lsn::new(unaddr_seg * SMALL.data_len());
        let near_max_ok =
            std::panic::catch_unwind(|| LogBuffer::new(&LOG, near_max, 0, &[])).is_ok();
        assert!(
            !zero_ok && !near_max_ok,
            "LogBuffer::new accepted invalid start LSNs: zero_ok={zero_ok}, near_max_ok={near_max_ok}"
        );
    }
}
