// SPDX-License-Identifier: AGPL-3.0-only

//! Reading a log: atomic groups, the end of the log, and the difference
//! between a torn tail and corruption (`docs/format/wal.md`, Opening).
//!
//! [`LogScanner`] is fed whole segment files, so it does no I/O and the
//! engine, the simulator's checker and `columnitectl` can share it.

use std::fmt;
use std::ops::Range;

use columnite_base::error::{SqlError, SqlState};
use columnite_base::id::Lsn;

use crate::record::{RECORD_ALIGN, Record, RuleError, Seed, TxnFields};
use crate::segment::{
    FIRST_SEGMENT, Geometry, LogId, SEGMENT_HEADER, SegmentError, SegmentHeader, file_name,
};
use crate::u32_at;

/// Where the log ends, and what its writer needs to continue it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogEnd {
    /// The end of the last complete group, or of a filler directly after it.
    /// Whatever follows was never acknowledged.
    pub end: Lsn,
    /// Checksum of the last record before `end`, the `prev_crc` of the next
    /// one; 0 in an empty log.
    pub prev_crc: u32,
    /// Everything below this position is known to have been durable. The
    /// bytes from here to `end` must be written again and fsynced before
    /// anything relies on them.
    pub durable: Lsn,
}

/// The part of the last checkpoint that the log's reader needs, from the
/// manifest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Anchor {
    /// Position of the first record to read: `redo`, or the start of the
    /// first group of the oldest transaction that was active then.
    pub undo_from: Lsn,
    /// Position of the first record to apply.
    pub redo: Lsn,
    /// The end of the checkpoint record: the log reaches at least this far.
    pub end: Lsn,
    /// Checksum of the checkpoint record. It covers the link to the record
    /// before it, and so on, so it verifies every record from `undo_from` to
    /// `end`. Without it, records that an earlier run left there could be
    /// taken for the log if a write there was lost.
    pub crc: u32,
}

impl Anchor {
    /// The anchor of a new database, whose log starts at `start`: the first
    /// record links to no record.
    #[must_use]
    pub const fn new_log(start: Lsn) -> Self {
        Self {
            undo_from: start,
            redo: start,
            end: start,
            crc: 0,
        }
    }

    /// `true` if a checkpoint, or the creation of the log, can have left this
    /// anchor: all positions are normal, multiples of 8 and in segments that
    /// can exist, `undo_from` is not above `redo`, and the end is above
    /// `redo`, except in a new log, where all three are its start. The end
    /// may also be the end of the last segment that can exist, where a log
    /// that filled it continues (review 3A).
    #[must_use]
    pub fn is_possible(&self, geometry: Geometry) -> bool {
        let exists = |n: u64| geometry.segment_start(n).is_some();
        let valid = |at: Lsn| {
            at == geometry.normalize(at)
                && at.get().is_multiple_of(RECORD_ALIGN as u64)
                && exists(geometry.locate(at).0)
        };
        let past_last = |at: Lsn| {
            let (n, offset) = geometry.locate(at);
            offset == SEGMENT_HEADER && !exists(n) && n.checked_sub(1).is_some_and(exists)
        };
        // In a new log nothing lies between: the first record links to 0.
        let ordered = if self.redo == self.end {
            Some(self.redo) == geometry.segment_start(FIRST_SEGMENT) && self.crc == 0
        } else {
            self.redo < self.end
        };
        ordered
            && self.undo_from <= self.redo
            && valid(self.undo_from)
            && valid(self.redo)
            && (valid(self.end) || past_last(self.end))
    }
}

/// Consecutive records of one segment.
#[derive(Debug)]
pub(crate) struct Piece {
    start: Lsn,
    bytes: Vec<u8>,
}

impl Piece {
    /// The records, without fillers.
    pub(crate) fn records(&self) -> impl Iterator<Item = Record<'_>> {
        records(&self.bytes, self.start)
    }
}

/// The records in `bytes`, which were verified before, without fillers.
fn records(mut bytes: &[u8], mut at: Lsn) -> impl Iterator<Item = Record<'_>> {
    let all = std::iter::from_fn(move || {
        if bytes.is_empty() {
            return None;
        }
        let (record, rest) = bytes.split_at(u32_at(bytes, 0) as usize);
        let record = Record::from_decoded(record, at);
        (bytes, at) = (rest, record.end());
        Some(record)
    });
    all.filter(|r| !r.is_filler())
}

/// Reads the segments of a log from a given position on.
///
/// Feed every existing segment from that of [`Anchor::undo_from`] on, in
/// order, to [`LogScanner::segment`], then call [`LogScanner::finish`]. The
/// complete groups reported on the way may be acted upon only after `finish`
/// has succeeded, because a later segment can still prove corruption.
#[derive(Debug)]
pub struct LogScanner {
    log: LogId,
    seed: Seed,
    anchor: Anchor,
    /// `true` once the chain has passed the anchor's end.
    anchored: bool,
    /// Number of the segment expected next.
    next_segment: u64,
    /// Position of the next record; `None` once the chain has ended.
    next: Option<Lsn>,
    /// Checksum that the next record must link to; `None` if not yet known.
    prev_crc: Option<u32>,
    end: LogEnd,
    /// Where the incomplete group begins in the segment being read.
    group: Option<usize>,
    /// The bytes of the incomplete group in that segment, if the log goes on
    /// in the next one. [`LogScanner::carry`] copies them.
    pending: Range<usize>,
    /// The incomplete group's bytes in the segments before, one for each.
    held: Vec<Piece>,
    /// The same of the group from before that ended in the segment just
    /// read.
    crossed: Vec<Piece>,
    /// The highest durable claim read, and the record that makes it.
    group_claim: (Lsn, Lsn),
    /// The last record of the incomplete group that has transaction fields,
    /// and its position.
    group_txn: Option<(TxnFields, Lsn)>,
}

impl LogScanner {
    /// A scanner for the part of a log that recovery needs.
    ///
    /// # Arguments
    /// * `log` - identity of the log, from the manifest.
    /// * `anchor` - the last checkpoint, from the manifest.
    ///
    /// # Errors
    /// [`LogError::BadAnchor`] if not [`Anchor::is_possible`].
    pub fn new(log: LogId, anchor: Anchor) -> Result<Self, LogError> {
        if !anchor.is_possible(log.geometry) {
            return Err(LogError::BadAnchor(anchor));
        }
        let from = anchor.undo_from;
        let anchored = anchor.redo == anchor.end;
        Ok(Self {
            log,
            seed: Seed::new(&log),
            anchor,
            anchored,
            next_segment: log.geometry.locate(from).0,
            next: Some(from),
            prev_crc: anchored.then_some(anchor.crc),
            end: LogEnd {
                end: from,
                prev_crc: anchor.crc,
                durable: from,
            },
            group: None,
            pending: 0..0,
            held: Vec::new(),
            crossed: Vec::new(),
            group_claim: (Lsn::ZERO, Lsn::ZERO),
            group_txn: None,
        })
    }

    /// Number of the segment to feed next.
    #[must_use]
    pub const fn next_segment(&self) -> u64 {
        self.next_segment
    }

    /// Where the log would end if no segment followed: what
    /// [`LogScanner::finish`] would return, without its checks and without
    /// raising `durable` to the end of the checkpoint.
    ///
    /// Whoever will continue the log uses it to decide which bytes to keep:
    /// those from the 4 KiB block that holds `durable`, or the checkpoint's
    /// end if that is higher, up to [`LogScanner::keep_until`]. Neither field ever moves
    /// down.
    #[must_use]
    pub const fn progress(&self) -> LogEnd {
        self.end
    }

    /// The end of the bytes that may still belong to the log: that of the
    /// segment just read if the chain of records goes on after it, even if
    /// the last group is not complete, otherwise `progress().end`.
    ///
    /// Moves down to `progress().end` when an incomplete group turns out to
    /// be the end of the log. Segments after that add nothing to keep. If
    /// there is no next segment, only [`LogScanner::finish`] finds that out,
    /// so what was kept must be cut at the end that it returns.
    #[must_use]
    pub const fn keep_until(&self) -> Lsn {
        match self.next {
            Some(next) => next,
            None => self.end.end,
        }
    }

    /// Bytes that the scanner holds: copies from the segments before.
    pub(crate) fn held(&self) -> usize {
        let pieces = self.held.iter().chain(&self.crossed);
        pieces.map(|piece| piece.bytes.len()).sum()
    }

    /// Bytes that [`LogScanner::carry`] will copy.
    pub(crate) fn pending(&self) -> usize {
        self.pending.len()
    }

    /// The part from the segments before of the group that began there and
    /// ended in the segment just read.
    pub(crate) fn crossed(&self) -> &[Piece] {
        &self.crossed
    }

