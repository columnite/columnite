// SPDX-License-Identifier: AGPL-3.0-only

//! Positions in the log, and the header of a segment file.

use std::fmt;

use columnite_base::crc32c::crc32c;
use columnite_base::id::Lsn;

use crate::record::{MAX_RECORD, RECORD_HEADER};
use crate::{u32_at, u64_at};

/// Bytes before the first record of a segment.
pub const SEGMENT_HEADER: usize = 4096;
/// Magic number at the start of every segment.
pub const MAGIC: [u8; 8] = *b"CLMNWLOG";
/// Format version of segments and the records in them.
pub const FORMAT: u32 = 2;
/// Number of a new database's first segment. Segment 0 does not exist, so
/// [`Lsn::ZERO`] is never a position.
pub const FIRST_SEGMENT: u64 = 1;
/// The header's checksum covers the bytes before this offset.
const CRC_AT: usize = 56;

/// Fewer bytes than this at a segment's end stay unused: the length of an
/// open record. Log data can therefore always continue with an open record,
/// whose nonce makes what follows it differ from anything an earlier run left
/// there. With less room a filler would have to come first, and that would be
/// the same bytes every time.
const MIN_ROOM: u64 = RECORD_HEADER as u64 + 8;

/// Size of the segment files, and with it the mapping between LSNs and
/// positions in them.
///
/// # Examples
/// ```
/// use columnite_base::id::Lsn;
/// use columnite_wal::segment::Geometry;
///
/// let g = Geometry::DEFAULT;
/// let start = g.segment_start(1).unwrap();
/// assert_eq!(g.locate(start), (1, 4096));
/// // The last 24 bytes of a segment are never used: the next segment.
/// // (Likewise the last 16 or 8.)
/// let gap = Lsn::new(g.segment_start(2).unwrap().get() - 24);
/// assert_eq!(g.normalize(gap), g.segment_start(2).unwrap());
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    segment_size: u32,
}

impl Geometry {
    /// 64 MiB segments: every real database.
    pub const DEFAULT: Self = Self {
        segment_size: 64 << 20,
    };

    /// A geometry with another segment size, for tests and the simulator.
    ///
    /// # Returns
    /// `None` unless the size is a multiple of 4 KiB from 128 KiB to 1 GiB.
    #[must_use]
    pub const fn new(segment_size: u32) -> Option<Self> {
        if segment_size.is_multiple_of(4096)
            && segment_size as usize >= 4 * MAX_RECORD
            && segment_size <= 1 << 30
        {
            Some(Self { segment_size })
        } else {
            None
        }
    }

    /// Size of a segment file.
    #[must_use]
    pub const fn segment_size(self) -> usize {
        self.segment_size as usize
    }

    /// Bytes of records in one segment.
    pub(crate) const fn data_len(self) -> u64 {
        self.segment_size as u64 - SEGMENT_HEADER as u64
    }

    /// LSN of the first record of a segment.
    ///
    /// # Returns
    /// `None` for segment 0, which does not exist, and if the segment would
    /// end beyond the largest LSN.
    #[must_use]
    pub const fn segment_start(self, number: u64) -> Option<Lsn> {
        if number < FIRST_SEGMENT {
            return None;
        }
        match number.checked_mul(self.data_len()) {
            Some(start) if start.checked_add(self.data_len()).is_some() => Some(Lsn::new(start)),
            _ => None,
        }
    }

    /// The segment and the byte offset in its file of a position.
    #[must_use]
    pub const fn locate(self, lsn: Lsn) -> (u64, usize) {
        let offset = lsn.get() % self.data_len();
        #[allow(clippy::cast_possible_truncation)] // below the segment size
        (
            lsn.get() / self.data_len(),
            offset as usize + SEGMENT_HEADER,
        )
    }

    /// The normal form of a position: where fewer than 32 bytes are left in
    /// the segment, the start of the next segment.
    /// Every position that is stored or compared must be normal.
    #[must_use]
    pub const fn normalize(self, lsn: Lsn) -> Lsn {
        let left = self.data_len() - lsn.get() % self.data_len();
        if left < MIN_ROOM {
            Lsn::new(lsn.get().saturating_add(left))
        } else {
            lsn
        }
    }
}

