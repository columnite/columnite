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

use crate::record::{RECORD_ALIGN, Record, RuleError, Seed};
use crate::segment::{LogId, SEGMENT_HEADER, SegmentError, SegmentHeader, file_name};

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
    /// Position of the first record to read.
    pub redo: Lsn,
    /// The end of the checkpoint record: the log reaches at least this far.
    pub end: Lsn,
    /// Checksum of the checkpoint record. It covers the link to the record
    /// before it, and so on, so it verifies every record from `redo` to
    /// `end`. Without it, records that an earlier run left at `redo` could be
    /// taken for the log if a write there was lost.
    pub crc: u32,
}

impl Anchor {
    /// The anchor of a new database, whose log starts at `start`: the first
    /// record links to no record.
    #[must_use]
    pub const fn new_log(start: Lsn) -> Self {
        Self {
            redo: start,
            end: start,
            crc: 0,
        }
    }
}

/// Reads the segments of a log from a given position on.
///
/// Feed every existing segment from the one that holds the redo LSN on, in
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
    /// Records of the group being read: positions and places in `bytes`.
    group: Vec<(Lsn, Range<usize>)>,
    bytes: Vec<u8>,
    /// The highest durable claim among them.
    group_claim: Lsn,
}

impl LogScanner {
    /// A scanner for the part of a log that recovery needs.
    ///
    /// # Arguments
    /// * `log` - identity of the log, from the manifest.
    /// * `anchor` - the last checkpoint, from the manifest.
    #[must_use]
    pub fn new(log: LogId, anchor: Anchor) -> Self {
        let redo = log.geometry.normalize(anchor.redo);
        let end = log.geometry.normalize(anchor.end);
        // Nothing lies between: the anchor is what the first record links to.
        let anchored = redo == end;
        Self {
            log,
            seed: Seed::new(&log),
            anchor: Anchor {
                redo,
                end,
                crc: anchor.crc,
            },
            anchored,
            next_segment: log.geometry.locate(redo).0,
            next: Some(redo),
            prev_crc: anchored.then_some(anchor.crc),
            end: LogEnd {
                end: redo,
                prev_crc: anchor.crc,
                durable: redo,
            },
            group: Vec::new(),
            bytes: Vec::new(),
            group_claim: Lsn::ZERO,
        }
    }

