// SPDX-License-Identifier: AGPL-3.0-only

//! The page file format (decision P1-D2; specification in
//! `docs/format/page.md`).
//!
//! `pages/main.db` is an array of [`PAGE_SIZE`] slots. Slot 0 holds the
//! [`FileHeader`]; every other slot holds a page: a 32-byte [`PageHeader`],
//! the page type's bytes ([`BODY`]) and 64 reserved zero bytes. Everything
//! here is a pure function over bytes, so the engine and `columnitectl`
//! share one decoder.
//!
//! # Examples
//! ```
//! use columnite_base::id::{PageId, Slot};
//! use columnite_buffer::page::{
//!     Owner, PAGE_SIZE, PageCodec, PageHeader, PageType,
//! };
//!
//! let codec = PageCodec::new([0x5A; 16]);
//! let mut page = vec![0u8; PAGE_SIZE];
//! let h = PageHeader::new(PageType::BtreeLeaf, PageId::new(7), Owner::SYSTEM);
//! h.write_to(&mut page);
//! let slot = Slot::new(3).unwrap();
//! codec.seal(slot, &mut page); // logical page 7 lives in slot 3
//! assert_eq!(codec.verify(slot, &page, PageId::new(7)).unwrap(), h);
//! assert!(codec.verify(Slot::MAX, &page, PageId::new(7)).is_err());
//! assert!(PageCodec::new([0; 16]).verify(slot, &page, PageId::new(7)).is_err());
//! page[100] ^= 1; // a flipped bit
//! assert!(codec.verify(slot, &page, PageId::new(7)).is_err());
//! ```

use std::fmt;
use std::ops::Range;

use columnite_base::crc32c::{crc32c, crc32c_append};
use columnite_base::error::SqlState;
use columnite_base::id::{IndexId, Lsn, PageId, Slot, TableId};

/// Size of a page and of a slot in the page file.
pub const PAGE_SIZE: usize = 16 * 1024;
/// Size of the common page header.
pub const HEADER_SIZE: usize = 32;
/// The bytes of a page that belong to its type: all but the header and the
/// 64 bytes at the end, which are reserved for encryption at rest (ADR 0020)
/// and zero in this file format.
pub const BODY: Range<usize> = HEADER_SIZE..PAGE_SIZE - 64;
/// The format of an empty page that has no type yet. One with a type has the
/// type's, see [`PageType::format`].
pub const PAGE_FORMAT: u16 = 1;

/// Byte offset of a page slot in the page file. Cannot overflow: the last
/// slot starts just below 2^46.
#[must_use]
pub const fn slot_offset(slot: Slot) -> u64 {
    slot.get() * PAGE_SIZE as u64
}

/// Page types (header byte 4). Value 6 (overflow) is reserved for a later
/// phase; 0 is never valid. Adding a type raises
/// [`FILE_FORMAT`], so that older releases refuse the file instead of
/// reporting its new pages as corrupt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum PageType {
    /// A node of the logical-to-physical mapping tree.
    Mapping = 1,
    /// The space page: which IDs and slots are unused.
    Space = 2,
    /// An inner B+tree node.
    BtreeInner = 3,
    /// A B+tree leaf.
    BtreeLeaf = 4,
    /// A hot row page (PAX).
    HotRow = 5,
    /// The system root page (logical page 1).
    SystemRoot = 7,
    /// A page of the list of free pages.
    FreeList = 8,
}

impl PageType {
    /// Decodes a type byte.
    ///
    /// # Returns
    /// `None` for 0, reserved and unknown values.
    pub const fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            1 => Self::Mapping,
            2 => Self::Space,
            3 => Self::BtreeInner,
            4 => Self::BtreeLeaf,
            5 => Self::HotRow,
            7 => Self::SystemRoot,
            8 => Self::FreeList,
            _ => return None,
        })
    }

    /// The format in which this release writes and reads pages of this type.
    #[must_use]
    pub const fn format(self) -> u16 {
        match self {
            Self::Mapping | Self::BtreeInner | Self::BtreeLeaf | Self::FreeList => 1,
            Self::Space | Self::HotRow | Self::SystemRoot => 2,
        }
    }

    /// Short lower-case name, as `columnitectl` prints it.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Mapping => "mapping",
            Self::Space => "space",
            Self::BtreeInner => "btree-inner",
            Self::BtreeLeaf => "btree-leaf",
            Self::HotRow => "hot-row",
            Self::SystemRoot => "system-root",
            Self::FreeList => "free-list",
        }
    }
}

/// The table or index a page belongs to: bit 31 clear for a table, set for
/// an index; 0 for system pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Owner(u32);

/// A decoded [`Owner`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OwnerKind {
    /// A system page (mapping, system root).
    System,
    /// A page of this table.
    Table(TableId),
    /// A page of this index.
    Index(IndexId),
}

const INDEX_BIT: u32 = 1 << 31;

impl Owner {
    /// The owner that a header or a record names.
    ///
    /// # Returns
    /// `None` for the one value that nobody can have.
    pub const fn from_raw(raw: u32) -> Option<Self> {
        match raw {
            INDEX_BIT => None,
            _ => Some(Self(raw)),
        }
    }

    /// System pages.
    pub const SYSTEM: Self = Self(0);

    /// A table's pages.
    ///
    /// # Returns
    /// `None` if the ID is 0 or uses bit 31.
    pub const fn table(id: TableId) -> Option<Self> {
        match id.get() {
            0 | INDEX_BIT.. => None,
            v => Some(Self(v)),
        }
    }

    /// An index's pages.
    ///
    /// # Returns
    /// `None` if the ID is 0 or uses bit 31.
    pub const fn index(id: IndexId) -> Option<Self> {
        match id.get() {
            0 | INDEX_BIT.. => None,
            v => Some(Self(v | INDEX_BIT)),
        }
    }

    /// The raw header value.
    pub const fn raw(self) -> u32 {
        self.0
    }

    /// Decodes the raw header value. The value `INDEX_BIT` alone (index 0)
    /// is reported as index 0, which no index has; [`PageHeader::read_from`]
    /// rejects it.
    pub const fn kind(self) -> OwnerKind {
        if self.0 == 0 {
            OwnerKind::System
        } else if self.0 & INDEX_BIT == 0 {
            OwnerKind::Table(TableId::new(self.0))
        } else {
            OwnerKind::Index(IndexId::new(self.0 & !INDEX_BIT))
        }
    }
}

/// The common 32-byte page header (all fields little-endian).
///
/// | Offset | Field | Size |
/// | --- | --- | --- |
/// | 0 | checksum: CRC32C of the cluster ID, the slot and bytes 4..16384 ([`PageCodec`]) | 4 |
/// | 4 | type | 1 |
/// | 5 | flags | 1 |
/// | 6 | format | 2 |
/// | 8 | `page_lsn`: end LSN of the last WAL record applied | 8 |
/// | 16 | `page_id` | 8 |
/// | 24 | owner | 4 |
/// | 28 | count | 2 |
/// | 30 | free | 2 |
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageHeader {
    /// Page type.
    pub page_type: PageType,
    /// Type-specific flags.
    pub flags: u8,
    /// Format version of this page type.
    pub format: u16,
    /// End LSN of the last WAL record applied to the page.
    pub page_lsn: Lsn,
    /// The page's logical ID.
    pub page_id: PageId,
    /// The table or index the page belongs to.
    pub owner: Owner,
    /// Type-specific count (keys, rows).
    pub count: u16,
    /// Type-specific start of free space.
    pub free: u16,
}

impl PageHeader {
    /// A header for a new page of the current format, with LSN 0 and empty
    /// counts.
    pub const fn new(page_type: PageType, page_id: PageId, owner: Owner) -> Self {
        Self {
            page_type,
            flags: 0,
            format: page_type.format(),
            page_lsn: Lsn::ZERO,
            page_id,
            owner,
            count: 0,
            free: 0,
        }
    }

    /// Writes the header into the first 32 bytes of `page`, leaving the
    /// checksum field alone ([`PageCodec::seal`] fills it).
    ///
    /// # Panics
    /// If `page` is shorter than [`HEADER_SIZE`].
    pub fn write_to(&self, page: &mut [u8]) {
        let h = &mut page[..HEADER_SIZE];
        h[4] = self.page_type as u8;
        h[5] = self.flags;
        h[6..8].copy_from_slice(&self.format.to_le_bytes());
        h[8..16].copy_from_slice(&self.page_lsn.get().to_le_bytes());
        h[16..24].copy_from_slice(&self.page_id.get().to_le_bytes());
        h[24..28].copy_from_slice(&self.owner.0.to_le_bytes());
        h[28..30].copy_from_slice(&self.count.to_le_bytes());
        h[30..32].copy_from_slice(&self.free.to_le_bytes());
    }

    /// Reads the header of `page` without verifying its checksum or ID, or
    /// the reserved bytes at the end of the page ([`check_reserved`]).
    ///
    /// # Errors
    /// [`PageError::WrongSize`], [`PageError::BadType`],
    /// [`PageError::BadOwner`] or [`PageError::UnknownFormat`].
    pub fn read_from(page: &[u8]) -> Result<Self, PageError> {
        if page.len() != PAGE_SIZE {
            return Err(PageError::WrongSize(page.len()));
        }
        let page_type = PageType::from_u8(page[4]).ok_or(PageError::BadType(page[4]))?;
        // What the file format fixes comes before the type's own format.
        let owner = u32_at(page, 24);
        if owner == INDEX_BIT {
            return Err(PageError::BadOwner(owner));
        }
        let format = u16_at(page, 6);
        if format != page_type.format() {
            return Err(PageError::UnknownFormat { page_type, format });
        }
        Ok(Self {
            page_type,
            flags: page[5],
            format,
            page_lsn: Lsn::new(u64_at(page, 8)),
            page_id: PageId::new(u64_at(page, 16)),
            owner: Owner(owner),
            count: u16_at(page, 28),
            free: u16_at(page, 30),
        })
    }
}

/// Checks that the bytes after [`BODY`] are zero. Separate from
/// [`PageHeader::read_from`], so that a diagnosis can still show the header of
/// a page that fails; [`PageCodec::verify`] does both.
///
/// # Errors
/// [`PageError::WrongSize`] or [`PageError::ReservedBytes`].
pub fn check_reserved(page: &[u8]) -> Result<(), PageError> {
    if page.len() != PAGE_SIZE {
        return Err(PageError::WrongSize(page.len()));
    }
    if page[BODY.end..].iter().any(|&b| b != 0) {
        return Err(PageError::ReservedBytes);
    }
    Ok(())
}

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[at..at + 8]);
    u64::from_le_bytes(a)
}

/// Seals and verifies pages for one database (P1-D2).
///
/// A page's checksum is the CRC32C of the database's 16-byte cluster ID, the
/// slot number (`u64`, little-endian) and bytes `4..PAGE_SIZE` of the page,
/// in that order. An intact page therefore fails verification in any other
/// slot of the same file (always: two [`Slot`]s differ in a burst of at most
/// 32 bits, which CRC32C always detects) and in another database (a miss has
/// probability 2^-32; `docs/format/page.md` gives the exact condition).
///
/// Build one per open database and pass the slot the page is read from or
/// written to; a page moved to another slot must be sealed again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageCodec {
    cluster_id: [u8; 16],
    /// CRC32C of the cluster ID, the start of every page checksum.
    seed: u32,
}

impl PageCodec {
    /// A codec for the database with this cluster ID.
    ///
    /// # Complexity
    /// O(1).
    #[must_use]
    pub fn new(cluster_id: [u8; 16]) -> Self {
        Self {
            cluster_id,
            seed: crc32c(&cluster_id),
        }
    }

    /// The cluster ID the codec seals with.
    #[must_use]
    pub const fn cluster_id(&self) -> [u8; 16] {
        self.cluster_id
    }

    /// The checksum of `page` in `slot`.
    fn checksum(&self, slot: Slot, page: &[u8]) -> u32 {
        crc32c_append(
            crc32c_append(self.seed, &slot.get().to_le_bytes()),
            &page[4..],
        )
    }

    /// The slot among `slots` that `page` was sealed for, if its checksum
    /// matches one: for a page that fails in its own slot, a write that
    /// landed in the wrong place (P1-A13).
    ///
    /// # Complexity
    /// One CRC32C pass per slot tried.
    #[must_use]
    pub fn sealed_for(&self, page: &[u8], slots: impl IntoIterator<Item = Slot>) -> Option<Slot> {
        if page.len() != PAGE_SIZE {
            return None;
        }
        let stored = u32_at(page, 0);
        // A slot never written matches no seal (see `verify_checksum`).
        if stored == 0 && page[4..].iter().all(|&b| b == 0) {
            return None;
        }
        slots
            .into_iter()
            .find(|&slot| self.checksum(slot, page) == stored)
    }

