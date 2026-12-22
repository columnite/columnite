// SPDX-License-Identifier: AGPL-3.0-only

//! WAL records.
//!
//! A record is written in two steps. [`RecordHeader::append_to`] lays it out
//! when the operation runs. [`stamp`] fills in the durable claim, the link to
//! the previous record and the checksum when the flusher writes the batch,
//! because only then is it known what is durable.

use std::fmt;

use columnite_base::crc32c::{crc32c, crc32c_append};
use columnite_base::id::Lsn;

use crate::segment::LogId;
use crate::{u16_at, u32_at, u64_at};

/// Size of the fixed part of a record.
pub const RECORD_HEADER: usize = 24;
/// Largest record.
pub const MAX_RECORD: usize = 32 * 1024;
/// Every record length and position is a multiple of this.
pub const RECORD_ALIGN: usize = 8;
/// Size of the transaction fields that follow the header with [`flags::TXN`].
pub const TXN_FIELDS: usize = 16;

/// Record flags.
pub mod flags {
    /// The record ends its atomic group.
    pub const GROUP_END: u16 = 1;
    /// Transaction fields follow the header: undo has to reverse the change,
    /// or the record is a commit.
    pub const TXN: u16 = 1 << 1;
    /// The body contains full page images.
    pub const PAGE_IMAGES: u16 = 1 << 2;
    /// The change reverses another one and is never reversed. Only with
    /// [`TXN`].
    pub const COMPENSATION: u16 = 1 << 3;
    /// Every flag this format defines.
    pub const ALL: u16 = GROUP_END | TXN | PAGE_IMAGES | COMPENSATION;
}

/// Resource manager 0: the log's own records.
pub const RM_LOG: u8 = 0;
/// [`RM_LOG`] kind: fills a block or the rest of a segment.
pub const KIND_FILLER: u8 = 0;
/// [`RM_LOG`] kind: the log was opened for writing; the body is a nonce.
pub const KIND_OPEN: u8 = 1;
/// [`RM_LOG`] kind: a checkpoint; recovery defines the body.
pub const KIND_CHECKPOINT: u8 = 2;
/// Largest body of a checkpoint record.
pub const MAX_CHECKPOINT: usize = 8 * 1024;

/// Resource manager 5: transactions.
pub const RM_TXN: u8 = 5;
/// [`RM_TXN`] kind: the transaction is committed; the body is its timestamp.
pub const KIND_COMMIT: u8 = 1;
/// The largest transaction ID and timestamp. Both come from one counter.
pub const MAX_TS: u64 = u64::MAX >> 1;

/// Start of every record checksum of one log: the CRC32C of the cluster ID
/// and the timeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Seed(u32);

impl Seed {
    /// The seed of a log.
    #[must_use]
    pub fn new(log: &LogId) -> Self {
        Self(crc32c_append(
            crc32c(&log.cluster_id),
            &log.timeline.to_le_bytes(),
        ))
    }

    /// The checksum of `record` (one whole record) at `start`.
    fn checksum(self, start: Lsn, record: &[u8]) -> u32 {
        let crc = crc32c_append(self.0, &start.get().to_le_bytes());
        crc32c_append(crc32c_append(crc, &record[..4]), &record[8..])
    }
}

/// Transaction fields of a record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TxnFields {
    /// The transaction that wrote the record.
    pub txn: u64,
    /// Where undo goes on after this record, 0 for nowhere: always a record
    /// that is still to be reversed.
    pub prev: Lsn,
    /// The record reverses another one ([`flags::COMPENSATION`]).
    pub compensation: bool,
}

/// The fields of a record that the operation chooses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordHeader {
    /// Resource manager.
    pub rm: u8,
    /// Operation of the resource manager.
    pub kind: u8,
    /// Ends the atomic group.
    pub group_end: bool,
    /// The body contains full page images.
    pub page_images: bool,
    /// Page space; 0 is the main one.
    pub space: u32,
    /// Transaction fields, if any.
    pub txn: Option<TxnFields>,
}

impl RecordHeader {
    /// The open record.
    pub const OPEN: Self = Self {
        rm: RM_LOG,
        kind: KIND_OPEN,
        group_end: true,
        page_images: false,
        space: 0,
        txn: None,
    };

    /// A checkpoint record.
    pub const CHECKPOINT: Self = Self {
        kind: KIND_CHECKPOINT,
        ..Self::OPEN
    };

