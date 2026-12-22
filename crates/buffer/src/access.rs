// SPDX-License-Identifier: AGPL-3.0-only

//! Typed access to the contents of a page in the pool.
//!
//! Offsets count from the start of the page. Reading may see all of it,
//! writing only what belongs to the page's type ([`BODY`]) and the fields of
//! the header that the type owns. An access outside of that is a programming
//! error and panics (rule C4).

use std::cmp::Ordering;
use std::ops::Range;

use columnite_base::id::{Lsn, PageId};

use crate::page::{BODY, HEADER_SIZE, Owner, PAGE_FORMAT, PAGE_SIZE, PageType};

/// A page that can be read.
#[derive(Clone, Copy)]
pub struct Page<'a>(&'a [u8]);

impl<'a> Page<'a> {
    /// All bytes of the page.
    pub(crate) const fn bytes(&self) -> &'a [u8] {
        self.0
    }

    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        debug_assert_eq!(bytes.len(), PAGE_SIZE);
        Self(bytes)
    }

    /// A page from a file, for tools. It should have been verified.
    ///
    /// # Returns
    /// `None` if it has not the size of a page.
    #[must_use]
    pub const fn from_bytes(bytes: &'a [u8]) -> Option<Self> {
        if bytes.len() == PAGE_SIZE {
            Some(Self(bytes))
        } else {
            None
        }
    }

    /// The byte at `at`.
    #[must_use]
    pub const fn u8_at(&self, at: usize) -> u8 {
        self.0[at]
    }

    /// The little-endian number at `at`.
    #[must_use]
    pub const fn u16_at(&self, at: usize) -> u16 {
        u16::from_le_bytes([self.0[at], self.0[at + 1]])
    }

    /// The little-endian number at `at`.
    #[must_use]
    pub const fn u32_at(&self, at: usize) -> u32 {
        u32::from_le_bytes([self.0[at], self.0[at + 1], self.0[at + 2], self.0[at + 3]])
    }

    /// The little-endian number at `at`.
    #[must_use]
    pub const fn u64_at(&self, at: usize) -> u64 {
        self.u32_at(at) as u64 | (self.u32_at(at + 4) as u64) << 32
    }

    /// Compares bytes of the page with `other`, as `memcmp` does.
    #[must_use]
    pub fn compare(&self, at: Range<usize>, other: &[u8]) -> Ordering {
        self.0[at].cmp(other)
    }

    /// Appends bytes of the page to `out`.
    pub fn copy_to(&self, at: Range<usize>, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.0[at]);
    }

    /// The page's ID.
    #[must_use]
    pub const fn page_id(&self) -> PageId {
        PageId::new(self.u64_at(16))
    }

    /// End of the last record that was applied. It rises with every change,
    /// so it is the page's version: the same value means the same contents.
    #[must_use]
    pub const fn page_lsn(&self) -> Lsn {
        Lsn::new(self.u64_at(8))
    }

    /// The page's type; `None` in an empty page.
    #[must_use]
    pub const fn page_type(&self) -> Option<PageType> {
        PageType::from_u8(self.0[4])
    }

    /// The type's flags.
    #[must_use]
    pub const fn flags(&self) -> u8 {
        self.0[5]
    }

    /// The owner's raw value ([`Owner::raw`]).
    #[must_use]
    pub const fn owner(&self) -> u32 {
        self.u32_at(24)
    }

    /// The type's count.
    #[must_use]
    pub const fn count(&self) -> u16 {
        self.u16_at(28)
    }

    /// The type's free space field.
    #[must_use]
    pub const fn free(&self) -> u16 {
        self.u16_at(30)
    }
}

/// A page that can be changed. In the pool only the function that applies
/// records gets one ([`crate::change::Apply`]).
pub struct PageMut<'a>(&'a mut [u8]);

impl<'a> PageMut<'a> {
    pub(crate) fn new(bytes: &'a mut [u8]) -> Self {
        debug_assert_eq!(bytes.len(), PAGE_SIZE);
        Self(bytes)
    }

    /// An empty page outside of the pool, for tests and tools.
    ///
    /// # Returns
    /// `None` if `bytes` has not the size of a page.
    #[must_use]
    pub fn empty(bytes: &'a mut [u8], id: PageId) -> Option<Self> {
        (bytes.len() == PAGE_SIZE).then(|| {
            let mut page = Self::new(bytes);
            page.clear(id);
            page
        })
    }

    /// A copy of a page outside of the pool, to try records on.
    ///
    /// # Returns
    /// `None` if `bytes` has not the size of a page.
    #[must_use]
    pub fn copy(page: Page<'_>, bytes: &'a mut [u8]) -> Option<Self> {
        (bytes.len() == PAGE_SIZE).then(|| {
            bytes.copy_from_slice(page.0);
            Self::new(bytes)
        })
    }

    /// Makes it an empty page with this ID.
    pub(crate) fn clear(&mut self, id: PageId) {
        self.0.fill(0);
        self.0[6..8].copy_from_slice(&PAGE_FORMAT.to_le_bytes());
        self.0[16..24].copy_from_slice(&id.get().to_le_bytes());
    }

    /// Puts a full page image back.
    pub(crate) fn restore(&mut self, image: &[u8]) {
        assert_eq!(
            image.len(),
            crate::change::IMAGE,
            "an image is the header and body"
        );
        self.0[..image.len()].copy_from_slice(image);
        self.0[image.len()..].fill(0);
    }

