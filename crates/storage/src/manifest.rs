// SPDX-License-Identifier: AGPL-3.0-only

//! The manifest: which database this is, and where its log has to be read from.
//!
//! Two files, `MANIFEST.a` and `MANIFEST.b`, hold one copy each, and the valid
//! copy with the higher sequence number counts. This module is the
//! format only, pure functions over bytes that are shared with `columnitectl`.
//! It is specified in `docs/format/manifest.md`.

use std::fmt;

use columnite_base::crc32c::crc32c;
use columnite_base::error::{SqlError, SqlState};
use columnite_base::id::Lsn;
use columnite_buffer::page::PAGE_SIZE;
use columnite_wal::scan::Anchor;
use columnite_wal::segment::{Geometry, LogId};

/// Magic number at the start of every copy.
pub const MAGIC: [u8; 8] = *b"CLMNMNFT";
/// Format version of the manifest.
pub const FORMAT: u32 = 2;
/// Length of a copy, and of its file.
pub const MANIFEST_SIZE: usize = 4096;
/// The timeline of every database until a replica can be promoted (Phase 7).
pub const TIMELINE: u64 = 1;

/// The header's checksum covers the bytes before this offset.
const HEADER_CRC_AT: usize = 32;
/// Bytes whose place and meaning no later format changes end here.
const HEADER_END: usize = HEADER_CRC_AT + 4;
/// End of the fields; zeros follow.
const FIELDS_END: usize = 88;
/// The checksum of the copy covers the bytes before this offset.
const CRC_AT: usize = MANIFEST_SIZE - 4;

/// One copy of the manifest.
///
/// # Examples
/// ```
/// use columnite_storage::manifest::{Manifest, TIMELINE};
/// use columnite_wal::scan::Anchor;
/// use columnite_wal::segment::{Geometry, LogId};
///
/// let geometry = Geometry::DEFAULT;
/// let new = Manifest {
///     log: LogId { cluster_id: [7; 16], timeline: TIMELINE, geometry },
///     sequence: 1,
///     anchor: Anchor::new_log(geometry.segment_start(1).unwrap()),
/// };
/// assert_eq!(Manifest::decode(&new.encode()), Ok(new));
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Manifest {
    /// Identity of the log, and with it of the database.
    pub log: LogId,
    /// 1 at creation, one more with every update.
    pub sequence: u64,
    /// The last checkpoint.
    pub anchor: Anchor,
}

impl Manifest {
    /// Encodes the copy as the whole contents of its file.
    ///
    /// # Returns
    /// [`MANIFEST_SIZE`] bytes.
    ///
    /// # Panics
    /// If [`Manifest::decode`] would refuse the copy. Written to one file, it
    /// would stop every opening, however good the other copy is.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        assert!(
            self.sequence != 0
                && self.log.timeline == TIMELINE
                && self.anchor.is_possible(self.log.geometry),
            "impossible manifest: {self:?}"
        );
        self.encode_unchecked()
    }

    fn encode_unchecked(&self) -> Vec<u8> {
        let mut b = vec![0u8; MANIFEST_SIZE];
        let mut put = |at: usize, bytes: &[u8]| b[at..at + bytes.len()].copy_from_slice(bytes);
        put(0, &MAGIC);
        put(8, &FORMAT.to_le_bytes());
        #[allow(clippy::cast_possible_truncation)] // 16384
        put(12, &(PAGE_SIZE as u32).to_le_bytes());
        put(16, &self.log.cluster_id);
        put(36, &self.anchor.crc.to_le_bytes());
        put(40, &self.sequence.to_le_bytes());
        put(48, &(self.log.geometry.segment_size() as u64).to_le_bytes());
        put(56, &self.log.timeline.to_le_bytes());
        put(64, &self.anchor.redo.get().to_le_bytes());
        put(72, &self.anchor.end.get().to_le_bytes());
        put(80, &self.anchor.undo_from.get().to_le_bytes());
        seal(&mut b);
        b
    }

    /// Decodes one copy.
    ///
    /// Any valid segment size is accepted.
    ///
    /// # Arguments
    /// * `file` - the contents of the file. Of a file that is longer than
    ///   [`MANIFEST_SIZE`], any longer part will do.
    ///
    /// # Errors
    /// The first check that fails, in the order of `docs/format/manifest.md`.
    /// [`CopyError::is_refused`] says whether a crash can have left it.
    pub fn decode(file: &[u8]) -> Result<Self, CopyError> {
        let Some(header) = file.get(..HEADER_END) else {
            return Err(CopyError::WrongLength(file.len()));
        };
        if header[..8] != MAGIC {
            return Err(CopyError::BadMagic);
        }
        verify(header, HEADER_CRC_AT)
            .map_err(|(stored, computed)| CopyError::HeaderChecksum { stored, computed })?;
        let format = u32_at(header, 8);
        if format != FORMAT {
            return Err(CopyError::UnknownFormat(format));
        }
        if file.len() != MANIFEST_SIZE {
            return Err(CopyError::WrongLength(file.len()));
        }
        verify(file, CRC_AT)
            .map_err(|(stored, computed)| CopyError::Checksum { stored, computed })?;
        let page_size = u32_at(file, 12);
        if page_size as usize != PAGE_SIZE {
            return Err(CopyError::PageSize(page_size));
        }
        let size = u64_at(file, 48);
        let geometry = u32::try_from(size).ok().and_then(Geometry::new);
        let geometry = geometry.ok_or(CopyError::SegmentSize(size))?;
        let timeline = u64_at(file, 56);
        if timeline != TIMELINE {
            return Err(CopyError::Timeline(timeline));
        }
        let sequence = u64_at(file, 40);
        if sequence == 0 {
            return Err(CopyError::Sequence);
        }
        if file[FIELDS_END..CRC_AT].iter().any(|&b| b != 0) {
            return Err(CopyError::Padding);
        }
        let anchor = Anchor {
            undo_from: Lsn::new(u64_at(file, 80)),
            redo: Lsn::new(u64_at(file, 64)),
            end: Lsn::new(u64_at(file, 72)),
            crc: u32_at(file, 36),
        };
        if !anchor.is_possible(geometry) {
            return Err(CopyError::BadAnchor(anchor));
        }
        let mut cluster_id = [0u8; 16];
        cluster_id.copy_from_slice(&file[16..32]);
        Ok(Self {
            log: LogId {
                cluster_id,
                timeline,
                geometry,
            },
            sequence,
            anchor,
        })
    }
}

