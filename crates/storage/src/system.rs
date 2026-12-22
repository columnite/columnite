// SPDX-License-Identifier: AGPL-3.0-only

//! The system root, page 1: where the trees of the tables are (P1-A22, P2-A6,
//! `docs/format/system.md`).
//!
//! It knows no names and no columns. Those are in the catalog, whose own
//! tables are found here.

use columnite_base::id::{IndexId, PageId, TableId};
use columnite_buffer::access::{Page, PageMut};
use columnite_buffer::change::Change;
use columnite_buffer::mapping;
use columnite_buffer::page::{BODY, Owner, PageType};

/// The page.
pub const SYSTEM_ROOT: PageId = PageId::new(1);
/// The resource manager of its records.
pub const RM_SYSTEM: u8 = 4;
/// The most indexes of a table.
pub const MAX_INDEXES: usize = 16;

/// Record: an empty system root.
pub(crate) const INIT: u8 = 1;
/// Record: one more table.
pub(crate) const ADD: u8 = 2;
/// Record: a table is dropped. Reverses [`ADD`].
pub(crate) const DROP: u8 = 3;
/// Record: it is not dropped any more. Reverses [`DROP`].
pub(crate) const RESTORE: u8 = 4;

/// Beside the number of indexes of a table: it is dropped.
const DROPPED: u32 = 1 << 31;

const NEXT_TABLE: usize = 32;
const NEXT_INDEX: usize = 36;
/// Zero up to [`TABLES`].
const RESERVED: usize = 40;
const TABLES: usize = 64;

/// Where the trees of a table are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Roots {
    /// The table.
    pub table: TableId,
    /// Root of its row ID tree.
    pub rows: PageId,
    /// Its indexes and their roots.
    pub indexes: Vec<(IndexId, PageId)>,
    /// It was dropped, or its creation was undone. After an opening nobody
    /// can see it any more; only its pages are still there.
    pub dropped: bool,
}

impl Roots {
    const fn len(indexes: usize) -> usize {
        16 + 16 * indexes
    }

    /// As it is in the page, and the body of an [`ADD`] record.
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut out = self.table.get().to_le_bytes().to_vec();
        let count = u32::try_from(self.indexes.len()).unwrap_or(u32::MAX);
        let dropped = if self.dropped { DROPPED } else { 0 };
        out.extend((count | dropped).to_le_bytes());
        out.extend(self.rows.get().to_le_bytes());
        for (id, root) in &self.indexes {
            out.extend(u64::from(id.get()).to_le_bytes());
            out.extend(root.get().to_le_bytes());
        }
        out
    }

    /// The roots of the table's trees.
    fn roots(&self) -> impl Iterator<Item = PageId> {
        Self::roots_of(self.rows, &self.indexes)
    }

    fn roots_of(rows: PageId, indexes: &[(IndexId, PageId)]) -> impl Iterator<Item = PageId> {
        std::iter::once(rows).chain(indexes.iter().map(|&(_, root)| root))
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let number = |at: usize, len: usize| {
            let bytes = bytes.get(at..at + len)?;
            Some(bytes.iter().rev().fold(0, |n, &b| n << 8 | u64::from(b)))
        };
        let table = TableId::new(u32::try_from(number(0, 4)?).ok()?);
        let count = u32::try_from(number(4, 4)?).ok()?;
        let dropped = count & DROPPED != 0;
        let count = usize::try_from(count & !DROPPED).ok()?;
        if count > MAX_INDEXES || bytes.len() != Self::len(count) {
            return None;
        }
        let indexes = (1..=count).map(|n| {
            let id = u32::try_from(number(16 * n, 8)?).ok()?;
            Some((IndexId::new(id), PageId::new(number(16 * n + 8, 8)?)))
        });
        let indexes: Vec<_> = indexes.collect::<Option<_>>()?;
        let rows = PageId::new(number(8, 8)?);
        // Every root is a page after the system root that can be mapped.
        let pages = SYSTEM_ROOT.get() + 1..mapping::END;
        if !Self::roots_of(rows, &indexes).all(|root| pages.contains(&root.get())) {
            return None;
        }
        Some(Self {
            table,
            rows,
            indexes,
            dropped,
        })
    }
}