    /// Reads one segment.
    ///
    /// # Arguments
    /// * `number` - the number in the file's name.
    /// * `file` - the whole file.
    /// * `visit` - called for every record of every complete group, in
    ///   order, once the group is complete. Fillers are not reported.
    ///
    /// # Errors
    /// [`LogError`] if the log is corrupt, or of a format this version does
    /// not read. The scanner must not be used after an error.
    ///
    /// # Complexity
    /// O(segment size) while the chain continues. After its end every
    /// 8-byte position is tried, and one that looks like a record costs a
    /// checksum of its length. Contents that look like records everywhere
    /// cost O(segment size · record size): about 0.4 s per MiB.
    ///
    /// Memory: what a group has in a segment is copied if it goes on in the
    /// next one, so a log whose groups never end is held in memory whole.
    pub fn segment(
        &mut self,
        number: u64,
        file: &[u8],
        visit: &mut dyn FnMut(&Record<'_>),
    ) -> Result<(), LogError> {
        self.read(number, file, visit)?;
        self.carry(file);
        Ok(())
    }

    /// [`LogScanner::segment`] without the copy, so that the caller can
    /// reserve [`LogScanner::pending`] bytes before it calls
    /// [`LogScanner::carry`].
    pub(crate) fn read(
        &mut self,
        number: u64,
        file: &[u8],
        visit: &mut dyn FnMut(&Record<'_>),
    ) -> Result<(), LogError> {
        debug_assert!(self.pending.is_empty(), "the last segment was not carried");
        self.crossed = Vec::new();
        if number != self.next_segment {
            return Err(LogError::MissingSegment(self.next_segment));
        }
        SegmentHeader::verify(file, &self.log, number)
            .map_err(|error| LogError::Segment { number, error })?;
        self.next_segment += 1;
        let stopped_at = match self.next {
            Some(next) => self.read_chain(next, number, file, visit)?,
            None => Some(SEGMENT_HEADER),
        };
        match stopped_at {
            Some(offset) => self.look_ahead(number, file, offset),
            None => Ok(()),
        }
    }

    /// Copies what the incomplete group has in `file`, the segment just
    /// read.
    pub(crate) fn carry(&mut self, file: &[u8]) {
        let range = std::mem::replace(&mut self.pending, 0..0);
        let start = self.log.geometry.segment_start(self.next_segment - 1);
        if let (Some(start), false) = (start, range.is_empty()) {
            self.held.push(Piece {
                start: Lsn::new(start.get() + (range.start - SEGMENT_HEADER) as u64),
                bytes: file[range].to_vec(),
            });
        }
    }

    /// Follows the chain from `at` to the end of the segment.
    ///
    /// # Returns
    /// The offset where the chain ended, or `None` if it may continue in the
    /// next segment.
    fn read_chain(
        &mut self,
        mut at: Lsn,
        number: u64,
        file: &[u8],
        visit: &mut dyn FnMut(&Record<'_>),
    ) -> Result<Option<usize>, LogError> {
        let geometry = self.log.geometry;
        if self.group.is_some() {
            self.group = Some(SEGMENT_HEADER);
        }
        let mut read_to = SEGMENT_HEADER;
        loop {
            at = geometry.normalize(at);
            let (segment, offset) = geometry.locate(at);
            if segment != number {
                self.next = Some(at);
                self.pending = self.group.map_or(0..0, |from| from..read_to);
                return Ok(None);
            }
            let record = Record::decode(self.seed, &file[offset..], at)
                .filter(|r| self.prev_crc.is_none_or(|crc| crc == r.prev_crc()));
            let Some(record) = record else {
                self.next = None;
                self.held = Vec::new();
                // Their writer knew that bytes after the end were durable.
                if self.group_claim.0 > self.end.end {
                    return Err(LogError::Lost {
                        end: self.end.end,
                        proof: self.group_claim.1,
                    });
                }
                return Ok(Some(offset));
            };
            at = record.end();
            read_to = offset + record.bytes().len();
            self.accept(&record, file, offset, visit)?;
            if !self.anchored && geometry.normalize(at) >= self.anchor.end {
                if geometry.normalize(at) != self.anchor.end || record.crc() != self.anchor.crc {
                    return Err(LogError::NotTheCheckpoint(self.anchor.end));
                }
                self.anchored = true;
            }
        }
    }

    /// Takes in one record of the chain.
    fn accept(
        &mut self,
        record: &Record<'_>,
        file: &[u8],
        offset: usize,
        visit: &mut dyn FnMut(&Record<'_>),
    ) -> Result<(), LogError> {
        let broken = |rule| LogError::Rule {
            at: record.start(),
            rule,
        };
        record.check().map_err(broken)?;
        self.prev_crc = Some(record.crc());
        // A writer claims normal positions only; others mean the same.
        let claim = self.log.geometry.normalize(record.durable_claim());
        if claim > self.group_claim.0 {
            self.group_claim = (claim, record.start());
        }
        if record.is_filler() {
            if self.group.is_none() {
                self.advance(record);
            } else if offset + record.bytes().len() != file.len() {
                return Err(broken(RuleError::FillerInGroup));
            }
            return Ok(());
        }
        if self.group.is_some() {
            if record.is_open() {
                return Err(broken(RuleError::OpenInGroup));
            }
            if record.is_checkpoint() {
                return Err(broken(RuleError::CheckpointInGroup));
            }
            if record.commit().is_some() {
                return Err(broken(RuleError::CommitInGroup));
            }
        }
        self.link(record).map_err(broken)?;
        // A group that began below the redo LSN has to end there: redo starts
        // between two groups.
        let redo = self.anchor.redo;
        if self.group.is_some() && record.start() >= redo && self.end.end < redo {
            return Err(broken(RuleError::RedoInGroup));
        }
        if !record.header().group_end {
            self.group.get_or_insert(offset);
            return Ok(());
        }
        if let Some(from) = self.group.take() {
            self.held
                .iter()
                .flat_map(Piece::records)
                .for_each(|r| visit(&r));
            let start = Lsn::new(record.start().get() - (offset - from) as u64);
            records(&file[from..offset], start).for_each(|r| visit(&r));
            if !self.held.is_empty() {
                self.crossed = std::mem::take(&mut self.held);
            }
        }
        visit(record);
        self.advance(record);
        Ok(())
    }

    /// Checks the transaction fields of a record against its position and
    /// its group: undo goes backwards, all records to undo in a group follow
    /// each other in one transaction, and a compensation is the only one.
    fn link(&mut self, record: &Record<'_>) -> Result<(), RuleError> {
        let header = record.header();
        if let Some(t) = header.txn {
            if t.prev >= record.start() {
                return Err(RuleError::PrevNotBelow);
            }
            if let Some((before, at)) = self.group_txn {
                let follows = t.txn == before.txn && t.prev == at;
                if !follows || t.compensation || before.compensation {
                    return Err(RuleError::TxnInGroup);
                }
            }
            self.group_txn = Some((t, record.start()));
        }
        if header.group_end {
            self.group_txn = None;
        }
        Ok(())
    }

    /// Moves the end of the log to the end of `record`.
    fn advance(&mut self, record: &Record<'_>) {
        self.end.end = self.log.geometry.normalize(record.end());
        self.end.prev_crc = record.crc();
        self.end.durable = self.end.durable.max(self.group_claim.0);
    }

    /// Searches the file from `offset` on for a record that proves that
    /// bytes after the end of the log were durable.
    fn look_ahead(&self, number: u64, file: &[u8], offset: usize) -> Result<(), LogError> {
        let Some(start) = self.log.geometry.segment_start(number) else {
            return Ok(()); // not reached: the header was verified
        };
        for at in (offset..file.len()).step_by(RECORD_ALIGN) {
            let lsn = Lsn::new(start.get() + (at - SEGMENT_HEADER) as u64);
            let end = self.end.end;
            if Record::decode_claiming_above(self.seed, &file[at..], lsn, end).is_some() {
                return Err(LogError::Lost { end, proof: lsn });
            }
        }
        Ok(())
    }

    /// Concludes the scan after the last existing segment.
    ///
    /// # Errors
    /// [`LogError`] if the log ends before the position it is known to have
    /// reached, or its first segment is missing.
    pub fn finish(mut self) -> Result<LogEnd, LogError> {
        let first = self.log.geometry.locate(self.anchor.undo_from).0;
        if self.next_segment == first {
            return Err(LogError::MissingSegment(first));
        }
        // The segments ended while the chain, with an open group, had not.
        if self.group_claim.0 > self.end.end {
            return Err(LogError::Lost {
                end: self.end.end,
                proof: self.group_claim.1,
            });
        }
        if self.end.end < self.anchor.end {
            return Err(LogError::TooShort {
                end: self.end.end,
                minimum: self.anchor.end,
            });
        }
        self.end.durable = self.end.durable.max(self.anchor.end);
        Ok(self.end)
    }
}

/// Why a log cannot be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogError {
    /// The manifest names a checkpoint that cannot exist.
    BadAnchor(Anchor),
    /// A segment file has a wrong header.
    Segment {
        /// Number in the file's name.
        number: u64,
        /// The check that failed.
        error: SegmentError,
    },
    /// This segment does not exist, although it must.
    MissingSegment(u64),
    /// An intact record breaks a rule of the format.
    Rule {
        /// Position of the record.
        at: Lsn,
        /// The rule.
        rule: RuleError,
    },
    /// Undo needs the record at this position, but no intact one is there.
    NoRecord(Lsn),
    /// Durable records are damaged: the log cannot be read beyond `end`, but
    /// a later record shows that it was durable beyond it.
    Lost {
        /// Where the readable log ends.
        end: Lsn,
        /// Position of a record that proves it.
        proof: Lsn,
    },
    /// The record that ends here is not the checkpoint record the manifest
    /// names: a write was lost, and older records are in its place.
    NotTheCheckpoint(Lsn),
    /// The log ends before the last checkpoint.
    TooShort {
        /// Where the readable log ends.
        end: Lsn,
        /// Where it must reach.
        minimum: Lsn,
    },
}

impl fmt::Display for LogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Segment { number, error } => write!(f, "wal/{}: {error}", file_name(*number)),
            Self::NoRecord(at) => write!(f, "no intact WAL record at LSN {}", at.get()),
            Self::MissingSegment(number) => write!(f, "wal/{}: missing", file_name(*number)),
            Self::Rule { at, rule } => write!(f, "WAL record at LSN {}: {rule}", at.get()),
            Self::Lost { end, proof } => write!(
                f,
                "the WAL is damaged at or after LSN {}: the record at LSN {} shows that it was durable beyond that",
                end.get(),
                proof.get()
            ),
            Self::BadAnchor(a) => write!(
                f,
                "impossible checkpoint in the manifest: undo from LSN {}, redo LSN {}, end LSN {}",
                a.undo_from.get(),
                a.redo.get(),
                a.end.get()
            ),
            Self::NotTheCheckpoint(at) => write!(
                f,
                "the WAL does not contain the last checkpoint, which ended at LSN {}",
                at.get()
            ),
            Self::TooShort { end, minimum } => write!(
                f,
                "the WAL ends at LSN {}, before the last checkpoint's end at LSN {}",
                end.get(),
                minimum.get()
            ),
        }
    }
}

impl std::error::Error for LogError {}

impl SqlError for LogError {
    fn sqlstate(&self) -> SqlState {
        match self {
            Self::Segment { error, .. } if error.is_unsupported() => {
                SqlState::FEATURE_NOT_SUPPORTED
            }
            _ => SqlState::DATA_CORRUPTED,
        }
    }