/// Writes both checksums of a copy.
fn seal(copy: &mut [u8]) {
    for at in [HEADER_CRC_AT, CRC_AT] {
        let crc = crc32c(&copy[..at]);
        copy[at..at + 4].copy_from_slice(&crc.to_le_bytes());
    }
}

/// Compares the checksum at `at` with that of the bytes before it.
///
/// # Errors
/// The stored and the computed checksum, if they differ.
fn verify(bytes: &[u8], at: usize) -> Result<(), (u32, u32)> {
    let (stored, computed) = (u32_at(bytes, at), crc32c(&bytes[..at]));
    if stored == computed {
        Ok(())
    } else {
        Err((stored, computed))
    }
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from(u32_at(b, at)) | u64::from(u32_at(b, at + 4)) << 32
}

/// Which check a copy of the manifest failed. The caller names the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyError {
    /// The file does not have [`MANIFEST_SIZE`] bytes, but this many, or at
    /// least this many if it is longer.
    WrongLength(usize),
    /// The file does not start with [`MAGIC`].
    BadMagic,
    /// The checksum of the header does not match it.
    HeaderChecksum {
        /// Checksum in the file.
        stored: u32,
        /// Checksum of the bytes read.
        computed: u32,
    },
    /// The checksum of the copy does not match it.
    Checksum {
        /// Checksum in the file.
        stored: u32,
        /// Checksum of the bytes read.
        computed: u32,
    },
    /// An intact header of a format this version does not read.
    UnknownFormat(u32),
    /// Another page size than [`PAGE_SIZE`].
    PageSize(u32),
    /// A segment size that is not valid.
    SegmentSize(u64),
    /// Another timeline than [`TIMELINE`].
    Timeline(u64),
    /// Sequence number 0.
    Sequence,
    /// Non-zero bytes after the fields.
    Padding,
    /// An anchor that no checkpoint can have left.
    BadAnchor(Anchor),
}

impl CopyError {
    /// `true` if no crash leaves such a copy: its checksums are right, but
    /// this version cannot use what it says. The database must not be opened
    /// then, whatever the other copy says. Otherwise the copy is merely
    /// unusable, as after a torn or lost update.
    #[must_use]
    pub const fn is_refused(&self) -> bool {
        !matches!(
            self,
            Self::WrongLength(_)
                | Self::BadMagic
                | Self::HeaderChecksum { .. }
                | Self::Checksum { .. }
        )
    }