    /// Writes the checksum of a page whose other bytes are final.
    ///
    /// # Arguments
    /// * `slot` - the slot the page will be written to.
    /// * `page` - the page; bytes `0..4` are overwritten.
    ///
    /// # Panics
    /// If `page` is not [`PAGE_SIZE`] bytes long or its reserved bytes are not
    /// zero (a write past [`BODY`]): sealing it would replace an intact page in
    /// the file by one that no reader accepts. This is the last line of
    /// defence: the change may already be in the log (P1-A16).
    ///
    /// # Complexity
    /// O(page size): one CRC32C pass (about 1.4 µs for 16 KiB, ADR 0019).
    pub fn seal(&self, slot: Slot, page: &mut [u8]) {
        assert_eq!(page.len(), PAGE_SIZE, "sealing a partial page");
        assert!(
            check_reserved(page).is_ok(),
            "reserved bytes set in page {} (type {}, page_lsn {}), sealed for slot {slot}",
            u64_at(page, 16),
            page[4],
            u64_at(page, 8)
        );
        let crc = self.checksum(slot, page);
        page[..4].copy_from_slice(&crc.to_le_bytes());
    }

    /// Checks a page's checksum only.
    ///
    /// # Errors
    /// [`PageError::WrongSize`], [`PageError::NeverWritten`] (all zero) or
    /// [`PageError::Checksum`] (damaged, or sealed by another database or for
    /// another slot).
    pub fn verify_checksum(&self, slot: Slot, page: &[u8]) -> Result<(), PageError> {
        if page.len() != PAGE_SIZE {
            return Err(PageError::WrongSize(page.len()));
        }
        let stored = u32_at(page, 0);
        // Before the comparison: for one 32-bit slot value per cluster ID,
        // the checksum of an all-zero page is 0 and would match. The scan
        // stops at the first non-zero byte (byte 4, the type, in a valid
        // page).
        if stored == 0 && page[4..].iter().all(|&b| b == 0) {
            return Err(PageError::NeverWritten);
        }
        let computed = self.checksum(slot, page);
        if stored != computed {
            return Err(PageError::Checksum { stored, computed });
        }
        Ok(())
    }

    /// Verifies a page read from `slot` for logical page `expected` (P1-D2):
    /// the checksum, the reserved bytes, the type, the owner, the format and
    /// the page ID (which catches a mapping that points at the wrong page).
    ///
    /// # Errors
    /// The first check that fails. The caller adds the file, the slot and the
    /// page ID to the message (see [`PageError`]).
    ///
    /// # Complexity
    /// O(page size).
    pub fn verify(
        &self,
        slot: Slot,
        page: &[u8],
        expected: PageId,
    ) -> Result<PageHeader, PageError> {
        self.verify_checksum(slot, page)?;
        check_reserved(page)?;
        let h = PageHeader::read_from(page)?;
        if h.page_id != expected {
            return Err(PageError::WrongPage {
                expected,
                found: h.page_id,
            });
        }
        Ok(h)
    }
}

/// Magic number at the start of `pages/main.db`.
pub const FILE_MAGIC: [u8; 8] = *b"CLMNPAGE";
/// Format version of the page file. A release that writes a new page type
/// raises it (`docs/format/page.md`).
pub const FILE_FORMAT: u32 = 2;
/// Bytes of slot 0 covered by the file header and its checksum.
const FILE_HEADER_LEN: usize = 36;

/// The page file header in slot 0: magic, format, page size, cluster ID and
/// a CRC32C of the preceding 32 bytes; the rest of the slot is zero.
///
/// | Offset | Field | Size |
/// | --- | --- | --- |
/// | 0 | magic `CLMNPAGE` | 8 |
/// | 8 | format | 4 |
/// | 12 | page size | 4 |
/// | 16 | cluster ID | 16 |
/// | 32 | CRC32C of bytes 0..32 | 4 |
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileHeader {
    /// The database's cluster ID (also in the manifest and WAL segments).
    pub cluster_id: [u8; 16],
}

impl FileHeader {
    /// Encodes the header as a full slot 0.
    pub fn encode(&self) -> Vec<u8> {
        let mut slot = vec![0u8; PAGE_SIZE];
        slot[..8].copy_from_slice(&FILE_MAGIC);
        slot[8..12].copy_from_slice(&FILE_FORMAT.to_le_bytes());
        #[allow(clippy::cast_possible_truncation)] // 16 KiB fits
        slot[12..16].copy_from_slice(&(PAGE_SIZE as u32).to_le_bytes());
        slot[16..32].copy_from_slice(&self.cluster_id);
        let crc = crc32c(&slot[..32]);
        slot[32..FILE_HEADER_LEN].copy_from_slice(&crc.to_le_bytes());
        slot
    }

    /// Decodes slot 0.
    ///
    /// # Errors
    /// [`PageError::WrongSize`], [`PageError::NeverWritten`],
    /// [`PageError::BadMagic`], [`PageError::Checksum`],
    /// [`PageError::UnknownFileFormat`], [`PageError::PageSize`] or
    /// [`PageError::FileHeaderPadding`].
    pub fn decode(slot: &[u8]) -> Result<Self, PageError> {
        if slot.len() != PAGE_SIZE {
            // Only the frozen bytes are read: a newer format may have
            // another page size, and a file shorter than one slot of ours.
            let frozen = slot.len() >= FILE_HEADER_LEN
                && slot[..8] == FILE_MAGIC
                && u32_at(slot, 32) == crc32c(&slot[..32]);
            let format = if frozen { u32_at(slot, 8) } else { FILE_FORMAT };
            if format != FILE_FORMAT {
                return Err(PageError::UnknownFileFormat(format));
            }
            return Err(PageError::WrongSize(slot.len()));
        }
        if slot.iter().all(|&b| b == 0) {
            return Err(PageError::NeverWritten);
        }
        if slot[..8] != FILE_MAGIC {
            return Err(PageError::BadMagic);
        }
        let stored = u32_at(slot, 32);
        let computed = crc32c(&slot[..32]);
        if stored != computed {
            return Err(PageError::Checksum { stored, computed });
        }
        let format = u32_at(slot, 8);
        if format != FILE_FORMAT {
            return Err(PageError::UnknownFileFormat(format));
        }
        if slot[FILE_HEADER_LEN..].iter().any(|&b| b != 0) {
            return Err(PageError::FileHeaderPadding);
        }
        let size = u32_at(slot, 12);
        if size as usize != PAGE_SIZE {
            return Err(PageError::PageSize(size));
        }
        let mut cluster_id = [0u8; 16];
        cluster_id.copy_from_slice(&slot[16..32]);
        Ok(Self { cluster_id })
    }
}

/// Which check a page or the file header failed.
///
/// Deliberately not an [`SqlError`](columnite_base::error::SqlError): an
/// error shown to a client must name the file, the slot and the page (P1-D1),
/// which only the reader knows. The reader wraps this in its own error, with
/// the state and the hint given here; forgetting to does not compile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageError {
    /// The buffer is not one page long.
    WrongSize(usize),
    /// The slot holds only zeros: it was never written.
    NeverWritten,
    /// The stored checksum does not match the content.
    Checksum {
        /// Checksum in the header.
        stored: u32,
        /// Checksum of the content.
        computed: u32,
    },
    /// The type byte is 0, reserved or unknown.
    BadType(u8),
    /// The owner field holds index ID 0, which no index has.
    BadOwner(u32),
    /// The 64 bytes after [`BODY`] are not zero.
    ReservedBytes,
    /// Bytes 36.. of slot 0 are not zero.
    FileHeaderPadding,
    /// The page passes its checksum, but its type's format is broken.
    Malformed(&'static str),
    /// The page type's format version is not one this release reads.
    UnknownFormat {
        /// The page's type.
        page_type: PageType,
        /// The format found.
        format: u16,
    },
    /// The slot holds another page: the mapping points at the wrong slot. (A
    /// misdirected write fails the checksum, which covers the slot; once slots
    /// are reused, a lost write can also show up here.)
    WrongPage {
        /// The page that was requested.
        expected: PageId,
        /// The page found in its slot.
        found: PageId,
    },
    /// Slot 0 does not start with [`FILE_MAGIC`].
    BadMagic,
    /// The file header's format is not one this release reads.
    UnknownFileFormat(u32),
    /// The header names another page size, which this format cannot have: a
    /// new page size comes with a new file format.
    PageSize(u32),
}

impl fmt::Display for PageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WrongSize(n) => write!(f, "page buffer of {n} bytes, expected {PAGE_SIZE}"),
            Self::NeverWritten => f.write_str("page was never written (all zero)"),
            Self::Checksum { stored, computed } => write!(
                f,
                "checksum mismatch: stored {stored:#010x}, computed {computed:#010x}"
            ),
            Self::BadType(t) => write!(f, "invalid page type {t}"),
            Self::BadOwner(o) => write!(f, "invalid owner {o:#010x}"),
            Self::ReservedBytes => {
                f.write_str("reserved bytes at the end of the page are not zero")
            }
            Self::FileHeaderPadding => f.write_str("file header padding is not zero"),
            Self::Malformed(problem) => write!(f, "the page is damaged: {problem}"),
            Self::UnknownFormat { page_type, format } => {
                write!(f, "unknown {} page format {format}", page_type.name())
            }
            Self::WrongPage { expected, found } => {
                write!(f, "slot holds page {found}, expected page {expected}")
            }
            Self::BadMagic => f.write_str("not a Columnite page file (bad magic)"),
            Self::UnknownFileFormat(v) => write!(f, "unknown page file format {v}"),
            Self::PageSize(n) => write!(
                f,
                "impossible page size {n} in page file format {FILE_FORMAT}"
            ),
        }
    }
}

impl std::error::Error for PageError {}

impl PageError {
    /// Whether the data is intact but written in a form this release does not
    /// read, as opposed to damaged. [`PageCodec::verify`] and
    /// [`FileHeader::decode`] report this only after the checksum held. Every
    /// format but this release's is, an older one too; format 0 was never
    /// issued, and a page size other than 16384 is damage, since a new page
    /// size raises the file format.
    #[must_use]
    pub const fn is_unsupported(&self) -> bool {
        match self {
            Self::UnknownFormat { page_type, format } => {
                *format != 0 && *format != page_type.format()
            }
            Self::UnknownFileFormat(v) => *v != 0 && *v != FILE_FORMAT,
            _ => false,
        }
    }

    /// The SQLSTATE for the reader's error: `0A000` for an unsupported
    /// format, otherwise `XX001`.
    #[must_use]
    pub const fn sqlstate(&self) -> SqlState {
        if self.is_unsupported() {
            SqlState::FEATURE_NOT_SUPPORTED
        } else {
            SqlState::DATA_CORRUPTED
        }
    }

