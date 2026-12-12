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
    MAX_CHECKPOINT, RECORD_HEADER, Record, RecordHeader, RuleError, Seed, append_filler, flags,
    stamp,
};
use crate::segment::{Geometry, LogId, SEGMENT_HEADER};
use crate::u32_at;

/// Batches start and end at multiples of this.
pub(crate) const BLOCK: usize = 4096;
/// Largest piece of a batch that is stamped and written at once.
pub(crate) const PIECE: usize = 1 << 20;
/// Most bytes that cutting a batch adds: the padding to a block boundary
/// when fewer than 24 bytes are left before it.
pub(crate) const MAX_PADDING: usize = BLOCK + RECORD_HEADER - 8;

/// Offset of the flags in a record.
const FLAGS_AT: usize = 18;

/// The records of one atomic group, not yet in the log.
#[derive(Debug)]
pub(crate) struct Group {
    bytes: Vec<u8>,
    /// Start of the last record in `bytes`, and the number of records.
    last: usize,
    records: usize,
    limit: usize,
}

impl Group {
    /// An empty group that may hold `limit` bytes of records.
    pub(crate) const fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            last: 0,
            records: 0,
            limit,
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
        Ok(group)
    }

    /// Adds a record.
    ///
    /// # Arguments
    /// * `header` - its fields; `group_end` is ignored, because
    ///   [`LogBuffer::place`] sets it on the last record.
    ///
    /// # Returns
    /// The record's index in the group.
    ///
    /// # Errors
    /// [`WalError`] for a record that the log's reader would refuse; the
    /// group is unchanged.
    ///
    /// # Panics
    /// If the group would exceed its limit: space for it was not reserved.
    pub(crate) fn append(&mut self, header: &RecordHeader, body: &[u8]) -> Result<usize, WalError> {
        if header.rm == crate::record::RM_LOG {
            return Err(WalError::ReservedManager);
        }
        self.push(
            &RecordHeader {
                group_end: false,
                ..*header
            },
            body,
        )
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

/// Where a checkpoint record ended, for the manifest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CheckpointEnd {
    /// Position after the record.
    pub(crate) end: Lsn,
    /// The record's own checksum.
    pub(crate) crc: u32,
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
    /// Everything below is durable.
    durable: Lsn,
    /// Checksum of the last record before `start`. Not known while a batch
    /// is in flight.
    prev_crc: Option<u32>,
    /// An empty buffer whose memory the next batch will use.
    spare: Vec<u8>,
}

impl LogBuffer {
    /// An empty buffer that continues a log.
    ///
    /// # Arguments
    /// * `at` - end of the log; everything below is durable.
    /// * `prev_crc` - checksum of the record before `at`.
    ///
    /// # Panics
    /// If `at` is not the normal form of a block boundary: the next batch
    /// would write durable bytes again.
    pub(crate) fn new(log: &LogId, at: Lsn, prev_crc: u32) -> Self {
        let offset = log.geometry.locate(at).1;
        assert!(
            log.geometry.normalize(at) == at && offset.is_multiple_of(BLOCK),
            "a batch cannot start at {at:?}"
        );
        Self {
            geometry: log.geometry,
            seed: Seed::new(log),
            start: at,
            at,
            bytes: Vec::new(),
            durable: at,
            prev_crc: Some(prev_crc),
            spare: Vec::new(),
        }
    }

    /// Position of the next record.
    pub(crate) const fn position(&self) -> Lsn {
        self.at
    }

    /// Everything below this position is durable.
    pub(crate) const fn durable(&self) -> Lsn {
        self.durable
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

    /// Gives the records of a group their positions, in one step.
    ///
    /// # Returns
    /// The normal end of each record. The last one is the end of the group.
    ///
    /// # Panics
    /// If the group has no records.
    ///
    /// # Complexity
    /// O(bytes of the group).
    pub(crate) fn place(&mut self, mut group: Group) -> Vec<Lsn> {
        assert!(group.records > 0, "a WAL group without records");
        group.bytes[group.last + FLAGS_AT] |= flags::GROUP_END.to_le_bytes()[0];
        let mut ends = Vec::with_capacity(group.records);
        let mut rest = &group.bytes[..];
        while !rest.is_empty() {
            let (record, after) = rest.split_at(u32_at(rest, 0) as usize);
            rest = after;
            let left = self.geometry.segment_size() - self.geometry.locate(self.at).1;
            if record.len() > left {
                self.filler(left);
            }
            self.bytes.extend_from_slice(record);
            self.advance(record.len());
            ends.push(self.at);
        }
        ends
    }

    /// Takes everything placed as a batch, padded to a block boundary.
    ///
    /// # Returns
    /// `None` if there is nothing to write, or a batch is in flight: the
    /// records of the next one claim that this one is durable.
    pub(crate) fn cut(&mut self) -> Option<Batch> {
        if self.bytes.is_empty() {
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
            stamped: 0,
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
        LogBuffer::new(&LOG, TestLog::start(), 0)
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
        let ends = buffer.place(group(&[b"one", b"two"]));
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
        let txn = Some(TxnFields {
            txn: 1,
            prev: Lsn::ZERO,
        });
        for (header, body, want) in [
            (RecordHeader::OPEN, 8, WalError::ReservedManager),
            (RecordHeader::CHECKPOINT, 8, WalError::ReservedManager),
            (
                RecordHeader { space: 2, ..HEADER },
                8,
                WalError::InvalidRecord(RuleError::UnknownSpace(2)),
            ),
            (
                RecordHeader { txn, ..HEADER },
                8,
                WalError::InvalidRecord(RuleError::ReservedTxn),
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

    #[test]
    #[should_panic(expected = "exceeds its credit of 63")]
    fn a_group_cannot_exceed_its_credit() {
        let mut g = Group::new(63);
        g.append(&HEADER, &[0; 8]).unwrap();
        let _ = g.append(&HEADER, &[0; 8]);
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
        LogBuffer::new(&LOG, Lsn::new(TestLog::start().get() + 8), 0);
    }

    /// The checksum handed to the manifest is the record's own, not that of
    /// the last record of the batch, and the reader accepts it.
    #[test]
    fn a_checkpoint_reports_its_own_checksum() {
        let mut buffer = new_buffer();
        let mut log = TestLog::new();
        buffer.place(group(&[b"before"]));
        let redo = buffer.position();
        let end = buffer.place(Group::checkpoint(&[7; MAX_CHECKPOINT]).unwrap())[0];
        buffer.place(group(&[b"after"]));
        let found = flush(&mut buffer, &mut log);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].end, end);
        let mut s = crate::scan::LogScanner::new(
            LOG,
            crate::scan::Anchor {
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
            let end = buffer.place(checkpoint)[0];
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
        let mut buffer = LogBuffer::new(&log, start, 0);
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
                    let end = *buffer.place(g).last().unwrap();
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
}