    /// Number of the segment to feed next.
    #[must_use]
    pub const fn next_segment(&self) -> u64 {
        self.next_segment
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
    pub fn segment(
        &mut self,
        number: u64,
        file: &[u8],
        visit: &mut dyn FnMut(&Record<'_>),
    ) -> Result<(), LogError> {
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
        loop {
            at = geometry.normalize(at);
            let (segment, offset) = geometry.locate(at);
            if segment != number {
                self.next = Some(at);
                return Ok(None);
            }
            let record = Record::decode(self.seed, &file[offset..], at)
                .filter(|r| self.prev_crc.is_none_or(|crc| crc == r.prev_crc()));
            let Some(record) = record else {
                self.next = None;
                // Their writer knew that bytes after the end were durable.
                if self.group_claim > self.end.end {
                    return Err(LogError::Lost {
                        end: self.end.end,
                        proof: self.group[0].0,
                    });
                }
                return Ok(Some(offset));
            };
            at = record.end();
            self.accept(&record, offset + record.bytes().len() == file.len(), visit)?;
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
        ends_segment: bool,
        visit: &mut dyn FnMut(&Record<'_>),
    ) -> Result<(), LogError> {
        let broken = |rule| LogError::Rule {
            at: record.start(),
            rule,
        };
        record.check().map_err(broken)?;
        self.prev_crc = Some(record.crc());
        self.group_claim = self.group_claim.max(record.durable_claim());
        if record.is_filler() {
            if self.group.is_empty() {
                self.advance(record);
            } else if !ends_segment {
                return Err(broken(RuleError::FillerInGroup));
            }
            return Ok(());
        }
        if record.is_open() && !self.group.is_empty() {
            return Err(broken(RuleError::OpenInGroup));
        }
        if !record.header().group_end {
            let from = self.bytes.len();
            self.bytes.extend_from_slice(record.bytes());
            self.group.push((record.start(), from..self.bytes.len()));
            return Ok(());
        }
        for (start, range) in self.group.drain(..) {
            visit(&Record::from_decoded(&self.bytes[range], start));
        }
        self.bytes.clear();
        visit(record);
        self.advance(record);
        Ok(())
    }

    /// Moves the end of the log to the end of `record`.
    fn advance(&mut self, record: &Record<'_>) {
        self.end.end = self.log.geometry.normalize(record.end());
        self.end.prev_crc = record.crc();
        self.end.durable = self.end.durable.max(self.group_claim);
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
        let first = self.log.geometry.locate(self.anchor.redo).0;
        if self.next_segment == first {
            return Err(LogError::MissingSegment(first));
        }
        // The segments ended while the chain, with an open group, had not.
        if self.group_claim > self.end.end && !self.group.is_empty() {
            return Err(LogError::Lost {
                end: self.end.end,
                proof: self.group[0].0,
            });
        }
        if self.end.end < self.anchor.end {
            return Err(LogError::TooShort {
                end: self.end.end,
                minimum: self.anchor.end,
            });
        }
        // Only an anchor whose end lies before its redo position gets here.
        if !self.anchored {
            return Err(LogError::NotTheCheckpoint(self.anchor.end));
        }
        self.end.durable = self.end.durable.max(self.anchor.end);
        Ok(self.end)
    }
}

/// Why a log cannot be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogError {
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
            Self::MissingSegment(number) => write!(f, "wal/{}: missing", file_name(*number)),
            Self::Rule { at, rule } => write!(f, "WAL record at LSN {}: {rule}", at.get()),
            Self::Lost { end, proof } => write!(
                f,
                "the WAL is damaged at or after LSN {}: the record at LSN {} shows that it was durable beyond that",
                end.get(),
                proof.get()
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
            "open the database with the Columnite version that wrote it, or a newer one"
        } else {
            "restore the database from a backup; do not delete WAL files"
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{MAX_RECORD, RECORD_HEADER, RecordHeader, append_filler, stamp};
    use crate::segment::Geometry;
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

    /// EGM finding: a batch that ends 8 or 16 bytes before a segment's end
    /// ends at the start of the next one. With two names for that position,
    /// a torn batch after it was taken for corruption.
    #[test]
    fn a_batch_that_ends_just_before_a_segment_end() {
        for left in [8u64, 16, 24] {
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
            // The position before the gap is the same position.
            let before = Lsn::new(next.get() - left);
            if left < 24 {
                assert_eq!(scan(&log, before, before).unwrap().1.len(), 2);
            }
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
        let mut s = LogScanner::new(LOG, Anchor::new_log(TestLog::start()));
        assert_eq!(s.next_segment(), 1);
        s.segment(1, log.file(0), &mut |_| {}).unwrap();
        assert_eq!(
            s.segment(3, log.file(2), &mut |_| {}),
            Err(LogError::MissingSegment(2))
        );
        let s = LogScanner::new(LOG, Anchor::new_log(TestLog::start()));
        assert_eq!(s.finish(), Err(LogError::MissingSegment(1)));
        // A segment under another's name.
        let mut s = LogScanner::new(LOG, Anchor::new_log(TestLog::start()));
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
        for (record, want) in [
            (filler(), RuleError::FillerInGroup),
            (open(), RuleError::OpenInGroup),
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
    fn errors_name_the_place_and_the_class() {
        let unsupported = LogError::Segment {
            number: 26,
            error: SegmentError::UnknownFormat(2),
        };
        assert_eq!(unsupported.sqlstate(), SqlState::FEATURE_NOT_SUPPORTED);
        assert!(unsupported.hint().unwrap().contains("version"));
        assert!(unsupported.to_string().contains("wal/000000000000001a.wal"));
        for (e, text) in [
            (LogError::MissingSegment(2), "0002.wal: missing"),
            (LogError::NotTheCheckpoint(Lsn::new(44)), "LSN 44"),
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
        let s = LogScanner::new(
            LogId { geometry: g, ..LOG },
            Anchor::new_log(Lsn::new(g.segment_start(5).unwrap().get() - 8)),
        );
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
            let mut s = LogScanner::new(LOG, anchor);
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
            // The end lies before the redo position, with and without records.
            Anchor {
                redo: end,
                end: a,
                ..good
            },
            Anchor {
                redo: log.position(),
                end: a,
                ..good
            },
        ] {
            assert_eq!(run(bad), Err(LogError::NotTheCheckpoint(bad.end)));
        }
        // A new log's first record links to nothing.
        assert_eq!(run(Anchor::new_log(end)).unwrap().end, end);
    }

    /// E has 24 bytes left in its segment (a record without a body began a
    /// group there; the rest was lost), so the 32-byte open record goes to the
    /// next segment, after a filler. Then the filler is lost, the open record
    /// is not.
    fn open_after_24_bytes(durable_back_is_0: bool) -> Result<LogEnd, LogError> {
        let mut log = TestLog::new();
        log.open(1);
        log.fill_segment_leaving(4096);
        let d = log.flush();
        log.fill_segment_leaving(24);
        let e = log.position();
        assert_eq!(e.get(), 2 * DATA - 24);
        log.group(&[b"", b"continues in segment 2"]);
        log.flush();
        log.zero(2 * DATA, 4096); // power loss: segment 2's block is lost
        let end = scan(&log, TestLog::start(), d).unwrap().0;
        assert_eq!((end.end, end.durable), (e, d));
        let before = log.file(0)[(128 << 10) - 24..].to_vec();
        log.resume(&end); // step 6 is done: everything below E is durable
        let mut filler = Vec::new();
        append_filler(24, &mut filler);
        log.raw(filler, None);
        let mut open = Vec::new();
        RecordHeader::OPEN.append_to(&[2; 8], &mut open).unwrap();
        let claim = if durable_back_is_0 { log.position() } else { e };
        log.raw(open, Some(claim));
        // Power loss before the fsync of step 7: segment 1's block is lost.
        log.write(e.get(), &before);
        scan(&log, TestLog::start(), d).map(|r| r.0)
    }

    #[test]
    fn s4_open_record_in_the_next_segment_claiming_e() {
        assert_eq!(open_after_24_bytes(false).unwrap().end.get(), 2 * DATA - 24);
    }

    /// The specification once said that the open record's `durable_back` is 0.
    /// This is why it must claim the end of the log instead.
    #[test]
    fn s4_open_record_in_the_next_segment_with_durable_back_0() {
        let got = open_after_24_bytes(true);
        assert!(matches!(got, Err(LogError::Lost { .. })), "{got:?}");
    }
}