    /// The hint for the reader's error.
    #[must_use]
    pub const fn hint(&self) -> &'static str {
        if self.is_unsupported() {
            "open the database with a Columnite release that supports this format"
        } else {
            "restore from a backup; do not delete WAL or manifest files"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const CLUSTER: [u8; 16] = *b"columnite-test-1";
    const SLOT: Slot = Slot::new(9).unwrap();

    fn slot(raw: u64) -> Slot {
        Slot::new(raw).unwrap()
    }

    fn codec() -> PageCodec {
        PageCodec::new(CLUSTER)
    }

    fn sample() -> PageHeader {
        PageHeader {
            page_type: PageType::HotRow,
            flags: 0xA5,
            format: PageType::HotRow.format(),
            page_lsn: Lsn::new(0x0102_0304_0506_0708),
            page_id: PageId::new(0x1122_3344_5566_7788),
            owner: Owner::table(TableId::new(42)).unwrap(),
            count: 513,
            free: 16_000,
        }
    }

    fn sealed(h: &PageHeader) -> Vec<u8> {
        let mut p = vec![0u8; PAGE_SIZE];
        h.write_to(&mut p);
        p[BODY].iter_mut().enumerate().for_each(|(i, b)| {
            #[allow(clippy::cast_possible_truncation)]
            {
                *b = i as u8;
            }
        });
        codec().seal(SLOT, &mut p);
        p
    }

    /// A change to a page.
    type Edit = fn(&mut [u8]);

    /// Writes a checksum that holds, for pages `seal` refuses.
    fn force_seal(p: &mut [u8]) {
        let crc = codec().checksum(SLOT, p);
        p[..4].copy_from_slice(&crc.to_le_bytes());
    }

    #[test]
    fn header_layout_is_little_endian_at_fixed_offsets() {
        let p = sealed(&sample());
        assert_eq!(p[4], 5);
        assert_eq!(p[5], 0xA5);
        assert_eq!(&p[6..8], &[2, 0]);
        assert_eq!(&p[8..16], &[8, 7, 6, 5, 4, 3, 2, 1]);
        assert_eq!(
            &p[16..24],
            &[0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11]
        );
        assert_eq!(&p[24..28], &[42, 0, 0, 0]);
        assert_eq!(&p[28..30], &[1, 2]);
        assert_eq!(&p[30..32], &16_000u16.to_le_bytes());
        // The checksum covers the cluster ID, the slot and bytes 4.. in order.
        let mut msg = CLUSTER.to_vec();
        msg.extend_from_slice(&SLOT.get().to_le_bytes());
        msg.extend_from_slice(&p[4..]);
        assert_eq!(u32_at(&p, 0), crc32c(&msg));
    }

    #[test]
    fn roundtrip_and_verification() {
        let h = sample();
        let p = sealed(&h);
        assert_eq!(PageHeader::read_from(&p).unwrap(), h);
        assert_eq!(codec().verify(SLOT, &p, h.page_id).unwrap(), h);
        assert_eq!(
            codec().verify(SLOT, &p, PageId::new(1)),
            Err(PageError::WrongPage {
                expected: PageId::new(1),
                found: h.page_id
            })
        );
    }

    #[test]
    fn rejections() {
        assert_eq!(
            codec().verify(SLOT, &[0u8; 10], PageId::new(1)),
            Err(PageError::WrongSize(10))
        );
        assert_eq!(
            PageHeader::read_from(&[0u8; 10]),
            Err(PageError::WrongSize(10))
        );
        assert_eq!(
            codec().verify(SLOT, &vec![0u8; PAGE_SIZE], PageId::new(1)),
            Err(PageError::NeverWritten)
        );
        // Type 0, reserved types and an unknown format, each correctly sealed.
        for t in [0u8, 6, 9, 255] {
            let mut p = sealed(&sample());
            p[4] = t;
            codec().seal(SLOT, &mut p);
            assert_eq!(
                codec().verify(SLOT, &p, sample().page_id),
                Err(PageError::BadType(t))
            );
        }
        let mut p = sealed(&sample());
        p[6] = 3;
        codec().seal(SLOT, &mut p);
        assert_eq!(
            codec().verify(SLOT, &p, sample().page_id),
            Err(PageError::UnknownFormat {
                page_type: PageType::HotRow,
                format: 3
            })
        );
    }

    #[test]
    fn page_types_roundtrip() {
        for t in [
            PageType::Mapping,
            PageType::BtreeInner,
            PageType::BtreeLeaf,
            PageType::HotRow,
            PageType::SystemRoot,
            PageType::Space,
            PageType::FreeList,
        ] {
            assert_eq!(PageType::from_u8(t as u8), Some(t));
            assert!(!t.name().is_empty());
        }
    }

    #[test]
    fn owners() {
        assert_eq!(Owner::SYSTEM.kind(), OwnerKind::System);
        let t = Owner::table(TableId::new(7)).unwrap();
        assert_eq!((t.raw(), t.kind()), (7, OwnerKind::Table(TableId::new(7))));
        let i = Owner::index(IndexId::new(7)).unwrap();
        assert_eq!(i.raw(), 7 | INDEX_BIT);
        assert_eq!(i.kind(), OwnerKind::Index(IndexId::new(7)));
        assert_eq!(Owner::table(TableId::new(0)), None);
        assert_eq!(Owner::table(TableId::new(INDEX_BIT)), None);
        assert_eq!(Owner::index(IndexId::new(0)), None);
        assert_eq!(Owner::index(IndexId::new(u32::MAX)), None);
        assert_eq!(Owner(INDEX_BIT).kind(), OwnerKind::Index(IndexId::new(0)));
        let mut p = sealed(&sample());
        p[24..28].copy_from_slice(&INDEX_BIT.to_le_bytes());
        codec().seal(SLOT, &mut p);
        assert_eq!(
            codec().verify(SLOT, &p, sample().page_id),
            Err(PageError::BadOwner(INDEX_BIT))
        );
    }

    #[test]
    fn slot_offsets() {
        assert_eq!(slot_offset(Slot::MIN), PAGE_SIZE as u64);
        assert_eq!(slot_offset(slot(3)), 3 * PAGE_SIZE as u64);
        assert_eq!(slot_offset(Slot::MAX), (1 << 46) - PAGE_SIZE as u64);
    }

    #[test]
    fn checksum_binds_the_cluster_and_the_slot() {
        let p = sealed(&sample());
        assert_eq!(codec().cluster_id(), CLUSTER);
        let other = PageCodec::new(*b"columnite-test-2");
        assert!(matches!(
            other.verify(SLOT, &p, sample().page_id),
            Err(PageError::Checksum { .. })
        ));
        // Every other slot is refused (burst of at most 32 bits); a sample
        // is checked here, the burst argument covers the rest.
        for s in (1..4096).chain([SLOT.get() ^ 1 << 31, u64::from(u32::MAX)]) {
            let s = slot(s);
            if s != SLOT {
                assert!(codec().verify_checksum(s, &p).is_err(), "slot {s}");
            }
        }
        // A never-written slot is still told apart from a damaged one.
        assert_eq!(
            other.verify_checksum(Slot::MIN, &vec![0u8; PAGE_SIZE]),
            Err(PageError::NeverWritten)
        );
    }

    #[test]
    fn checksum_test_vector() {
        // Pinned in docs/format/page.md: changing it changes the format.
        let mut p = vec![0u8; PAGE_SIZE];
        PageHeader::new(PageType::BtreeLeaf, PageId::new(7), Owner::SYSTEM).write_to(&mut p);
        PageCodec::new([0x5A; 16]).seal(slot(3), &mut p);
        assert_eq!(u32_at(&p, 0), TEST_VECTOR);
    }

    #[test]
    fn file_header() {
        let h = FileHeader {
            cluster_id: *b"0123456789abcdef",
        };
        let slot = h.encode();
        assert_eq!(&slot[..8], b"CLMNPAGE");
        assert!(slot[FILE_HEADER_LEN..].iter().all(|&b| b == 0));
        assert_eq!(FileHeader::decode(&slot), Ok(h));
        assert_eq!(
            FileHeader::decode(&slot[..10]),
            Err(PageError::WrongSize(10))
        );
        assert_eq!(
            FileHeader::decode(&vec![0u8; PAGE_SIZE]),
            Err(PageError::NeverWritten)
        );
        let mut bad = slot.clone();
        bad[0] = b'X';
        assert_eq!(FileHeader::decode(&bad), Err(PageError::BadMagic));
        let mut bad = slot.clone();
        bad[20] ^= 1;
        assert!(matches!(
            FileHeader::decode(&bad),
            Err(PageError::Checksum { .. })
        ));
        let reseal = |mut s: Vec<u8>| {
            let crc = crc32c(&s[..32]);
            s[32..36].copy_from_slice(&crc.to_le_bytes());
            s
        };
        let mut bad = slot.clone();
        bad[8] = 3;
        assert_eq!(
            FileHeader::decode(&reseal(bad)),
            Err(PageError::UnknownFileFormat(3))
        );
        let mut bad = slot.clone();
        bad[PAGE_SIZE - 1] = 1;
        assert_eq!(FileHeader::decode(&bad), Err(PageError::FileHeaderPadding));
        let mut bad = slot;
        bad[12..16].copy_from_slice(&8192u32.to_le_bytes());
        assert_eq!(
            FileHeader::decode(&reseal(bad)),
            Err(PageError::PageSize(8192))
        );
    }

    #[test]
    fn errors_are_corruption_with_messages() {
        let all = [
            PageError::WrongSize(1),
            PageError::NeverWritten,
            PageError::Checksum {
                stored: 1,
                computed: 2,
            },
            PageError::BadType(9),
            PageError::UnknownFormat {
                page_type: PageType::Mapping,
                format: 3,
            },
            PageError::WrongPage {
                expected: PageId::new(1),
                found: PageId::new(2),
            },
            PageError::BadMagic,
            PageError::BadOwner(INDEX_BIT),
            PageError::ReservedBytes,
            PageError::FileHeaderPadding,
            PageError::UnknownFileFormat(3),
            PageError::PageSize(8192),
            PageError::PageSize(1),
            PageError::PageSize(0),
            PageError::PageSize(1 << 17),
        ];
        for e in all {
            // Damage sends the user to a backup, a newer format does not.
            let (state, hint) = match e {
                PageError::UnknownFormat { .. } | PageError::UnknownFileFormat(_) => {
                    (SqlState::FEATURE_NOT_SUPPORTED, "release")
                }
                _ => (SqlState::DATA_CORRUPTED, "backup"),
            };
            assert_eq!(e.sqlstate(), state);
            assert!(e.hint().contains(hint), "{e}");
            assert!(!e.to_string().is_empty());
        }
    }

    /// See `checksum_test_vector`.
    const TEST_VECTOR: u32 = 0x2C4C_B751;

    // ---- From the S4 lens A review (adversarial), ported to PageCodec ----

    /// Every single-bit flip of a sealed page, exhaustively (not sampled),
    /// plus every 32-bit burst at a 4-byte stride and every 512-byte sector
    /// replaced by zeros or by the matching sector of an older version (a
    /// torn write).
    #[test]
    fn exhaustive_flips_bursts_and_torn_sectors() {
        let h = sample();
        let p = sealed(&h);
        assert_eq!(codec().verify(SLOT, &p, h.page_id), Ok(h));
        for bit in 0..PAGE_SIZE * 8 {
            let mut q = p.clone();
            q[bit / 8] ^= 1 << (bit % 8);
            assert!(
                codec().verify(SLOT, &q, h.page_id).is_err(),
                "bit {bit} undetected"
            );
        }
        for at in (0..PAGE_SIZE - 4).step_by(4) {
            let mut q = p.clone();
            q[at..at + 4].iter_mut().for_each(|b| *b ^= 0xFF);
            assert!(
                codec().verify(SLOT, &q, h.page_id).is_err(),
                "burst at {at}"
            );
        }
        let mut old_h = h;
        old_h.page_lsn = Lsn::new(1);
        let mut old = sealed(&old_h);
        old[BODY].iter_mut().for_each(|b| *b = b.wrapping_add(1));
        codec().seal(SLOT, &mut old);
        for sector in 0..PAGE_SIZE / 512 {
            let r = sector * 512..(sector + 1) * 512;
            let mut zero = p.clone();
            zero[r.clone()].fill(0);
            assert!(
                codec().verify(SLOT, &zero, h.page_id).is_err(),
                "zero sector {sector}"
            );
            if old[r.clone()] != p[r.clone()] {
                let mut torn = p.clone();
                torn[r.clone()].copy_from_slice(&old[r]);
                assert!(
                    codec().verify(SLOT, &torn, h.page_id).is_err(),
                    "torn {sector}"
                );
            }
        }
    }

    /// A page sealed for one logical ID and found in the slot of another is
    /// refused, for neighbouring and far IDs.
    #[test]
    fn misdirected_write_is_refused() {
        for (written, read) in [
            (1u64, 2u64),
            (2, 1),
            (7, 7 | 1 << 63),
            (0, 1),
            (u64::MAX, 0),
        ] {
            let mut h = sample();
            h.page_id = PageId::new(written);
            let p = sealed(&h);
            assert_eq!(
                codec().verify(SLOT, &p, PageId::new(read)),
                Err(PageError::WrongPage {
                    expected: PageId::new(read),
                    found: PageId::new(written)
                })
            );
        }
    }

    /// Question 5: a page of another database (another cluster ID) with the
    /// same logical page ID, e.g. the system root (logical page 1) that every
    /// database has, landing in this database's slot through a misdirected
    /// write or a mixed-up restore. Refused since the checksum is seeded with
    /// the cluster ID (it was accepted before).
    #[test]
    fn page_of_another_database_is_refused() {
        // Database A and database B each have a system root, logical page 1,
        // with different contents.
        let mut root_a = PageHeader::new(PageType::SystemRoot, PageId::new(1), Owner::SYSTEM);
        root_a.page_lsn = Lsn::new(100);
        let mut root_b = root_a;
        root_b.page_lsn = Lsn::new(900);
        let mut page_b = vec![0u8; PAGE_SIZE];
        root_b.write_to(&mut page_b);
        page_b[HEADER_SIZE..HEADER_SIZE + 8].copy_from_slice(b"B's data");
        PageCodec::new(*b"another-databas!").seal(SLOT, &mut page_b);
        // Database A reads logical page 1 and finds B's page in the slot.
        assert!(
            codec().verify(SLOT, &page_b, root_a.page_id).is_err(),
            "a page of another database was accepted: {:?}",
            codec().verify(SLOT, &page_b, root_a.page_id)
        );
    }

    /// Every bit flip in the file header's 36 covered bytes is refused.
    #[test]
    fn file_header_every_bit_flip() {
        let slot = FileHeader {
            cluster_id: [0x5A; 16],
        }
        .encode();
        for bit in 0..FILE_HEADER_LEN * 8 {
            let mut bad = slot.clone();
            bad[bit / 8] ^= 1 << (bit % 8);
            assert!(FileHeader::decode(&bad).is_err(), "bit {bit}");
        }
    }

    /// The specification says bytes 36..16384 of slot 0 are zero; they are
    /// not covered by the checksum, so they are checked.
    #[test]
    fn file_header_padding_must_be_zero() {
        let mut slot = FileHeader {
            cluster_id: [0x5A; 16],
        }
        .encode();
        slot[100] = 1;
        assert!(FileHeader::decode(&slot).is_err());
    }

    proptest! {
        #[test]
        fn pages_of_other_databases_are_refused(a in any::<[u8; 16]>(), b in any::<[u8; 16]>()) {
            prop_assume!(a != b);
            let mut p = vec![0u8; PAGE_SIZE];
            sample().write_to(&mut p);
            PageCodec::new(a).seal(SLOT, &mut p);
            // CRC32C is affine: a pair of IDs collides on every page or none,
            // with probability 2^-32; any found collision would be news.
            prop_assert!(PageCodec::new(b).verify_checksum(SLOT, &p).is_err());
        }

        #[test]
        fn pages_of_other_slots_are_refused(
            s in 1..=u64::from(u32::MAX),
            t in 1..=u64::from(u32::MAX),
        ) {
            prop_assume!(s != t);
            let (s, t) = (slot(s), slot(t));
            let mut p = vec![0u8; PAGE_SIZE];
            sample().write_to(&mut p);
            codec().seal(s, &mut p);
            prop_assert!(codec().verify_checksum(t, &p).is_err());
        }

        /// Any single-bit flip anywhere in a sealed page is detected
        /// (gate item 2 at the page level).
        #[test]
        fn every_bit_flip_is_detected(bit in 0usize..PAGE_SIZE * 8) {
            let mut p = sealed(&sample());
            p[bit / 8] ^= 1 << (bit % 8);
            prop_assert!(codec().verify(SLOT, &p, sample().page_id).is_err());
        }

        /// Arbitrary 16 KiB input: no panic, and never accepted unless its
        /// checksum holds (here it holds with probability 2^-32).
        #[test]
        fn arbitrary_pages_are_refused_by_checksum(
            bytes in prop::collection::vec(any::<u8>(), PAGE_SIZE),
            id: u64,
        ) {
            let r = codec().verify(SLOT, &bytes, PageId::new(id));
            prop_assert!(
                matches!(r, Err(PageError::Checksum { .. } | PageError::NeverWritten)),
                "{r:?}"
            );
            let _ = FileHeader::decode(&bytes);
        }

        /// Arbitrary content with a correct checksum: accepted only with a
        /// valid type, format 1, zero reserved bytes and the expected ID; never
        /// panics.
        #[test]
        fn arbitrary_sealed_pages(
            mut bytes in prop::collection::vec(any::<u8>(), PAGE_SIZE),
            t in prop_oneof![3 => prop::sample::select(vec![1u8, 2, 3, 4, 5, 7]), 1 => any::<u8>()],
            fmt in prop_oneof![3 => Just(1u16), 1 => any::<u16>()],
            id: u64, same_id: bool, zero_reserve: bool,
        ) {
            bytes[4] = t;
            bytes[6..8].copy_from_slice(&fmt.to_le_bytes());
            if same_id {
                bytes[16..24].copy_from_slice(&id.to_le_bytes());
            }
            if zero_reserve {
                bytes[16_320..].fill(0);
            }
            force_seal(&mut bytes);
            let r = codec().verify(SLOT, &bytes, PageId::new(id));
            let ok = PageType::from_u8(t).is_some_and(|t| u16_at(&bytes, 6) == t.format())
                && u32_at(&bytes, 24) != INDEX_BIT
                && bytes[16_320..].iter().all(|&b| b == 0)
                && u64_at(&bytes, 16) == id;
            prop_assert_eq!(r.is_ok(), ok);
        }

        #[test]
        fn headers_roundtrip(
            t in prop::sample::select(vec![1u8, 2, 3, 4, 5, 7]),
            flags: u8, lsn: u64, id: u64, owner: u32, count: u16, free: u16,
        ) {
            prop_assume!(owner != INDEX_BIT);
            let page_type = PageType::from_u8(t).unwrap();
            let h = PageHeader {
                page_type,
                flags,
                format: page_type.format(),
                page_lsn: Lsn::new(lsn),
                page_id: PageId::new(id),
                owner: Owner(owner),
                count,
                free,
            };
            prop_assert_eq!(codec().verify(SLOT, &sealed(&h), PageId::new(id)), Ok(h));
        }
    }

    // ---- From the S4 lens B review (Gemini) ----

    /// Bit-at-a-time RFC 3720 CRC32C oracle derived solely from
    /// `docs/format/page.md` and `docs/format/README.md` (no engine helpers).
    fn spec_crc32c(data: &[u8]) -> u32 {
        let mut crc = !0u32;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = if crc & 1 == 1 {
                    (crc >> 1) ^ 0x82F6_3B78
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    /// Clean-room test vector reproduction, all 256 page types and owner bit-31
    /// boundary values.
    #[test]
    fn independent_spec_oracle_and_type_owner_edges() {
        // 1. Reproduce the `page.md` test vector strictly from the spec bytes.
        let mut tv = vec![0u8; 16_384];
        tv[4] = 4;
        tv[6..8].copy_from_slice(&1u16.to_le_bytes());
        tv[16..24].copy_from_slice(&7u64.to_le_bytes());
        let mut msg = vec![0x5Au8; 16];
        msg.extend_from_slice(&3u64.to_le_bytes());
        msg.extend_from_slice(&tv[4..]);
        let crc = spec_crc32c(&msg);
        assert_eq!(crc, 0x2C4C_B751);
        tv[0..4].copy_from_slice(&crc.to_le_bytes());
        assert_eq!(&tv[0..4], &[0x51, 0xB7, 0x4C, 0x2C]);
        // The second vector of `page.md`: a cluster ID whose byte order
        // matters, type 2, `page_id` 9, slot 5 (review 2B).
        let id: [u8; 16] = std::array::from_fn(|i| u8::try_from(i).unwrap());
        let mut tv2 = vec![0u8; 16_384];
        tv2[4] = 2;
        tv2[6..8].copy_from_slice(&1u16.to_le_bytes());
        tv2[16..24].copy_from_slice(&9u64.to_le_bytes());
        let mut msg2 = id.to_vec();
        msg2.extend_from_slice(&5u64.to_le_bytes());
        msg2.extend_from_slice(&tv2[4..]);
        let crc2 = spec_crc32c(&msg2);
        assert_eq!(crc2, 0xC9B2_04FE);
        let mut tv2_sealed = tv2.clone();
        PageCodec::new(id).seal(slot(5), &mut tv2_sealed);
        assert_eq!(&tv2_sealed[..4], &crc2.to_le_bytes());
        let tv_hdr = PageCodec::new([0x5A; 16])
            .verify(slot(3), &tv, PageId::new(7))
            .unwrap();
        assert_eq!(tv_hdr.page_type, PageType::BtreeLeaf);
        assert_eq!(tv_hdr.owner, Owner::SYSTEM);

        // 2. Every possible type byte 0..=255: only 1 to 5, 7 and 8 accepted;
        //    0, reserved 6, and 9..=255 refused with BadType.
        for t in 0u8..=255 {
            let mut p = sealed(&sample());
            p[4] = t;
            p[6] = if matches!(t, 2 | 5 | 7) { 2 } else { 1 };
            codec().seal(SLOT, &mut p);
            let res = codec().verify(SLOT, &p, sample().page_id);
            if matches!(t, 1..=5 | 7 | 8) {
                assert!(res.is_ok(), "valid type {t} rejected: {res:?}");
            } else {
                assert_eq!(res, Err(PageError::BadType(t)), "type {t}");
            }
        }

        // 3. Owner bit-31 boundaries: 0 (System), 1..=0x7FFF_FFFF (Table),
        //    0x8000_0000 (invalid index 0), 0x8000_0001..=u32::MAX (Index).
        for (raw, expected_kind) in [
            (0u32, Some(OwnerKind::System)),
            (1, Some(OwnerKind::Table(TableId::new(1)))),
            (
                0x7FFF_FFFF,
                Some(OwnerKind::Table(TableId::new(0x7FFF_FFFF))),
            ),
            (0x8000_0000, None),
            (0x8000_0001, Some(OwnerKind::Index(IndexId::new(1)))),
            (u32::MAX, Some(OwnerKind::Index(IndexId::new(0x7FFF_FFFF)))),
        ] {
            let mut p = sealed(&sample());
            p[24..28].copy_from_slice(&raw.to_le_bytes());
            codec().seal(SLOT, &mut p);
            let res = codec().verify(SLOT, &p, sample().page_id);
            match expected_kind {
                Some(k) => assert_eq!(res.unwrap().owner.kind(), k),
                None => assert_eq!(res, Err(PageError::BadOwner(raw))),
            }
        }
    }

    /// `page.md`, "Reserved bytes": exactly the last 64 bytes, each bit of
    /// them.
    #[test]
    fn reserved_bytes_must_be_zero() {
        assert_eq!(BODY, 32..16_320);
        assert_eq!(check_reserved(&[0; 10]), Err(PageError::WrongSize(10)));
        let h = sample();
        let good = sealed(&h);
        assert_ne!(good[16_319], 0, "the body reaches its last byte");
        for bit in 16_320 * 8..PAGE_SIZE * 8 {
            let mut p = good.clone();
            p[bit / 8] ^= 1 << (bit % 8);
            force_seal(&mut p);
            assert_eq!(codec().verify_checksum(SLOT, &p), Ok(()));
            for id in [h.page_id, PageId::new(1)] {
                let r = codec().verify(SLOT, &p, id);
                assert_eq!(r, Err(PageError::ReservedBytes), "bit {bit}");
            }
        }
        // Also under a newer layout of the type, which may not use them.
        let mut p = good;
        p[16_320] = 1;
        p[6] = 3;
        force_seal(&mut p);
        let r = codec().verify(SLOT, &p, h.page_id);
        assert_eq!(r, Err(PageError::ReservedBytes));
    }

    /// Format 0 was never issued: damage, not a newer release.
    #[test]
    fn format_zero_is_damage() {
        let mut p = sealed(&sample());
        for (format, state) in [
            (0u16, SqlState::DATA_CORRUPTED),
            (3, SqlState::FEATURE_NOT_SUPPORTED),
            (u16::MAX, SqlState::FEATURE_NOT_SUPPORTED),
        ] {
            p[6..8].copy_from_slice(&format.to_le_bytes());
            force_seal(&mut p);
            let e = codec().verify(SLOT, &p, sample().page_id).unwrap_err();
            assert_eq!(e.sqlstate(), state, "{e}");
            let mut slot = FileHeader {
                cluster_id: CLUSTER,
            }
            .encode();
            slot[8..12].copy_from_slice(&u32::from(format).to_le_bytes());
            let crc = crc32c(&slot[..32]);
            slot[32..36].copy_from_slice(&crc.to_le_bytes());
            assert_eq!(FileHeader::decode(&slot).unwrap_err().sqlstate(), state);
        }
    }

    #[test]
    #[should_panic(expected = "reserved bytes set")]
    fn a_page_with_reserved_bytes_set_is_not_sealed() {
        let mut p = sealed(&sample());
        p[PAGE_SIZE - 1] = 1;
        codec().seal(SLOT, &mut p);
    }

    /// Multi-fault verification rejection order, forward-version refusal and
    /// panic-freedom on wrong-size slices.
    #[test]
    fn verification_precedence_and_future_version_refusal() {
        // 1. Multi-fault rejection precedence on pages (`page.md`
        //    Verification 1..6): every fault at once, then repaired in order.
        let mut multi = vec![0u8; PAGE_SIZE];
        multi[4] = 6;
        multi[6..8].copy_from_slice(&9u16.to_le_bytes());
        multi[16..24].copy_from_slice(&999u64.to_le_bytes());
        multi[24..28].copy_from_slice(&INDEX_BIT.to_le_bytes());
        multi[PAGE_SIZE - 1] = 1;
        multi[0] = 0xEE;
        assert!(matches!(
            codec().verify(SLOT, &multi, PageId::new(1)),
            Err(PageError::Checksum { .. })
        ));
        let steps: [(PageError, Edit); 5] = [
            (PageError::ReservedBytes, |p| p[PAGE_SIZE - 1] = 0),
            (PageError::BadType(6), |p| p[4] = PageType::HotRow as u8),
            (PageError::BadOwner(INDEX_BIT), |p| p[27] = 0),
            (
                PageError::UnknownFormat {
                    page_type: PageType::HotRow,
                    format: 9,
                },
                |p| p[6] = 2,
            ),
            (
                PageError::WrongPage {
                    expected: PageId::new(1),
                    found: PageId::new(999),
                },
                |p| p[16..24].copy_from_slice(&1u64.to_le_bytes()),
            ),
        ];
        for (want, repair) in steps {
            force_seal(&mut multi);
            assert_eq!(codec().verify(SLOT, &multi, PageId::new(1)), Err(want));
            repair(&mut multi);
        }
        force_seal(&mut multi);
        assert!(codec().verify(SLOT, &multi, PageId::new(1)).is_ok());

        // 5. Future page formats and future file formats (v2 header with 64 KiB
        //    page size and extension bytes in 36..16384, keeping 0..36 frozen).
        for fmt in [0u16, 1, 3, 0x0100, u16::MAX] {
            let mut p = sealed(&sample());
            p[6..8].copy_from_slice(&fmt.to_le_bytes());
            codec().seal(SLOT, &mut p);
            assert_eq!(
                codec().verify(SLOT, &p, sample().page_id),
                Err(PageError::UnknownFormat {
                    page_type: PageType::HotRow,
                    format: fmt
                })
            );
        }
        let mut fh_v2 = FileHeader {
            cluster_id: CLUSTER,
        }
        .encode();
        fh_v2[8..12].copy_from_slice(&3u32.to_le_bytes());
        fh_v2[12..16].copy_from_slice(&65_536u32.to_le_bytes());
        fh_v2[36..52].copy_from_slice(b"v2-extra-header!");
        let fh_crc = spec_crc32c(&fh_v2[..32]);
        fh_v2[32..36].copy_from_slice(&fh_crc.to_le_bytes());
        assert_eq!(
            FileHeader::decode(&fh_v2),
            Err(PageError::UnknownFileFormat(3))
        );

        // 6. Arbitrary wrong-size buffers never panic.
        for len in [
            0usize,
            1,
            3,
            4,
            31,
            32,
            35,
            36,
            PAGE_SIZE - 1,
            PAGE_SIZE + 1,
        ] {
            let buf = vec![0xA5u8; len];
            assert_eq!(
                codec().verify(SLOT, &buf, PageId::new(1)),
                Err(PageError::WrongSize(len))
            );
            assert_eq!(FileHeader::decode(&buf), Err(PageError::WrongSize(len)));
        }
    }

    /// When `CRC32C(cluster_id || slot || [0; 16380]) == 0`, an all-zero
    /// slot has `stored == 0 == computed`; it is still never written, not a
    /// page of type 0.
    #[test]
    fn all_zero_slot_with_zero_crc_must_be_never_written() {
        let zero = vec![0u8; PAGE_SIZE];
        for (cluster_id, raw) in [
            (*b"columnite-db\x36\x41\x01\x9b", 1u64),
            (CLUSTER, 0xAA7E_96D5u64),
        ] {
            let c = PageCodec::new(cluster_id);
            let slot = slot(raw);
            assert_eq!(c.checksum(slot, &zero), 0, "the case this test is about");
            assert_eq!(
                c.verify_checksum(slot, &zero),
                Err(PageError::NeverWritten),
                "all-zero slot {slot} accepted by verify_checksum"
            );
            assert_eq!(
                c.verify(slot, &zero, PageId::new(1)),
                Err(PageError::NeverWritten),
                "all-zero slot {slot} not reported as NeverWritten in step 1"
            );
        }
    }

    /// The slot bound is what makes the wrong-slot guarantee true, and it is
    /// tight: XOR with the reflected Castagnoli polynomial,
    /// `(0x82F6_3B78 << 1) | 1`, keeps the checksum of every page, and takes
    /// every valid slot out of the valid range.
    #[test]
    fn slots_that_collide_are_out_of_range() {
        const DELTA: u64 = 0x1_05EC_76F1;
        for s in [1, 3, 0x05EC_76F1, u64::from(u32::MAX)] {
            assert!(Slot::new(s).is_some());
            assert_eq!(Slot::new(s ^ DELTA), None);
            let (a, b) = (s.to_le_bytes(), (s ^ DELTA).to_le_bytes());
            assert_eq!(crc32c(&a), crc32c(&b), "{s:#x}");
        }
    }

    /// A zeroed header followed by other data is damage, not a slot that was
    /// never written (which may mean a new file).
    #[test]
    fn file_header_nonzero_tail_with_zero_prefix_is_not_never_written() {
        let mut slot0 = vec![0u8; PAGE_SIZE];
        slot0[FILE_HEADER_LEN..].fill(0xFF);
        assert_eq!(FileHeader::decode(&slot0), Err(PageError::BadMagic));
    }

    // ---- From the S4 lens B follow-up reviews ----

    /// A plausible next version: any meaning of bytes 12..32 and 36..16384 of
    /// slot 0, with only the frozen part kept. This version must call it newer,
    /// never damaged, and a damaged one damaged, never newer.
    #[test]
    fn frozen_part_tells_newer_from_damaged() {
        for (format, fill) in [(3u32, 0u8), (3, 0xFF), (0x0100_0000, 0x50), (u32::MAX, 1)] {
            let mut s = vec![fill; PAGE_SIZE];
            s[..8].copy_from_slice(b"CLMNPAGE");
            s[8..12].copy_from_slice(&format.to_le_bytes());
            let crc = spec_crc32c(&s[..32]);
            s[32..36].copy_from_slice(&crc.to_le_bytes());
            let e = FileHeader::decode(&s).unwrap_err();
            assert_eq!(e, PageError::UnknownFileFormat(format));
            assert_eq!(e.sqlstate(), SqlState::FEATURE_NOT_SUPPORTED);
            for bit in 0..36 * 8 {
                let mut bad = s.clone();
                bad[bit / 8] ^= 1 << (bit % 8);
                let e = FileHeader::decode(&bad).unwrap_err();
                assert_eq!(e.sqlstate(), SqlState::DATA_CORRUPTED, "bit {bit}: {e}");
            }
        }
    }

    #[test]
    #[should_panic(expected = "sealing a partial page")]
    fn a_partial_page_is_not_sealed() {
        codec().seal(SLOT, &mut [0; 512]);
    }

    /// The accepted page types belong to the file format: a new type must
    /// raise `FILE_FORMAT` (`docs/format/page.md`, Page header), and both
    /// change here together. Type 2 came without that, before any release had
    /// written a file.
    #[test]
    fn page_types_are_tied_to_the_file_format() {
        let types: Vec<u8> = (0..=255)
            .filter(|&t| PageType::from_u8(t).is_some())
            .collect();
        assert_eq!((FILE_FORMAT, types), (2, vec![1, 2, 3, 4, 5, 7, 8]));
    }

    /// Proof, not a sample, for every pair of valid slots: the checksum is
    /// affine in the slot's 32 bits, so no pair collides if and only if the 32
    /// per-bit differences are linearly independent over GF(2).
    #[test]
    fn slot_to_checksum_is_injective_on_all_valid_slots() {
        for page in [sealed(&sample()), vec![0xFF; PAGE_SIZE]] {
            let crc = |s: u64| codec().checksum(slot(s), &page);
            let base = crc(1) ^ crc(3) ^ crc(2); // the value at "slot 0"
            let mut basis: Vec<u32> = Vec::new();
            for bit in 0..32 {
                let mut v = crc(1 << bit) ^ base;
                for b in &basis {
                    v = v.min(v ^ b);
                }
                assert_ne!(v, 0, "slot bit {bit} depends on lower bits");
                basis.push(v);
            }
            // Affinity itself, on far slots.
            for s in [0x8000_0001u64, 0xDEAD_BEEF, u64::from(u32::MAX)] {
                let sum = (0..32).filter(|b| s >> b & 1 == 1);
                let want = sum.fold(base, |c, b| c ^ crc(1 << b) ^ base);
                assert_eq!(crc(s), want);
            }
        }
    }

    /// All one- and two-bit errors, through the distinctness of the 131,072
    /// single-bit syndromes.
    #[test]
    fn all_one_and_two_bit_errors_are_detected() {
        let p = sealed(&sample());
        let good = codec().checksum(SLOT, &p);
        let mut syn: Vec<u32> = (0..32).map(|b| 1 << b).collect();
        let mut q = p.clone();
        for bit in 32..PAGE_SIZE * 8 {
            q[bit / 8] ^= 1 << (bit % 8);
            syn.push(codec().checksum(SLOT, &q) ^ good);
            q[bit / 8] ^= 1 << (bit % 8);
        }
        syn.sort_unstable();
        assert_ne!(syn[0], 0);
        assert!(syn.windows(2).all(|w| w[0] != w[1]));
    }

    /// `page.md`, "Another database": a foreign page passes in slot `s ^ x`,
    /// `x = crc(a) ^ crc(b)`, whatever the page, and nowhere else.
    #[test]
    fn foreign_page_passes_in_exactly_one_slot() {
        let (a, b) = (*b"another-databas!", CLUSTER);
        let x = u64::from(crc32c(&a) ^ crc32c(&b));
        assert_ne!(x, 0);
        for s in [1u64, 9, 0x1234_5678] {
            let mut p = sealed(&sample());
            p[500] = s.to_le_bytes()[0];
            PageCodec::new(a).seal(slot(s), &mut p);
            assert_eq!(codec().verify_checksum(slot(s ^ x), &p), Ok(()));
            for d in (0..32).map(|b| 1u64 << b).chain(1..512) {
                if let Some(t) = Slot::new(s ^ x ^ d) {
                    assert!(codec().verify_checksum(t, &p).is_err());
                }
            }
        }
    }

    /// A burst of 32 bits across the end of the checksum field is NOT always
    /// detected: the field is first in the page but last in the CRC codeword.
    /// This one turns every sealed leaf into an accepted inner node.
    #[test]
    fn burst_across_the_checksum_field_escapes() {
        for (cluster, s) in [(CLUSTER, 9u64), ([0x5A; 16], 3), ([0; 16], 77)] {
            let c = PageCodec::new(cluster);
            let mut h = sample();
            h.page_type = PageType::BtreeLeaf;
            h.format = 1;
            let mut p = sealed(&h);
            c.seal(slot(s), &mut p);
            // Bits 3..=34 of the page: a span of 32 bits.
            for (b, e) in p.iter_mut().zip([0x18, 0x48, 0xDC, 0x65, 0x07]) {
                *b ^= e;
            }
            let got = c.verify(slot(s), &p, h.page_id).unwrap();
            assert_eq!(got.page_type, PageType::BtreeInner);
        }
    }

    /// Slot 0 overwritten, wholly or from any sector on or up to any sector,
    /// by a sealed page of any type; and the file header written over a page.
    #[test]
    fn slot_zero_and_page_slots_do_not_mix() {
        let fh = FileHeader {
            cluster_id: CLUSTER,
        }
        .encode();
        for t in [1u8, 2, 3, 4, 5, 7] {
            let mut h = sample();
            h.page_type = PageType::from_u8(t).unwrap();
            let p = sealed(&h);
            for cut in (0..=PAGE_SIZE).step_by(512) {
                let mut head = fh.clone();
                head[..cut].copy_from_slice(&p[..cut]);
                assert_eq!(FileHeader::decode(&head).is_ok(), cut == 0);
                let mut tail = fh.clone();
                tail[cut..].copy_from_slice(&p[cut..]);
                assert_eq!(FileHeader::decode(&tail).is_ok(), cut == PAGE_SIZE);
            }
        }
        assert!(codec().verify(SLOT, &fh, PageId::new(0)).is_err());
        // Even if the checksum happened to hold, the type byte refuses it.
        assert_eq!(PageHeader::read_from(&fh), Err(PageError::BadType(0x50)));
    }

    proptest! {
        /// A crash leaves any subset of 512-byte sectors new and the rest old,
        /// never written (zero) or from a foreign page in the same slot.
        #[test]
        fn torn_subset_of_sectors_is_refused(
            new in prop::collection::vec(any::<u8>(), BODY.len()),
            old in prop::collection::vec(any::<u8>(), BODY.len()),
            mask in prop_oneof![any::<u32>(), (0..32u32).prop_map(|b| 1 << b), (0..32u32).prop_map(|b| !(1 << b))],
            base in 0u8..3,
        ) {
            let build = |body: &[u8], lsn, cluster| {
                let mut p = vec![0u8; PAGE_SIZE];
                let mut h = sample();
                h.page_lsn = Lsn::new(lsn);
                h.write_to(&mut p);
                p[BODY].copy_from_slice(body);
                PageCodec::new(cluster).seal(SLOT, &mut p);
                p
            };
            let new = build(&new, 900, CLUSTER);
            let old = match base {
                0 => build(&old, 100, CLUSTER),
                1 => vec![0u8; PAGE_SIZE],
                _ => build(&old, 100, *b"another-databas!"),
            };
            let mut torn = old.clone();
            for s in (0..32).filter(|s| mask >> s & 1 == 1) {
                torn[s * 512..(s + 1) * 512].copy_from_slice(&new[s * 512..(s + 1) * 512]);
            }
            let ok = codec().verify(SLOT, &torn, sample().page_id).is_ok();
            prop_assert_eq!(ok, torn == new || (base == 0 && torn == old));
        }
    }

    /// `page.md`, "Damage in place": all damage to four consecutive bytes
    /// is detected, at every offset, the checksum field included. A window's 2^32 - 1 patterns are
    /// all detected if and only if its 32 syndromes are linearly independent.
    #[test]
    fn all_damage_to_four_consecutive_bytes_is_detected() {
        let p = sealed(&sample());
        let good = codec().checksum(SLOT, &p);
        let mut q = p.clone();
        // A flipped bit of the checksum field changes the stored value itself.
        let mut syndromes: Vec<u32> = (0..32).map(|b| 1 << b).collect();
        for bit in 32..PAGE_SIZE * 8 {
            q[bit / 8] ^= 1 << (bit % 8);
            syndromes.push(codec().checksum(SLOT, &q) ^ good);
            q[bit / 8] ^= 1 << (bit % 8);
        }
        for (i, window) in syndromes.windows(32).enumerate().step_by(8) {
            let mut basis: Vec<u32> = Vec::new();
            for &s in window {
                let v = basis.iter().fold(s, |v, b| v.min(v ^ b));
                assert_ne!(v, 0, "four bytes at {}", i / 8);
                basis.push(v);
            }
        }
    }

    /// Why the promise is in bytes: a 32-bit burst that counts bits from the
    /// most significant one touches five bytes and can escape.
    #[test]
    fn damage_across_five_bytes_can_escape() {
        for err in [
            [0x01u8, 0x03, 0x83, 0x6B, 0xF2],
            [0x62, 0x95, 0xE3, 0xFD, 0x80],
        ] {
            let mut p = sealed(&sample());
            for (b, e) in p[1000..].iter_mut().zip(err) {
                *b ^= e;
            }
            assert!(codec().verify(SLOT, &p, sample().page_id).is_ok());
        }
    }

    // ---- From the S4 lens A follow-up review (reserved bytes) ----

    /// `seal` refuses every single reserved bit, before it touches the page,
    /// and nothing below the reserve: each body byte may hold any value.
    #[test]
    fn seal_refuses_every_reserved_bit_and_leaves_the_page_alone() {
        let good = sealed(&sample());
        for bit in 16_320 * 8..PAGE_SIZE * 8 {
            let mut p = good.clone();
            p[..4].fill(0xEE);
            p[bit / 8] ^= 1 << (bit % 8);
            let before = p.clone();
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                codec().seal(SLOT, &mut p);
            }));
            assert!(r.is_err(), "bit {bit} sealed");
            assert!(p == before, "bit {bit}: page changed before the panic");
        }
        for at in 32..16_320 {
            let mut p = good.clone();
            p[at] ^= 0xFF;
            codec().seal(SLOT, &mut p);
            let r = codec().verify(SLOT, &p, sample().page_id);
            assert_eq!(r, Ok(sample()), "body byte {at}");
        }
    }