    /// `true` if the copy is intact, but another version's. No version
    /// writes format 0, so a copy that claims it is corrupt.
    #[must_use]
    pub const fn is_unsupported(&self) -> bool {
        match self {
            Self::UnknownFormat(v) => *v != 0 && *v != FORMAT,
            // The format fixes the sizes it can hold; others need a new one.
            _ => false,
        }
    }
}

impl fmt::Display for CopyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            // The caller need not have read all of it.
            Self::WrongLength(n) if *n > MANIFEST_SIZE => {
                write!(f, "wrong length: more than {MANIFEST_SIZE} bytes")
            }
            Self::WrongLength(n) => {
                write!(f, "wrong length: {n} bytes instead of {MANIFEST_SIZE}")
            }
            Self::BadMagic => f.write_str("not a manifest (wrong magic number)"),
            Self::HeaderChecksum { stored, computed } => write!(
                f,
                "header checksum mismatch: stored {stored:#010x}, computed {computed:#010x}"
            ),
            Self::Checksum { stored, computed } => write!(
                f,
                "checksum mismatch: stored {stored:#010x}, computed {computed:#010x}"
            ),
            Self::UnknownFormat(0) => f.write_str("impossible manifest format 0"),
            Self::UnknownFormat(v) => write!(f, "manifest format {v} is not supported"),
            Self::PageSize(n) => write!(f, "impossible page size {n} in manifest format {FORMAT}"),
            Self::SegmentSize(n) => {
                write!(
                    f,
                    "impossible WAL segment size {n} in manifest format {FORMAT}"
                )
            }
            Self::Timeline(n) => write!(f, "impossible timeline {n}"),
            Self::Sequence => f.write_str("impossible sequence number 0"),
            Self::Padding => f.write_str("non-zero bytes after the fields"),
            Self::BadAnchor(a) => write!(
                f,
                "impossible checkpoint: undo from LSN {}, redo LSN {}, end {}, checksum {:#010x}",
                a.undo_from, a.redo, a.end, a.crc
            ),
        }
    }
}

impl std::error::Error for CopyError {}

impl SqlError for CopyError {
    fn sqlstate(&self) -> SqlState {
        if self.is_unsupported() {
            SqlState::FEATURE_NOT_SUPPORTED
        } else {
            SqlState::DATA_CORRUPTED
        }
    }