/// The body of a [`DROP`] or [`RESTORE`] record. Its length is that of a
/// record, so redo gives it back as it is.
pub(crate) fn encode_id(table: TableId) -> Vec<u8> {
    u64::from(table.get()).to_le_bytes().to_vec()
}

fn decode_id(body: &[u8]) -> Option<TableId> {
    let id = u64::from_le_bytes(body.try_into().ok()?);
    Some(TableId::new(u32::try_from(id).ok()?))
}

/// What reverses a change, from its record alone
/// (`columnite_buffer::change::Undo`).
///
/// # Returns
/// The kind and the body of the reversing record. `None` if this is no change
/// of a transaction, or a damaged one.
#[must_use]
pub fn compensation(change: Change<'_>) -> Option<(u8, Vec<u8>)> {
    match (change.rm, change.kind) {
        (RM_SYSTEM, ADD) => Some((DROP, encode_id(Roots::decode(change.body)?.table))),
        (RM_SYSTEM, DROP) => Some((RESTORE, encode_id(decode_id(change.body)?))),
        _ => None,
    }
}

/// What the page says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct System {
    /// The tables, in the order of their IDs, with those that are dropped.
    pub tables: Vec<Roots>,
    /// ID of the next table, above all that there are.
    pub next_table: u32,
    /// ID of the next index, above all that there are.
    pub next_index: u32,
}

impl System {
    /// Reads the page.
    ///
    /// # Returns
    /// `None` if it is damaged.
    #[must_use]
    pub fn read(page: Page<'_>) -> Option<Self> {
        let end = usize::from(page.free());
        let header = page.page_type() == Some(PageType::SystemRoot)
            && page.page_id() == SYSTEM_ROOT
            && page.owner() == Owner::SYSTEM.raw()
            && page.flags() == 0;
        if !header || !(TABLES..=BODY.end).contains(&end) {
            return None;
        }
        let mut unused = Vec::new();
        page.copy_to(RESERVED..TABLES, &mut unused);
        page.copy_to(end..BODY.end, &mut unused);
        if unused.iter().any(|&b| b != 0) {
            return None;
        }
        let mut this = Self {
            tables: Vec::new(),
            next_table: 1,
            next_index: 1,
        };
        let mut at = TABLES;
        for _ in 0..page.count() {
            if at + 8 > end {
                return None;
            }
            let count = usize::try_from(page.u32_at(at + 4) & !DROPPED).ok()?;
            let next = at + Roots::len(count.min(MAX_INDEXES));
            if next > end {
                return None;
            }
            let mut bytes = Vec::new();
            page.copy_to(at..next, &mut bytes);
            this.add(Roots::decode(&bytes)?)?;
            at = next;
        }
        let (table, index) = (page.u32_at(NEXT_TABLE), page.u32_at(NEXT_INDEX));
        if at != end || table < this.next_table || index < this.next_index {
            return None;
        }
        (this.next_table, this.next_index) = (table, index);
        Some(this)
    }

