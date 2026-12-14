// SPDX-License-Identifier: AGPL-3.0-only

//! The system root, page 1: where the trees of the tables are (P1-A22,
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
}

impl Roots {
    const fn len(indexes: usize) -> usize {
        16 + 16 * indexes
    }

    /// As it is in the page, and the body of an [`ADD`] record.
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut out = self.table.get().to_le_bytes().to_vec();
        let count = u32::try_from(self.indexes.len()).unwrap_or(u32::MAX);
        out.extend(count.to_le_bytes());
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
        let count = usize::try_from(number(4, 4)?).ok()?;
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
        })
    }
}

/// What the page says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct System {
    /// The tables, in the order of their IDs.
    pub tables: Vec<Roots>,
    /// ID of the next table.
    pub next_table: u32,
    /// ID of the next index.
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
            let count = usize::try_from(page.u32_at(at + 4)).ok()?;
            let next = at + Roots::len(count.min(MAX_INDEXES));
            if next > end {
                return None;
            }
            let mut bytes = Vec::new();
            page.copy_to(at..next, &mut bytes);
            this.add(Roots::decode(&bytes)?)?;
            at = next;
        }
        let next = (page.u32_at(NEXT_TABLE), page.u32_at(NEXT_INDEX));
        (at == end && next == (this.next_table, this.next_index)).then_some(this)
    }

    /// Adds a table. The IDs rise without gaps, and no two trees have one
    /// root.
    ///
    /// # Complexity
    /// O(r) for r roots of all tables; reading a page is O(r²), at most
    /// about 500² comparisons, and done only when tables are listed or added.
    fn add(&mut self, roots: Roots) -> Option<()> {
        if roots.table.get() != self.next_table {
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
        self.next_table += 1;
        for (id, _) in &roots.indexes {
            if id.get() != self.next_index {
                return None;
            }
            Owner::index(*id)?;
            self.next_index += 1;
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
        _ => false,
    }
}

fn add(body: &[u8], page: &mut PageMut<'_>) -> Option<()> {
    let mut system = System::read(page.as_page())?;
    let roots = Roots::decode(body)?;
    if !has_room(page.as_page(), roots.indexes.len()) {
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
        // Type, flags, owner, count, end, next IDs, reserved, table ID,
        // number of indexes, index ID, a byte after the end.
        for at in [4, 5, 24, 28, 30, 31, 32, 36, 44, 64, 68, 71, 80, 84, 112] {
            let mut bytes = bytes.clone();
            bytes[at] ^= 0x41;
            assert_eq!(
                System::read(Page::from_bytes(&bytes).unwrap()),
                None,
                "{at}"
            );
        }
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