    /// `page.md`, "Damage in place": all damage confined to four consecutive
    /// bytes. Windows inside the data are ordinary bursts; those that straddle
    /// the stored checksum (bytes 1..5, 2..6, 3..7) are not, so every error
    /// pattern of their data bytes is tried. CRC differences are linear.
    #[test]
    fn damage_across_the_checksum_boundary_is_always_detected() {
        let good = sealed(&sample());
        let base = codec().checksum(SLOT, &good);
        for data_bytes in 1..=3usize {
            let delta: Vec<u32> = (0..8 * data_bytes)
                .map(|bit| {
                    let mut p = good.clone();
                    p[4 + bit / 8] ^= 1 << (bit % 8);
                    codec().checksum(SLOT, &p) ^ base
                })
                .collect();
            // The window covers the last `4 - data_bytes` stored bytes; a miss
            // needs a difference confined to them.
            let outside = (1u32 << (8 * data_bytes)) - 1;
            let mut d = 0;
            for i in 1u32..1 << (8 * data_bytes) {
                d ^= delta[i.trailing_zeros() as usize]; // Gray code order
                assert_ne!(d & outside, 0, "{data_bytes} data bytes, step {i}");
            }
        }
    }

    /// A write torn at any byte, old over new or new over old, where the tail
    /// that did not arrive includes the reserve, or a foreign tail (nonzero
    /// reserve, as an encrypted page of a later format has) replaces it.
    #[test]
    fn a_tail_from_another_write_is_refused() {
        let new = sealed(&sample());
        let mut foreign = new.clone();
        foreign[32..].iter_mut().for_each(|b| *b ^= 0xA7);
        force_seal(&mut foreign);
        for cut in (512..PAGE_SIZE).step_by(512).chain(16_320..PAGE_SIZE) {
            for (a, b) in [(&new, &foreign), (&foreign, &new)] {
                let mut p = a.clone();
                p[cut..].copy_from_slice(&b[cut..]);
                let r = codec().verify(SLOT, &p, sample().page_id);
                assert!(matches!(r, Err(PageError::Checksum { .. })), "{cut}: {r:?}");
            }
        }
    }