    /// Length of a record with a body of `body` bytes, padding included.
    ///
    /// # Returns
    /// `None` if it would be longer than [`MAX_RECORD`].
    #[must_use]
    pub const fn record_len(&self, body: usize) -> Option<usize> {
        let fixed = RECORD_HEADER + if self.txn.is_some() { TXN_FIELDS } else { 0 };
        if body > MAX_RECORD - fixed {
            None
        } else {
            Some((fixed + body).next_multiple_of(RECORD_ALIGN))
        }
    }

    /// Appends a record to `out`, without its stamp (see [`stamp`]).
    ///
    /// # Returns
    /// The record's length, or `None` (and `out` unchanged) if it would be
    /// longer than [`MAX_RECORD`].
    pub fn append_to(&self, body: &[u8], out: &mut Vec<u8>) -> Option<usize> {
        let len = self.record_len(body.len())?;
        let at = out.len();
        let mut flag_bits = 0;
        for (on, bit) in [
            (self.group_end, flags::GROUP_END),
            (self.txn.is_some(), flags::TXN),
            (self.page_images, flags::PAGE_IMAGES),
            (
                self.txn.is_some_and(|t| t.compensation),
                flags::COMPENSATION,
            ),
        ] {
            if on {
                flag_bits |= bit;
            }
        }
        push_header(out, len, self.rm, self.kind, flag_bits, self.space);
        if let Some(t) = self.txn {
            out.extend_from_slice(&t.txn.to_le_bytes());
            out.extend_from_slice(&t.prev.get().to_le_bytes());
        }
        out.extend_from_slice(body);
        out.resize(at + len, 0);
        Some(len)
    }
}

fn push_header(out: &mut Vec<u8>, len: usize, rm: u8, kind: u8, flag_bits: u16, space: u32) {
    #[allow(clippy::cast_possible_truncation)] // at most MAX_RECORD
    out.extend_from_slice(&(len as u32).to_le_bytes());
    out.extend_from_slice(&[0; 12]); // crc, prev_crc, durable_back
    out.extend_from_slice(&[rm, kind]);
    out.extend_from_slice(&flag_bits.to_le_bytes());
    out.extend_from_slice(&space.to_le_bytes());
}

/// Appends a filler of exactly `len` bytes to `out`, without its stamp.
///
/// # Panics
/// If `len` is not a valid record length.
pub fn append_filler(len: usize, out: &mut Vec<u8>) {
    assert!(valid_len(len), "invalid filler length");
    let at = out.len();
    push_header(out, len, RM_LOG, KIND_FILLER, 0, 0);
    out.resize(at + len, 0);
}

const fn valid_len(len: usize) -> bool {
    len >= RECORD_HEADER && len <= MAX_RECORD && len.is_multiple_of(RECORD_ALIGN)
}

/// Completes a record: the durable claim, the link to the previous record
/// and the checksum.
///
/// # Arguments
/// * `record` - exactly one record, as laid out by [`RecordHeader::append_to`].
/// * `start` - its position.
/// * `prev_crc` - checksum of the record before it.
/// * `durable` - everything below this position is durable.
///
/// # Returns
/// The record's checksum, the `prev_crc` of the next record.
///
/// # Panics
/// If `durable` is above `start`, not a multiple of 8 below it, or more than
/// 32 GiB below it. The claim must be exact or too low: one that is too high
/// makes a healthy log look corrupt.
pub fn stamp(seed: Seed, record: &mut [u8], start: Lsn, prev_crc: u32, durable: Lsn) -> u32 {
    debug_assert_eq!(u32_at(record, 0) as usize, record.len());
    let distance = start.get().checked_sub(durable.get());
    let back = distance
        .filter(|d| d.is_multiple_of(8))
        .and_then(|d| u32::try_from(d / 8).ok());
    let Some(back) = back else {
        panic!("a record at {start:?} cannot claim {durable:?}");
    };
    record[8..12].copy_from_slice(&prev_crc.to_le_bytes());
    record[12..16].copy_from_slice(&back.to_le_bytes());
    let crc = seed.checksum(start, record);
    record[4..8].copy_from_slice(&crc.to_le_bytes());
    crc
}

/// A record with a valid checksum.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Record<'a> {
    bytes: &'a [u8],
    start: Lsn,
}