    fn hint(&self) -> Option<&str> {
        Some(if self.is_unsupported() {
            "open the database with the Columnite version that wrote it"
        } else {
            "restore the database from a backup; do not delete manifest or WAL files"
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const SMALL: Geometry = match Geometry::new(128 << 10) {
        Some(g) => g,
        None => unreachable!(),
    };
    /// Start of segment 1 with [`SMALL`] segments.
    const START: u64 = (128 << 10) - 4096;

    fn sample() -> Manifest {
        Manifest {
            log: LogId {
                cluster_id: std::array::from_fn(|i| u8::try_from(i).unwrap()),
                timeline: 1,
                geometry: SMALL,
            },
            sequence: 2,
            anchor: Anchor {
                undo_from: Lsn::new(START + 8),
                redo: Lsn::new(START + 8),
                end: Lsn::new(START + 800),
                crc: 0x1234_5678,
            },
        }
    }

    /// The sample with the bytes at `at` replaced and both checksums right.
    fn sealed(at: usize, bytes: &[u8]) -> Vec<u8> {
        let mut b = sample().encode();
        b[at..at + bytes.len()].copy_from_slice(bytes);
        seal(&mut b);
        b
    }

    /// The layout of `docs/format/manifest.md`, written down again by hand,
    /// with its test vector.
    #[test]
    fn layout() {
        let b = sample().encode();
        assert_eq!(b.len(), 4096);
        let mut want = Vec::new();
        want.extend_from_slice(b"CLMNMNFT");
        want.extend_from_slice(&[2, 0, 0, 0, 0, 0x40, 0, 0]);
        want.extend(0..16);
        want.extend_from_slice(&b[32..36]);
        want.extend_from_slice(&[0x78, 0x56, 0x34, 0x12]);
        for field in [2, 131_072, 1, 126_984, 127_776, 126_984u64] {
            want.extend_from_slice(&field.to_le_bytes());
        }
        want.resize(4092, 0);
        assert_eq!(b[..4092], want);
        assert_eq!(u32_at(&b, 32), crc32c(&b[..32]));
        assert_eq!(u32_at(&b, 4092), crc32c(&b[..4092]));
        assert_eq!(
            (u32_at(&b, 32), u32_at(&b, 4092)),
            (0x6B76_D75F, 0x3939_474D)
        );
    }

    #[test]
    fn every_flipped_bit_is_noticed() {
        let good = sample().encode();
        assert_eq!(Manifest::decode(&good), Ok(sample()));
        for bit in 0..8 * MANIFEST_SIZE {
            let mut b = good.clone();
            b[bit / 8] ^= 1 << (bit % 8);
            // Damage is never taken for a copy that stops the opening.
            assert!(!Manifest::decode(&b).unwrap_err().is_refused(), "bit {bit}");
        }
    }

    /// What a crash can leave: the other copy decides.
    #[test]
    fn unusable_copies() {
        let good = sample().encode();
        for len in [0, 35, 36, 4095] {
            let e = Manifest::decode(&good[..len]).unwrap_err();
            assert_eq!(e, CopyError::WrongLength(len));
            assert!(!e.is_refused());
        }
        let mut long = good.clone();
        long.push(0);
        assert_eq!(Manifest::decode(&long), Err(CopyError::WrongLength(4097)));
        assert_eq!(Manifest::decode(&[0; 4096]), Err(CopyError::BadMagic));
        // Torn between two sectors.
        let mut old = sample();
        old.sequence = 4;
        old.anchor.end = Lsn::new(START + 8000);
        let mut torn = good;
        torn[..512].copy_from_slice(&old.encode()[..512]);
        let e = Manifest::decode(&torn).unwrap_err();
        assert!(matches!(e, CopyError::Checksum { .. }), "{e}");
    }

    /// What no crash leaves: the database is not opened.
    #[test]
    fn refused_copies() {
        let anchor = |redo: u64, end: u64, crc: u32| {
            let mut m = sample();
            m.anchor = Anchor {
                undo_from: Lsn::new(redo),
                redo: Lsn::new(redo),
                end: Lsn::new(end),
                crc,
            };
            (
                m.encode_unchecked(),
                CopyError::BadAnchor(m.anchor),
                "XX001",
            )
        };
        let cases = [
            (sealed(8, &[3]), CopyError::UnknownFormat(3), "0A000"),
            // Phase 1 wrote it: intact, but no longer read.
            (sealed(8, &[1]), CopyError::UnknownFormat(1), "0A000"),
            (sealed(8, &[0]), CopyError::UnknownFormat(0), "XX001"),
            (sealed(12, &[1]), CopyError::PageSize(16385), "XX001"),
            (sealed(48, &[1]), CopyError::SegmentSize(131_073), "XX001"),
            (
                sealed(52, &[1]),
                CopyError::SegmentSize((1 << 32) + 131_072),
                "XX001",
            ),
            (sealed(56, &[2]), CopyError::Timeline(2), "XX001"),
            (sealed(56, &[0]), CopyError::Timeline(0), "XX001"),
            (sealed(40, &[0]), CopyError::Sequence, "XX001"),
            (sealed(88, &[1]), CopyError::Padding, "XX001"),
            (sealed(4091, &[1]), CopyError::Padding, "XX001"),
            // Equal positions are those of a new log only.
            anchor(START, START, 1),
            anchor(START + 8, START + 8, 0),
            anchor(START + 8, START, 1),
            anchor(START - 8, START + 8, 1),
            anchor(START + 4, START + 800, 1),
            anchor(0, START + 800, 1),
            // In a segment that would end beyond the largest LSN.
            anchor(START + 8, u64::MAX - 7, 1),
        ];
        for (bytes, error, code) in cases {
            assert_eq!(Manifest::decode(&bytes), Err(error));
            assert!(error.is_refused(), "{error}");
            assert_eq!(error.sqlstate().as_str(), code, "{error}");
        }
    }

    /// A newer format is recognised by the first 36 bytes, whatever its
    /// length and the rest of it.
    #[test]
    fn a_newer_format_may_look_different() {
        let mut b = sealed(8, &[9]);
        let newer = Err(CopyError::UnknownFormat(9));
        b[100] = 1; // not covered by this format's checksum any more
        assert_eq!(Manifest::decode(&b), newer);
        assert_eq!(Manifest::decode(&b[..36]), newer);
        b.resize(8192, 7);
        assert_eq!(Manifest::decode(&b), newer);
    }

    #[test]
    fn texts_and_hints() {
        let (stored, computed) = (1, 2);
        for (e, text, version) in [
            (CopyError::WrongLength(5), "5 bytes instead of 4096", false),
            (CopyError::WrongLength(4097), "more than 4096 bytes", false),
            (CopyError::BadMagic, "not a manifest", false),
            (
                CopyError::HeaderChecksum { stored, computed },
                "header checksum mismatch: stored 0x00000001, computed 0x00000002",
                false,
            ),
            (
                CopyError::Checksum { stored, computed },
                "checksum mismatch: stored 0x00000001",
                false,
            ),
            (CopyError::UnknownFormat(3), "format 3 is not", true),
            (
                CopyError::UnknownFormat(0),
                "impossible manifest format 0",
                false,
            ),
            (CopyError::PageSize(8192), "page size 8192", false),
            (CopyError::SegmentSize(9), "segment size 9", false),
            (CopyError::Timeline(3), "timeline 3", false),
            (CopyError::Sequence, "sequence number 0", false),
            (CopyError::Padding, "non-zero bytes", false),
            (
                CopyError::BadAnchor(sample().anchor),
                "redo LSN 126984, end 127776, checksum 0x12345678",
                false,
            ),
        ] {
            assert!(e.to_string().contains(text), "{e}");
            assert_eq!(e.hint().unwrap().contains("version"), version, "{e}");
        }
    }

    /// Copies 4, 5 and 6 of one database, the states that a file of either
    /// name can hold around an update: consecutive updates move the anchor, a
    /// repair at an opening does not.
    fn generations() -> [Manifest; 3] {
        let mut m = sample();
        m.sequence = 4;
        let mut next = m;
        next.sequence = 5; // only the number differs
        let mut last = next;
        last.sequence = 6;
        last.anchor = Anchor {
            undo_from: Lsn::new(START + 8000),
            redo: Lsn::new(START + 8000),
            end: Lsn::new(START + 2 * START), // the start of segment 3
            crc: 0,
        };
        [m, next, last]
    }

    /// Whole copies only, or unusable: never refused, never a mixture.
    fn whole_or_unusable(bytes: &[u8], whole: &[Manifest], what: &str) {
        match Manifest::decode(bytes) {
            Ok(m) => {
                assert!(whole.contains(&m), "{what}: mixture accepted: {m:?}");
                assert_eq!(m.encode(), bytes, "{what}");
            }
            Err(e) => assert!(!e.is_refused(), "{what}: a crash left {e}"),
        }
    }

    /// Every choice of the eight sectors among three generations, zeros and
    /// the bytes of another file.
    #[test]
    fn every_mixture_of_sectors() {
        let whole = generations();
        let mut sources: Vec<Vec<u8>> = whole.iter().map(Manifest::encode).collect();
        sources.push(vec![0; MANIFEST_SIZE]);
        sources.push(vec![0xA5; MANIFEST_SIZE]);
        let n = sources.len();
        let mut b = vec![0; MANIFEST_SIZE];
        for mix in 0..n.pow(8) {
            let mut rest = mix;
            for sector in 0..8 {
                let at = sector * 512..(sector + 1) * 512;
                b[at.clone()].copy_from_slice(&sources[rest % n][at]);
                rest /= n;
            }
            whole_or_unusable(&b, &whole, &format!("mix {mix}"));
        }
    }

    /// A tear at any byte, in both directions, and any shorter file. This is
    /// finer than a device tears.
    #[test]
    fn tear_at_every_byte() {
        let whole = generations();
        for old in &whole {
            for new in &whole {
                let (o, n) = (old.encode(), new.encode());
                for cut in 0..=MANIFEST_SIZE {
                    let torn = [&n[..cut], &o[cut..]].concat();
                    whole_or_unusable(&torn, &whole, &format!("cut {cut}"));
                    let mut grown = n[..cut].to_vec();
                    whole_or_unusable(&grown, &whole, &format!("length {cut}"));
                    grown.resize(MANIFEST_SIZE, 0);
                    whole_or_unusable(&grown, &whole, &format!("zeros from {cut}"));
                }
            }
        }
    }

    /// A copy that lands some sectors away from its place, over an old copy.
    #[test]
    fn shifted_copy() {
        let whole = generations();
        for old in &whole {
            for new in &whole {
                let (o, n) = (old.encode(), new.encode());
                for shift in (512..MANIFEST_SIZE).step_by(512) {
                    let late = [&o[..shift], &n[..MANIFEST_SIZE - shift]].concat();
                    whole_or_unusable(&late, &whole, "late");
                    let early = [&n[shift..], &o[MANIFEST_SIZE - shift..]].concat();
                    whole_or_unusable(&early, &whole, "early");
                }
            }
        }
    }

    /// `encode` panics exactly when `decode` refuses.
    #[test]
    fn encode_panics_exactly_when_decode_refuses() {
        let d = START;
        let last = (u64::MAX / d) * d; // the end of the last possible segment
        let at = [0, d - 32, d, d + 4, d + 8, 2 * d - 32, 2 * d - 24, 2 * d];
        let top = [last - 40, last - 32, last - 8, last, u64::MAX];
        let positions: Vec<u64> = at.into_iter().chain(top).collect();
        let (mut good, mut bad) = (0, 0);
        for &redo in &positions {
            for &end in &positions {
                for (crc, sequence, timeline) in
                    [(0, 1, 1), (9, u64::MAX, 1), (0, 0, 1), (0, 2, 0), (0, 2, 2)]
                {
                    let mut m = sample();
                    (m.sequence, m.log.timeline) = (sequence, timeline);
                    m.anchor = Anchor {
                        undo_from: Lsn::new(redo),
                        redo: Lsn::new(redo),
                        end: Lsn::new(end),
                        crc,
                    };
                    let decoded = Manifest::decode(&m.encode_unchecked());
                    let encoded = std::panic::catch_unwind(|| m.encode());
                    assert_eq!(decoded.is_ok(), encoded.is_ok(), "{m:?}: {decoded:?}");
                    if let Ok(read) = decoded {
                        assert_eq!(read, m);
                        good += 1;
                    } else {
                        assert!(decoded.unwrap_err().is_refused());
                        bad += 1;
                    }
                }
            }
        }
        assert!(good > 20 && bad > 20, "{good} {bad}");
    }

    /// An encoder written from `docs/format/manifest.md` alone (S4 lens B), at
    /// the limits of the fields; then copies that fail every check from some
    /// point on, which must report the first.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn limits_and_the_order_of_the_checks() {
        fn spec_encode(
            cluster_id: [u8; 16],
            ckpt_crc: u32,
            seq: u64,
            seg_size: u64,
            timeline: u64,
            redo: u64,
            end: u64,
        ) -> [u8; 4096] {
            let mut buf = [0u8; 4096];
            buf[0..8].copy_from_slice(b"CLMNMNFT");
            buf[8..12].copy_from_slice(&2u32.to_le_bytes());
            buf[12..16].copy_from_slice(&16384u32.to_le_bytes());
            buf[16..32].copy_from_slice(&cluster_id);
            let hcrc = crc32c(&buf[0..32]);
            buf[32..36].copy_from_slice(&hcrc.to_le_bytes());
            buf[36..40].copy_from_slice(&ckpt_crc.to_le_bytes());
            buf[40..48].copy_from_slice(&seq.to_le_bytes());
            buf[48..56].copy_from_slice(&seg_size.to_le_bytes());
            buf[56..64].copy_from_slice(&timeline.to_le_bytes());
            buf[64..72].copy_from_slice(&redo.to_le_bytes());
            buf[72..80].copy_from_slice(&end.to_le_bytes());
            buf[80..88].copy_from_slice(&redo.to_le_bytes());
            let fcrc = crc32c(&buf[0..4092]);
            buf[4092..4096].copy_from_slice(&fcrc.to_le_bytes());
            buf
        }

        // Non-palindromic cluster ID catches any byte-reversal of bytes 16..32.
        let cid: [u8; 16] = std::array::from_fn(|i| u8::try_from(i).unwrap());
        // Include S = 33 * 4096 (data_len = 2^17, which divides 2^64 evenly),
        // plus the minimum (128 KiB) and maximum (1 GiB) segment sizes.
        for seg_size in [128u32 << 10, 33 * 4096, 1u32 << 30] {
            let g = Geometry::new(seg_size).unwrap();
            let d = u64::from(seg_size) - 4096;
            let k_max = (u64::MAX / d) - 1;
            let last_end = (k_max + 1) * d - 32;
            for (seq, redo, end, crc) in [
                (1u64, d, d, 0u32),
                // Checkpoint CRC 0 is valid whenever R < M.
                (2, d, d + 32, 0),
                (u64::MAX - 1, d, 2 * d - 32, u32::MAX),
                (u64::MAX, last_end - 32, last_end, 0xDEAD_BEEF),
            ] {
                let raw = spec_encode(cid, crc, seq, u64::from(seg_size), 1, redo, end);
                let got = Manifest::decode(&raw).expect("valid limit copy");
                assert_eq!(got.encode(), raw);
                assert_eq!(got.log.cluster_id, cid);
                assert_eq!(got.sequence, seq);
                assert_eq!(got.log.geometry, g);
                assert_eq!(got.anchor.redo.get(), redo);
                assert_eq!(got.anchor.end.get(), end);
                assert_eq!(got.anchor.crc, crc);
            }
        }

        // Check-order precedence ladder (checks 1..7) when all later checks also fail.
        // 1 before 2: < 36 bytes with wrong magic is WrongLength, not BadMagic.
        assert_eq!(
            Manifest::decode(&[0xFF; 20]),
            Err(CopyError::WrongLength(20))
        );

        // 2 before 3 & 4: wrong magic with format=3 and valid header CRC is BadMagic (unusable).
        let mut b = [0u8; 36];
        b[0..8].copy_from_slice(b"CLMNPAGE");
        b[8..12].copy_from_slice(&3u32.to_le_bytes());
        let hcrc = crc32c(&b[..32]);
        b[32..36].copy_from_slice(&hcrc.to_le_bytes());
        let e = Manifest::decode(&b).unwrap_err();
        assert_eq!(e, CopyError::BadMagic);
        assert!(!e.is_refused());

        // 3 before 4: right magic with format=3 and bad header CRC is HeaderChecksum (unusable).
        b[0..8].copy_from_slice(&MAGIC);
        let e = Manifest::decode(&b).unwrap_err();
        assert!(matches!(e, CopyError::HeaderChecksum { .. }));
        assert!(!e.is_refused());

        // 4 before 5: both format=0 (XX001) and format=u32::MAX (0A000) refuse at len 36 and 8192.
        for (fmt, state) in [(0u32, "XX001"), (u32::MAX, "0A000")] {
            let mut v = vec![0xAA; 8192];
            v[0..8].copy_from_slice(&MAGIC);
            v[8..12].copy_from_slice(&fmt.to_le_bytes());
            let crc = crc32c(&v[..32]);
            v[32..36].copy_from_slice(&crc.to_le_bytes());
            for slice in [&v[..36], &v[..]] {
                let err = Manifest::decode(slice).unwrap_err();
                assert_eq!(err, CopyError::UnknownFormat(fmt));
                assert!(err.is_refused());
                assert_eq!(err.sqlstate().as_str(), state);
            }
        }

        // 5 before 6 & 7: the right format with valid header CRC and bad page_size, at wrong lengths.
        let mut bad7 = sample().encode();
        bad7[12..16].copy_from_slice(&8192u32.to_le_bytes()); // bad page_size
        bad7[48..56].copy_from_slice(&0u64.to_le_bytes()); // bad segment_size
        bad7[56..64].copy_from_slice(&9u64.to_le_bytes()); // bad timeline
        bad7[40..48].copy_from_slice(&0u64.to_le_bytes()); // bad sequence
        bad7[88] = 1; // bad padding
        bad7[64..72].copy_from_slice(&3u64.to_le_bytes()); // bad anchor
        let hcrc = crc32c(&bad7[..32]);
        bad7[32..36].copy_from_slice(&hcrc.to_le_bytes());
        for len in [36usize, 4095] {
            let err = Manifest::decode(&bad7[..len]).unwrap_err();
            assert_eq!(err, CopyError::WrongLength(len));
            assert!(!err.is_refused());
        }
        let mut longer = bad7.clone();
        longer.push(0);
        let err = Manifest::decode(&longer).unwrap_err();
        assert_eq!(err, CopyError::WrongLength(4097));
        assert!(!err.is_refused());

        // 6 before 7: valid header CRC, len 4096, bad full CRC -> Checksum (unusable), never refused.
        let err = Manifest::decode(&bad7).unwrap_err();
        assert!(matches!(err, CopyError::Checksum { .. }));
        assert!(!err.is_refused());

        // 7a..7f internal order: page_size -> segment_size -> timeline -> sequence -> padding -> anchor.
        seal(&mut bad7);
        assert_eq!(Manifest::decode(&bad7), Err(CopyError::PageSize(8192)));
        bad7[12..16].copy_from_slice(&16384u32.to_le_bytes());
        seal(&mut bad7);
        assert_eq!(Manifest::decode(&bad7), Err(CopyError::SegmentSize(0)));
        bad7[48..56].copy_from_slice(&131_072u64.to_le_bytes());
        seal(&mut bad7);
        assert_eq!(Manifest::decode(&bad7), Err(CopyError::Timeline(9)));
        bad7[56..64].copy_from_slice(&1u64.to_le_bytes());
        seal(&mut bad7);
        assert_eq!(Manifest::decode(&bad7), Err(CopyError::Sequence));
        bad7[40..48].copy_from_slice(&2u64.to_le_bytes());
        seal(&mut bad7);
        assert_eq!(Manifest::decode(&bad7), Err(CopyError::Padding));
        bad7[88] = 0;
        seal(&mut bad7);
        assert!(matches!(
            Manifest::decode(&bad7),
            Err(CopyError::BadAnchor(_))
        ));
    }

    /// This release opens a directory in which a newer one
    /// was interrupted at any sector of either write of "Upgrading", or
    /// in which one new copy was damaged later. It may go on only with the
    /// old copy in use, and only before the second write began.
    #[test]
    fn an_interrupted_upgrade_is_never_overwritten() {
        // What this release would do with two files; `None`: refuses.
        fn open(files: [&[u8]; 2]) -> Option<Manifest> {
            let read = files.map(Manifest::decode);
            if read.iter().any(|r| r.is_err_and(|e| e.is_refused())) {
                return None;
            }
            let best = read.into_iter().flatten().max_by_key(|m| m.sequence);
            Some(best.expect("the upgrade lost both copies"))
        }
        // The sectors of `new` in `mask` over `old`; the file has `len` bytes.
        fn torn(old: &[u8], new: &[u8], mask: u32, len: usize) -> Vec<u8> {
            let mut b = old.to_vec();
            b.resize(len, 0);
            for (i, sector) in new.chunks(512).enumerate() {
                if mask >> i & 1 == 1 && (i + 1) * 512 <= len {
                    b[i * 512..(i + 1) * 512].copy_from_slice(sector);
                }
            }
            b
        }
        let [older, in_use, _] = generations();
        let (older, used) = (older.encode(), in_use.encode());
        for new_len in [512usize, 2048, 4096, 8192] {
            let mut new = vec![0xC3; new_len];
            new[..8].copy_from_slice(&MAGIC);
            new[8..12].copy_from_slice(&(FORMAT + 1).to_le_bytes());
            let crc = crc32c(&new[..32]);
            new[32..36].copy_from_slice(&crc.to_le_bytes());
            let sectors = new_len / 512;
            // The length changes before or after the bytes.
            for len in [4096, new_len] {
                for mask in 0..1u32 << sectors.min(10) {
                    let first = torn(&older, &new, mask, len);
                    let got = open([&used, &first]);
                    let want = (mask & 1 == 0).then_some(in_use);
                    assert_eq!(got, want, "first write, {new_len}/{len}, {mask:b}");
                    let second = torn(&used, &new, mask, len);
                    assert_eq!(open([&second, &new]), None, "second write");
                }
            }
            for damaged in [&[][..], &[0; 4096], &[0xFF; 8192], &new[..35]] {
                assert_eq!(open([&new, damaged]), None);
                assert_eq!(open([damaged, &new]), None);
            }
        }
    }

    proptest! {
        #[test]
        fn round_trip(
            cluster_id: [u8; 16],
            sequence in 1u64..,
            undo in 0u64..1 << 40,
            above in 0u64..1 << 30,
            len in 4u64..1 << 30,
            crc: u32,
            size in 32u32..=1 << 18,
        ) {
            let geometry = Geometry::new(size * 4096).unwrap();
            let start = geometry.segment_start(1).unwrap().get();
            let redo = undo + above;
            let m = Manifest {
                log: LogId { cluster_id, timeline: 1, geometry },
                sequence,
                anchor: Anchor {
                    undo_from: geometry.normalize(Lsn::new(start + undo * 8)),
                    redo: geometry.normalize(Lsn::new(start + redo * 8)),
                    end: geometry.normalize(Lsn::new(start + (redo + len) * 8)),
                    crc,
                },
            };
            prop_assert_eq!(Manifest::decode(&m.encode()), Ok(m));
        }

        /// Any bytes behind right checksums give a copy that encodes to the
        /// same bytes, or an error.
        #[test]
        fn any_fields(fields in proptest::collection::vec(any::<u8>(), 80), rest: u8) {
            let mut b = vec![0u8; MANIFEST_SIZE];
            b[..8].copy_from_slice(&MAGIC);
            b[8..88].copy_from_slice(&fields);
            b[500] = rest & 1;
            seal(&mut b);
            if let Ok(m) = Manifest::decode(&b) {
                prop_assert_eq!(m.encode(), b);
            }
        }
    }
}