    // ---- From the S4 lens B follow-up review (Gemini, reserved bytes) ----

    /// Clean-room page sealer derived strictly from `docs/format/page.md`
    /// without `PageCodec`'s reserve assertion.
    fn spec_seal_page(cluster: [u8; 16], s: u64, page: &mut [u8]) {
        let mut msg = Vec::with_capacity(16 + 8 + (16_384 - 4));
        msg.extend_from_slice(&cluster);
        msg.extend_from_slice(&s.to_le_bytes());
        msg.extend_from_slice(&page[4..16_384]);
        let crc = spec_crc32c(&msg);
        page[0..4].copy_from_slice(&crc.to_le_bytes());
    }

    /// Clean-room page verifier derived strictly from `docs/format/page.md`
    /// Verification steps 1..6 and SQLSTATE rules (`0A000` vs `XX001`).
    fn spec_verify_page(
        cluster: [u8; 16],
        s: u64,
        page: &[u8],
        expected_id: u64,
    ) -> Result<(), (&'static str, SqlState)> {
        if page.len() != 16_384 {
            return Err(("WrongSize", SqlState::DATA_CORRUPTED));
        }
        if page.iter().all(|&b| b == 0) {
            return Err(("NeverWritten", SqlState::DATA_CORRUPTED));
        }
        let mut msg = Vec::with_capacity(16 + 8 + (16_384 - 4));
        msg.extend_from_slice(&cluster);
        msg.extend_from_slice(&s.to_le_bytes());
        msg.extend_from_slice(&page[4..16_384]);
        let stored = u32::from_le_bytes([page[0], page[1], page[2], page[3]]);
        if stored != spec_crc32c(&msg) {
            return Err(("Checksum", SqlState::DATA_CORRUPTED));
        }
        if page[16_320..16_384].iter().any(|&b| b != 0) {
            return Err(("ReservedBytes", SqlState::DATA_CORRUPTED));
        }
        if !matches!(page[4], 1..=5 | 7 | 8) {
            return Err(("BadType", SqlState::DATA_CORRUPTED));
        }
        if u32::from_le_bytes([page[24], page[25], page[26], page[27]]) == 0x8000_0000 {
            return Err(("BadOwner", SqlState::DATA_CORRUPTED));
        }
        // The space page, hot rows and the system root have format 2, every
        // other type 1.
        match (page[4], u16::from_le_bytes([page[6], page[7]])) {
            (_, 0) => return Err(("UnknownFormat", SqlState::DATA_CORRUPTED)),
            (2 | 5 | 7, 2) | (1 | 3 | 4 | 8, 1) => {}
            _ => return Err(("UnknownFormat", SqlState::FEATURE_NOT_SUPPORTED)),
        }
        let found_id = u64::from_le_bytes(page[16..24].try_into().unwrap());
        if found_id != expected_id {
            return Err(("WrongPage", SqlState::DATA_CORRUPTED));
        }
        Ok(())
    }