/// Directory of the segments in the data directory.
pub const DIRECTORY: &str = "wal";

/// File name of a segment inside `wal/`.
#[must_use]
pub fn file_name(number: u64) -> String {
    format!("{number:016x}.wal")
}

/// The segment number of a file name made by [`file_name`].
///
/// # Returns
/// `None` for any other name, including other spellings of a number.
#[must_use]
pub fn parse_file_name(name: &str) -> Option<u64> {
    let number = u64::from_str_radix(name.strip_suffix(".wal")?, 16).ok()?;
    (number >= FIRST_SEGMENT && file_name(number) == name).then_some(number)
}

/// What all segments of one log have in common.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogId {
    /// The database's cluster ID.
    pub cluster_id: [u8; 16],
    /// The timeline; 1 until a replica is promoted (Phase 7).
    pub timeline: u64,
    /// Size of the segments.
    pub geometry: Geometry,
}

/// The header of a segment file.
///
/// | Offset | Field | Size |
/// | --- | --- | --- |
/// | 0 | magic `CLMNWLOG` | 8 |
/// | 8 | format | 4 |
/// | 12 | segment size | 4 |
/// | 16 | cluster ID | 16 |
/// | 32 | segment number | 8 |
/// | 40 | first LSN | 8 |
/// | 48 | timeline | 8 |
/// | 56 | CRC32C of bytes 0..56 | 4 |
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SegmentHeader {
    /// Identity of the log.
    pub log: LogId,
    /// Number of the segment.
    pub number: u64,
    /// LSN of its first record.
    pub first_lsn: Lsn,
}

impl SegmentHeader {
    /// The header of segment `number`.
    ///
    /// # Returns
    /// `None` if the segment lies beyond the largest LSN.
    #[must_use]
    pub const fn new(log: LogId, number: u64) -> Option<Self> {
        match log.geometry.segment_start(number) {
            Some(first_lsn) => Some(Self {
                log,
                number,
                first_lsn,
            }),
            None => None,
        }
    }

    /// Encodes the header as the first [`SEGMENT_HEADER`] bytes of the file.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut h = vec![0u8; SEGMENT_HEADER];
        h[..8].copy_from_slice(&MAGIC);
        h[8..12].copy_from_slice(&FORMAT.to_le_bytes());
        h[12..16].copy_from_slice(&self.log.geometry.segment_size.to_le_bytes());
        h[16..32].copy_from_slice(&self.log.cluster_id);
        h[32..40].copy_from_slice(&self.number.to_le_bytes());
        h[40..48].copy_from_slice(&self.first_lsn.get().to_le_bytes());
        h[48..56].copy_from_slice(&self.log.timeline.to_le_bytes());
        let crc = crc32c(&h[..CRC_AT]);
        h[CRC_AT..CRC_AT + 4].copy_from_slice(&crc.to_le_bytes());
        h
    }

    /// Decodes the start of a segment file, without knowing which log it
    /// belongs to ([`SegmentHeader::verify`] compares that).
    ///
    /// # Errors
    /// The first check that fails, in the order of `docs/format/wal.md`.
    pub fn decode(bytes: &[u8]) -> Result<Self, SegmentError> {
        let Some(h) = bytes.get(..SEGMENT_HEADER) else {
            return Err(SegmentError::WrongLength(bytes.len()));
        };
        if h[..8] != MAGIC {
            return Err(SegmentError::BadMagic);
        }
        let stored = u32_at(h, CRC_AT);
        let computed = crc32c(&h[..CRC_AT]);
        if stored != computed {
            return Err(SegmentError::Checksum { stored, computed });
        }
        let format = u32_at(h, 8);
        if format != FORMAT {
            return Err(SegmentError::UnknownFormat(format));
        }
        let size = u32_at(h, 12);
        let geometry = Geometry::new(size).ok_or(SegmentError::SegmentSize(size))?;
        if h[CRC_AT + 4..].iter().any(|&b| b != 0) {
            return Err(SegmentError::Padding);
        }
        let mut cluster_id = [0u8; 16];
        cluster_id.copy_from_slice(&h[16..32]);
        let number = u64_at(h, 32);
        let first_lsn = Lsn::new(u64_at(h, 40));
        if geometry.segment_start(number) != Some(first_lsn) {
            return Err(SegmentError::FirstLsn { number, first_lsn });
        }
        Ok(Self {
            log: LogId {
                cluster_id,
                timeline: u64_at(h, 48),
                geometry,
            },
            number,
            first_lsn,
        })
    }

    /// Checks that `file`, the whole contents of a segment file, is segment
    /// `number` of `log`.
    ///
    /// # Errors
    /// The first check that fails.
    pub fn verify(file: &[u8], log: &LogId, number: u64) -> Result<(), SegmentError> {
        let h = Self::decode(file)?;
        if h.log.geometry != log.geometry {
            return Err(SegmentError::SegmentSize(h.log.geometry.segment_size));
        }
        if file.len() != log.geometry.segment_size() {
            return Err(SegmentError::WrongLength(file.len()));
        }
        if h.log.cluster_id != log.cluster_id {
            return Err(SegmentError::OtherDatabase);
        }
        if h.number != number {
            return Err(SegmentError::WrongNumber(h.number));
        }
        if h.log.timeline != log.timeline {
            return Err(SegmentError::WrongTimeline(h.log.timeline));
        }
        Ok(())
    }
}