impl<'a> Record<'a> {
    /// Decodes the record at the start of `bytes`.
    ///
    /// Only the length and the checksum are checked. What an intact record
    /// may contain is checked by [`Record::check`], because breaking those
    /// rules is corruption, while a failure here may be the end of the log.
    ///
    /// # Arguments
    /// * `bytes` - the rest of the segment from `start` on.
    ///
    /// # Returns
    /// `None` if there is no record, also if it would end past [`Lsn::MAX`],
    /// where no segment can be (review 3A).
    ///
    /// # Complexity
    /// O(record length).
    #[must_use]
    pub fn decode(seed: Seed, bytes: &'a [u8], start: Lsn) -> Option<Self> {
        let record = framed(bytes)?;
        start.get().checked_add(record.len() as u64)?;
        (u32_at(record, 4) == seed.checksum(start, record)).then_some(Self {
            bytes: record,
            start,
        })
    }

    /// Like [`Record::decode`], but only if the record's durable claim is
    /// above `end`. The claim is tested first, so positions that hold no
    /// such record rarely cost a checksum. A record that breaks a rule of
    /// the format counts: its checksum shows that it was written.
    pub(crate) fn decode_claiming_above(
        seed: Seed,
        bytes: &'a [u8],
        start: Lsn,
        end: Lsn,
    ) -> Option<Self> {
        let r = Self {
            bytes: framed(bytes)?,
            start,
        };
        (r.durable_claim() > end).then_some(())?;
        Self::decode(seed, bytes, start)
    }

    /// Wraps the bytes of a record that was decoded before.
    pub(crate) const fn from_decoded(bytes: &'a [u8], start: Lsn) -> Self {
        Self { bytes, start }
    }