    /// Adversarial Lens B check of `ce45d03..fc11a90`: exact `BODY`/reserve
    /// byte boundary (16319 vs 16320..16384), `seal` panic atomicity and wrong
    /// buffer sizes, and equivalence with a clean-room verifier derived strictly from `docs/format/page.md`.
    #[test]
    fn seal_and_verify_reserved_boundary_and_clean_room_oracle() {
        use std::panic::{AssertUnwindSafe, catch_unwind};

        // 1. Mapping fan-out geometry and last `BODY` byte (16319) freedom.
        assert_eq!(BODY, 32..16_320);
        assert_eq!(BODY.len(), 1_018 * 16);
        let h = sample();
        for last_body_byte in [0x00u8, 0x01, 0x7F, 0x80, 0xFF] {
            let mut p = sealed(&h);
            p[16_319] = last_body_byte;
            codec().seal(SLOT, &mut p);
            assert_eq!(codec().verify(SLOT, &p, h.page_id), Ok(h));
            assert_eq!(
                spec_verify_page(CLUSTER, SLOT.get(), &p, h.page_id.get()),
                Ok(())
            );
        }

        // 2. Wrong buffer sizes (both undersized and oversized): `seal` panics
        //    without writing a checksum, and `check_reserved`/`verify` return
        //    `WrongSize` without panicking.
        for bad_len in [
            0usize,
            31,
            32,
            16_319,
            16_320,
            PAGE_SIZE - 1,
            PAGE_SIZE + 1,
            PAGE_SIZE + 64,
        ] {
            let mut buf = vec![0u8; bad_len];
            if bad_len >= 4 {
                buf[..4].copy_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
            }
            let panicked = catch_unwind(AssertUnwindSafe(|| {
                codec().seal(SLOT, &mut buf);
            }))
            .is_err();
            assert!(panicked, "seal did not panic on length {bad_len}");
            if bad_len >= 4 {
                assert_eq!(&buf[..4], &0xDEAD_BEEFu32.to_le_bytes());
            }
            assert_eq!(check_reserved(&buf), Err(PageError::WrongSize(bad_len)));
            assert_eq!(
                codec().verify(SLOT, &buf, h.page_id),
                Err(PageError::WrongSize(bad_len))
            );
        }

        // 3. All 512 bits of the 64 reserved bytes (16320..16384):
        //    (a) unsealed flip is caught by CRC32C;
        //    (b) `seal` panics and leaves `page[0..4]` untouched;
        //    (c) externally sealed page is rejected with `ReservedBytes` (`XX001`).
        let base = sealed(&h);
        for bit in 16_320 * 8..PAGE_SIZE * 8 {
            let mut p = base.clone();
            p[bit / 8] ^= 1 << (bit % 8);
            assert!(matches!(
                codec().verify(SLOT, &p, h.page_id),
                Err(PageError::Checksum { .. })
            ));
            assert_eq!(
                spec_verify_page(CLUSTER, SLOT.get(), &p, h.page_id.get()),
                Err(("Checksum", SqlState::DATA_CORRUPTED))
            );

            p[..4].copy_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
            let panicked = catch_unwind(AssertUnwindSafe(|| {
                codec().seal(SLOT, &mut p);
            }))
            .is_err();
            assert!(panicked, "seal accepted non-zero reserved bit {bit}");
            assert_eq!(
                &p[..4],
                &0xDEAD_BEEFu32.to_le_bytes(),
                "seal mutated checksum before panicking on bit {bit}"
            );

            spec_seal_page(CLUSTER, SLOT.get(), &mut p);
            let err = codec().verify(SLOT, &p, h.page_id).unwrap_err();
            assert_eq!(err, PageError::ReservedBytes, "bit {bit}");
            assert_eq!(err.sqlstate(), SqlState::DATA_CORRUPTED);
            assert_eq!(
                spec_verify_page(CLUSTER, SLOT.get(), &p, h.page_id.get()),
                Err(("ReservedBytes", err.sqlstate()))
            );
        }

        // 4. Clean-room oracle agreement on multi-fault pages.
        for (fmt, owner, reserved, req_id, expected_tag) in [
            (0u16, 42u32, 1, h.page_id.get(), "ReservedBytes"),
            (3, INDEX_BIT, 1, 1, "ReservedBytes"),
            (3, INDEX_BIT, 0, 1, "BadOwner"),
            (0, 42, 0, 1, "UnknownFormat"),
            (3, 42, 0, 1, "UnknownFormat"),
            (1, 42, 0, 1, "UnknownFormat"),
            (2, 42, 0, 1, "WrongPage"),
        ] {
            let mut p = base.clone();
            p[6..8].copy_from_slice(&fmt.to_le_bytes());
            p[24..28].copy_from_slice(&owner.to_le_bytes());
            p[16_320] = reserved;
            spec_seal_page(CLUSTER, SLOT.get(), &mut p);
            let code_err = codec().verify(SLOT, &p, PageId::new(req_id)).unwrap_err();
            let (tag, spec_state) = spec_verify_page(CLUSTER, SLOT.get(), &p, req_id).unwrap_err();
            assert_eq!(tag, expected_tag);
            assert_eq!(code_err.sqlstate(), spec_state);
        }
    }