    /// Adds a table. The IDs of tables rise, those of indexes are unique,
    /// and no two trees have one root.
    ///
    /// # Complexity
    /// O(r) for r roots of all tables; reading a page is O(r²), at most
    /// about 1000² comparisons, and done only when tables are listed, added
    /// or dropped.
    fn add(&mut self, roots: Roots) -> Option<()> {
        if roots.table.get() < self.next_table {
            return None;
        }
        let new: Vec<_> = roots.roots().collect();
        let shared = |root: &PageId| {
            self.tables
                .iter()
                .flat_map(Roots::roots)
                .any(|o| o == *root)
        };
        let twice = new
            .iter()
            .enumerate()
            .any(|(n, root)| new[..n].contains(root));
        if twice || new.iter().any(shared) {
            return None;
        }
        Owner::table(roots.table)?;
        self.next_table = roots.table.get() + 1;
        for (n, (id, _)) in roots.indexes.iter().enumerate() {
            let others = self.tables.iter().flat_map(|table| &table.indexes);
            let mut others = others.chain(&roots.indexes[..n]);
            if others.any(|(other, _)| other == id) {
                return None;
            }
            Owner::index(*id)?;
            self.next_index = self.next_index.max(id.get() + 1);
        }
        self.tables.push(roots);
        Some(())
    }
}

/// `true` if the page has room for a table with so many indexes.
pub(crate) fn has_room(page: Page<'_>, indexes: usize) -> bool {
    usize::from(page.free()) + Roots::len(indexes) <= BODY.end
}

/// Applies a record of this resource manager (`columnite_buffer::change::Apply`).
///
/// # Returns
/// `false` if it does not fit to the page.
#[must_use]
pub fn apply(change: Change<'_>, page: &mut PageMut<'_>) -> bool {
    match (change.rm, change.kind) {
        (RM_SYSTEM, INIT) => {
            // Only on the new page 1, which nothing is changed on otherwise.
            // Its bytes may come from a damaged image: none of them stays.
            let new = page.as_page().page_type().is_none();
            if !change.body.is_empty() || !new || page.as_page().page_id() != SYSTEM_ROOT {
                return false;
            }
            page.set_kind(PageType::SystemRoot, Owner::SYSTEM);
            page.set_flags(0);
            page.set_count(0);
            page.fill(BODY, 0);
            page.put_u32(NEXT_TABLE, 1);
            page.put_u32(NEXT_INDEX, 1);
            page.set_free(64);
            true
        }
        (RM_SYSTEM, ADD) => add(change.body, page).is_some(),
        (RM_SYSTEM, DROP) => mark(change.body, true, page).is_some(),
        (RM_SYSTEM, RESTORE) => mark(change.body, false, page).is_some(),
        _ => false,
    }
}

fn add(body: &[u8], page: &mut PageMut<'_>) -> Option<()> {
    let mut system = System::read(page.as_page())?;
    let roots = Roots::decode(body)?;
    // It gets the next IDs, all of them.
    let next = (system.next_index..).zip(&roots.indexes);
    let given = roots.table.get() == system.next_table
        && next.into_iter().all(|(next, (id, _))| id.get() == next);
    if !given || roots.dropped || !has_room(page.as_page(), roots.indexes.len()) {
        return None;
    }
    system.add(roots)?;
    let (at, count) = (page.as_page().free(), page.as_page().count());
    page.put(at.into(), body);
    page.put_u32(NEXT_TABLE, system.next_table);
    page.put_u32(NEXT_INDEX, system.next_index);
    page.set_count(count + 1);
    page.set_free(at + u16::try_from(body.len()).ok()?);
    Some(())
}

/// Drops a table that is there, or restores one that is dropped.
fn mark(body: &[u8], dropped: bool, page: &mut PageMut<'_>) -> Option<()> {
    let id = decode_id(body)?;
    let system = System::read(page.as_page())?;
    let place = system.tables.iter().position(|roots| roots.table == id)?;
    let (before, roots) = (&system.tables[..place], &system.tables[place]);
    if roots.dropped == dropped {
        return None;
    }
    let lengths = before.iter().map(|roots| Roots::len(roots.indexes.len()));
    let at = TABLES + lengths.sum::<usize>() + 4;
    page.put_u32(at, page.as_page().u32_at(at) ^ DROPPED);
    Some(())
}

#[cfg(test)]
mod tests {
    use columnite_buffer::page::PAGE_SIZE;

    use super::*;