    /// The whole record.
    #[must_use]
    pub const fn bytes(&self) -> &'a [u8] {
        self.bytes
    }

    /// Position of the record.
    #[must_use]
    pub const fn start(&self) -> Lsn {
        self.start
    }

    /// Position after the record, not normalized.
    #[must_use]
    pub const fn end(&self) -> Lsn {
        Lsn::new(self.start.get() + self.bytes.len() as u64)
    }

    /// The record's checksum.
    #[must_use]
    pub fn crc(&self) -> u32 {
        u32_at(self.bytes, 4)
    }

    /// Checksum of the record before it.
    #[must_use]
    pub fn prev_crc(&self) -> u32 {
        u32_at(self.bytes, 8)
    }

    /// The position below which everything was durable when the record was
    /// written.
    #[must_use]
    pub fn durable_claim(&self) -> Lsn {
        let back = u64::from(u32_at(self.bytes, 12)) * 8;
        Lsn::new(self.start.get().saturating_sub(back))
    }

    /// The flag bits ([`flags`]).
    #[must_use]
    pub fn flag_bits(&self) -> u16 {
        u16_at(self.bytes, 18)
    }

    /// `true` for a filler.
    #[must_use]
    pub fn is_filler(&self) -> bool {
        self.bytes[16] == RM_LOG && self.bytes[17] == KIND_FILLER
    }

    /// `true` for an open record.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.bytes[16] == RM_LOG && self.bytes[17] == KIND_OPEN
    }

    /// `true` for a checkpoint record.
    #[must_use]
    pub fn is_checkpoint(&self) -> bool {
        self.bytes[16] == RM_LOG && self.bytes[17] == KIND_CHECKPOINT
    }

    /// The timestamp of a commit record.
    ///
    /// # Returns
    /// `None` if it is another record or breaks a rule for commits: a group
    /// of its own, and a timestamp above the transaction's ID.
    #[must_use]
    pub fn commit(&self) -> Option<u64> {
        let h = self.header();
        let txn = h.txn.filter(|t| !t.compensation)?;
        let shape = (h.rm, h.kind) == (RM_TXN, KIND_COMMIT) && h.group_end && !h.page_images;
        let ts = u64::from_le_bytes(self.body().try_into().ok()?);
        (shape && ts > txn.txn && ts <= MAX_TS).then_some(ts)
    }

    /// The fields the operation chose. Meaningful if [`Record::check`]
    /// passes.
    #[must_use]
    pub fn header(&self) -> RecordHeader {
        let bits = self.flag_bits();
        let has_txn = bits & flags::TXN != 0 && self.bytes.len() >= RECORD_HEADER + TXN_FIELDS;
        RecordHeader {
            rm: self.bytes[16],
            kind: self.bytes[17],
            group_end: bits & flags::GROUP_END != 0,
            page_images: bits & flags::PAGE_IMAGES != 0,
            space: u32_at(self.bytes, 20),
            txn: has_txn.then(|| TxnFields {
                txn: u64_at(self.bytes, 24),
                prev: Lsn::new(u64_at(self.bytes, 32)),
                compensation: bits & flags::COMPENSATION != 0,
            }),
        }
    }

    /// The body, with up to 7 bytes of zero padding after it: the length of
    /// its contents is for the resource manager to know.
    #[must_use]
    pub fn body(&self) -> &'a [u8] {
        let fixed = if self.header().txn.is_some() {
            RECORD_HEADER + TXN_FIELDS
        } else {
            RECORD_HEADER
        };
        &self.bytes[fixed..]
    }

    /// Checks the rules of the format that an intact record must follow,
    /// wherever it is. The log's reader also checks its place and its group.
    ///
    /// # Errors
    /// The rule it breaks.
    pub fn check(&self) -> Result<(), RuleError> {
        let h = self.header();
        let bits = self.flag_bits();
        if bits & !flags::ALL != 0 {
            return Err(RuleError::UnknownFlags(bits));
        }
        if bits & (flags::TXN | flags::COMPENSATION) != 0 {
            // Also `None` if the record is too short for the fields.
            let valid = h.txn.is_some_and(|t| {
                (1..=MAX_TS).contains(&t.txn) && t.prev.get().is_multiple_of(RECORD_ALIGN as u64)
            });
            if !valid {
                return Err(RuleError::BadTxn);
            }
        }
        if h.space != 0 {
            return Err(RuleError::UnknownSpace(h.space));
        }
        if h.rm == RM_TXN {
            return match h.kind {
                KIND_COMMIT if self.commit().is_some() => Ok(()),
                KIND_COMMIT => Err(RuleError::BadCommit),
                k => Err(RuleError::UnknownTxnKind(k)),
            };
        }
        if h.rm != RM_LOG {
            return Ok(());
        }
        match h.kind {
            KIND_FILLER if bits == 0 && self.body().iter().all(|&b| b == 0) => Ok(()),
            KIND_FILLER => Err(RuleError::BadFiller),
            KIND_OPEN if h == RecordHeader::OPEN && self.body().len() == 8 => Ok(()),
            KIND_OPEN => Err(RuleError::BadOpen),
            KIND_CHECKPOINT
                if h == RecordHeader::CHECKPOINT && self.body().len() <= MAX_CHECKPOINT =>
            {
                Ok(())
            }
            KIND_CHECKPOINT => Err(RuleError::BadCheckpoint),
            k => Err(RuleError::UnknownLogKind(k)),
        }
    }
}

/// The bytes of the record at the start of `bytes`, if its length is valid.
fn framed(bytes: &[u8]) -> Option<&[u8]> {
    if bytes.len() < RECORD_HEADER {
        return None;
    }
    let len = u32_at(bytes, 0) as usize;
    if valid_len(len) {
        bytes.get(..len)
    } else {
        None
    }
}

/// A rule of the format that an intact record breaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuleError {
    /// Flag bits that the format does not define.
    UnknownFlags(u16),
    /// Transaction fields that are missing or impossible.
    BadTxn,
    /// A commit record with other fields or an impossible timestamp.
    BadCommit,
    /// A transaction record of a kind that the format does not define.
    UnknownTxnKind(u8),
    /// The record at which undo would go on is not below this one.
    PrevNotBelow,
    /// Two records in an atomic group that do not follow each other in one
    /// transaction, or a compensation beside another record to undo.
    TxnInGroup,
    /// A commit record inside an atomic group.
    CommitInGroup,
    /// A page space other than 0, which this format does not have.
    UnknownSpace(u32),
    /// A filler with flags or a body other than zeros.
    BadFiller,
    /// An open record with other fields or a body other than a nonce.
    BadOpen,
    /// A checkpoint record with other fields or too long a body.
    BadCheckpoint,
    /// A log record of a kind that the format does not define.
    UnknownLogKind(u8),
    /// A filler inside an atomic group that does not end the segment.
    FillerInGroup,
    /// An open record inside an atomic group.
    OpenInGroup,
    /// A checkpoint record inside an atomic group.
    CheckpointInGroup,
    /// The redo LSN lies inside an atomic group.
    RedoInGroup,
}

