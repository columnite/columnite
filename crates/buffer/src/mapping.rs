// SPDX-License-Identifier: AGPL-3.0-only

//! The mapping from page IDs to slots: its pages and records
//! (`docs/format/mapping.md`, P1-A20).
//!
//! A tree of three fixed levels holds the slot of every page. The space page
//! holds the first unused ID and slot. Both are ordinary pages of the pool;
//! [`crate::pool::Permit::page`] and [`crate::pool::Permit::allocate`] use
//! them.

use columnite_base::id::{PageId, Slot};

use crate::access::{Page, PageMut};
use crate::change::Change;
use crate::page::{Owner, PAGE_SIZE, PageCodec, PageHeader, PageType};

/// The resource manager of the mapping's records.
pub const RM_MAPPING: u8 = 1;
/// Record: new counters of the space page.
pub(crate) const COUNTERS: u8 = 1;
/// Record: a new mapping page.
pub(crate) const INIT: u8 = 2;
/// Record: consecutive entries get consecutive slots.
pub(crate) const SET: u8 = 3;

/// Entries of a mapping page.
pub const FANOUT: u64 = 1018;
/// The first page ID that cannot be mapped.
pub const END: u64 = FANOUT * FANOUT * FANOUT;
/// The first slot that does not exist.
pub const END_SLOT: u64 = 1 << 32;
/// Level of the root. Leaves have level 1.
pub const ROOT_LEVEL: u8 = 3;

/// The space page.
pub const SPACE: PageId = PageId::new(MAPPING_BIT);

/// Slots that creation writes: file header, space page and root.
const FIRST_SLOT: u64 = 3;
const MAPPING_BIT: u64 = 1 << 63;
const LEVEL_SHIFT: u32 = 56;
const ENTRIES: usize = 32;
const ENTRY: usize = 16;
const ALLOCATED: u16 = 1;

/// Where the space page is.
#[must_use]
pub const fn space_slot() -> Slot {
    Slot::MIN
}

/// Where the root is.
#[must_use]
pub fn root_slot() -> Slot {
    Slot::new(2).unwrap_or(Slot::MIN)
}

/// The ID of a mapping page.
///
/// # Arguments
/// * `level` - 1 to [`ROOT_LEVEL`].
/// * `number` - its number on this level: the first ID that it covers,
///   divided by [`FANOUT`] to the power of `level`.
#[must_use]
pub const fn node(level: u8, number: u64) -> PageId {
    PageId::new(MAPPING_BIT | (level as u64) << LEVEL_SHIFT | number)
}

/// The level and number of a mapping page; `None` if it is none.
#[must_use]
pub const fn parse_node(id: PageId) -> Option<(u8, u64)> {
    let number = id.get() & ((1 << LEVEL_SHIFT) - 1);
    let (level, count) = match id.get() >> LEVEL_SHIFT {
        0x81 => (1, FANOUT * FANOUT),
        0x82 => (2, FANOUT),
        0x83 => (3, 1),
        _ => return None,
    };
    if number < count {
        Some((level, number))
    } else {
        None
    }
}

/// The contents of the space page: the first unused page ID and slot.
///
/// # Returns
/// `None` if it is not an intact space page.
#[must_use]
pub fn counters(page: Page<'_>) -> Option<(u64, u64)> {
    let (id, slot) = (page.u64_at(32), page.u64_at(40));
    let valid = page.page_type() == Some(PageType::Space)
        && (1..=END).contains(&id)
        && (FIRST_SLOT..=END_SLOT).contains(&slot);
    valid.then_some((id, slot))
}

/// An entry of a mapping page.
///
/// # Arguments
/// * `index` - below [`FANOUT`].
///
/// # Returns
/// The slot, or `None` if nothing is mapped there.
///
/// # Errors
/// `Err(())` if this is not an intact entry of a mapping page.
#[expect(clippy::result_unit_err, reason = "the caller knows the page")]
pub fn entry(page: Page<'_>, index: u64) -> Result<Option<Slot>, ()> {
    if page.page_type() != Some(PageType::Mapping) || index >= FANOUT {
        return Err(());
    }
    let at = offset(index);
    let (slot, reserved) = (u64::from(page.u32_at(at)), page.u16_at(at + 4));
    match (page.u16_at(at + 6), reserved, page.u64_at(at + 8)) {
        (0, 0, 0) if slot == 0 => Ok(None),
        (ALLOCATED, 0, 0) if slot >= FIRST_SLOT => Ok(Slot::new(slot)),
        _ => Err(()),
    }
}

fn offset(index: u64) -> usize {
    ENTRIES + ENTRY * usize::try_from(index).unwrap_or(usize::MAX / ENTRY / 2)
}

/// The slots after the file header in a new database, sealed: the space page
/// and an empty root. No record made them, so their `page_lsn` is 0, and
/// their first change carries an image.
///
/// # Arguments
/// * `first` - the first page ID to be given out; 1 but for tests.
#[must_use]
pub fn initial(codec: &PageCodec, first: u64) -> Vec<u8> {
    let mut pages = vec![0; 2 * PAGE_SIZE];
    let (space, root) = pages.split_at_mut(PAGE_SIZE);
    PageHeader::new(PageType::Space, SPACE, Owner::SYSTEM).write_to(space);
    space[32..40].copy_from_slice(&first.to_le_bytes());
    space[40..48].copy_from_slice(&FIRST_SLOT.to_le_bytes());
    codec.seal(space_slot(), space);
    PageHeader::new(PageType::Mapping, node(ROOT_LEVEL, 0), Owner::SYSTEM).write_to(root);
    codec.seal(root_slot(), root);
    pages
}