    pub(crate) fn set_lsn(&mut self, lsn: Lsn) {
        self.0[8..16].copy_from_slice(&lsn.get().to_le_bytes());
    }

    /// Reads it.
    #[must_use]
    pub const fn as_page(&self) -> Page<'_> {
        Page(self.0)
    }

    /// The bytes `at`, which must lie in the body.
    fn body(&mut self, at: Range<usize>) -> &mut [u8] {
        assert!(
            BODY.start <= at.start && at.start <= at.end && at.end <= BODY.end,
            "a write to {at:?} of a page"
        );
        &mut self.0[at]
    }

    /// Writes bytes at `at`.
    pub fn put(&mut self, at: usize, bytes: &[u8]) {
        self.body(at..at + bytes.len()).copy_from_slice(bytes);
    }

    /// Writes a little-endian number at `at`.
    pub fn put_u16(&mut self, at: usize, v: u16) {
        self.put(at, &v.to_le_bytes());
    }

    /// Writes a little-endian number at `at`.
    pub fn put_u32(&mut self, at: usize, v: u32) {
        self.put(at, &v.to_le_bytes());
    }

    /// Writes a little-endian number at `at`.
    pub fn put_u64(&mut self, at: usize, v: u64) {
        self.put(at, &v.to_le_bytes());
    }

    /// Sets bytes to `v`.
    pub fn fill(&mut self, at: Range<usize>, v: u8) {
        self.body(at).fill(v);
    }

    /// Moves bytes within the body; the ranges may overlap.
    pub fn copy_within(&mut self, from: Range<usize>, to: usize) {
        self.body(to..to + from.len());
        self.body(from.clone());
        self.0.copy_within(from, to);
    }

    /// Sets the type, its format and the owner, the first thing to do with an
    /// empty page.
    pub fn set_kind(&mut self, page_type: PageType, owner: Owner) {
        self.0[4] = page_type as u8;
        self.0[6..8].copy_from_slice(&page_type.format().to_le_bytes());
        self.0[24..28].copy_from_slice(&owner.raw().to_le_bytes());
    }

    /// Sets the type's flags.
    pub const fn set_flags(&mut self, v: u8) {
        self.0[5] = v;
    }

    /// Sets the type's count.
    pub fn set_count(&mut self, v: u16) {
        self.0[28..30].copy_from_slice(&v.to_le_bytes());
    }

    /// Sets the type's free space field.
    pub fn set_free(&mut self, v: u16) {
        self.0[30..HEADER_SIZE].copy_from_slice(&v.to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::page::PageHeader;

    #[test]
    fn the_header_agrees_with_the_format() {
        let mut bytes = vec![0xAA; PAGE_SIZE];
        let mut page = PageMut::new(&mut bytes);
        page.clear(PageId::new(77));
        assert_eq!(page.as_page().page_type(), None);
        page.set_kind(PageType::HotRow, Owner::SYSTEM);
        page.set_flags(3);
        page.set_count(4);
        page.set_free(5);
        page.set_lsn(Lsn::new(6));
        let p = page.as_page();
        assert_eq!((p.flags(), p.count(), p.free(), p.owner()), (3, 4, 5, 0));
        assert_eq!((p.page_id(), p.page_lsn()), (PageId::new(77), Lsn::new(6)));
        assert_eq!(p.page_type(), Some(PageType::HotRow));
        let mut expected = PageHeader::new(PageType::HotRow, PageId::new(77), Owner::SYSTEM);
        (expected.flags, expected.count, expected.free) = (3, 4, 5);
        expected.page_lsn = Lsn::new(6);
        assert_eq!(PageHeader::read_from(&bytes), Ok(expected));
    }

    #[test]
    fn reading_and_writing_the_body() {
        let mut bytes = vec![0; PAGE_SIZE];
        let mut page = PageMut::new(&mut bytes);
        page.put_u16(32, 0x0102);
        page.put_u32(34, 0x0304_0506);
        page.put_u64(40, u64::MAX - 1);
        page.put(BODY.end - 3, b"abc");
        page.copy_within(BODY.end - 3..BODY.end, BODY.end - 4);
        page.fill(32..33, 9);
        let p = page.as_page();
        assert_eq!((p.u8_at(32), p.u16_at(32)), (9, 0x0109));
        assert_eq!((p.u32_at(34), p.u64_at(40)), (0x0304_0506, u64::MAX - 1));
        let tail = BODY.end - 4..BODY.end;
        assert_eq!(p.compare(tail.clone(), b"abcc"), Ordering::Equal);
        assert_eq!(p.compare(tail.clone(), b"abd"), Ordering::Less);
        let mut out = vec![1];
        p.copy_to(tail, &mut out);
        assert_eq!(out, b"\x01abcc");
    }

    #[test]
    fn nothing_outside_the_body_can_be_written() {
        for (at, len) in [(31, 1), (0, 4), (BODY.end - 1, 2), (PAGE_SIZE - 1, 1)] {
            let write = std::panic::catch_unwind(|| {
                PageMut::new(&mut vec![0; PAGE_SIZE]).put(at, &vec![1; len]);
            });
            assert!(write.is_err(), "{at} {len}");
        }
        let copy = std::panic::catch_unwind(|| {
            PageMut::new(&mut vec![0; PAGE_SIZE]).copy_within(40..50, BODY.end - 5);
        });
        assert!(copy.is_err());
    }
}