impl fmt::Display for RuleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownFlags(b) => write!(f, "unknown record flags {b:#06x}"),
            Self::BadTxn => f.write_str("missing or impossible transaction fields"),
            Self::BadCommit => f.write_str("malformed commit record"),
            Self::UnknownTxnKind(k) => write!(f, "unknown transaction record kind {k}"),
            Self::PrevNotBelow => f.write_str("undo would not go backwards from this record"),
            Self::TxnInGroup => {
                f.write_str("the transaction records of an atomic group do not belong together")
            }
            Self::CommitInGroup => f.write_str("commit inside an atomic group"),
            Self::UnknownSpace(space) => write!(f, "unknown page space {space}"),
            Self::BadFiller => f.write_str("malformed filler record"),
            Self::BadOpen => f.write_str("malformed open record"),
            Self::BadCheckpoint => f.write_str("malformed checkpoint record"),
            Self::UnknownLogKind(k) => write!(f, "unknown log record kind {k}"),
            Self::FillerInGroup => f.write_str("filler inside an atomic group"),
            Self::OpenInGroup => f.write_str("the log was opened inside an atomic group"),
            Self::CheckpointInGroup => f.write_str("checkpoint inside an atomic group"),
            Self::RedoInGroup => f.write_str("the redo LSN lies inside an atomic group"),
        }
    }
}