/// Which check a segment header failed. The caller names the file
/// ([`crate::scan::LogError::Segment`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SegmentError {
    /// The file does not have the length of a segment.
    WrongLength(usize),
    /// The file does not start with [`MAGIC`].
    BadMagic,
    /// The stored checksum does not match the header.
    Checksum {
        /// Checksum in the header.
        stored: u32,
        /// Checksum of the bytes read.
        computed: u32,
    },
    /// An intact header of a format this version does not read.
    UnknownFormat(u32),
    /// A segment size that is not valid, or not this log's.
    SegmentSize(u32),
    /// Non-zero bytes after the header fields.
    Padding,
    /// The first LSN does not follow from the number.
    FirstLsn {
        /// Segment number in the header.
        number: u64,
        /// First LSN in the header.
        first_lsn: Lsn,
    },
    /// The cluster ID is another database's.
    OtherDatabase,
    /// The header belongs to the segment with this number.
    WrongNumber(u64),
    /// The header has this timeline, not the log's.
    WrongTimeline(u64),
}

impl SegmentError {
    /// `true` if the file is intact but of another version's format. No
    /// version writes format 0, so a file that claims it is corrupt.
    #[must_use]
    pub const fn is_unsupported(&self) -> bool {
        matches!(self, Self::UnknownFormat(v) if *v != 0 && *v != FORMAT)
    }
}

impl fmt::Display for SegmentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WrongLength(n) => write!(f, "the file has {n} bytes, not a segment's length"),
            Self::BadMagic => f.write_str("not a WAL segment (wrong magic number)"),
            Self::Checksum { stored, computed } => write!(
                f,
                "header checksum mismatch (stored {stored:#010x}, computed {computed:#010x})"
            ),
            Self::UnknownFormat(v) => {
                write!(f, "unknown WAL format {v} (this version reads {FORMAT})")
            }
            Self::SegmentSize(n) => write!(f, "unsupported segment size {n}"),
            Self::Padding => f.write_str("non-zero bytes after the segment header"),
            Self::FirstLsn { number, first_lsn } => write!(
                f,
                "segment {number} cannot start at LSN {}",
                first_lsn.get()
            ),
            Self::OtherDatabase => f.write_str("the segment belongs to another database"),
            Self::WrongNumber(n) => write!(f, "the file holds segment {n}"),
            Self::WrongTimeline(t) => write!(f, "the segment is on timeline {t}"),
        }
    }
}

impl std::error::Error for SegmentError {}