    // ---- From the second S4 lens A follow-up review (order, format 0) ----

    /// Every format value under every combination of the file format's own
    /// faults: another release is named only for an otherwise sound page, and
    /// format 0 never.
    #[test]
    fn only_a_sound_page_is_ever_called_newer() {
        let h = sample();
        for format in 0..=u16::MAX {
            for faults in 0u8..8 {
                // Faults at the edges, every format without one.
                if faults != 0 && !matches!(format, 0..=3 | 256 | u16::MAX) {
                    continue;
                }
                let mut p = vec![0u8; PAGE_SIZE];
                h.write_to(&mut p);
                p[6..8].copy_from_slice(&format.to_le_bytes());
                if faults & 1 != 0 {
                    p[16_320] = 0x80;
                }
                if faults & 2 != 0 {
                    p[4] = 6;
                }
                if faults & 4 != 0 {
                    p[24..28].copy_from_slice(&INDEX_BIT.to_le_bytes());
                }
                force_seal(&mut p);
                let want = match (faults.trailing_zeros(), format) {
                    (0, _) => Err(PageError::ReservedBytes),
                    (1, _) => Err(PageError::BadType(6)),
                    (2, _) => Err(PageError::BadOwner(INDEX_BIT)),
                    (_, 2) => Ok(h),
                    _ => Err(PageError::UnknownFormat {
                        page_type: h.page_type,
                        format,
                    }),
                };
                let got = codec().verify(SLOT, &p, h.page_id);
                assert_eq!(got, want, "format {format}, faults {faults:#b}");
                if let Err(e) = got {
                    let newer = faults == 0 && format != 0;
                    assert_eq!(e.is_unsupported(), newer, "{e}");
                    let state = if newer { "0A000" } else { "XX001" };
                    assert_eq!(e.sqlstate().to_string(), state);
                    assert_eq!(e.hint().contains("backup"), !newer);
                }
            }
        }
    }

    // ---- From the second S4 lens B follow-up review ----

    /// The exact first failure, its SQLSTATE and the decoded
    /// fields against a model written from `page.md` only, for type bytes at every edge
    /// combined with format, owner, reserve and page ID faults; then the same
    /// for slot 0.
    #[test]
    fn first_failure_matches_the_specification() {
        for t in (0..=8u8).chain([0x50, 255]) {
            for format in [0u16, 1, 2, 0x0100, u16::MAX] {
                for owner in [0u32, 1, 0x7FFF_FFFF, 0x8000_0000, 0x8000_0001, u32::MAX] {
                    for reserve in [None, Some(16_320usize), Some(16_383)] {
                        let mut p = vec![0u8; 16_384];
                        p[4] = t;
                        p[5] = 0xFF;
                        p[6..8].copy_from_slice(&format.to_le_bytes());
                        p[16..24].copy_from_slice(&77u64.to_le_bytes());
                        p[24..28].copy_from_slice(&owner.to_le_bytes());
                        p[28..32].copy_from_slice(&[0x34, 0x12, 0x78, 0x56]);
                        p[16_319] = 0xFF;
                        if let Some(at) = reserve {
                            p[at] = 0x10;
                        }
                        spec_seal_page(CLUSTER, 9, &mut p);
                        for id in [77u64, 78] {
                            let want = if reserve.is_some() {
                                Some(("reserved bytes at", "XX001"))
                            } else if !matches!(t, 1..=5 | 7 | 8) {
                                Some(("invalid page type", "XX001"))
                            } else if owner == 0x8000_0000 {
                                Some(("invalid owner", "XX001"))
                            } else if format == 0 {
                                Some(("unknown", "XX001"))
                            } else if format != if matches!(t, 2 | 5 | 7) { 2 } else { 1 } {
                                Some(("unknown", "0A000"))
                            } else if id != 77 {
                                Some(("slot holds page 77", "XX001"))
                            } else {
                                None
                            };
                            let got = codec().verify(SLOT, &p, PageId::new(id));
                            let ctx = format!("{t} {format} {owner:#x} {reserve:?} {id}: {got:?}");
                            match (want, got) {
                                (None, Ok(h)) => {
                                    assert_eq!((h.page_type as u8, h.flags), (t, 0xFF));
                                    assert_eq!((h.count, h.free), (0x1234, 0x5678));
                                    assert_eq!(h.owner.raw(), owner);
                                }
                                (Some((text, state)), Err(e)) => {
                                    assert!(e.to_string().starts_with(text), "{ctx}");
                                    assert_eq!(e.sqlstate().as_str(), state, "{ctx}");
                                    assert_eq!(e.hint().contains("release"), state == "0A000");
                                }
                                _ => panic!("{ctx}"),
                            }
                        }
                    }
                }
            }
        }
        for format in [0u32, 1, 2, 0x0001_0000, u32::MAX] {
            for size in [16_384u32, 8192] {
                for pad in [0u8, 1] {
                    let mut s = vec![0u8; 16_384];
                    s[..8].copy_from_slice(b"CLMNPAGE");
                    s[8..12].copy_from_slice(&format.to_le_bytes());
                    s[12..16].copy_from_slice(&size.to_le_bytes());
                    let crc = spec_crc32c(&s[..32]);
                    s[32..36].copy_from_slice(&crc.to_le_bytes());
                    s[16_383] = pad;
                    let want = match (format, size, pad) {
                        (2, 16_384, 0) => None,
                        // A format has one page size; padding counts first.
                        (0 | 2, ..) => Some("XX001"),
                        _ => Some("0A000"),
                    };
                    let got = FileHeader::decode(&s).err().map(|e| e.sqlstate());
                    assert_eq!(
                        got.as_ref().map(SqlState::as_str),
                        want,
                        "{format} {size} {pad}"
                    );
                }
            }
        }
    }

    // Tests from the review of step 2 (lens A, 2A).

    /// Finding 1 (Q5): `page.md` freezes only bytes `0..8` (magic), `8..12`
    /// (format) and `32..36` (CRC32C of `0..32`) across all file formats. A
    /// valid file of a newer format whose total length is below 16 KiB (e.g. a newly
    /// created 3-slot 4 KiB database = 12,288 bytes, as `Manifests::open` reads
    /// via `len.min(PAGE_SIZE)`) or a full 64 KiB slot-0 slice must be
    /// reported as `UnknownFileFormat(3)` (`0A000`), not `WrongSize` (`XX001`).
    #[test]
    fn a_newer_file_format_of_another_length() {
        for (len, page_size) in [(12_288usize, 4_096u32), (8_192, 8_192), (65_536, 65_536)] {
            let mut s = vec![0u8; len];
            s[..8].copy_from_slice(b"CLMNPAGE");
            s[8..12].copy_from_slice(&3u32.to_le_bytes());
            s[12..16].copy_from_slice(&page_size.to_le_bytes());
            s[16..32].copy_from_slice(&CLUSTER);
            let crc = spec_crc32c(&s[..32]);
            s[32..36].copy_from_slice(&crc.to_le_bytes());
            let err = FileHeader::decode(&s).unwrap_err();
            assert_eq!(err, PageError::UnknownFileFormat(3), "len {len}");
            assert_eq!(err.sqlstate(), SqlState::FEATURE_NOT_SUPPORTED, "len {len}");
        }
    }

    /// Finding 2 (Q5, Q8): `page_size == 0` (or `< HEADER_SIZE + 64` / non-power
    /// of two) in a Format 1 file header can never be issued by any release
    /// (analogous to `format == 0`), and a Format 1 header with `size == 32_768`
    /// whose unchecksummed Format 1 zero padding `36..16384` has a 1-bit flip
    /// (`s[100] = 1`) is damaged, not intact. Both must map to `XX001`
    /// (`DATA_CORRUPTED`), never `0A000` (`FEATURE_NOT_SUPPORTED`).
    #[test]
    fn impossible_sizes_and_damaged_padding_are_damage() {
        let mut damaged_32k = FileHeader {
            cluster_id: CLUSTER,
        }
        .encode();
        damaged_32k[12..16].copy_from_slice(&32_768u32.to_le_bytes());
        let crc = spec_crc32c(&damaged_32k[..32]);
        damaged_32k[32..36].copy_from_slice(&crc.to_le_bytes());
        damaged_32k[100] ^= 1; // 1-bit rot in unchecksummed Format 1 slot-0 padding
        assert_eq!(
            FileHeader::decode(&damaged_32k).unwrap_err().sqlstate(),
            SqlState::DATA_CORRUPTED,
            "1-bit rot in Format 1 slot-0 padding reported as 0A000"
        );

        let mut zero_sz = FileHeader {
            cluster_id: CLUSTER,
        }
        .encode();
        zero_sz[12..16].copy_from_slice(&0u32.to_le_bytes());
        let crc = spec_crc32c(&zero_sz[..32]);
        zero_sz[32..36].copy_from_slice(&crc.to_le_bytes());
        let err = FileHeader::decode(&zero_sz).unwrap_err();
        assert_eq!(err, PageError::PageSize(0));
        assert!(!err.is_unsupported(), "0-byte page size treated as newer");
        assert_eq!(err.sqlstate(), SqlState::DATA_CORRUPTED);
    }

    /// Finding 3 (Q4): for the unique 32-bit slot per cluster ID where an
    /// all-zero page has `CRC32C == 0`, `verify_checksum` rejects the buffer as
    /// `NeverWritten`, so `sealed_for` must not claim it was sealed for that slot.
    #[test]
    fn a_zero_slot_was_sealed_for_no_slot() {
        let zero = vec![0u8; PAGE_SIZE];
        for (cluster_id, raw) in [
            (*b"columnite-db\x36\x41\x01\x9b", 1u64),
            (CLUSTER, 0xAA7E_96D5u64),
        ] {
            let c = PageCodec::new(cluster_id);
            let s = slot(raw);
            let mut real = vec![0u8; PAGE_SIZE];
            sample().write_to(&mut real);
            c.seal(s, &mut real);
            assert_eq!(c.sealed_for(&real, [Slot::MIN, s, Slot::MAX]), Some(s));
            assert_eq!(c.verify_checksum(s, &zero), Err(PageError::NeverWritten));
            assert_eq!(
                c.sealed_for(&zero, [s]),
                None,
                "unwritten all-zero buffer matched slot {s}"
            );
        }
    }