    fn hint(&self) -> Option<&str> {
        Some(if self.sqlstate() == SqlState::FEATURE_NOT_SUPPORTED {
            "open the database with the Columnite version that wrote it"
        } else {
            "restore the database from a backup; do not delete WAL or manifest files"
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{MAX_RECORD, RECORD_HEADER, RecordHeader, append_filler, stamp};
    use crate::testlog::{LOG, SMALL, TestLog, rec, scan};
    use proptest::prelude::*;

    const DATA: u64 = (128 << 10) - 4096;

    /// Three batches: an open record, then two groups, then one group.
    fn three_batches() -> (TestLog, Lsn, Lsn, Lsn) {
        let mut log = TestLog::new();
        log.open(1);
        let a = log.flush();
        log.group(&[b"one", b"two"]);
        log.group(&[b"three"]);
        let b = log.flush();
        log.group(&[b"four", &[0x5A; 5000]]);
        let c = log.flush();
        (log, a, b, c)
    }

    #[test]
    fn reads_complete_groups() {
        let (log, _, b, c) = three_batches();
        let (end, bodies) = scan(&log, TestLog::start(), TestLog::start()).unwrap();
        assert_eq!(end.end, c);
        assert_eq!(end.durable, b, "the last batch claims the one before it");
        assert_eq!(end.prev_crc, log.prev_crc());
        assert_eq!(bodies.len(), 6);
        assert_eq!(&bodies[1][..3], b"one");
        assert_eq!(&bodies[5][..5000], &[0x5A; 5000]);
        // From the middle, as after a checkpoint.
        let (end, bodies) = scan(&log, b, c).unwrap();
        assert_eq!((end.end, end.durable, bodies.len()), (c, c, 2));
    }

    /// Reading starts at `undo_from`, also in an earlier segment than redo,
    /// and the checkpoint's checksum covers all of it.
    #[test]
    fn reads_from_undo_from() {
        let mut log = TestLog::new();
        log.open(1);
        let first = log.flush();
        log.group(&[b"old"]);
        log.fill_segment_leaving(4096);
        log.group(&[&[1; 6000]]);
        let redo = log.flush();
        log.group(&[b"new"]);
        let end = log.flush();
        assert!(log.segments() == 2 && SMALL.locate(redo).0 == 2);
        let anchor = Anchor {
            undo_from: first,
            ..log.anchor(redo, end)
        };
        let run = |log: &TestLog, anchor, from: usize| {
            let (mut s, mut starts) = (LogScanner::new(LOG, anchor)?, Vec::new());
            for n in from..log.segments() {
                let mut visit = |r: &Record<'_>| starts.push(r.start());
                s.segment(n as u64 + 1, log.file(n), &mut visit)?;
            }
            s.finish().map(|end| (end.end, starts))
        };
        let (got, starts) = run(&log, anchor, 0).unwrap();
        assert_eq!((got, starts[0]), (end, first));
        assert!(starts.contains(&redo));
        let missing = Err(LogError::MissingSegment(1));
        assert_eq!(run(&log, anchor, 2), missing);
        // Damage below the redo LSN counts.
        let mut hurt = log.clone();
        hurt.flip(first.get() + 24, 1);
        assert!(run(&hurt, anchor, 0).is_err());
        let above = Anchor {
            undo_from: Lsn::new(redo.get() + 8),
            ..anchor
        };
        assert_eq!(run(&log, above, 0), Err(LogError::BadAnchor(above)));
        let new = Anchor {
            undo_from: first,
            ..Anchor::new_log(TestLog::start())
        };
        assert!(!new.is_possible(SMALL));
    }

    #[test]
    fn a_group_does_not_reach_across_the_redo_lsn() {
        let mut log = TestLog::new();
        log.open(1);
        let from = log.flush();
        log.group(&[b"one", b"two"]);
        let end = log.flush();
        let redo = Lsn::new(from.get() + 32);
        let anchor = Anchor {
            undo_from: from,
            ..log.anchor(redo, end)
        };
        let mut s = LogScanner::new(LOG, anchor).unwrap();
        let rule = RuleError::RedoInGroup;
        let broken = Err(LogError::Rule { at: redo, rule });
        assert_eq!(s.segment(1, log.file(0), &mut |_| {}), broken);
    }

    /// Transaction fields against the place of the record and its group.
    #[test]
    fn transaction_records_belong_together() {
        const FIRST: u64 = DATA + 32; // after the open record
        // Transaction (0: none), prev, compensation, end of the group. Each
        // record has 48 bytes, or 32 without a transaction.
        type R = (u64, u64, bool, bool);
        let run = |records: &[R]| {
            let mut log = TestLog::new();
            log.open(1);
            for &(txn, prev, compensation, group_end) in records {
                let txn = (txn != 0).then_some(TxnFields {
                    txn,
                    prev: Lsn::new(prev),
                    compensation,
                });
                let header = RecordHeader {
                    rm: 9,
                    kind: 1,
                    group_end,
                    txn,
                    ..RecordHeader::OPEN
                };
                let mut r = Vec::new();
                header.append_to(b"x", &mut r).unwrap();
                log.raw(r, None);
            }
            let mut s = LogScanner::new(LOG, Anchor::new_log(TestLog::start())).unwrap();
            match s.segment(1, log.file(0), &mut |_| {}) {
                Ok(()) => Ok(()),
                Err(LogError::Rule { rule, .. }) => Err(rule),
                Err(e) => panic!("{e}"),
            }
        };
        let two = FIRST + 48;
        // A move, with a record between that nobody undoes.
        assert_eq!(
            run(&[(5, 0, false, false), (5, FIRST, false, true)]),
            Ok(())
        );
        let split = [
            (5, 0, false, false),
            (0, 0, false, false),
            (5, FIRST, false, true),
        ];
        assert_eq!(run(&split), Ok(()));
        // Groups of several transactions, and a compensation.
        let groups = [(5, 0, false, true), (6, 0, false, true), (5, 0, true, true)];
        assert_eq!(run(&groups), Ok(()));
        for bad in [FIRST, FIRST + 8, two] {
            let rule = Err(RuleError::PrevNotBelow);
            assert_eq!(run(&[(5, bad, false, true)]), rule);
        }
        for second in [
            (6, FIRST, false, true), // another transaction
            (5, 0, false, true),     // does not follow
            (5, FIRST, true, true),
        ] {
            let got = run(&[(5, 0, false, false), second]);
            assert_eq!(got, Err(RuleError::TxnInGroup), "{second:?}");
        }
        let after = [(5, 0, true, false), (5, FIRST, false, true)];
        assert_eq!(run(&after), Err(RuleError::TxnInGroup));
    }

    #[test]
    fn a_commit_is_a_group_of_its_own() {
        for (inside, want) in [(false, None), (true, Some(RuleError::CommitInGroup))] {
            let mut log = TestLog::new();
            log.open(1);
            log.raw(crate::testlog::rec(b"x", !inside), None);
            let header = RecordHeader {
                rm: crate::record::RM_TXN,
                kind: crate::record::KIND_COMMIT,
                txn: Some(TxnFields {
                    txn: 5,
                    prev: Lsn::ZERO,
                    compensation: false,
                }),
                ..RecordHeader::OPEN
            };
            let mut r = Vec::new();
            header.append_to(&6u64.to_le_bytes(), &mut r).unwrap();
            log.raw(r, None);
            let mut s = LogScanner::new(LOG, Anchor::new_log(TestLog::start())).unwrap();
            let got = s.segment(1, log.file(0), &mut |_| {}).err();
            let rule = got.map(|e| match e {
                LogError::Rule { rule, .. } => rule,
                e => panic!("{e}"),
            });
            assert_eq!(rule, want);
        }
    }

    #[test]
    fn an_empty_log() {
        let log = TestLog::new();
        let start = TestLog::start();
        let (end, bodies) = scan(&log, start, start).unwrap();
        assert_eq!((end.end, end.prev_crc, end.durable), (start, 0, start));
        assert!(bodies.is_empty());
    }

    /// Every flipped bit of every batch but the last is reported; in the
    /// last batch it shortens the log, never below the batch's start.
    #[test]
    fn damage_is_corruption_except_in_the_last_batch() {
        let (log, _, b, c) = three_batches();
        let group = Lsn::new(b.get() + 32 + 5024);
        let len = (c.get() - TestLog::start().get()) * 8;
        for bit in (0..len).step_by(7) {
            let mut hurt = log.clone();
            hurt.flip(TestLog::start().get() + bit / 8, 1 << (bit % 8));
            let got = scan(&hurt, TestLog::start(), TestLog::start());
            if bit / 8 < b.get() - TestLog::start().get() {
                assert!(matches!(got, Err(LogError::Lost { .. })), "{bit}: {got:?}");
            } else {
                let end = got.unwrap().0.end;
                // Damage in the last filler leaves the group before it.
                assert!(end == b || end == group, "{bit}: {end:?}");
                // A checkpoint at the end makes it visible.
                let got = scan(&hurt, TestLog::start(), c);
                assert_eq!(got, Err(LogError::TooShort { end, minimum: c }));
            }
        }
    }

    /// Any subset of the last batch's blocks may be missing after a crash;
    /// the log then ends at a group's end and is never called corrupt.
    #[test]
    fn a_torn_batch_is_a_torn_tail() {
        let (log, _, b, c) = three_batches();
        let blocks = (c.get() - b.get()) / 4096;
        assert_eq!(blocks, 2);
        for mask in 0..1u32 << blocks {
            let mut torn = log.clone();
            for k in (0..blocks).filter(|k| mask & 1 << k != 0) {
                torn.zero(b.get() + k * 4096, 4096);
            }
            let end = scan(&torn, TestLog::start(), b).unwrap().0;
            assert_eq!(end.end, if mask == 0 { c } else { b });
        }
    }

    /// EGM finding: a batch that ends 8 to 24 bytes before a segment's end
    /// ends at the start of the next one. With two names for that position,
    /// a torn batch after it was taken for corruption.
    #[test]
    fn a_batch_that_ends_just_before_a_segment_end() {
        for left in [8u64, 16, 24, 32] {
            let mut log = TestLog::new();
            log.open(1);
            log.fill_segment_leaving(left);
            let full = log.flush();
            let next = Lsn::new(2 * DATA);
            assert_eq!(full, next, "{left}");
            log.group(&[&[1; 5000]]);
            log.group(&[b"intact, and claims the end of the batch before"]);
            log.flush();
            let mut torn = log.clone();
            torn.zero(next.get(), 4096);
            let end = scan(&torn, TestLog::start(), TestLog::start()).unwrap().0;
            assert_eq!(end.end, next, "{left}");
        }
    }

    #[test]
    fn groups_cross_segments() {
        let mut log = TestLog::new();
        log.open(1);
        let body = vec![3u8; 30_000];
        let group: Vec<&[u8]> = vec![&body; 11]; // 330 KB: four segments
        log.group(&group);
        let end = log.flush();
        assert!(log.segments() >= 3);
        let (got, bodies) = scan(&log, TestLog::start(), end).unwrap();
        assert_eq!((got.end, bodies.len()), (end, 12));
        // Without its last segment the group is incomplete: all of it goes.
        let mut cut = log.clone();
        cut.pop_segment();
        let (got, bodies) = scan(&cut, TestLog::start(), TestLog::start()).unwrap();
        assert_eq!(bodies.len(), 1);
        assert!(got.end.get() < TestLog::start().get() + 64);
    }

    /// An incomplete group whose records claim more than what precedes it
    /// was durable, so its missing part was, too.
    #[test]
    fn an_incomplete_group_with_a_high_claim_is_corruption() {
        for segments_end in [false, true] {
            let mut log = TestLog::new();
            log.open(1);
            log.raw(rec(b"half", false), None);
            let at = log.position();
            if segments_end {
                // The chain continues to the end of the only segment.
                log.raw(rec(b"second", false), Some(at));
                while log.position().get() < 2 * DATA {
                    let left = 2 * DATA - log.position().get();
                    let body =
                        vec![0; usize::try_from(left).unwrap().min(MAX_RECORD) - RECORD_HEADER];
                    log.raw(rec(&body, false), None);
                }
                assert_eq!(log.segments(), 1);
            } else {
                log.raw(rec(b"second", false), Some(at));
            }
            let got = scan(&log, TestLog::start(), TestLog::start());
            assert!(matches!(got, Err(LogError::Lost { .. })), "{got:?}");
        }
    }

    /// Two crashes: what the first run left behind is neither taken for new
    /// records nor for a proof of corruption.
    #[test]
    fn leftovers_of_an_earlier_run() {
        let (log, _, b, _) = three_batches();
        let mut second = log.clone();
        second.zero(b.get(), 4096); // first crash: the batch's head is lost
        let end = scan(&second, TestLog::start(), b).unwrap().0;
        assert_eq!(end.end, b);
        second.resume(&end);
        second.open(2);
        let opened = second.flush();
        assert_eq!(opened.get(), b.get() + 4096);
        // Second crash, with block 2 of the first run's batch still there.
        let got = scan(&second, TestLog::start(), b).unwrap().0;
        assert_eq!(got.end, opened);
        // The same if the open record itself was torn.
        second.zero(b.get(), 4096);
        assert_eq!(scan(&second, TestLog::start(), b).unwrap().0.end, b);
    }

    #[test]
    fn missing_segments() {
        let mut log = TestLog::new();
        log.open(1);
        for _ in 0..12 {
            log.group(&[&vec![1; 30_000]]);
        }
        log.flush();
        assert!(log.segments() >= 3);
        let mut s = LogScanner::new(LOG, Anchor::new_log(TestLog::start())).unwrap();
        assert_eq!(s.next_segment(), 1);
        s.segment(1, log.file(0), &mut |_| {}).unwrap();
        assert_eq!(
            s.segment(3, log.file(2), &mut |_| {}),
            Err(LogError::MissingSegment(2))
        );
        let s = LogScanner::new(LOG, Anchor::new_log(TestLog::start())).unwrap();
        assert_eq!(s.finish(), Err(LogError::MissingSegment(1)));
        // A segment under another's name.
        let mut s = LogScanner::new(LOG, Anchor::new_log(TestLog::start())).unwrap();
        assert_eq!(
            s.segment(1, log.file(1), &mut |_| {}),
            Err(LogError::Segment {
                number: 1,
                error: SegmentError::WrongNumber(2)
            })
        );
    }

    #[test]
    fn broken_rules_are_corruption() {
        let filler = || {
            let mut r = Vec::new();
            append_filler(24, &mut r);
            r
        };
        let open = || {
            let mut r = Vec::new();
            RecordHeader::OPEN.append_to(&[9; 8], &mut r).unwrap();
            r
        };
        let checkpoint = || {
            let mut r = Vec::new();
            RecordHeader::CHECKPOINT.append_to(b"c", &mut r).unwrap();
            r
        };
        for (record, want) in [
            (filler(), RuleError::FillerInGroup),
            (open(), RuleError::OpenInGroup),
            (checkpoint(), RuleError::CheckpointInGroup),
            (
                {
                    let mut r = rec(b"", true);
                    r[18] |= 1 << 5;
                    r
                },
                RuleError::UnknownFlags(1 | 1 << 5),
            ),
        ] {
            let mut log = TestLog::new();
            log.raw(rec(b"half", false), None);
            let at = log.position();
            log.raw(record, None);
            let e = scan(&log, TestLog::start(), TestLog::start()).unwrap_err();
            assert_eq!(e, LogError::Rule { at, rule: want });
        }
    }

    #[test]
    fn a_checkpoint_is_a_group_of_its_own() {
        let mut log = TestLog::new();
        log.group(&[b"before"]);
        let mut r = Vec::new();
        RecordHeader::CHECKPOINT.append_to(b"c", &mut r).unwrap();
        log.raw(r, None);
        log.group(&[b"after"]);
        log.flush();
        let (_, bodies) = scan(&log, TestLog::start(), TestLog::start()).unwrap();
        assert_eq!(bodies.len(), 3);
        assert_eq!(bodies[1][0], b'c');
    }

    /// An incomplete group's claim does not count: the bytes from the claim
    /// of the last complete one on are still needed.
    #[test]
    fn progress_ignores_an_incomplete_group() {
        let (mut log, _, b, c) = three_batches();
        log.raw(rec(b"half", false), None);
        let mut s = LogScanner::new(LOG, Anchor::new_log(TestLog::start())).unwrap();
        assert_eq!(s.progress().end, TestLog::start());
        s.segment(1, log.file(0), &mut |_| {}).unwrap();
        assert_eq!((s.progress().end, s.progress().durable), (c, b));
    }

    #[test]
    fn errors_name_the_place_and_the_class() {
        let unsupported = LogError::Segment {
            number: 26,
            error: SegmentError::UnknownFormat(3),
        };
        assert_eq!(unsupported.sqlstate(), SqlState::FEATURE_NOT_SUPPORTED);
        assert!(unsupported.hint().unwrap().contains("version"));
        assert!(unsupported.to_string().contains("wal/000000000000001a.wal"));
        for (e, text) in [
            (LogError::MissingSegment(2), "0002.wal: missing"),
            (LogError::NotTheCheckpoint(Lsn::new(44)), "LSN 44"),
            (LogError::BadAnchor(Anchor::new_log(Lsn::new(45))), "LSN 45"),
            (
                LogError::Rule {
                    at: Lsn::new(77),
                    rule: RuleError::BadOpen,
                },
                "LSN 77",
            ),
            (
                LogError::Lost {
                    end: Lsn::new(5),
                    proof: Lsn::new(9),
                },
                "LSN 9",
            ),
            (
                LogError::TooShort {
                    end: Lsn::new(5),
                    minimum: Lsn::new(8),
                },
                "LSN 8",
            ),
        ] {
            assert_eq!(e.sqlstate(), SqlState::DATA_CORRUPTED);
            assert!(e.hint().unwrap().contains("backup"));
            assert!(e.to_string().contains(text), "{e}");
        }
    }

    /// The seed keeps user data from passing for a record, even where it is
    /// a perfect record of another database.
    #[test]
    fn user_data_cannot_prove_corruption() {
        let mut log = TestLog::new();
        log.open(1);
        let a = log.flush();
        let other = LogId {
            cluster_id: [0xEE; 16],
            ..LOG
        };
        let mut body = Vec::new();
        for k in 0..100u64 {
            // Each one is valid at its position, and claims that position.
            let at = Lsn::new(a.get() + RECORD_HEADER as u64 + k * 32);
            let mut r = rec(b"forged!!", true);
            stamp(Seed::new(&other), &mut r, at, 0, at);
            body.extend_from_slice(&r);
        }
        log.group(&[&body]);
        log.flush();
        log.flip(a.get() + 20, 1); // tear the record around them
        let end = scan(&log, TestLog::start(), a).unwrap().0;
        assert_eq!(end.end, a);
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(200))]

        /// Random batches, then a crash that loses any blocks of the last
        /// batch: exactly the groups before the first loss survive, whole.
        #[test]
        fn a_crash_keeps_a_prefix_of_groups(
            batches in proptest::collection::vec(
                proptest::collection::vec(
                    proptest::collection::vec(0usize..20_000, 1..5), 1..5), 1..6),
            lost in proptest::collection::vec(any::<u16>(), 0..4),
        ) {
            let mut log = TestLog::new();
            log.open(1);
            let mut durable = log.flush();
            let mut ends = vec![(durable, 1)];
            let mut records = 1;
            let mut before_last = durable;
            for batch in &batches {
                before_last = durable;
                for group in batch {
                    let bodies: Vec<Vec<u8>> = group.iter().map(|&n| vec![n.to_le_bytes()[0] | 1; n]).collect();
                    log.group(&bodies.iter().map(Vec::as_slice).collect::<Vec<_>>());
                    records += group.len();
                    ends.push((log.position(), records));
                }
                durable = log.flush();
            }
            let blocks = (durable.get() - before_last.get()).div_ceil(4096);
            let mut first_lost = durable;
            for l in &lost {
                let at = before_last.get() + u64::from(*l) % blocks * 4096;
                if log.zero(at, 4096) {
                    first_lost = first_lost.min(Lsn::new(at));
                }
            }
            let (end, bodies) = scan(&log, TestLog::start(), before_last).unwrap();
            let survivors = ends.iter().rfind(|(e, _)| *e <= first_lost).unwrap();
            prop_assert_eq!(bodies.len(), survivors.1);
            prop_assert!(end.end >= SMALL.normalize(survivors.0));
            prop_assert!(end.durable >= before_last && end.durable <= end.end);
        }

        /// No input makes the scanner panic or run away.
        #[test]
        fn any_bytes_are_safe(
            junk in proptest::collection::vec(any::<u8>(), 1..4000),
            at in 0usize..120_000,
        ) {
            let mut log = TestLog::new();
            log.open(1);
            log.flush();
            let at = TestLog::start().get() + (at as u64).min(DATA - 4000);
            log.write(at, &junk);
            let _ = scan(&log, TestLog::start(), TestLog::start());
        }
    }

    #[test]
    fn other_geometries() {
        let g = Geometry::new(256 << 10).unwrap();
        let log = LogId { geometry: g, ..LOG };
        let redo = g.segment_start(5).unwrap();
        let end = Lsn::new(redo.get() + 64);
        let s = LogScanner::new(
            log,
            Anchor {
                undo_from: redo,
                redo,
                end,
                crc: 1,
            },
        )
        .unwrap();
        assert_eq!(s.next_segment(), 5);
    }

    /// Run 1's torn batch leaves an intact block B2 behind. Run 2 opens in B1,
    /// checkpoints with R = B2, and the write of B2 is lost. The stale block is
    /// read from R, where `prev_crc` is not checked.
    fn stale_block_at_redo(later_batches: usize) -> (TestLog, Lsn, Lsn) {
        let mut log = TestLog::new();
        log.open(1);
        let d = log.flush();
        log.group(&[&vec![1; 4096 - 24]]); // exactly block B1
        log.group(&[b"never acknowledged"]); // block B2, with its filler
        log.flush();
        log.zero(d.get(), 4096); // power loss: B1 did not reach the disk
        let end = scan(&log, TestLog::start(), d).unwrap().0;
        assert_eq!(end.end, d);
        let stale = log.clone();
        log.resume(&end);
        log.open(2);
        let redo = log.flush();
        assert_eq!(redo.get(), d.get() + 4096);
        // As long as the stale group: only the checksum tells them apart.
        log.group(&[b"checkpoint, synced"]);
        let minimum = log.position();
        log.flush();
        for _ in 0..later_batches {
            log.group(&[b"acknowledged, in a later batch"]);
            log.flush();
        }
        assert_eq!(
            scan(&log, redo, minimum).unwrap().1.len(),
            1 + later_batches
        );
        // The device loses the checkpoint's block.
        let (s, o) = SMALL.locate(redo);
        let old = stale.file(usize::try_from(s - 1).unwrap())[o..o + 4096].to_vec();
        log.write(redo.get(), &old);
        (log, redo, minimum)
    }

    #[test]
    fn s4_lost_write_below_the_minimum() {
        let (log, redo, minimum) = stale_block_at_redo(0);
        let got = scan(&log, redo, minimum);
        assert!(got.is_err(), "stale records accepted: {got:?}");
    }

    #[test]
    fn s4_lost_write_before_a_later_batch() {
        let (log, redo, minimum) = stale_block_at_redo(1);
        let got = scan(&log, redo, minimum);
        assert!(got.is_err(), "stale records accepted: {got:?}");
    }

    #[test]
    fn s4_lost_write_before_two_later_batches() {
        let (log, redo, minimum) = stale_block_at_redo(2);
        let got = scan(&log, redo, minimum);
        assert_eq!(got, Err(LogError::NotTheCheckpoint(minimum)));
    }

    #[test]
    fn anchor_must_name_a_record() {
        let mut log = TestLog::new();
        log.open(1);
        let a = log.flush();
        log.group(&[b"x"]);
        let end = log.position();
        log.flush();
        let good = log.anchor(a, end);
        let run = |anchor| {
            let mut s = LogScanner::new(LOG, anchor)?;
            s.segment(1, log.file(0), &mut |_| {})?;
            s.finish()
        };
        assert!(run(good).is_ok());
        for bad in [
            Anchor {
                crc: !good.crc,
                ..good
            },
            // No record ends there.
            Anchor {
                end: Lsn::new(end.get() - 8),
                ..good
            },
        ] {
            assert_eq!(run(bad), Err(LogError::NotTheCheckpoint(bad.end)));
        }
        let start = TestLog::start();
        let at = |lsn: Lsn, add: u64| Lsn::new(lsn.get() + add);
        for (redo, end, crc) in [
            (end, a, good.crc),        // end before redo
            (a, a, good.crc),          // nothing between, not a new log
            (start, start, 1),         // a new log links to 0
            (at(a, 1), end, good.crc), // not multiples of 8
            (a, at(end, 4), good.crc),
            (Lsn::ZERO, end, good.crc), // segment 0 does not exist
            (Lsn::new(start.get() - 40), end, good.crc),
            (Lsn::new(start.get() - 8), end, good.crc), // not normal
            (a, Lsn::new(2 * DATA - 24), good.crc),
        ] {
            let bad = Anchor {
                undo_from: redo,
                redo,
                end,
                crc,
            };
            assert_eq!(run(bad), Err(LogError::BadAnchor(bad)));
        }
    }

    /// Anchors around the last segment that can exist. The
    /// scanner takes a possible one and reads without a panic; positions
    /// beyond it are refused.
    #[test]
    fn anchor_at_the_largest_lsn() {
        for size in [128 << 10, 132 << 10, 64 << 20, 1 << 30] {
            let g = Geometry::new(size).unwrap();
            let log = LogId { geometry: g, ..LOG };
            let mut last = u64::MAX / g.data_len();
            while g.segment_start(last).is_none() {
                last -= 1;
            }
            let start = g.segment_start(last).unwrap().get();
            let beyond = start + g.data_len();
            for end in [start + 8, start + 64, beyond - 32] {
                for redo in [start - g.data_len(), start - 32, start] {
                    let anchor = Anchor {
                        undo_from: Lsn::new(redo),
                        redo: Lsn::new(redo),
                        end: Lsn::new(end),
                        crc: 1,
                    };
                    let mut s = LogScanner::new(log, anchor).unwrap();
                    while s.next_segment() <= last && size < 1 << 20 {
                        let number = s.next_segment();
                        let mut file = SegmentHeader::new(log, number).unwrap().encode();
                        file.resize(g.segment_size(), 0);
                        s.segment(number, &file, &mut |_| {}).unwrap();
                    }
                    assert!(s.finish().is_err());
                }
            }
            for at in (beyond..=u64::MAX).step_by(8).take(40_000) {
                for (redo, end) in [(start, at), (at, at), (at, u64::MAX), (at, start)] {
                    if (redo, end) == (start, beyond) {
                        continue; // the end of a log that filled the last segment
                    }
                    let anchor = Anchor {
                        undo_from: Lsn::new(redo),
                        redo: Lsn::new(redo),
                        end: Lsn::new(end),
                        crc: 0,
                    };
                    assert!(!anchor.is_possible(g), "{size} {anchor:?}");
                    assert!(LogScanner::new(log, anchor).is_err());
                }
            }
        }
    }

    /// Anchors at a segment's end and at the largest LSN, for both standard
    /// non-power-of-two `data_len` (`SMALL`, 128 KiB) and `S = 33 * 4096` where
    /// `data_len = 2^17` divides `2^64` evenly: the last normal position of
    /// `k_max` scans without panic or overflow, and the start of `k_max + 1`
    /// is accepted only as the end, where a log that filled `k_max` ends.
    #[test]
    fn anchors_at_last_possible_segment_end_and_largest_lsn() {
        let pow2_data = Geometry::new(33 * 4096).unwrap(); // data_len = 131_072 = 2^17
        for g in [SMALL, pow2_data, Geometry::DEFAULT] {
            let d = g.data_len();
            let start1 = g.segment_start(1).unwrap();
            let k_max = (u64::MAX / d) - 1;
            let k_max_start = g.segment_start(k_max).unwrap().get();
            assert!(g.segment_start(k_max + 1).is_none());
            let unaddressable_start = (k_max + 1) * d;
            let last_normal = unaddressable_start - 32;

            // Valid extremes: creation, CRC=0 checkpoint, segment-1 end-32, and k_max end-32.
            for good in [
                Anchor::new_log(start1),
                Anchor {
                    undo_from: start1,
                    redo: start1,
                    end: Lsn::new(start1.get() + 32),
                    crc: 0,
                },
                Anchor {
                    undo_from: Lsn::new(2 * d - 32),
                    redo: Lsn::new(2 * d - 32),
                    end: Lsn::new(2 * d),
                    crc: 7,
                },
                Anchor {
                    undo_from: Lsn::new(k_max_start),
                    redo: Lsn::new(k_max_start),
                    end: Lsn::new(last_normal),
                    crc: 0,
                },
                Anchor {
                    undo_from: Lsn::new(last_normal - 32),
                    redo: Lsn::new(last_normal - 32),
                    end: Lsn::new(last_normal),
                    crc: u32::MAX,
                },
                // A log that filled k_max ends where k_max + 1 would start
                // (review 3A); only the end may lie there.
                Anchor {
                    undo_from: Lsn::new(last_normal - 32),
                    redo: Lsn::new(last_normal - 32),
                    end: Lsn::new(unaddressable_start),
                    crc: 1,
                },
            ] {
                assert!(good.is_possible(g), "{g:?} {good:?}");
                let log = LogId { geometry: g, ..LOG };
                assert!(LogScanner::new(log, good).is_ok(), "{g:?} {good:?}");
            }

            // Invalid extremes near segment boundaries and u64::MAX.
            for (r, m, c) in [
                (0, start1.get() + 32, 1),
                (d - 32, start1.get() + 32, 1),
                (start1.get(), 2 * d - 24, 1),
                (start1.get(), 2 * d - 16, 1),
                (start1.get(), 2 * d - 8, 1),
                (last_normal, last_normal, 0),
                (last_normal - 32, unaddressable_start - 24, 1),
                (last_normal - 32, unaddressable_start - 16, 1),
                (last_normal - 32, unaddressable_start - 8, 1),
                (unaddressable_start, unaddressable_start + 32, 1),
                (start1.get(), !7, 1),
                (start1.get(), u64::MAX, 1),
                (u64::MAX, u64::MAX, 0),
            ] {
                let bad = Anchor {
                    undo_from: Lsn::new(r),
                    redo: Lsn::new(r),
                    end: Lsn::new(m),
                    crc: c,
                };
                assert!(!bad.is_possible(g), "accepted bad anchor {g:?} {bad:?}");
                let log = LogId { geometry: g, ..LOG };
                assert_eq!(
                    LogScanner::new(log, bad).unwrap_err(),
                    LogError::BadAnchor(bad)
                );
            }
        }
    }

    /// A checkpoint that ends 32 bytes before the end of the last segment that
    /// can exist, and one record after it.
    #[test]
    fn the_last_possible_segment_is_read_to_its_end() {
        let pow2_data = Geometry::new(33 * 4096).unwrap();
        for g in [SMALL, pow2_data] {
            let log = LogId { geometry: g, ..LOG };
            let seed = Seed::new(&log);
            let d = g.data_len();
            let k_max = (u64::MAX / d) - 1;
            let last_normal = (k_max + 1) * d - 32;
            let ckpt_at = last_normal - 32;

            let mut file = SegmentHeader::new(log, k_max).unwrap().encode();
            file.resize(g.segment_size(), 0);

            let mut r1 = Vec::new();
            RecordHeader::CHECKPOINT
                .append_to(&[0xAA; 8], &mut r1)
                .unwrap();
            let c1 = stamp(seed, &mut r1, Lsn::new(ckpt_at), 0, Lsn::new(ckpt_at));
            let off1 = g.locate(Lsn::new(ckpt_at)).1;
            file[off1..off1 + 32].copy_from_slice(&r1);

            let mut r2 = Vec::new();
            RecordHeader::OPEN.append_to(&[0xBB; 8], &mut r2).unwrap();
            let c2 = stamp(
                seed,
                &mut r2,
                Lsn::new(last_normal),
                c1,
                Lsn::new(last_normal),
            );
            let off2 = g.locate(Lsn::new(last_normal)).1;
            file[off2..off2 + 32].copy_from_slice(&r2);

            let anchor = Anchor {
                undo_from: Lsn::new(ckpt_at),
                redo: Lsn::new(ckpt_at),
                end: Lsn::new(last_normal),
                crc: c1,
            };
            let mut scanner = LogScanner::new(log, anchor).unwrap();
            assert_eq!(scanner.next_segment(), k_max);
            let mut count = 0usize;
            scanner.segment(k_max, &file, &mut |_| count += 1).unwrap();
            let end = scanner.finish().unwrap();
            assert_eq!(count, 2);
            assert_eq!(end.end, Lsn::new((k_max + 1) * d));
            assert_eq!(end.prev_crc, c2);
        }
    }

    /// The shortest room for an open record: a group that began there is lost,
    /// and the open record takes exactly the rest of the segment. With one
    /// record less room, a filler that is the same in every opening would come
    /// first, and the open record of an interrupted opening could follow it.
    #[test]
    fn s4_open_record_in_the_last_32_bytes() {
        let mut log = TestLog::new();
        log.open(1);
        log.fill_segment_leaving(4096);
        let d = log.flush();
        log.fill_segment_leaving(32);
        let e = log.position();
        assert_eq!(e.get(), 2 * DATA - 32);
        log.group(&[b"", b"continues in segment 2"]);
        log.flush();
        log.zero(2 * DATA, 4096); // power loss: segment 2's block is lost
        let end = scan(&log, TestLog::start(), d).unwrap().0;
        assert_eq!((end.end, end.durable), (e, d));
        log.resume(&end);
        log.open(2);
        assert_eq!(log.position().get(), 2 * DATA);
        assert_eq!(log.flush().get(), 2 * DATA);
        log.group(&[b"acknowledged"]);
        let all = log.flush();
        assert_eq!(scan(&log, TestLog::start(), d).unwrap().0.end, all);
        // Damage in the open record: the batch after it proves the loss.
        log.flip(e.get() + 25, 1);
        let got = scan(&log, TestLog::start(), d);
        assert!(matches!(got, Err(LogError::Lost { .. })), "{got:?}");
    }

    /// Damage in every byte from R to M, for a checkpoint
    /// that ends 0 to 32 bytes before a segment's end.
    #[test]
    fn s4_everything_between_redo_and_minimum() {
        for left in [0u64, 8, 16, 24, 32, 40, 4096] {
            let mut log = TestLog::new();
            log.open(1);
            log.fill_segment_leaving(12288);
            log.flush();
            let redo = log.position();
            log.group(&[&[1; 1000], &[2; 3072]]);
            // The last record is the checkpoint.
            if left == 0 {
                log.fill_segment_leaving(1024);
                log.raw(rec(&[7; 1000], true), None);
            } else {
                log.fill_segment_leaving(left);
            }
            let end = log.position();
            let physical = 2 * DATA - left;
            log.flush();
            let good = log.anchor(redo, end);
            let run = |log: &TestLog, anchor| {
                let mut s = LogScanner::new(LOG, anchor)?;
                for k in 0..log.segments() {
                    s.segment(k as u64 + 1, log.file(k), &mut |_| {})?;
                }
                s.finish()
            };
            assert!(run(&log, good).unwrap().end >= end, "{left}");
            for at in redo.get()..physical {
                let mut hurt = log.clone();
                hurt.flip(at, 1 << (at % 8));
                assert!(run(&hurt, good).is_err(), "{left} {at}");
            }
            for near in [end.get() - 32, end.get() + 24] {
                let bad = Anchor {
                    end: Lsn::new(near),
                    ..good
                };
                assert!(run(&log, bad).is_err(), "{left} {near}");
            }
            assert!(
                run(
                    &log,
                    Anchor {
                        crc: good.crc ^ 1,
                        ..good
                    }
                )
                .is_err()
            );
        }
    }

    /// An intact later record that breaks a rule still proves the loss.
    #[test]
    fn s4_rule_breaker_as_proof() {
        let mut log = TestLog::new();
        log.open(1);
        let d = log.flush();
        log.group(&[b"lost"]);
        log.flush();
        let mut r = rec(b"unknown flag", true);
        r[18] |= 1 << 5;
        log.raw(r, None);
        assert!(scan(&log, TestLog::start(), d).is_err(), "undamaged: rule");
        log.zero(d.get(), 4096);
        let got = scan(&log, TestLog::start(), d).map(|r| r.0);
        assert!(got.is_err(), "hidden: {got:?}");
    }

    #[test]
    fn s4_new_log() {
        let mut log = TestLog::new();
        log.open(1);
        log.flush();
        log.group(&[b"later"]);
        log.flush();
        log.zero(TestLog::start().get(), 4096);
        let got = scan(&log, TestLog::start(), TestLog::start());
        assert!(matches!(got, Err(LogError::Lost { .. })), "{got:?}");
    }

    /// S4 lens B: a claim in the unused bytes at a segment's end.
    #[test]
    fn s4_claims_are_normalized() {
        let mut log = TestLog::new();
        log.open(1);
        log.fill_segment_leaving(16);
        log.raw(rec(b"seg2", true), Some(Lsn::new(2 * DATA - 16)));
        let end = scan(&log, TestLog::start(), TestLog::start()).unwrap().0;
        assert_eq!(end.durable.get(), 2 * DATA);
    }

    /// S4 lens B: the error names the record that proves the loss, not the
    /// first one of its group, which cannot claim more than its own start.
    #[test]
    fn s4_lost_names_the_proving_record() {
        let mut log = TestLog::new();
        log.open(1);
        let end = log.position();
        log.raw(rec(b"first", false), Some(TestLog::start()));
        let proof = log.position();
        log.raw(rec(b"second", false), Some(proof));
        let got = scan(&log, TestLog::start(), TestLog::start());
        assert_eq!(got, Err(LogError::Lost { end, proof }));
    }

    /// S4 lens B: another database's segment, of another size, is damage and
    /// not an unsupported feature.
    #[test]
    fn s4_foreign_segment_of_another_size() {
        let other = LogId {
            cluster_id: [0xEE; 16],
            geometry: Geometry::new(256 << 10).unwrap(),
            ..LOG
        };
        let mut f = SegmentHeader::new(other, 1).unwrap().encode();
        f.resize(256 << 10, 0);
        let mut s = LogScanner::new(LOG, Anchor::new_log(TestLog::start())).unwrap();
        let e = s.segment(1, &f, &mut |_| {}).unwrap_err();
        assert_eq!(e.sqlstate(), SqlState::DATA_CORRUPTED);
    }

    /// S4 lens A: groups of three records over a segment's end, with every amount
    /// of room left there: whole, or absent if the next segment's block is lost.
    #[test]
    fn s4_groups_over_a_segment_end() {
        for room in (24u64..=200).step_by(8) {
            for body in [0usize, 8, 16, 40, 100] {
                let mut log = TestLog::new();
                log.open(1);
                log.fill_segment_leaving(4096);
                let d = log.flush();
                log.fill_segment_leaving(room);
                let b = vec![9; body];
                log.group(&[&b, &b, &b]);
                let end = log.position();
                log.flush();
                let (got, bodies) = scan(&log, d, end).unwrap();
                assert!(got.end >= end, "{room} {body}");
                assert_eq!(bodies.len(), 4, "{room} {body}");
                let mut cut = log.clone();
                if cut.segments() == 2 && cut.zero(2 * DATA, 4096) {
                    let (got, bodies) = scan(&cut, TestLog::start(), d).unwrap();
                    assert!(
                        bodies.iter().filter(|x| x.first() != Some(&7)).count() % 3 == 1,
                        "{room} {body}"
                    );
                    // Opening there leaves a log that is read to its end.
                    cut.resume(&got);
                    cut.open(2);
                    cut.flush();
                    cut.group(&[b"next"]);
                    let all = cut.flush();
                    assert_eq!(
                        scan(&cut, TestLog::start(), d).unwrap().0.end,
                        all,
                        "{room} {body}"
                    );
                }
            }
        }
    }

    /// S4 lens A: R is the insert position when the checkpoint starts. If the
    /// flusher pads the batch before the next group is appended, a filler
    /// starts at R, not a group.
    #[test]
    fn s4_a_filler_at_redo() {
        let mut log = TestLog::new();
        log.open(1);
        log.group(&[b"appended, not yet flushed"]);
        let redo = log.position();
        log.flush();
        log.group(&[b"checkpoint"]);
        let minimum = log.position();
        let all = log.flush();
        let mut s = LogScanner::new(LOG, log.anchor(redo, minimum)).unwrap();
        s.segment(1, log.file(0), &mut |_| {}).unwrap();
        assert_eq!(s.finish().unwrap().end, all);
        let (_, offset) = SMALL.locate(redo);
        let first = Record::decode(Seed::new(&LOG), &log.file(0)[offset..], redo);
        assert!(first.unwrap().is_filler());
    }

    /// After segment 1, a log that ended there and one whose group goes on
    /// in segment 2 have the same progress. `keep_until` tells them apart, so
    /// that an opener keeps the rest of segment 1 only in the second case.
    #[test]
    fn s4_opener_memory_with_progress_across_segments() {
        let geom = Geometry::new(1 << 20).unwrap(); // 1 MiB segments, L = 64 KiB
        let log_id = LogId {
            geometry: geom,
            ..LOG
        };
        let start1 = geom.segment_start(1).unwrap();
        let make_seg = |n: u64| {
            let mut f = SegmentHeader::new(log_id, n).unwrap().encode();
            f.resize(geom.segment_size(), 0);
            f
        };

        // Build Log A: one 4 KiB group `[4,096..8,192)` in Segment 1, empty spare Segment 2.
        let hdr = RecordHeader {
            rm: 9,
            kind: 1,
            group_end: false,
            page_images: false,
            space: 0,
            txn: None,
        };
        let mut files_a = [make_seg(1), make_seg(2)];
        let mut buf_a = crate::buffer::LogBuffer::new(&log_id, start1, 0, &[]);
        let mut g1_a = crate::buffer::Group::new(4096);
        g1_a.append(&hdr, &[0xAA; 4096 - RECORD_HEADER]).unwrap();
        buf_a.place(g1_a);
        let mut b_a = buf_a.cut().unwrap();
        while let Some(p) = b_a.next_piece() {
            let off = usize::try_from(p.offset).unwrap();
            files_a[usize::try_from(p.segment - 1).unwrap()][off..off + p.bytes.len()]
                .copy_from_slice(p.bytes);
        }
        buf_a.complete(b_a);

        // Build Log B: same `g1` (`[4,096..8,192)`), followed in the same batch
        // (so `durable` stays `start1`) by one multi-record atomic group that
        // spans `[8,192 .. 1 MiB)` of Segment 1 (ending with a 24,576-byte
        // segment-end filler inside the group) and finishes in Segment 2.
        let mut files_b = [make_seg(1), make_seg(2)];
        let mut buf_b = crate::buffer::LogBuffer::new(&log_id, start1, 0, &[]);
        let mut g1_b = crate::buffer::Group::new(4096);
        g1_b.append(&hdr, &[0xAA; 4096 - RECORD_HEADER]).unwrap();
        buf_b.place(g1_b);

        let mut g_span = crate::buffer::Group::new(2 << 20);
        // Segment 1 has `1,048,576 - 8,192 = 1,040,384` bytes left (`31 * 32,768 + 24,576`).
        // Append 31 records of 32,768 bytes, leaving 24,576 bytes in Segment 1,
        // then one 32,768-byte record, which forces a 24,576-byte segment-end
        // filler inside the group and lands in Segment 2!
        for _ in 0..32 {
            g_span
                .append(&hdr, &vec![0xBB; MAX_RECORD - RECORD_HEADER])
                .unwrap();
        }
        buf_b.place(g_span);
        let mut b_b = buf_b.cut().unwrap();
        while let Some(p) = b_b.next_piece() {
            let off = usize::try_from(p.offset).unwrap();
            files_b[usize::try_from(p.segment - 1).unwrap()][off..off + p.bytes.len()]
                .copy_from_slice(p.bytes);
        }
        buf_b.complete(b_b);

        // Scan Segment 1 of both logs and record EVERYTHING `LogScanner` exposes.
        let mut sa = LogScanner::new(log_id, Anchor::new_log(start1)).unwrap();
        let mut sb = LogScanner::new(log_id, Anchor::new_log(start1)).unwrap();
        let (mut va, mut vb) = (Vec::new(), Vec::new());
        sa.segment(1, &files_a[0], &mut |r| va.push(r.bytes().to_vec()))
            .unwrap();
        sb.segment(1, &files_b[0], &mut |r| vb.push(r.bytes().to_vec()))
            .unwrap();

        assert_eq!(va, vb);
        assert_eq!(sa.progress(), sb.progress());
        let start2 = geom.segment_start(2).unwrap();
        assert_eq!(sa.keep_until(), sa.progress().end);
        assert_eq!(sb.keep_until(), start2);
        // An empty spare segment adds nothing to keep.
        sa.segment(2, &files_a[1], &mut |_| {}).unwrap();
        assert_eq!(sa.keep_until(), sa.progress().end);
        // The group is complete, or it never will be.
        let mut torn = LogScanner::new(log_id, Anchor::new_log(start1)).unwrap();
        torn.segment(1, &files_b[0], &mut |_| {}).unwrap();
        torn.segment(2, &make_seg(2), &mut |_| {}).unwrap();
        assert_eq!(torn.keep_until(), sa.progress().end);
        sb.segment(2, &files_b[1], &mut |_| {}).unwrap();
        assert_eq!(sb.keep_until(), buf_b.durable());
    }

    /// What an opener that follows P1-A17 keeps in memory.
    #[derive(Default)]
    struct S4Kept {
        from: u64,
        to: u64,
        peak: u64,
    }

    /// Reads segment by segment and keeps only what `progress` and
    /// `keep_until` say. Bytes dropped once cannot come back.
    fn s4_open(log: LogId, anchor: Anchor, files: &[Vec<u8>]) -> (LogEnd, S4Kept) {
        let g = log.geometry;
        let mut s = LogScanner::new(log, anchor).unwrap();
        let mut k = S4Kept::default();
        while let Some(f) = files.get(usize::try_from(s.next_segment() - 1).unwrap()) {
            let n = s.next_segment();
            s.segment(n, f, &mut |_| {}).unwrap();
            let from = s.progress().durable.max(anchor.end).get();
            let from = from - from % g.data_len() % 4096;
            let to = s.keep_until().get();
            let (lo, hi) = (n * g.data_len(), (n + 1) * g.data_len());
            if k.from == k.to {
                (k.from, k.to) = (lo, lo);
            }
            if k.to == lo {
                k.to = hi; // the segment just read can be added
            }
            k.to = k.to.min(to);
            k.from = k.from.max(from).min(k.to);
            k.peak = k.peak.max(k.to - k.from);
        }
        (s.finish().unwrap(), k)
    }

    fn s4_write(files: &mut Vec<Vec<u8>>, log: LogId, b: &mut crate::buffer::Batch) {
        while let Some(p) = b.next_piece() {
            while files.len() < usize::try_from(p.segment).unwrap() {
                let n = files.len() as u64 + 1;
                let mut f = SegmentHeader::new(log, n).unwrap().encode();
                f.resize(log.geometry.segment_size(), 0);
                files.push(f);
            }
            let at = usize::try_from(p.offset).unwrap();
            files[usize::try_from(p.segment).unwrap() - 1][at..at + p.bytes.len()]
                .copy_from_slice(p.bytes);
        }
    }

    const S4_HEADER: RecordHeader = RecordHeader {
        rm: 9,
        ..RecordHeader::OPEN
    };

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(400))]

        /// The last batch is torn at any position, spare segments follow or
        /// the file of the rest is missing. What the opener kept must be
        /// all that steps 6 and 7 write again.
        #[test]
        fn s4_the_opener_kept_what_it_must_rewrite(
            batches in proptest::collection::vec(
                (proptest::collection::vec((1usize..9, 0usize..=32_744), 1..5), any::<bool>()), 1..7),
            tear in any::<u64>(),
            spares in 0usize..3,
            drop_files in any::<bool>(),
        ) {
            let g = SMALL;
            let start = g.segment_start(1).unwrap();
            let mut buf = crate::buffer::LogBuffer::new(&LOG, start, 0, &[]);
            let mut files = Vec::new();
            let mut anchor = Anchor::new_log(start);
            let mut last = start;
            for (groups, checkpoint) in &batches {
                for (records, n) in groups {
                    let mut group = crate::buffer::Group::new(usize::MAX);
                    for i in 0..*records {
                        group.append(&S4_HEADER, &vec![7; (n * (i + 1)) % 32_745]).unwrap();
                    }
                    buf.place(group);
                }
                let redo = buf.position();
                if *checkpoint {
                    buf.place(crate::buffer::Group::checkpoint(&[1; 99]).unwrap());
                }
                last = buf.durable();
                let mut b = buf.cut().unwrap();
                s4_write(&mut files, LOG, &mut b);
                if let Some(c) = buf.complete(b).first() {
                    anchor = Anchor { undo_from: redo, redo, end: c.end, crc: c.crc };
                }
            }
            // Tear: nothing from `cut` on reached the disk.
            let low = last.max(anchor.end).get();
            let cut = low + tear % (buf.durable().get() - low + 1) / 8 * 8;
            for (i, f) in files.iter_mut().enumerate() {
                let first = (i as u64 + 1) * g.data_len();
                let keep = usize::try_from(cut.saturating_sub(first).min(g.data_len())).unwrap();
                f[SEGMENT_HEADER + keep..].fill(0);
            }
            if drop_files {
                let n = usize::try_from(g.locate(Lsn::new(cut)).0).unwrap();
                files.truncate(n.max(1));
            } else {
                for _ in 0..spares {
                    let mut f = SegmentHeader::new(LOG, files.len() as u64 + 1).unwrap().encode();
                    f.resize(g.segment_size(), 0);
                    files.push(f);
                }
            }
            let (end, kept) = s4_open(LOG, anchor, &files);
            prop_assert!(end.end >= last.max(anchor.end));
            let from = end.durable.get() - end.durable.get() % g.data_len() % 4096;
            if from < end.end.get() {
                prop_assert!(kept.from <= from && kept.to >= end.end.get(),
                    "kept {}..{}, needed {}..{}", kept.from, kept.to, from, end.end.get());
            }
        }
    }

    /// P1-A17, Opening: the bytes kept are up to two batches, because the
    /// claim of the second counts only once its first group is complete.
    /// Here each batch is one group that is charged exactly the limit.
    #[test]
    fn s4_bytes_kept_are_at_most_two_batches() {
        let limit = 1usize << 20;
        let start = SMALL.segment_start(1).unwrap();
        let mut buf = crate::buffer::LogBuffer::new(&LOG, start, 0, &[]);
        let mut files = Vec::new();
        for _ in 0..2 {
            let most = limit - crate::buffer::MAX_PADDING;
            let mut group = crate::buffer::Group::new(most);
            for _ in 0..most / 8192 {
                group
                    .append(&S4_HEADER, &[7; 8192 - RECORD_HEADER])
                    .unwrap();
            }
            buf.place(group);
            let mut b = buf.cut().unwrap();
            s4_write(&mut files, LOG, &mut b);
            buf.complete(b);
        }
        let (_, kept) = s4_open(LOG, Anchor::new_log(start), &files);
        assert!(
            (limit as u64 * 3 / 2..=limit as u64 * 2).contains(&kept.peak),
            "kept {} of L = {limit}",
            kept.peak
        );
    }

    /// The same two batches, of records that leave long fillers at the
    /// segment ends. The bytes kept are two batches and those fillers.
    #[test]
    fn s4_bytes_kept_with_long_fillers() {
        let limit = 1usize << 20;
        let start = SMALL.segment_start(1).unwrap();
        let mut buf = crate::buffer::LogBuffer::new(&LOG, start, 0, &[]);
        let mut files = Vec::new();
        for _ in 0..2 {
            let most = limit - crate::buffer::MAX_PADDING;
            let mut group = crate::buffer::Group::new(most);
            for _ in 0..most / MAX_RECORD {
                group
                    .append(&S4_HEADER, &vec![7; MAX_RECORD - RECORD_HEADER])
                    .unwrap();
            }
            buf.place(group);
            let mut b = buf.cut().unwrap();
            s4_write(&mut files, LOG, &mut b);
            buf.complete(b);
        }
        let fillers = (files.len() * MAX_RECORD) as u64;
        let (_, kept) = s4_open(LOG, Anchor::new_log(start), &files);
        assert!(
            (limit as u64 * 2..=limit as u64 * 2 + fillers).contains(&kept.peak),
            "kept {} of L = {limit}",
            kept.peak
        );
    }

    /// A crash leaves an intact record of the run before exactly where the
    /// log continues after a new open record. Only its link shows that it
    /// does not belong there.
    #[test]
    fn a_stale_record_after_the_open_record() {
        let mut old = TestLog::new();
        old.open(1);
        let next = old.flush();
        old.group(&[b"of the run before"]);
        old.flush();
        let mut log = TestLog::new();
        log.open(2);
        assert_eq!(log.flush(), next);
        let offset = SMALL.locate(next).1;
        log.write(next.get(), &old.file(0)[offset..offset + 4096]);
        let mut seen = 0;
        let mut s = LogScanner::new(LOG, Anchor::new_log(TestLog::start())).unwrap();
        s.segment(1, log.file(0), &mut |_| seen += 1).unwrap();
        assert_eq!(seen, 1);
        assert_eq!(s.finish().unwrap().end, next);
    }

    /// The complete groups of an undamaged log, read by the tables of
    /// `docs/format/wal.md` alone: start, resource manager and body of each
    /// record.
    fn s4_by_the_specification(log: &TestLog) -> Vec<Vec<(u64, u8, Vec<u8>)>> {
        let (mut groups, mut open) = (Vec::new(), Vec::new());
        for index in 0..log.segments() {
            let file = log.file(index);
            let mut offset = 4096;
            while file.len() - offset >= 32 {
                let len = u32::from_le_bytes(file[offset..offset + 4].try_into().unwrap()) as usize;
                if len == 0 {
                    return groups;
                }
                let (rm, kind, flags) = (file[offset + 16], file[offset + 17], file[offset + 18]);
                if (rm, kind) != (0, 0) {
                    let at = (index as u64 + 1) * DATA + offset as u64 - 4096;
                    open.push((at, rm, file[offset + 24..offset + len].to_vec()));
                    if flags & 1 == 1 {
                        groups.push(std::mem::take(&mut open));
                    }
                }
                offset += len;
            }
        }
        groups
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(300))]

        /// groups over up to a dozen segments,
        /// with segments that end 0 to 24 bytes after a record, where bytes
        /// of an earlier run lie. The first read, the copies for the second
        /// one and their sizes must follow from the specification.
        #[test]
        fn s4_long_groups_are_copied_exactly(
            groups in proptest::collection::vec(
                proptest::collection::vec((0usize..=4093, 0u64..6), 1..50), 1..5),
            stale in any::<u8>(),
        ) {
            let mut log = TestLog::new();
            log.open(1);
            log.flush();
            for group in &groups {
                for (k, &(words, left)) in group.iter().enumerate() {
                    // Now and then a record ends just before the segment does.
                    let at = log.position();
                    let room = SMALL.segment_size() - SMALL.locate(at).1;
                    let fitted = room.checked_sub(usize::try_from(left * 8).unwrap());
                    let fitted = fitted.filter(|n| left < 4 && (24..=MAX_RECORD).contains(n));
                    let len = fitted.map_or(words * 8, |n| n - RECORD_HEADER);
                    let mut r = rec(&vec![k.to_le_bytes()[0]; len], k + 1 == group.len());
                    if r.len() > room {
                        let mut filler = Vec::new();
                        append_filler(room, &mut filler);
                        log.raw(filler, None);
                    }
                    log.raw(std::mem::take(&mut r), None);
                    let end = log.position();
                    if SMALL.locate(end).1 == SEGMENT_HEADER && fitted.is_some() && left > 0 {
                        let bytes = vec![stale; usize::try_from(left * 8).unwrap()];
                        log.write(end.get() - left * 8, &bytes);
                    }
                }
            }
            log.flush();
            let want = s4_by_the_specification(&log);
            prop_assert_eq!(want.len(), groups.len() + 1);

            let seen = |r: &Record<'_>| (r.start().get(), r.header().rm, r.body().to_vec());
            let mut s = LogScanner::new(LOG, Anchor::new_log(TestLog::start())).unwrap();
            let (mut first, mut read) = (Vec::new(), 0);
            for index in 0..log.segments() {
                let number = index as u64 + 1;
                let before = first.len();
                s.read(number, log.file(index), &mut |r| first.push(seen(r))).unwrap();
                // What came from the segments before, and no more.
                let start = number * DATA;
                let crossed: Vec<_> = s.crossed().iter().flat_map(Piece::records).map(|r| seen(&r)).collect();
                let wanted: Vec<_> = first[before..].iter().filter(|r| r.0 < start).cloned().collect();
                prop_assert_eq!(crossed, wanted);
                let size = s.held() + s.pending();
                s.carry(log.file(index));
                prop_assert_eq!((s.held(), s.pending()), (size, 0));
                read = first.len();
            }
            prop_assert_eq!(read, first.len());
            prop_assert_eq!(first, want.concat());
            prop_assert_eq!(s.finish().unwrap().end, log.position());
        }
    }

    /// Independent bit-by-bit polynomial CRC32C (Castagnoli, reflected), sharing
    /// no implementation with `columnite_base::crc32c`.
    fn spec_crc32c(chunks: &[&[u8]]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for chunk in chunks {
            for &b in *chunk {
                crc ^= u32::from(b);
                for _ in 0..8 {
                    let mask = u32::wrapping_neg(crc & 1);
                    crc = (crc >> 1) ^ (0x82F6_3B78 & mask);
                }
            }
        }
        !crc
    }

    /// Adversarial test (Q1, Q2, Q3, Q4):
    /// 1. Builds a multi-segment log with a clean-room writer written solely from
    ///    the tables in `docs/format/wal.md` and `spec_crc32c`, and compares every
    ///    byte of every segment file with `LogBuffer` + `Batch` across batches
    ///    ending 0, 8, 16, 24, 32 and 40 bytes before block and segment ends.
    /// 2. Tests all 2^8 = 256 subsets of zeroed 512-byte sectors of a 4 KiB
    ///    multi-group last batch (followed by an interrupted open record torn across
    ///    512-byte sectors), and verifies every 512-byte damage in an earlier batch
    ///    is reported as `LogError::Lost` when any later-batch record is intact.
    #[test]
    #[allow(clippy::too_many_lines, clippy::cast_possible_truncation)] // a writer of its own
    fn a_writer_built_from_the_specification_and_torn_sectors() {
        let seg_size = SMALL.segment_size();
        let data_len = seg_size as u64 - 4096;
        let norm = |pos: u64| {
            let left = data_len - (pos % data_len);
            if left < 32 { pos + left } else { pos }
        };
        let make_hdr = |num: u64| {
            let mut h = vec![0u8; seg_size];
            h[0..8].copy_from_slice(b"CLMNWLOG");
            h[8..12].copy_from_slice(&1u32.to_le_bytes());
            h[12..16].copy_from_slice(&(seg_size as u32).to_le_bytes());
            h[16..32].copy_from_slice(&LOG.cluster_id);
            h[32..40].copy_from_slice(&num.to_le_bytes());
            h[40..48].copy_from_slice(&(num * data_len).to_le_bytes());
            h[48..56].copy_from_slice(&LOG.timeline.to_le_bytes());
            let crc = spec_crc32c(&[&h[0..56]]);
            h[56..60].copy_from_slice(&crc.to_le_bytes());
            h
        };

        // Part 1: clean-room spec writer vs `LogBuffer` + `Batch` byte-for-byte.
        for target_left in [0usize, 8, 16, 24, 32, 40] {
            let mut spec_files = vec![make_hdr(1), make_hdr(2)];
            let mut spec_at = data_len;
            let mut spec_durable = data_len;
            let mut spec_prev = 0u32;

            let put_rec = |files: &mut Vec<Vec<u8>>,
                           at: &mut u64,
                           prev: &mut u32,
                           dur: u64,
                           rm: u8,
                           kind: u8,
                           fl: u16,
                           body: &[u8]| {
                *at = norm(*at);
                let len = (24 + body.len()).next_multiple_of(8);
                let mut seg = (*at / data_len) as usize;
                let mut off = (*at % data_len) as usize + 4096;
                if off + len > seg_size {
                    let flen = seg_size - off;
                    let mut filler = vec![0u8; flen];
                    filler[0..4].copy_from_slice(&(flen as u32).to_le_bytes());
                    filler[8..12].copy_from_slice(&prev.to_le_bytes());
                    let back = ((*at - dur) / 8) as u32;
                    filler[12..16].copy_from_slice(&back.to_le_bytes());
                    let fcrc = spec_crc32c(&[
                        &LOG.cluster_id,
                        &LOG.timeline.to_le_bytes(),
                        &at.to_le_bytes(),
                        &filler[0..4],
                        &filler[8..],
                    ]);
                    filler[4..8].copy_from_slice(&fcrc.to_le_bytes());
                    files[seg - 1][off..off + flen].copy_from_slice(&filler);
                    *prev = fcrc;
                    *at = norm(*at + flen as u64);
                    seg = (*at / data_len) as usize;
                    off = (*at % data_len) as usize + 4096;
                }
                while files.len() < seg {
                    files.push(make_hdr(files.len() as u64 + 1));
                }
                let mut rec = vec![0u8; len];
                rec[0..4].copy_from_slice(&(len as u32).to_le_bytes());
                rec[8..12].copy_from_slice(&prev.to_le_bytes());
                let back = ((*at - dur) / 8) as u32;
                rec[12..16].copy_from_slice(&back.to_le_bytes());
                rec[16] = rm;
                rec[17] = kind;
                rec[18..20].copy_from_slice(&fl.to_le_bytes());
                rec[24..24 + body.len()].copy_from_slice(body);
                let rcrc = spec_crc32c(&[
                    &LOG.cluster_id,
                    &LOG.timeline.to_le_bytes(),
                    &at.to_le_bytes(),
                    &rec[0..4],
                    &rec[8..],
                ]);
                rec[4..8].copy_from_slice(&rcrc.to_le_bytes());
                files[seg - 1][off..off + len].copy_from_slice(&rec);
                *prev = rcrc;
                *at = norm(*at + len as u64);
            };

            let flush_spec =
                |files: &mut Vec<Vec<u8>>, at: &mut u64, prev: &mut u32, dur: &mut u64| {
                    *at = norm(*at);
                    let off = (*at % data_len) as usize + 4096;
                    let rem = (4096 - off % 4096) % 4096;
                    if rem > 0 {
                        let pad = if rem < 24 { rem + 4096 } else { rem };
                        let seg = (*at / data_len) as usize;
                        let mut filler = vec![0u8; pad];
                        filler[0..4].copy_from_slice(&(pad as u32).to_le_bytes());
                        filler[8..12].copy_from_slice(&prev.to_le_bytes());
                        let back = ((*at - *dur) / 8) as u32;
                        filler[12..16].copy_from_slice(&back.to_le_bytes());
                        let fcrc = spec_crc32c(&[
                            &LOG.cluster_id,
                            &LOG.timeline.to_le_bytes(),
                            &at.to_le_bytes(),
                            &filler[0..4],
                            &filler[8..],
                        ]);
                        filler[4..8].copy_from_slice(&fcrc.to_le_bytes());
                        files[seg - 1][off..off + pad].copy_from_slice(&filler);
                        *prev = fcrc;
                        *at = norm(*at + pad as u64);
                    }
                    *dur = *at;
                };

            let mut buf = crate::buffer::LogBuffer::new(&LOG, Lsn::new(data_len), 0, &[]);
            let mut real_files = vec![make_hdr(1), make_hdr(2)];
            let hdr = RecordHeader {
                rm: 9,
                kind: 3,
                group_end: false,
                page_images: false,
                space: 0,
                txn: None,
            };

            // Batch 1 ends `target_left` bytes before the first 4 KiB block boundary.
            let b1_body = vec![0x3C; 4096 - 24 - target_left];
            put_rec(
                &mut spec_files,
                &mut spec_at,
                &mut spec_prev,
                spec_durable,
                9,
                3,
                1,
                &b1_body,
            );
            flush_spec(
                &mut spec_files,
                &mut spec_at,
                &mut spec_prev,
                &mut spec_durable,
            );

            let mut g1 = crate::buffer::Group::new(8192);
            g1.append(&hdr, &b1_body).unwrap();
            buf.place(g1);
            let mut batch1 = buf.cut().unwrap();
            s4_write(&mut real_files, LOG, &mut batch1);
            buf.complete(batch1);

            // Batch 2 fills up to `target_left` bytes before segment 1's end, then Batch 3 enters segment 2.
            let seg1_target = 2 * data_len - target_left as u64;
            let mut steps = 0usize;
            while spec_at < seg1_target {
                steps += 1;
                assert!(steps <= 16, "unexpected loop in test setup");
                let room = (seg1_target - spec_at) as usize;
                let mut rlen = room.min(MAX_RECORD);
                if room - rlen > 0 && room - rlen < 24 {
                    rlen -= 24;
                }
                let body = vec![0x71; rlen - 24];
                put_rec(
                    &mut spec_files,
                    &mut spec_at,
                    &mut spec_prev,
                    spec_durable,
                    9,
                    3,
                    1,
                    &body,
                );
                let mut g = crate::buffer::Group::new(MAX_RECORD);
                g.append(&hdr, &body).unwrap();
                buf.place(g);
            }
            flush_spec(
                &mut spec_files,
                &mut spec_at,
                &mut spec_prev,
                &mut spec_durable,
            );
            let mut batch2 = buf.cut().unwrap();
            s4_write(&mut real_files, LOG, &mut batch2);
            buf.complete(batch2);

            put_rec(
                &mut spec_files,
                &mut spec_at,
                &mut spec_prev,
                spec_durable,
                9,
                3,
                0,
                b"part1",
            );
            put_rec(
                &mut spec_files,
                &mut spec_at,
                &mut spec_prev,
                spec_durable,
                9,
                3,
                1,
                b"part2..",
            );
            flush_spec(
                &mut spec_files,
                &mut spec_at,
                &mut spec_prev,
                &mut spec_durable,
            );
            let mut g3 = crate::buffer::Group::new(1024);
            g3.append(&hdr, b"part1").unwrap();
            g3.append(&hdr, b"part2..").unwrap();
            buf.place(g3);
            let mut batch3 = buf.cut().unwrap();
            s4_write(&mut real_files, LOG, &mut batch3);
            buf.complete(batch3);

            assert_eq!(
                real_files, spec_files,
                "mismatch for target_left={target_left}"
            );
        }

        // Part 2: all 256 subsets of lost 512-byte sectors of a 4 KiB batch + look-ahead alignment.
        let mut base = TestLog::new();
        base.open(1);
        let ack_lsn = base.flush();
        // Three groups inside one 4 KiB batch: 1-record, 2-record (crossing 512 B boundaries), 1-record.
        base.group(&[&[0x11; 480]]);
        base.group(&[&[0x22; 600], &[0x33; 700]]);
        base.group(&[&[0x44; 500]]);
        let tail_end = base.flush();
        assert_eq!(tail_end.get() - ack_lsn.get(), 4096);

        for mask in 1u16..256 {
            let mut torn = base.clone();
            for sec in 0..8u64 {
                if mask & (1 << sec) != 0 {
                    torn.zero(ack_lsn.get() + sec * 512, 512);
                }
            }
            let (end, bodies) = scan(&torn, TestLog::start(), ack_lsn).unwrap();
            assert!(
                end.end >= ack_lsn,
                "mask={mask:#010b}: lost acknowledged data"
            );
            // Never half of the 2-record group `[0x22; 600], [0x33; 700]`.
            let has_22 = bodies.iter().any(|b| b.first() == Some(&0x22));
            let has_33 = bodies.iter().any(|b| b.first() == Some(&0x33));
            assert_eq!(
                has_22, has_33,
                "mask={mask:#010b}: partial atomic group reported"
            );

            // Resume with an open record at `end`, then tear any subset of the open record's sectors.
            torn.resume(&end);
            torn.open(99);
            let after_open = torn.flush();
            let mut open_torn = torn.clone();
            open_torn.zero(end.end.get(), 512);
            let (end2, _) = scan(&open_torn, TestLog::start(), ack_lsn).unwrap();
            assert_eq!(
                end2.end, end.end,
                "mask={mask:#010b}, after_open={after_open:?}"
            );
        }

        // Part 3: damage in `base`'s batch followed by ONLY one intact record at odd 8-byte alignment (`+8`).
        let mut followed = base;
        followed.group(&[b""]); // 24 bytes at `tail_end`, so next record starts at `tail_end + 24` (not 16-aligned!)
        followed.group(&[b"proves_earlier_batch_was_durable"]); // 56 bytes at `[tail_end + 24 .. tail_end + 80)`
        let later_end = followed.flush();
        // Leave only the single odd-8-byte record `[tail_end + 24 .. tail_end + 80)` intact in the later batch.
        for sec in 0..8u64 {
            let mut damaged = followed.clone();
            damaged.zero(tail_end.get(), 24);
            damaged.zero(
                tail_end.get() + 80,
                (later_end.get() - (tail_end.get() + 80)) as usize,
            );
            damaged.flip(ack_lsn.get() + sec * 512 + 4, 1);
            let res = scan(&damaged, TestLog::start(), ack_lsn);
            assert!(
                matches!(res, Err(LogError::Lost { .. })),
                "sector {sec}: expected LogError::Lost from odd-8-byte look-ahead record, got {res:?}"
            );
        }
    }
}