/// Where a log that ended at the normal position `lsn` continues after the
/// cut that made it durable: the cut fills the rest of the block, and where
/// fewer bytes than a record header are left, the next block too, as
/// `LogBuffer` does (`docs/format/wal.md`). `lsn` itself at a boundary.
/// Saturates at [`Lsn::MAX`].
#[must_use]
pub const fn block_end(lsn: Lsn) -> Lsn {
    let block = crate::buffer::BLOCK as u64;
    let rem = (block - lsn.get() % block) % block;
    let add = if rem > 0 && rem < crate::record::RECORD_HEADER as u64 {
        rem + block
    } else {
        rem
    };
    Lsn::new(lsn.get().saturating_add(add))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testlog::{LOG, SMALL};

    fn file() -> Vec<u8> {
        let mut f = SegmentHeader::new(LOG, 3).unwrap().encode();
        f.resize(SMALL.segment_size(), 0);
        f
    }

    fn reseal(f: &mut [u8]) {
        let crc = crc32c(&f[..CRC_AT]);
        f[CRC_AT..CRC_AT + 4].copy_from_slice(&crc.to_le_bytes());
    }

    #[test]
    fn geometry_limits() {
        for bad in [
            0,
            4096,
            124 << 10,
            (128 << 10) + 8,
            (1 << 30) + 4096,
            u32::MAX,
        ] {
            assert_eq!(Geometry::new(bad), None, "{bad}");
        }
        assert_eq!(Geometry::new(64 << 20), Some(Geometry::DEFAULT));
        assert!(Geometry::new(1 << 30).is_some());
    }

    #[test]
    fn positions() {
        let data = (128 << 10) - 4096;
        assert_eq!(SMALL.segment_start(0), None);
        assert_eq!(parse_file_name(&file_name(0)), None);
        assert_eq!(SMALL.segment_start(2), Some(Lsn::new(2 * data)));
        assert_eq!(SMALL.segment_start(u64::MAX / data), None);
        assert!(SMALL.segment_start(u64::MAX / data - 1).is_some());
        assert_eq!(SMALL.segment_start(u64::MAX), None);
        assert_eq!(SMALL.locate(Lsn::new(2 * data + 40)), (2, 4136));
        assert_eq!(SMALL.locate(Lsn::new(2 * data - 8)), (1, (128 << 10) - 8));
        for (left, normal) in [
            (8, 2 * data),
            (16, 2 * data),
            (24, 2 * data),
            (32, 2 * data - 32),
        ] {
            assert_eq!(
                SMALL.normalize(Lsn::new(2 * data - left)),
                Lsn::new(normal),
                "{left}"
            );
        }
        assert_eq!(SMALL.normalize(Lsn::new(2 * data)), Lsn::new(2 * data));
        // Positions are read from disk: no input may overflow.
        assert!(SMALL.normalize(Lsn::MAX).get() >= u64::MAX - 8);
    }

    #[test]
    fn names() {
        assert_eq!(file_name(0x1a), "000000000000001a.wal");
        assert_eq!(parse_file_name("000000000000001a.wal"), Some(0x1a));
        for bad in [
            "1a.wal",
            "000000000000001A.wal",
            "+00000000000001a.wal",
            "000000000000001a.tmp",
            "00000000000000001a.wal",
            "",
        ] {
            assert_eq!(parse_file_name(bad), None, "{bad}");
        }
    }

    /// Pins the layout: these bytes may change only with [`FORMAT`].
    #[test]
    fn header_layout() {
        let f = file();
        assert_eq!(&f[..8], b"CLMNWLOG");
        assert_eq!(f[8..16], [2, 0, 0, 0, 0, 0, 2, 0]);
        assert_eq!(f[16..32], LOG.cluster_id);
        assert_eq!(u64_at(&f, 32), 3);
        assert_eq!(u64_at(&f, 40), 3 * 126_976);
        assert_eq!(u64_at(&f, 48), 1);
        assert_eq!(u32_at(&f, 56), crc32c(&f[..56]));
        assert!(f[60..4096].iter().all(|&b| b == 0));
        let h = SegmentHeader::decode(&f).unwrap();
        assert_eq!(h, SegmentHeader::new(LOG, 3).unwrap());
        assert_eq!(SegmentHeader::verify(&f, &LOG, 3), Ok(()));
        assert_eq!(SegmentHeader::new(LOG, u64::MAX), None);
    }

    #[test]
    fn every_flipped_header_bit_is_detected() {
        let mut f = file();
        for bit in 0..SEGMENT_HEADER * 8 {
            f[bit / 8] ^= 1 << (bit % 8);
            let e = SegmentHeader::verify(&f, &LOG, 3).unwrap_err();
            assert!(!e.is_unsupported(), "bit {bit}: {e}");
            f[bit / 8] ^= 1 << (bit % 8);
        }
    }

    #[test]
    fn rejections() {
        type E = SegmentError;
        let with = |at: usize, bytes: &[u8]| {
            let mut f = file();
            f[at..at + bytes.len()].copy_from_slice(bytes);
            reseal(&mut f);
            SegmentHeader::verify(&f, &LOG, 3).unwrap_err()
        };
        // Format 1 was that of Phase 1: intact, but no longer read.
        for other in [1, 3] {
            assert_eq!(with(8, &[other]), E::UnknownFormat(other.into()));
            assert!(with(8, &[other]).is_unsupported());
        }
        assert_eq!(with(8, &[0]), E::UnknownFormat(0));
        assert!(!with(8, &[0]).is_unsupported());
        assert!(!E::UnknownFormat(FORMAT).is_unsupported());
        assert_eq!(with(12, &[8]), E::SegmentSize((128 << 10) + 8));
        // Another valid size, with the first LSN that belongs to it.
        let other = LogId {
            geometry: Geometry::new(256 << 10).unwrap(),
            ..LOG
        };
        let mut f = SegmentHeader::new(other, 3).unwrap().encode();
        f.resize(256 << 10, 0);
        assert_eq!(
            SegmentHeader::verify(&f, &LOG, 3),
            Err(E::SegmentSize(256 << 10))
        );
        assert_eq!(with(16, &[0]), E::OtherDatabase);
        assert_eq!(with(48, &[2]), E::WrongTimeline(2));
        assert!(matches!(with(32, &[4]), E::FirstLsn { number: 4, .. }));
        assert!(matches!(with(32, &[0xFF; 8]), E::FirstLsn { .. }));
        assert_eq!(
            SegmentHeader::verify(&file(), &LOG, 4),
            Err(E::WrongNumber(3))
        );
        let f = file();
        assert_eq!(SegmentHeader::decode(&f[..4095]), Err(E::WrongLength(4095)));
        let short = f.len() - 4096;
        assert_eq!(
            SegmentHeader::verify(&f[..short], &LOG, 3),
            Err(E::WrongLength(short))
        );
        assert_eq!(SegmentHeader::decode(&[0; 4096]), Err(E::BadMagic));
        for e in [
            E::WrongLength(1),
            E::BadMagic,
            E::Checksum {
                stored: 1,
                computed: 2,
            },
            E::UnknownFormat(2),
            E::SegmentSize(3),
            E::Padding,
            E::FirstLsn {
                number: 1,
                first_lsn: Lsn::ZERO,
            },
            E::OtherDatabase,
            E::WrongNumber(1),
            E::WrongTimeline(2),
        ] {
            assert!(!e.to_string().is_empty());
        }
    }

    /// Adversarial test (Q4): `segment::block_end(lsn)` claims that the cut
    /// making a record at `lsn` durable leaves the log's insert position at
    /// `block_end(lsn)` when nothing was appended afterwards. Check positions
    /// 0, 8, 16, 24, 32 and 40 bytes before an interior 4 KiB block boundary.
    #[test]
    fn block_end_is_where_a_cut_continues() {
        let start = SMALL.segment_start(1).unwrap();
        let hdr = crate::record::RecordHeader {
            rm: 9,
            kind: 1,
            group_end: false,
            page_images: false,
            space: 0,
            txn: None,
        };
        for left in [0usize, 8, 16, 24, 32, 40] {
            let mut buf = crate::buffer::LogBuffer::new(&LOG, start, 0, &[]);
            let mut g = crate::buffer::Group::new(8192);
            let body_len = 4096 - RECORD_HEADER - left;
            g.append(&hdr, &vec![0xAA; body_len]).unwrap();
            let rec_end = *buf.place(g).ends.last().unwrap();
            let mut batch = buf.cut().unwrap();
            while batch.next_piece().is_some() {}
            buf.complete(batch);
            assert_eq!(
                block_end(rec_end),
                buf.position(),
                "left={left} bytes before block end: segment::block_end({rec_end:?}) != post-cut insert position {:?}",
                buf.position()
            );
        }
    }
}