    /// Adversarial check of Q2, Q3, Q4 and Q6:
    /// 1. A zero checksum (`stored == 0`) over a page that is zero except for a
    ///    single bit anywhere in `0..16384` (including on the zero-CRC slot!)
    ///    is never hidden as `NeverWritten` and never accepted; likewise for
    ///    slot 0 (`FileHeader::decode`).
    /// 2. All five decoders (`verify`, `verify_checksum`, `read_from`,
    ///    `check_reserved`, `FileHeader::decode`) and `sealed_for` never panic
    ///    on arbitrary lengths around header, reserve and page boundaries.
    /// 3. All valid `PageType`s (`1..=5`, `7` and `8`, including `Space = 2`) at
    ///    `Slot::MIN` and `Slot::MAX` reject every single-bit wrong-slot move
    ///    and every slot-0/page cross-overwrite.
    #[test]
    fn one_byte_lengths_and_every_type() {
        // 1. Zero except for one bit/byte at every offset 0..16384, tested on
        //    both `CLUSTER` and the zero-CRC `(cluster_id, slot(1))` pair.
        let zero_crc_codec = PageCodec::new(*b"columnite-db\x36\x41\x01\x9b");
        assert_eq!(zero_crc_codec.checksum(Slot::MIN, &[0u8; PAGE_SIZE]), 0);
        for (c, s) in [(codec(), SLOT), (zero_crc_codec, Slot::MIN)] {
            let mut page = vec![0u8; PAGE_SIZE];
            for at in 0..PAGE_SIZE {
                for mask in [0x01u8, 0x80] {
                    page[at] = mask;
                    let cs_err = c.verify_checksum(s, &page).unwrap_err();
                    assert_ne!(
                        cs_err,
                        PageError::NeverWritten,
                        "damage at byte {at} ({mask:#x}) hidden as NeverWritten"
                    );
                    assert!(matches!(cs_err, PageError::Checksum { .. }));
                    let v_err = c.verify(s, &page, PageId::new(1)).unwrap_err();
                    assert_ne!(v_err, PageError::NeverWritten);
                    let fh_err = FileHeader::decode(&page).unwrap_err();
                    assert_ne!(
                        fh_err,
                        PageError::NeverWritten,
                        "slot 0 damage at byte {at} hidden as NeverWritten"
                    );
                    assert_eq!(fh_err, PageError::BadMagic);
                    page[at] = 0;
                }
            }
        }

        // 2. Arbitrary buffer lengths: never panic, always `WrongSize` / `None`.
        for len in (0..=96).chain(16_310..=16_400).filter(|&n| n != PAGE_SIZE) {
            for fill in [0x00u8, 0xFF] {
                let mut buf = vec![fill; len];
                if len >= 8 && fill == 0xFF {
                    buf[..8].copy_from_slice(&FILE_MAGIC);
                }
                assert_eq!(
                    codec().verify(SLOT, &buf, PageId::new(1)),
                    Err(PageError::WrongSize(len))
                );
                assert_eq!(
                    codec().verify_checksum(SLOT, &buf),
                    Err(PageError::WrongSize(len))
                );
                assert_eq!(PageHeader::read_from(&buf), Err(PageError::WrongSize(len)));
                assert_eq!(check_reserved(&buf), Err(PageError::WrongSize(len)));
                assert_eq!(FileHeader::decode(&buf), Err(PageError::WrongSize(len)));
                assert_eq!(codec().sealed_for(&buf, [SLOT]), None);
            }
        }

        // 3. Every valid `PageType` (1, 2 = Space, 3, 4, 5, 7) at `Slot::MIN`
        //    and `Slot::MAX`: wrong-slot bit flips and slot-0 cross-overwrites.
        let fh = FileHeader {
            cluster_id: CLUSTER,
        }
        .encode();
        for raw_type in [1u8, 2, 3, 4, 5, 7] {
            let pt = PageType::from_u8(raw_type).unwrap();
            for s in [Slot::MIN, Slot::MAX] {
                let mut h = sample();
                h.page_type = pt;
                h.format = pt.format();
                let mut p = vec![0u8; PAGE_SIZE];
                h.write_to(&mut p);
                p[BODY.end - 1] = raw_type;
                codec().seal(s, &mut p);
                assert_eq!(codec().verify(s, &p, h.page_id), Ok(h));

                for bit in 0..32u32 {
                    if let Some(other) = Slot::new(s.get() ^ (1u64 << bit)) {
                        assert!(
                            matches!(
                                codec().verify(other, &p, h.page_id),
                                Err(PageError::Checksum { .. })
                            ),
                            "type {raw_type} from {s} accepted in {other}"
                        );
                    }
                }

                // Page written over slot 0 (full or torn at sector 1).
                assert_eq!(FileHeader::decode(&p), Err(PageError::BadMagic));
                let mut torn_fh = fh.clone();
                torn_fh[512..].copy_from_slice(&p[512..]);
                assert_eq!(
                    FileHeader::decode(&torn_fh),
                    Err(PageError::FileHeaderPadding)
                );
            }
        }
    }

    // ---- Tests from the review of step 2 (lens B, 2B) ----

    /// Clean-room slot-0 decoder derived strictly from `docs/format/page.md`,
    /// "File header" and "Verification".
    fn spec_decode_slot0(buf: &[u8]) -> Result<[u8; 16], SqlState> {
        if buf.len() != 16_384 {
            if buf.len() >= 36 && &buf[..8] == b"CLMNPAGE" {
                let stored = u32::from_le_bytes([buf[32], buf[33], buf[34], buf[35]]);
                let fmt = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
                if stored == spec_crc32c(&buf[..32]) && fmt != 2 {
                    return Err(SqlState::FEATURE_NOT_SUPPORTED);
                }
            }
            return Err(SqlState::DATA_CORRUPTED);
        }
        if buf.iter().all(|&b| b == 0) || &buf[..8] != b"CLMNPAGE" {
            return Err(SqlState::DATA_CORRUPTED);
        }
        let stored = u32::from_le_bytes([buf[32], buf[33], buf[34], buf[35]]);
        if stored != spec_crc32c(&buf[..32]) {
            return Err(SqlState::DATA_CORRUPTED);
        }
        match u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]) {
            0 => return Err(SqlState::DATA_CORRUPTED),
            2 => {}
            _ => return Err(SqlState::FEATURE_NOT_SUPPORTED),
        }
        if buf[36..16_384].iter().any(|&b| b != 0) {
            return Err(SqlState::DATA_CORRUPTED);
        }
        let sz = u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]);
        if sz == 16_384 {
            let mut cid = [0u8; 16];
            cid.copy_from_slice(&buf[16..32]);
            Ok(cid)
        } else {
            // P1-A28: a new page size raises the file format.
            Err(SqlState::DATA_CORRUPTED)
        }
    }

    /// Clean-room page builder derived strictly from `docs/format/page.md`,
    /// "Page header" and "Checksum".
    fn spec_build_raw_page(cluster: [u8; 16], raw_slot: u64, raw_type: u8) -> Vec<u8> {
        let mut raw_page = vec![0u8; 16_384];
        raw_page[4] = raw_type;
        raw_page[5] = 0x5C;
        raw_page[6..8].copy_from_slice(
            &if matches!(raw_type, 2 | 5 | 7) {
                2u16
            } else {
                1
            }
            .to_le_bytes(),
        );
        raw_page[8..16].copy_from_slice(&0xFEDC_BA98_7654_3210u64.to_le_bytes());
        raw_page[16..24].copy_from_slice(&0x0123_4567_89AB_CDEFu64.to_le_bytes());
        raw_page[24..28].copy_from_slice(&0x8000_0007u32.to_le_bytes());
        raw_page[28..30].copy_from_slice(&0x1357u16.to_le_bytes());
        raw_page[30..32].copy_from_slice(&0x2468u16.to_le_bytes());
        raw_page[32] = 0xDE;
        raw_page[16_319] = 0xAD;
        spec_seal_page(cluster, raw_slot, &mut raw_page);
        raw_page
    }

    /// Independent clean-room slot-0 and page reader built solely from
    /// `docs/format/page.md` and `docs/format/README.md`, checked against
    /// `FileHeader::decode`, `PageCodec::verify` and `PoolError::Page`:
    /// non-palindromic cluster IDs, slot boundaries `1` and `2^32 - 1`, 512-byte
    /// torn writes, 4-byte bursts across slot 0's CRC boundary, verification
    /// order, and `PoolError::Page` naming file, slot and page ID.
    #[test]
    fn a_reader_built_from_the_specification() {
        use crate::pool::PoolError;
        use columnite_base::error::SqlError;

        let asym_id: [u8; 16] = std::array::from_fn(|i| u8::try_from(i + 1).unwrap());
        let flipped_id: [u8; 16] = std::array::from_fn(|i| u8::try_from(16 - i).unwrap());
        let slot0 = FileHeader {
            cluster_id: asym_id,
        }
        .encode();
        assert_eq!(&slot0[16..32], &asym_id);
        assert_eq!(spec_decode_slot0(&slot0), Ok(asym_id));
        assert_eq!(FileHeader::decode(&slot0).unwrap().cluster_id, asym_id);

        for start in 0..=32usize {
            let mut damaged = slot0.clone();
            damaged[start..start + 4]
                .iter_mut()
                .for_each(|b| *b ^= 0xA5);
            let err = FileHeader::decode(&damaged).unwrap_err();
            assert_eq!(err.sqlstate(), SqlState::DATA_CORRUPTED, "offset {start}");
            assert_eq!(spec_decode_slot0(&damaged), Err(SqlState::DATA_CORRUPTED));
        }

        let asym_codec = PageCodec::new(asym_id);
        let flipped_codec = PageCodec::new(flipped_id);
        for raw_slot in [1u64, u64::from(u32::MAX)] {
            let s = slot(raw_slot);
            for raw_type in [1u8, 2, 3, 4, 5, 7] {
                let raw_page = spec_build_raw_page(asym_id, raw_slot, raw_type);
                assert_eq!(
                    spec_verify_page(asym_id, raw_slot, &raw_page, 0x0123_4567_89AB_CDEF),
                    Ok(())
                );
                let decoded = asym_codec
                    .verify(s, &raw_page, PageId::new(0x0123_4567_89AB_CDEF))
                    .unwrap();
                assert_eq!(
                    (decoded.page_type as u8, decoded.flags, decoded.format),
                    (
                        raw_type,
                        0x5C,
                        if matches!(raw_type, 2 | 5 | 7) { 2 } else { 1 }
                    )
                );
                assert_eq!(decoded.page_lsn.get(), 0xFEDC_BA98_7654_3210);
                assert_eq!(decoded.owner.kind(), OwnerKind::Index(IndexId::new(7)));
                assert_eq!((decoded.count, decoded.free), (0x1357, 0x2468));
                assert!(matches!(
                    flipped_codec.verify(s, &raw_page, decoded.page_id),
                    Err(PageError::Checksum { .. })
                ));

                let mut newer = raw_page.clone();
                newer[8..16].copy_from_slice(&0xFFFF_FFFF_FFFF_FFF0u64.to_le_bytes());
                newer[16_319] ^= 0x55;
                asym_codec.seal(s, &mut newer);
                for cut in (512..16_384).step_by(512) {
                    let mut torn = raw_page.clone();
                    torn[cut..].copy_from_slice(&newer[cut..]);
                    let code_res = asym_codec.verify(s, &torn, decoded.page_id);
                    let spec_res =
                        spec_verify_page(asym_id, raw_slot, &torn, decoded.page_id.get());
                    assert!(code_res.is_err() && spec_res.is_err(), "cut {cut}");
                }
            }
        }

        let (target_page, target_slot, page_type) =
            (PageId::new(4242), Slot::MAX, PageType::HotRow);
        for (error, want_state, want_backup_hint) in [
            (PageError::NeverWritten, SqlState::DATA_CORRUPTED, true),
            (PageError::ReservedBytes, SqlState::DATA_CORRUPTED, true),
            (
                PageError::UnknownFormat {
                    page_type,
                    format: 0,
                },
                SqlState::DATA_CORRUPTED,
                true,
            ),
            (
                PageError::UnknownFormat {
                    page_type,
                    format: 3,
                },
                SqlState::FEATURE_NOT_SUPPORTED,
                false,
            ),
        ] {
            let pe = PoolError::Page {
                id: target_page,
                slot: target_slot,
                error,
            };
            let msg = pe.to_string();
            assert!(
                msg.contains("pages/main.db")
                    && msg.contains("4242")
                    && msg.contains(&target_slot.to_string())
            );
            assert_eq!(pe.sqlstate(), want_state, "{pe}");
            assert_eq!(pe.hint().unwrap().contains("backup"), want_backup_hint);
        }
    }

    /// Format 1 has one page size (P1-A28): a format 1 header naming another
    /// is damage, however much of the file is read, and the same files with
    /// format 2 are newer (review 2B, which found the old promise of `0A000`
    /// for format 1 unkeepable).
    #[test]
    fn another_page_size_is_a_new_format() {
        let build_db = |format: u32, page_size: usize, slots: usize| -> Vec<u8> {
            let mut db = vec![0u8; page_size * slots];
            // Slot 0 (`0..page_size`): intact Format 2 header, zeros in `36..page_size`.
            db[..8].copy_from_slice(b"CLMNPAGE");
            db[8..12].copy_from_slice(&format.to_le_bytes());
            #[allow(clippy::cast_possible_truncation)]
            db[12..16].copy_from_slice(&(page_size as u32).to_le_bytes());
            db[16..32].copy_from_slice(&CLUSTER);
            let crc = spec_crc32c(&db[..32]);
            db[32..36].copy_from_slice(&crc.to_le_bytes());
            // Slot 1 (`page_size..2*page_size`): non-zero space page (`page.md`, File).
            if slots >= 2 {
                db[page_size + 4] = PageType::Space as u8;
                db[page_size + 6..page_size + 8].copy_from_slice(&1u16.to_le_bytes());
                db[page_size + 32..page_size + 40].copy_from_slice(&1u64.to_le_bytes());
                db[page_size + 40..page_size + 48].copy_from_slice(&3u64.to_le_bytes());
            }
            // Slot 2 (`2*page_size..3*page_size`): non-zero mapping root.
            if slots >= 3 {
                db[2 * page_size + 4] = PageType::Mapping as u8;
                db[2 * page_size + 6..2 * page_size + 8].copy_from_slice(&1u16.to_le_bytes());
            }
            db
        };

        for (page_size, slots) in [(8_192, 3), (4_096, 3), (32_768, 1)] {
            for (format, want) in [
                (2, SqlState::DATA_CORRUPTED),
                (3, SqlState::FEATURE_NOT_SUPPORTED),
            ] {
                let db = build_db(format, page_size, slots);
                // As `Manifests::open` reads it, and whole.
                for read in [&db[..db.len().min(PAGE_SIZE)], &db[..]] {
                    let err = FileHeader::decode(read).unwrap_err();
                    assert_eq!(err.sqlstate(), want, "{page_size} {format}: {err}");
                }
            }
        }
    }
}