    const fn change(kind: u8, body: &[u8]) -> Change<'_> {
        Change {
            rm: RM_SYSTEM,
            kind,
            body,
        }
    }

    fn roots(table: u32, first_index: u32, indexes: u32) -> Roots {
        Roots {
            table: TableId::new(table),
            rows: PageId::new(u64::from(table) + 100_000),
            indexes: (first_index..first_index + indexes)
                .map(|n| (IndexId::new(n), PageId::new(u64::from(n) + 200)))
                .collect(),
            dropped: false,
        }
    }

    #[test]
    fn tables_are_added_until_the_page_is_full() {
        let mut bytes = vec![0; PAGE_SIZE];
        let mut page = PageMut::empty(&mut bytes, SYSTEM_ROOT).unwrap();
        assert_eq!(System::read(page.as_page()), None);
        assert!(apply(change(INIT, &[]), &mut page));
        // Only an empty page becomes a system root.
        assert!(!apply(change(INIT, &[]), &mut page));
        let mut expected = Vec::new();
        // Wrong IDs, a wrong length, too many indexes.
        for wrong in [roots(2, 1, 0), roots(1, 2, 1), roots(1, 1, 17)] {
            assert!(!apply(change(ADD, &wrong.encode()), &mut page));
        }
        assert!(!apply(
            change(ADD, &roots(1, 1, 1).encode()[1..]),
            &mut page
        ));
        assert!(!apply(change(9, &[]), &mut page));
        let mut index = 1;
        for table in 1.. {
            let next = roots(table, index, table % 17);
            let added = apply(change(ADD, &next.encode()), &mut page);
            if !added {
                assert!(!has_room(page.as_page(), next.indexes.len()));
                break;
            }
            index += table % 17;
            expected.push(next);
        }
        assert!(expected.len() > 100, "{}", expected.len());
        let system = System::read(page.as_page()).unwrap();
        assert_eq!(system.next_index, index);
        assert_eq!(system.tables, expected);
    }

    #[test]
    fn damage_is_noticed() {
        let mut bytes = vec![0; PAGE_SIZE];
        let mut page = PageMut::empty(&mut bytes, SYSTEM_ROOT).unwrap();
        assert!(apply(change(INIT, &[]), &mut page));
        assert!(apply(change(ADD, &roots(1, 1, 2).encode()), &mut page));
        assert_eq!(page.as_page().free(), 64 + 48);
        // The next IDs may be higher than needed, not lower.
        for at in [32, 36] {
            let mut bytes = bytes.clone();
            bytes[at] += 1;
            assert!(System::read(Page::from_bytes(&bytes).unwrap()).is_some());
            bytes[at] = 1;
            assert_eq!(System::read(Page::from_bytes(&bytes).unwrap()), None);
        }
        // Type, flags, owner, count, end, reserved, table ID,
        // number of indexes, index ID, a byte after the end.
        for at in [4, 5, 24, 28, 30, 31, 44, 64, 68, 71, 80, 84, 112] {
            let mut bytes = bytes.clone();
            bytes[at] ^= 0x41;
            assert_eq!(
                System::read(Page::from_bytes(&bytes).unwrap()),
                None,
                "{at}"
            );
        }
    }

    /// Dropping and restoring change one bit, in any order of the tables, and
    /// a record that does not fit changes nothing.
    #[test]
    fn tables_are_dropped_and_restored() {
        let mut bytes = vec![0; PAGE_SIZE];
        let mut page = PageMut::empty(&mut bytes, SYSTEM_ROOT).unwrap();
        assert!(apply(change(INIT, &[]), &mut page));
        let mut tables = vec![roots(1, 1, 2), roots(2, 3, 0), roots(3, 3, 16)];
        for table in &tables {
            assert!(apply(change(ADD, &table.encode()), &mut page));
        }
        let free = page.as_page().free();
        let id = |table: u32| encode_id(TableId::new(table));
        for (table, kind) in [(3, DROP), (1, DROP), (3, RESTORE), (2, DROP), (1, RESTORE)] {
            let other = if kind == DROP { RESTORE } else { DROP };
            assert!(!apply(change(other, &id(table)), &mut page));
            assert!(apply(change(kind, &id(table)), &mut page));
            assert!(!apply(change(kind, &id(table)), &mut page));
            tables[table as usize - 1].dropped = kind == DROP;
            assert_eq!(System::read(page.as_page()).unwrap().tables, tables);
        }
        assert_eq!(page.as_page().free(), free);
        // No such table; a wrong length; no ID.
        for wrong in [id(0), id(4), id(1)[..4].to_vec(), vec![1; 8]] {
            assert!(!apply(change(DROP, &wrong), &mut page));
        }
        // A dropped table takes part in all checks, and none is added so.
        let mut shared = roots(4, 19, 0);
        shared.rows = tables[1].rows;
        assert!(!apply(change(ADD, &shared.encode()), &mut page));
        let mut dropped = roots(4, 19, 0);
        dropped.dropped = true;
        assert!(!apply(change(ADD, &dropped.encode()), &mut page));
        assert!(apply(change(ADD, &roots(4, 19, 0).encode()), &mut page));
    }

    /// What undo makes of a record as it is in the log.
    #[test]
    fn records_are_reversed() {
        let table = roots(7, 1, 3);
        let id = encode_id(table.table);
        // Redo and undo see bodies with the padding of a record.
        assert_eq!((id.len() % 8, table.encode().len() % 8), (0, 0));
        let add = table.encode();
        assert_eq!(compensation(change(ADD, &add)), Some((DROP, id.clone())));
        assert_eq!(compensation(change(DROP, &id)), Some((RESTORE, id.clone())));
        for (kind, body) in [(INIT, &id), (RESTORE, &id), (ADD, &id), (DROP, &add)] {
            assert_eq!(compensation(change(kind, body)), None);
        }
        let mut other = change(DROP, &id);
        other.rm = 3;
        assert_eq!(compensation(other), None);
    }

    /// IDs may have gaps: tables will leave the page.
    #[test]
    fn ids_have_gaps_but_come_once() {
        let mut bytes = vec![0; PAGE_SIZE];
        let mut page = PageMut::empty(&mut bytes, SYSTEM_ROOT).unwrap();
        assert!(apply(change(INIT, &[]), &mut page));
        page.put_u32(NEXT_TABLE, 5);
        page.put_u32(NEXT_INDEX, 9);
        assert!(!apply(change(ADD, &roots(1, 9, 2).encode()), &mut page));
        assert!(!apply(change(ADD, &roots(5, 1, 2).encode()), &mut page));
        assert!(apply(change(ADD, &roots(5, 9, 2).encode()), &mut page));
        assert!(apply(change(ADD, &roots(6, 11, 1).encode()), &mut page));
        let system = System::read(page.as_page()).unwrap();
        assert_eq!((system.next_table, system.next_index), (7, 12));
        // The second table gets the ID of the first one, then an index of it.
        let second = TABLES + 48;
        page.put_u32(second, 5);
        assert_eq!(System::read(page.as_page()), None);
        page.put_u32(second, 6);
        page.put_u32(second + 16, 10);
        assert_eq!(System::read(page.as_page()), None);
    }

    #[test]
    fn roots_and_init_are_checked() {
        // A root that is no page after the system root.
        for root in [0, 1] {
            let mut bad = roots(1, 1, 1);
            bad.indexes[0].1 = PageId::new(root);
            assert_eq!(Roots::decode(&bad.encode()), None);
            bad = roots(1, 1, 0);
            bad.rows = PageId::new(root);
            assert_eq!(Roots::decode(&bad.encode()), None);
        }
        // INIT only on page 1, and nothing of the old bytes stays.
        let mut bytes = vec![0; PAGE_SIZE];
        let mut page = PageMut::empty(&mut bytes, PageId::new(2)).unwrap();
        assert!(!apply(change(INIT, &[]), &mut page));
        let mut page = PageMut::empty(&mut bytes, SYSTEM_ROOT).unwrap();
        page.set_flags(3);
        page.put_u32(100, 7);
        assert!(!apply(change(INIT, &[1]), &mut page));
        assert!(apply(change(INIT, &[]), &mut page));
        let system = System::read(page.as_page()).unwrap();
        assert_eq!((system.tables.len(), system.next_table), (0, 1));
    }

    #[test]
    fn init_over_dirty_untyped_image_is_refused_or_readable() {
        let mut bytes = vec![0; PAGE_SIZE];
        let mut page = PageMut::empty(&mut bytes, SYSTEM_ROOT).unwrap();
        // A crafted `Base::Image` in redo can have `page_type == None` (byte 4
        // zero) while `count` (bytes 28..30) is non-zero.
        page.set_count(5);
        page.put_u32(44, 0xDEAD_BEEF);
        if apply(change(INIT, &[]), &mut page) {
            assert!(
                System::read(page.as_page()).is_some(),
                "system::apply accepted INIT and left an unreadable SystemRoot"
            );
        }
    }

    #[test]
    fn no_two_trees_share_a_root_and_every_root_can_be_mapped() {
        let mut bytes = vec![0; PAGE_SIZE];
        let mut page = PageMut::empty(&mut bytes, SYSTEM_ROOT).unwrap();
        assert!(apply(change(INIT, &[]), &mut page));
        assert!(apply(change(ADD, &roots(1, 1, 2).encode()), &mut page));
        let mut twice = roots(2, 3, 2);
        twice.indexes[1].1 = twice.indexes[0].1;
        let mut old = roots(2, 3, 1);
        old.rows = PageId::new(201);
        let mut far = roots(2, 3, 1);
        far.indexes[0].1 = PageId::new(mapping::END);
        for wrong in [twice, old, far] {
            assert!(!apply(change(ADD, &wrong.encode()), &mut page), "{wrong:?}");
        }
        let mut last = roots(2, 3, 1);
        last.rows = PageId::new(mapping::END - 1);
        assert!(apply(change(ADD, &last.encode()), &mut page));
        assert_eq!(System::read(page.as_page()).unwrap().tables.len(), 2);
        // The same on a page that says so already.
        page.put_u64(TABLES + 16 + 8, 100_001);
        assert_eq!(System::read(page.as_page()), None);
    }

    #[test]
    fn init_over_non_empty_untyped_page_leaves_openable_root_or_refuses() {
        let mut bytes = vec![0; PAGE_SIZE];
        let mut page = PageMut::empty(&mut bytes, SYSTEM_ROOT).unwrap();
        // As in redo with Base::Image where byte 4 is 0 (no valid PageType) and count is 1.
        page.set_count(1);
        let accepted = apply(change(INIT, &[]), &mut page);
        assert!(
            !accepted || System::read(page.as_page()).is_some(),
            "system::INIT accepted a non-empty page and left one that System::read refuses"
        );
    }

    #[test]
    fn system_read_and_add_refuse_reserved_bytes_and_zero_root() {
        let mut clean = vec![0; PAGE_SIZE];
        let mut sys = PageMut::empty(&mut clean, SYSTEM_ROOT).unwrap();
        assert!(apply(change(INIT, &[]), &mut sys));
        let zero_root = Roots {
            table: TableId::new(1),
            rows: PageId::ZERO,
            indexes: vec![(IndexId::new(1), PageId::ZERO)],
            dropped: false,
        };
        assert!(
            !apply(change(ADD, &zero_root.encode()), &mut sys),
            "system::ADD accepted root PageId(0)"
        );
        sys.put(45, &[0xFF]);
        assert_eq!(
            System::read(sys.as_page()),
            None,
            "System::read accepted non-zero reserved bytes in 40..64"
        );
    }
}