/// Body of a [`COUNTERS`] record.
pub(crate) fn counters_body(id: u64, slot: u64) -> [u8; 16] {
    let mut body = [0; 16];
    body[..8].copy_from_slice(&id.to_le_bytes());
    body[8..].copy_from_slice(&slot.to_le_bytes());
    body
}

/// Body of a [`SET`] record: `count` entries from `index` on get the slots
/// from `slot` on.
pub(crate) fn set_body(index: u64, count: u64, slot: u64) -> [u8; 8] {
    (index | count << 16 | slot << 32).to_le_bytes()
}

/// Applies the mapping's records ([`crate::change::Apply`]).
pub(crate) fn apply(change: Change<'_>, page: &mut PageMut<'_>) -> bool {
    let number = |at: usize| {
        let bytes = &change.body[at..at + 8];
        bytes.iter().rev().fold(0, |n, &b| n << 8 | u64::from(b))
    };
    match (change.kind, change.body.len()) {
        (COUNTERS, 16) => {
            let Some((id, slot)) = counters(page.as_page()) else {
                return false;
            };
            page.put_u64(32, number(0));
            page.put_u64(40, number(8));
            number(0) >= id && number(8) >= slot && counters(page.as_page()).is_some()
        }
        (INIT, 0) => {
            let empty = page.as_page().page_type().is_none();
            page.set_kind(PageType::Mapping, Owner::SYSTEM);
            empty && parse_node(page.as_page().page_id()).is_some()
        }
        (SET, 8) => {
            let body = number(0);
            let (index, count, slot) = (body & 0xFFFF, body >> 16 & 0xFFFF, body >> 32);
            if count == 0 || slot < FIRST_SLOT || slot + count > END_SLOT {
                return false;
            }
            for i in 0..count {
                if entry(page.as_page(), index + i) != Ok(None) {
                    return false;
                }
                let value = (slot + i) | u64::from(ALLOCATED) << 48;
                page.put_u64(offset(index + i), value);
            }
            true
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(kind: u8, body: &[u8], page: &mut [u8]) -> bool {
        let rm = RM_MAPPING;
        apply(Change { rm, kind, body }, &mut PageMut::new(page))
    }

    #[test]
    fn ids_of_mapping_pages() {
        for (level, number) in [(1, 0), (1, FANOUT * FANOUT - 1), (2, FANOUT - 1), (3, 0)] {
            assert_eq!(parse_node(node(level, number)), Some((level, number)));
        }
        for id in [
            PageId::new(1),
            SPACE,
            node(1, FANOUT * FANOUT),
            node(2, FANOUT),
            node(3, 1),
            node(4, 0),
        ] {
            assert_eq!(parse_node(id), None);
        }
        // The entries fill the body of a page.
        assert_eq!(offset(FANOUT), crate::page::BODY.end);
    }

    #[test]
    fn a_new_space() {
        let codec = PageCodec::new([1; 16]);
        let mut pages = initial(&codec, 1);
        let (space, root) = pages.split_at_mut(PAGE_SIZE);
        codec.verify(space_slot(), space, SPACE).unwrap();
        codec.verify(root_slot(), root, node(3, 0)).unwrap();
        assert_eq!(counters(Page::new(space)), Some((1, 3)));
        assert_eq!(counters(Page::new(root)), None);
        assert_eq!(entry(Page::new(root), FANOUT - 1), Ok(None));
        assert_eq!(entry(Page::new(root), FANOUT), Err(()));
        assert_eq!(entry(Page::new(space), 0), Err(()));

        assert!(change(COUNTERS, &counters_body(END, END_SLOT), space));
        assert_eq!(counters(Page::new(space)), Some((END, END_SLOT)));
        for body in [counters_body(5, END_SLOT), counters_body(END + 1, END_SLOT)] {
            assert!(!change(COUNTERS, &body, &mut space.to_vec()));
        }
        assert!(!change(COUNTERS, &counters_body(9, 9), root));
        assert!(!change(INIT, &[], root), "it exists");
        assert!(!change(9, &[], root));

        assert!(change(SET, &set_body(1016, 2, END_SLOT - 2), root));
        assert_eq!(entry(Page::new(root), 1015), Ok(None));
        assert_eq!(entry(Page::new(root), 1017), Ok(Some(Slot::MAX)));
        // The bytes of the specification.
        assert_eq!(
            root[32 + 16 * 1016..][..8],
            [254, 255, 255, 255, 0, 0, 1, 0]
        );
        for (index, count, slot) in [
            (1017, 1, 9),
            (0, 0, 9),
            (0, 1, 2),
            (1018, 1, 9),
            (0, 2, END_SLOT - 1),
        ] {
            let body = set_body(index, count, slot);
            assert!(
                !change(SET, &body, &mut root.to_vec()),
                "{index} {count} {slot}"
            );
        }
        for at in [4, 6, 8] {
            let mut bad = root.to_vec();
            bad[32 + at] = 2;
            assert_eq!(entry(Page::new(&bad), 0), Err(()));
        }
    }
}