impl std::error::Error for RuleError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testlog::LOG;
    use proptest::prelude::*;

    const PLAIN: RecordHeader = RecordHeader {
        rm: 9,
        kind: 4,
        group_end: true,
        page_images: false,
        space: 0,
        txn: None,
    };

    fn sealed(h: &RecordHeader, body: &[u8], start: u64) -> Vec<u8> {
        let mut out = Vec::new();
        h.append_to(body, &mut out).unwrap();
        stamp(
            Seed::new(&LOG),
            &mut out,
            Lsn::new(start),
            0xA1B2_C3D4,
            Lsn::new(start - 16),
        );
        out
    }

    /// A record that would end past the last LSN is none, sealed or not.
    #[test]
    fn no_record_ends_past_the_last_position() {
        let seed = Seed::new(&LOG);
        let fits = u64::MAX - 32;
        let r = sealed(&PLAIN, b"x", fits);
        assert_eq!(r.len(), 32);
        assert_eq!(
            Record::decode(seed, &r, Lsn::new(fits)).unwrap().end(),
            Lsn::MAX
        );
        let past = u64::MAX - 24;
        let r = sealed(&PLAIN, b"x", past);
        assert!(Record::decode(seed, &r, Lsn::new(past)).is_none());
    }

    /// Pins the layout: these bytes may change only with the WAL format.
    #[test]
    fn record_layout() {
        let h = RecordHeader {
            page_images: true,
            space: 0x0102_0304,
            txn: Some(TxnFields {
                txn: 5,
                prev: Lsn::new(16),
                compensation: true,
            }),
            ..PLAIN
        };
        let r = sealed(&h, b"abc", 4096);
        assert_eq!(r.len(), 48);
        assert_eq!(r[..4], 48u32.to_le_bytes());
        assert_eq!(r[8..12], 0xA1B2_C3D4u32.to_le_bytes());
        assert_eq!(r[12..16], 2u32.to_le_bytes());
        assert_eq!(r[16..24], [9, 4, 0b1111, 0, 4, 3, 2, 1]);
        assert_eq!(r[24..40], [5, 0, 0, 0, 0, 0, 0, 0, 16, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&r[40..], b"abc\0\0\0\0\0");
        let mut covered = LOG.cluster_id.to_vec();
        covered.extend_from_slice(&1u64.to_le_bytes());
        covered.extend_from_slice(&4096u64.to_le_bytes());
        covered.extend_from_slice(&r[..4]);
        covered.extend_from_slice(&r[8..]);
        assert_eq!(r[4..8], crc32c(&covered).to_le_bytes());

        let d = Record::decode(Seed::new(&LOG), &r, Lsn::new(4096)).unwrap();
        assert_eq!(d.header(), h);
        assert_eq!(d.check(), Err(RuleError::UnknownSpace(0x0102_0304)));
        assert_eq!(d.body(), b"abc\0\0\0\0\0");
        assert_eq!((d.start().get(), d.end().get()), (4096, 4144));
        assert_eq!(d.prev_crc(), 0xA1B2_C3D4);
        assert_eq!(d.durable_claim(), Lsn::new(4080));
        assert_eq!(d.bytes(), &r[..]);
        assert!(!d.is_filler() && !d.is_open());
    }

    /// The test vector of `docs/format/wal.md`, computed independently.
    #[test]
    fn published_test_vector() {
        let log = LogId {
            cluster_id: std::array::from_fn(|i| i.to_le_bytes()[0]),
            timeline: 1,
            geometry: crate::segment::Geometry::DEFAULT,
        };
        let header = crate::segment::SegmentHeader::new(log, 1).unwrap();
        assert_eq!(u32_at(&header.encode(), 56), 0x7ba7_97d9);
        assert_eq!(header.first_lsn.get(), 67_104_768);
        let mut r = Vec::new();
        RecordHeader::OPEN
            .append_to(&[1, 2, 3, 4, 5, 6, 7, 8], &mut r)
            .unwrap();
        let at = header.first_lsn;
        stamp(Seed::new(&log), &mut r, at, 0, at);
        assert_eq!(
            r,
            [
                0x20, 0x00, 0x00, 0x00, 0xfd, 0x6c, 0xf9, 0x5f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x02, 0x03, 0x04,
                0x05, 0x06, 0x07, 0x08
            ]
        );
    }

    #[test]
    fn lengths() {
        assert_eq!(PLAIN.record_len(0), Some(24));
        assert_eq!(PLAIN.record_len(1), Some(32));
        assert_eq!(PLAIN.record_len(MAX_RECORD - 24), Some(MAX_RECORD));
        assert_eq!(PLAIN.record_len(MAX_RECORD - 23), None);
        assert_eq!(PLAIN.record_len(usize::MAX), None);
        let mut out = vec![1];
        assert_eq!(PLAIN.append_to(&vec![0; MAX_RECORD], &mut out), None);
        assert_eq!(out, [1]);
        let seed = Seed::new(&LOG);
        for len in [0u32, 8, 16, 25, 32 * 1024 + 8, u32::MAX] {
            let mut b = vec![0; 40_000];
            b[..4].copy_from_slice(&len.to_le_bytes());
            assert_eq!(Record::decode(seed, &b, Lsn::new(8)), None, "{len}");
        }
        assert_eq!(Record::decode(seed, &[24; 23], Lsn::new(8)), None);
        // Cut off by the end of the segment.
        let r = sealed(&PLAIN, b"0123456789", 4096);
        assert_eq!(
            Record::decode(seed, &r[..r.len() - 8], Lsn::new(4096)),
            None
        );
    }

    #[test]
    fn a_record_is_bound_to_its_place() {
        let r = sealed(&PLAIN, b"x", 4096);
        let seed = Seed::new(&LOG);
        assert!(Record::decode(seed, &r, Lsn::new(4096)).is_some());
        assert_eq!(Record::decode(seed, &r, Lsn::new(4104)), None);
        let other = LogId {
            cluster_id: [1; 16],
            ..LOG
        };
        assert_eq!(Record::decode(Seed::new(&other), &r, Lsn::new(4096)), None);
        let promoted = LogId { timeline: 2, ..LOG };
        assert_eq!(
            Record::decode(Seed::new(&promoted), &r, Lsn::new(4096)),
            None
        );
    }

    #[test]
    fn claims_are_exact_or_refused() {
        let try_claim = |start: u64, durable: u64| {
            std::panic::catch_unwind(|| {
                let mut r = Vec::new();
                PLAIN.append_to(b"", &mut r);
                stamp(
                    Seed::new(&LOG),
                    &mut r,
                    Lsn::new(start),
                    0,
                    Lsn::new(durable),
                );
                Record::from_decoded(&r, Lsn::new(start))
                    .durable_claim()
                    .get()
            })
            .ok()
        };
        let far = u64::from(u32::MAX) * 8;
        assert_eq!(try_claim(far + 80, 80), Some(80));
        assert_eq!(try_claim(far + 88, 80), None);
        assert_eq!(try_claim(80, 80), Some(80));
        assert_eq!(try_claim(80, 88), None);
        assert_eq!(try_claim(80, 79), None);
    }

    #[test]
    fn rules_for_intact_records() {
        let check = |f: &dyn Fn(&mut Vec<u8>)| {
            let mut r = Vec::new();
            f(&mut r);
            Record::from_decoded(&r, Lsn::new(8)).check()
        };
        assert_eq!(check(&|r| append_filler(4096, r)), Ok(()));
        assert_eq!(check(&|r| append_filler(24, r)), Ok(()));
        let open = |r: &mut Vec<u8>| {
            RecordHeader::OPEN.append_to(&[7; 8], r).unwrap();
        };
        assert_eq!(check(&open), Ok(()));
        let checkpoint = |r: &mut Vec<u8>| {
            let body = [7; MAX_CHECKPOINT];
            RecordHeader::CHECKPOINT.append_to(&body, r).unwrap();
        };
        assert_eq!(check(&checkpoint), Ok(()));
        let edit = |base: &dyn Fn(&mut Vec<u8>), at: usize, v: u8| {
            check(&|r| {
                base(r);
                r[at] = v;
            })
        };
        let filler = |r: &mut Vec<u8>| append_filler(40, r);
        let plain = |r: &mut Vec<u8>| {
            PLAIN.append_to(b"", r).unwrap();
        };
        for (got, want) in [
            (edit(&filler, 18, 1), RuleError::BadFiller),
            (edit(&filler, 20, 1), RuleError::UnknownSpace(1)),
            (edit(&filler, 39, 1), RuleError::BadFiller),
            (edit(&filler, 17, 3), RuleError::UnknownLogKind(3)),
            (edit(&checkpoint, 18, 0), RuleError::BadCheckpoint),
            (edit(&checkpoint, 18, 5), RuleError::BadCheckpoint),
            (edit(&checkpoint, 20, 1), RuleError::UnknownSpace(1)),
            (
                check(&|r| {
                    let body = [7; MAX_CHECKPOINT + 1];
                    RecordHeader::CHECKPOINT.append_to(&body, r).unwrap();
                }),
                RuleError::BadCheckpoint,
            ),
            (edit(&open, 18, 0), RuleError::BadOpen),
            (edit(&open, 20, 1), RuleError::UnknownSpace(1)),
            (edit(&plain, 18, 16), RuleError::UnknownFlags(16)),
            (edit(&plain, 18, 8), RuleError::BadTxn),
            (edit(&plain, 19, 1), RuleError::UnknownFlags(0x101)),
            (edit(&plain, 18, 2), RuleError::BadTxn), // too short
            (edit(&open, 18, 3), RuleError::BadTxn),
            (
                check(&|r| {
                    RecordHeader::OPEN.append_to(&[7; 9], r).unwrap();
                }),
                RuleError::BadOpen,
            ),
        ] {
            assert_eq!(got, Err(want));
            assert!(!want.to_string().is_empty());
        }
        assert!(RuleError::FillerInGroup.to_string().contains("filler"));
        assert!(RuleError::OpenInGroup.to_string().contains("opened"));
    }

    #[test]
    fn rules_for_transaction_records() {
        let check = |rm, kind, group_end, page_images, txn, prev, compensation, body: &[u8]| {
            let txn = Some(TxnFields {
                txn,
                prev: Lsn::new(prev),
                compensation,
            });
            let h = RecordHeader {
                rm,
                kind,
                group_end,
                page_images,
                space: 0,
                txn,
            };
            let mut r = Vec::new();
            h.append_to(body, &mut r).unwrap();
            let r = Record::from_decoded(&r, Lsn::new(8));
            (r.check(), r.commit())
        };
        let ts = |n: u64| n.to_le_bytes();
        let change = |txn, prev, comp| check(9, 1, false, true, txn, prev, comp, b"x").0;
        assert_eq!(change(1, 0, false), Ok(()));
        assert_eq!(change(MAX_TS, 80, true), Ok(()));
        for (txn, prev) in [(0, 0), (MAX_TS + 1, 0), (1, 4)] {
            assert_eq!(change(txn, prev, false), Err(RuleError::BadTxn));
        }
        let commit = |end, images, comp, body: &[u8]| {
            check(RM_TXN, KIND_COMMIT, end, images, 5, 0, comp, body)
        };
        assert_eq!(commit(true, false, false, &ts(6)), (Ok(()), Some(6)));
        assert_eq!(commit(true, false, false, &ts(MAX_TS)).0, Ok(()));
        for (got, _) in [
            commit(false, false, false, &ts(6)),
            commit(true, true, false, &ts(6)),
            commit(true, false, true, &ts(6)),
            commit(true, false, false, &ts(5)),
            commit(true, false, false, &ts(MAX_TS + 1)),
            commit(true, false, false, b""),
            commit(true, false, false, &[1; 16]),
        ] {
            assert_eq!(got, Err(RuleError::BadCommit));
        }
        let other = check(RM_TXN, 2, true, false, 5, 0, false, &ts(6));
        assert_eq!(other, (Err(RuleError::UnknownTxnKind(2)), None));
        // Without the fields it is no commit, and the log's own records have none.
        let bare = RecordHeader {
            rm: RM_TXN,
            kind: KIND_COMMIT,
            ..PLAIN
        };
        let mut r = Vec::new();
        bare.append_to(&ts(6), &mut r).unwrap();
        let r = Record::from_decoded(&r, Lsn::new(8));
        assert_eq!(r.check(), Err(RuleError::BadCommit));
        let own = check(RM_LOG, KIND_OPEN, true, false, 5, 0, false, &ts(6));
        assert_eq!(own.0, Err(RuleError::BadOpen));
        for rule in [
            RuleError::PrevNotBelow,
            RuleError::TxnInGroup,
            RuleError::CommitInGroup,
            RuleError::RedoInGroup,
        ] {
            assert!(!rule.to_string().is_empty());
        }
    }

    #[test]
    #[should_panic(expected = "invalid filler length")]
    fn fillers_have_valid_lengths() {
        append_filler(16, &mut Vec::new());
    }

    /// Any single flipped bit is detected, the checksum field included.
    #[test]
    fn every_flipped_bit_is_detected() {
        let mut r = sealed(&PLAIN, &[0x5A; 100], 4096);
        r.resize(MAX_RECORD, 0); // a longer length must not go out of bounds
        for bit in 0..128 * 8 {
            r[bit / 8] ^= 1 << (bit % 8);
            assert_eq!(
                Record::decode(Seed::new(&LOG), &r, Lsn::new(4096)),
                None,
                "{bit}"
            );
            r[bit / 8] ^= 1 << (bit % 8);
        }
    }

    proptest! {
        #[test]
        fn round_trip(
            rm in 1u8..,
            kind: u8,
            group_end: bool,
            page_images: bool,
            space: u32,
            txn in proptest::option::of((any::<u64>(), any::<u64>(), any::<bool>())),
            body in proptest::collection::vec(any::<u8>(), 0..300),
            at in 2u64..1 << 50,
        ) {
            let txn = txn.map(|(txn, prev, compensation)| TxnFields {
                txn, prev: Lsn::new(prev), compensation,
            });
            prop_assume!(rm != RM_TXN);
            let h = RecordHeader { rm, kind, group_end, page_images, space, txn };
            let r = sealed(&h, &body, at * 8);
            prop_assert_eq!(Some(r.len()), h.record_len(body.len()));
            let d = Record::decode(Seed::new(&LOG), &r, Lsn::new(at * 8)).unwrap();
            prop_assert_eq!(d.header(), h);
            let rule = match (txn, space) {
                (Some(t), _) if t.txn == 0 || t.txn > MAX_TS || t.prev.get() % 8 != 0 => {
                    Err(RuleError::BadTxn)
                }
                (_, 0) => Ok(()),
                (_, n) => Err(RuleError::UnknownSpace(n)),
            };
            prop_assert_eq!(d.check(), rule);
            prop_assert_eq!(&d.body()[..body.len()], &body[..]);
            prop_assert!(d.body()[body.len()..].iter().all(|&b| b == 0));
        }

        #[test]
        fn decoding_any_bytes_is_safe(b in proptest::collection::vec(any::<u8>(), 0..200), len in 0u32..64) {
            let mut b = b;
            if b.len() >= 4 { b[..4].copy_from_slice(&(len * 8).to_le_bytes()); }
            prop_assert_eq!(Record::decode(Seed::new(&LOG), &b, Lsn::new(8)), None);
        }
    }
}
