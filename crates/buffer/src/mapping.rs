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
    // The rest of the page is zero (mapping.md, review 7A).
    let valid = page.page_type() == Some(PageType::Space)
        && page.page_id() == SPACE
        && plain(page)
        && (1..=END).contains(&id)
        && (FIRST_SLOT..=END_SLOT).contains(&slot)
        && page.bytes()[48..crate::page::BODY.end]
            .iter()
            .all(|&b| b == 0);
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
    // The ID is checked too: the checksum does not cover a page changed in
    // memory (review 7B).
    if page.page_type() != Some(PageType::Mapping)
        || parse_node(page.page_id()).is_none()
        || !plain(page)
        || index >= FANOUT
    {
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

/// Whether the header has owner, flags, count and free 0 (mapping.md, review
/// 11A).
const fn plain(page: Page<'_>) -> bool {
    page.owner() == 0 && page.flags() == 0 && page.count() == 0 && page.free() == 0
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
///
/// Refuses, before it changes anything, every record that an allocation
/// cannot produce (review 7A): counters that do not advance, or do not
/// advance the slots at least as far as the IDs, or of another page; an
/// `init` of the root or of a page that is not empty; entries of a page that
/// is not a mapping page, past its end, or for page ID 0.
pub(crate) fn apply(change: Change<'_>, page: &mut PageMut<'_>) -> bool {
    let number = |at: usize| {
        let bytes = &change.body[at..at + 8];
        bytes.iter().rev().fold(0, |n, &b| n << 8 | u64::from(b))
    };
    let id = page.as_page().page_id();
    match (change.kind, change.body.len()) {
        (COUNTERS, 16) => {
            let Some((old_id, old_slot)) = counters(page.as_page()) else {
                return false;
            };
            let (new_id, new_slot) = (number(0), number(8));
            let valid = id == SPACE
                && new_id > old_id
                && new_id <= END
                && new_slot <= END_SLOT
                && new_slot.checked_sub(old_slot) >= Some(new_id - old_id);
            if valid {
                page.put_u64(32, new_id);
                page.put_u64(40, new_slot);
            }
            valid
        }
        (INIT, 0) => {
            let bytes = page.as_page().bytes();
            let empty = page.as_page().page_type().is_none() && bytes[32..].iter().all(|&b| b == 0);
            let valid = empty && matches!(parse_node(id), Some((1 | 2, _)));
            if valid {
                page.set_kind(PageType::Mapping, Owner::SYSTEM);
            }
            valid
        }
        (SET, 8) => {
            let body = number(0);
            let (index, count, slot) = (body & 0xFFFF, body >> 16 & 0xFFFF, body >> 32);
            let valid = parse_node(id).is_some()
                && count > 0
                && index + count <= FANOUT
                && slot >= FIRST_SLOT
                && slot + count <= END_SLOT
                && !(id == node(1, 0) && index == 0)
                && (index..index + count).all(|i| entry(page.as_page(), i) == Ok(None));
            if valid {
                for i in 0..count {
                    let value = (slot + i) | u64::from(ALLOCATED) << 48;
                    page.put_u64(offset(index + i), value);
                }
            }
            valid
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

    #[test]
    fn headers_have_nothing_in_owner_flags_count_and_free() {
        let codec = PageCodec::new([1; 16]);
        let pages = initial(&codec, 1);
        let (space, root) = pages.split_at(PAGE_SIZE);
        // Flags, owner, count, free.
        for at in [5, 24, 28, 30] {
            let (mut space, mut root) = (space.to_vec(), root.to_vec());
            space[at] = 1;
            root[at] = 1;
            assert_eq!(counters(Page::new(&space)), None, "{at}");
            assert_eq!(entry(Page::new(&root), 0), Err(()), "{at}");
        }
    }

    #[test]
    fn apply_refuses_records_allocate_cannot_produce() {
        let codec = PageCodec::new([7; 16]);
        let init_pages = initial(&codec, 1);
        let (base_space, base_root) = init_pages.split_at(PAGE_SIZE);
        let mut base_leaf = vec![0; PAGE_SIZE];
        PageMut::new(&mut base_leaf).clear(node(1, 0));

        // Exhaustively sweep all kinds 0..=255 and body lengths 0..=24 for
        // wrong-length or unknown-kind acceptance.
        for kind in 0..=u8::MAX {
            for len in 0..=24 {
                if matches!((kind, len), (COUNTERS, 16) | (INIT, 0) | (SET, 8)) {
                    continue;
                }
                let body = vec![0; len];
                assert!(!change(kind, &body, &mut base_space.to_vec()));
                assert!(!change(kind, &body, &mut base_root.to_vec()));
                assert!(!change(kind, &body, &mut base_leaf.clone()));
            }
        }

        let mut accepted = Vec::new();

        // 1. INIT on a page that is not empty (non-zero body bytes with byte 4 == 0).
        let mut non_empty = base_leaf.clone();
        non_empty[32..40].copy_from_slice(&(0x63_u64 | u64::from(ALLOCATED) << 48).to_le_bytes());
        if change(INIT, &[], &mut non_empty) {
            accepted.push("INIT on non-empty page carrying pre-populated entry");
        }

        // 2. INIT on the root mapping page node(3, 0), which creation writes and allocate never INITs.
        let mut empty_root = vec![0; PAGE_SIZE];
        PageMut::new(&mut empty_root).clear(node(ROOT_LEVEL, 0));
        if change(INIT, &[], &mut empty_root) {
            accepted.push("INIT on root mapping page node(3, 0)");
        }

        // 3. SET mapping PageId(0) (entry 0 of leaf node(1, 0)), which is never allocated.
        let mut leaf0 = base_leaf.clone();
        assert!(change(INIT, &[], &mut leaf0));
        if change(SET, &set_body(0, 1, FIRST_SLOT), &mut leaf0) {
            accepted.push("SET mapping PageId(0) at node(1, 0) index 0");
        }

        // 4. COUNTERS advancing next_id without advancing next_slot (or leaving both unchanged).
        if change(
            COUNTERS,
            &counters_body(5, FIRST_SLOT),
            &mut base_space.to_vec(),
        ) {
            accepted
                .push("COUNTERS advancing next_id (1 -> 5) without advancing next_slot (3 -> 3)");
        }

        // 5. COUNTERS on a page with PageType::Space whose page_id != SPACE.
        let mut impostor_space = base_space.to_vec();
        impostor_space[16..24].copy_from_slice(&PageId::new(42).get().to_le_bytes());
        if change(COUNTERS, &counters_body(2, 4), &mut impostor_space) {
            accepted.push("COUNTERS on non-SPACE page_id");
        }

        assert!(
            accepted.is_empty(),
            "mapping::apply accepted records allocate cannot produce: {accepted:?}"
        );
    }

    #[test]
    fn apply_body_lengths_and_strict_entry_fields() {
        // Exact example body from `docs/format/mapping.md`.
        assert_eq!(
            set_body(1016, 2, END_SLOT - 2),
            [0xf8, 0x03, 0x02, 0x00, 0xfe, 0xff, 0xff, 0xff]
        );

        let codec = PageCodec::new([2; 16]);
        let pages = initial(&codec, 1);
        let (space, root) = pages.split_at(PAGE_SIZE);
        let mut empty_leaf = vec![0; PAGE_SIZE];
        let _ = PageMut::empty(&mut empty_leaf, node(1, 0)).unwrap();

        // Every body length 0..=24 (including 8-byte WAL padding multiples) is
        // refused unless it matches one of the three record forms.
        for kind in [0, COUNTERS, INIT, SET, 4, 5, u8::MAX] {
            for len in 0..=24 {
                let zeros = vec![0u8; len];
                assert!(
                    !change(kind, &zeros, &mut space.to_vec()),
                    "space accepted kind {kind} len {len}"
                );
                assert!(
                    !change(kind, &zeros, &mut root.to_vec()),
                    "root accepted kind {kind} len {len}"
                );
                let ok_empty = kind == INIT && len == 0;
                assert_eq!(
                    change(kind, &zeros, &mut empty_leaf.clone()),
                    ok_empty,
                    "empty leaf kind {kind} len {len}"
                );
            }
        }
        for len in (0..=24).filter(|&n| n != 16) {
            let mut body = counters_body(2, 4).to_vec();
            body.resize(len, 0);
            assert!(!change(COUNTERS, &body, &mut space.to_vec()), "len {len}");
        }
        for len in (0..=24).filter(|&n| n != 8) {
            let mut body = set_body(1, 1, 3).to_vec();
            body.resize(len, 0);
            assert!(!change(SET, &body, &mut root.to_vec()), "len {len}");
        }

        // Strict `counters` ranges.
        for bad_id in [0, END + 1, u64::MAX] {
            let mut bad = space.to_vec();
            bad[32..40].copy_from_slice(&bad_id.to_le_bytes());
            assert_eq!(counters(Page::new(&bad)), None, "id {bad_id}");
        }
        for bad_slot in [0, 1, 2, END_SLOT + 1, u64::MAX] {
            let mut bad = space.to_vec();
            bad[40..48].copy_from_slice(&bad_slot.to_le_bytes());
            assert_eq!(counters(Page::new(&bad)), None, "slot {bad_slot}");
        }

        // Strict `entry` bits: 16 reserved bits, 15 non-allocated flag bits
        // (including bit 15), 8 expected-LSN bytes, and slots 0..=2.
        let mut mapped = root.to_vec();
        assert!(change(SET, &set_body(1, 1, 3), &mut mapped));
        for base in [root, &mapped[..]] {
            let at = 32 + 16;
            for bit in 0..16 {
                let mut bad = base.to_vec();
                let prev = u16::from_le_bytes([bad[at + 4], bad[at + 5]]);
                bad[at + 4..at + 6].copy_from_slice(&(prev | 1 << bit).to_le_bytes());
                assert_eq!(entry(Page::new(&bad), 1), Err(()), "reserved bit {bit}");
            }
            for bit in 1..16 {
                let mut bad = base.to_vec();
                let prev = u16::from_le_bytes([bad[at + 6], bad[at + 7]]);
                bad[at + 6..at + 8].copy_from_slice(&(prev | 1 << bit).to_le_bytes());
                assert_eq!(entry(Page::new(&bad), 1), Err(()), "flag bit {bit}");
            }
            for byte in 0..8 {
                let mut bad = base.to_vec();
                bad[at + 8 + byte] = 1;
                assert_eq!(entry(Page::new(&bad), 1), Err(()), "lsn byte {byte}");
            }
        }
        for (slot, flags) in [
            (0u32, ALLOCATED),
            (1, 0),
            (1, ALLOCATED),
            (2, 0),
            (2, ALLOCATED),
            (3, 0),
        ] {
            let mut bad = root.to_vec();
            bad[32..36].copy_from_slice(&slot.to_le_bytes());
            bad[38..40].copy_from_slice(&flags.to_le_bytes());
            assert_eq!(
                entry(Page::new(&bad), 0),
                Err(()),
                "slot {slot} flags {flags}"
            );
        }
    }

    #[test]
    fn apply_refuses_records_that_allocate_cannot_produce() {
        let codec = PageCodec::new([4; 16]);
        let pages = initial(&codec, 1);
        let (space, root) = pages.split_at(PAGE_SIZE);
        let mut accepted = Vec::new();

        // 1. `allocate` never emits `INIT` for the level-3 root in slot 2.
        let mut empty_root = vec![0; PAGE_SIZE];
        let _ = PageMut::empty(&mut empty_root, node(ROOT_LEVEL, 0)).unwrap();
        if change(INIT, &[], &mut empty_root) {
            accepted.push("INIT on level-3 root");
        }

        // 2. `INIT` requires an empty page (all zero except format and page ID),
        // not merely byte 4 == 0 with pre-populated entries in the body.
        let mut forged_empty = vec![0; PAGE_SIZE];
        let _ = PageMut::empty(&mut forged_empty, node(1, 0)).unwrap();
        forged_empty[32..40].copy_from_slice(&(0x03u64 | u64::from(ALLOCATED) << 48).to_le_bytes());
        if change(INIT, &[], &mut forged_empty) {
            accepted.push("INIT on non-empty body");
        }

        // 3. Page ID 0 (entry 0 of leaf 0) is never allocated (`mapping.md`).
        let mut leaf_zero = vec![0; PAGE_SIZE];
        let _ = PageMut::empty(&mut leaf_zero, node(1, 0)).unwrap();
        assert!(change(INIT, &[], &mut leaf_zero));
        if change(SET, &set_body(0, 1, FIRST_SLOT), &mut leaf_zero) {
            accepted.push("SET of page ID 0 in leaf 0");
        }

        // 4. `SET` on a page whose ID is not a mapping node ID must be refused.
        let mut non_mapping = vec![0; PAGE_SIZE];
        PageHeader::new(PageType::Mapping, PageId::new(7), Owner::SYSTEM)
            .write_to(&mut non_mapping);
        if change(SET, &set_body(1, 1, FIRST_SLOT), &mut non_mapping) {
            accepted.push("SET on non-mapping page ID");
        }

        // 5. `allocate` always consumes at least 1 page and at least as many slots as IDs.
        if change(
            COUNTERS,
            &counters_body(10, FIRST_SLOT),
            &mut space.to_vec(),
        ) {
            accepted.push("COUNTERS with next_id > next_slot");
        }
        if change(COUNTERS, &counters_body(1, FIRST_SLOT), &mut space.to_vec()) {
            accepted.push("COUNTERS with zero-page advance");
        }

        // 6. A rejected `apply` must not partially mutate the page in place.
        let mut untouched = root.to_vec();
        assert!(!change(SET, &set_body(1017, 2, FIRST_SLOT), &mut untouched));
        if untouched != root {
            accepted.push("failed SET mutated entry 1017");
        }

        assert!(
            accepted.is_empty(),
            "unproducible records/effects: {accepted:?}"
        );
    }

    #[test]
    fn counters_and_entry_enforce_mapping_md_strictly() {
        let codec = PageCodec::new([5; 16]);
        let pages = initial(&codec, 1);
        let (space, root) = pages.split_at(PAGE_SIZE);
        let mut accepted = Vec::new();

        // `docs/format/mapping.md`: space page bytes 48..16320 (16,272 bytes) are zero.
        for at in [48, 4096, crate::page::BODY.end - 1] {
            let mut bad = space.to_vec();
            bad[at] = 1;
            if counters(Page::new(&bad)).is_some() {
                accepted.push(format!("space non-zero padding at {at}"));
            }
        }

        // `docs/format/mapping.md`: both pages have owner 0, flags, count and free 0,
        // and fixed/valid mapping page IDs.
        for (at, field) in [
            (5, "flags"),
            (16, "page_id"),
            (24, "owner"),
            (28, "count"),
            (30, "free"),
        ] {
            let mut bad_space = space.to_vec();
            bad_space[at] ^= 1;
            if counters(Page::new(&bad_space)).is_some() {
                accepted.push(format!("space bad {field}"));
            }
            let mut bad_root = root.to_vec();
            bad_root[at] ^= 1;
            if entry(Page::new(&bad_root), 0).is_ok() {
                accepted.push(format!("mapping bad {field}"));
            }
        }

        assert!(accepted.is_empty(), "accepted corrupt bytes: {accepted:?}");
    }

    /// The space page must carry its own ID, and a mapping page the ID of a
    /// mapping page (review 7B).
    #[test]
    fn pages_of_the_mapping_carry_their_ids() {
        let codec = PageCodec::new([6; 16]);
        let pages = initial(&codec, 1);
        let (space, root) = pages.split_at(PAGE_SIZE);
        assert!(counters(Page::new(space)).is_some());
        assert_eq!(entry(Page::new(root), 0), Ok(None));
        for id in [PageId::new(1), node(1, 0)] {
            let mut bad = space.to_vec();
            bad[16..24].copy_from_slice(&id.get().to_le_bytes());
            assert_eq!(counters(Page::new(&bad)), None, "{id:?}");
        }
        for id in [PageId::new(1), SPACE, node(3, 1)] {
            let mut bad = root.to_vec();
            bad[16..24].copy_from_slice(&id.get().to_le_bytes());
            assert_eq!(entry(Page::new(&bad), 0), Err(()), "{id:?}");
        }
        // Any level will do: the caller knows which page it asked for.
        let mut leaf = root.to_vec();
        leaf[16..24].copy_from_slice(&node(1, 7).get().to_le_bytes());
        assert_eq!(entry(Page::new(&leaf), 0), Ok(None));
    }
}
