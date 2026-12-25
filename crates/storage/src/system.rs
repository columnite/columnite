// SPDX-License-Identifier: AGPL-3.0-only

//! The system root, page 1: where the trees of the tables are (P1-A22, P2-A6,
//! P2-A7, `docs/format/system.md`).
//!
//! The page is a list of trees. A table has one for its rows, and then one
//! for each index.
//!
//! It knows no names and no columns. Those are in the catalog, whose own
//! tables are found here.

use std::collections::BTreeSet;

use columnite_base::id::{IndexId, PageId, TableId};
use columnite_buffer::access::{Page, PageMut};
use columnite_buffer::change::Change;
use columnite_buffer::mapping;
use columnite_buffer::page::{BODY, Owner, PageType};

/// The page.
pub const SYSTEM_ROOT: PageId = PageId::new(1);
/// The resource manager of its records.
pub const RM_SYSTEM: u8 = 4;
/// The most indexes of a table that are not dropped.
pub const MAX_INDEXES: usize = 16;

/// Record: an empty system root.
pub(crate) const INIT: u8 = 1;
/// Record: the trees of one more table, or one more index of a table. The
/// index is dropped until it is filled.
pub(crate) const ADD: u8 = 2;
/// Record: a tree is dropped. Reverses [`ADD`] of a table and [`RESTORE`].
pub(crate) const DROP: u8 = 3;
/// Record: it is not dropped any more. Reverses [`DROP`], and is the last step
/// of creating an index.
pub(crate) const RESTORE: u8 = 4;
/// Record: a dropped tree has no pages any more, and its entry goes. Of a
/// table the rows go last. Never reversed.
pub(crate) const REMOVE: u8 = 5;

/// Beside the ID of the index: the tree is dropped.
const DROPPED: u32 = 1 << 31;
/// Bytes of a tree.
const TREE: usize = 16;

const NEXT_TABLE: usize = 32;
const NEXT_INDEX: usize = 36;
/// Zero up to [`TABLES`].
const RESERVED: usize = 40;
const TABLES: usize = 64;

/// Names a tree: the rows of a table, or an index.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct TreeId {
    /// The table.
    pub table: TableId,
    /// The index; `None` for the rows.
    pub index: Option<IndexId>,
}

impl TreeId {
    /// The owner of its pages.
    ///
    /// # Returns
    /// `None` for an ID that no page can name.
    pub(crate) fn owner(self) -> Option<Owner> {
        self.index.map_or(Owner::table(self.table), Owner::index)
    }

    /// The body of a [`DROP`] or [`RESTORE`] record, and the beginning of a
    /// tree on the page. Its length is that of a record, so redo gives it
    /// back as it is.
    pub(crate) fn encode(self) -> Vec<u8> {
        let mut out = self.table.get().to_le_bytes().to_vec();
        out.extend(self.index.map_or(0, IndexId::get).to_le_bytes());
        out
    }

    fn decode(body: &[u8]) -> Option<Self> {
        let (table, index) = body.split_first_chunk::<4>()?;
        let index = u32::from_le_bytes(index.try_into().ok()?);
        let table = TableId::new(u32::from_le_bytes(*table));
        Owner::table(table)?;
        let index = (index != 0).then(|| IndexId::new(index));
        // This refuses the bit too.
        index.map_or(Some(Owner::SYSTEM), Owner::index)?;
        Some(Self { table, index })
    }
}

/// A tree as it is on the page.
#[derive(Clone, Copy, Debug)]
struct Entry {
    id: TreeId,
    root: PageId,
    dropped: bool,
}

impl Entry {
    fn encode(self) -> Vec<u8> {
        let mut out = self.id.encode();
        if self.dropped {
            out[7] |= 0x80;
        }
        out.extend(self.root.get().to_le_bytes());
        out
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let (id, root) = bytes.split_first_chunk::<8>()?;
        let mut id = *id;
        let dropped = id[7] & 0x80 != 0;
        id[7] &= 0x7F;
        let root = u64::from_le_bytes(root.try_into().ok()?);
        // Every root is a page after the system root that can be mapped.
        let pages = SYSTEM_ROOT.get() + 1..mapping::END;
        pages.contains(&root).then_some(())?;
        Some(Self {
            id: TreeId::decode(&id)?,
            root: PageId::new(root),
            dropped,
        })
    }

    /// The body of an [`ADD`] record.
    fn decode_all(body: &[u8]) -> Option<Vec<Self>> {
        let trees = body.chunks(TREE).map(Self::decode);
        trees.collect::<Option<Vec<_>>>().filter(|t| !t.is_empty())
    }
}

/// An index of a table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IndexRoot {
    /// Its ID.
    pub id: IndexId,
    /// Its root.
    pub root: PageId,
    /// It was dropped, its creation was undone, or it is not filled yet.
    /// After an opening nobody can see it any more.
    pub dropped: bool,
}

impl IndexRoot {
    /// The body of an [`ADD`] record for one more index of a table.
    pub(crate) fn encode(&self, table: TableId) -> Vec<u8> {
        let entry = Entry {
            id: TreeId {
                table,
                index: Some(self.id),
            },
            root: self.root,
            dropped: self.dropped,
        };
        entry.encode()
    }
}

/// Where the trees of a table are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Roots {
    /// The table.
    pub table: TableId,
    /// Root of its row ID tree.
    pub rows: PageId,
    /// Its indexes, in the order in which they were created.
    pub indexes: Vec<IndexRoot>,
    /// It was dropped, or its creation was undone. After an opening nobody
    /// can see it any more; only its pages are still there.
    pub dropped: bool,
}

impl Roots {
    /// The body of an [`ADD`] record for a new table.
    pub(crate) fn encode(&self) -> Vec<u8> {
        let (table, dropped) = (self.table, self.dropped);
        let rows = Entry {
            id: TreeId { table, index: None },
            root: self.rows,
            dropped,
        };
        let indexes = self.indexes.iter().flat_map(|index| index.encode(table));
        rows.encode().into_iter().chain(indexes).collect()
    }

    /// The IDs of its indexes.
    #[must_use]
    pub fn index_ids(&self) -> Vec<IndexId> {
        self.indexes.iter().map(|index| index.id).collect()
    }

    /// Whether nobody can use an index: it or the table is dropped.
    #[must_use]
    pub const fn is_dead(&self, index: &IndexRoot) -> bool {
        self.dropped || index.dropped
    }
}

/// What reverses a change, from its record alone
/// (`columnite_buffer::change::Undo`). Not for a record that reverses another
/// one itself.
///
/// # Returns
/// The kind and the body of the reversing record. `None` if this is no change
/// of a transaction, or a damaged one.
#[must_use]
pub fn compensation(change: Change<'_>) -> Option<(u8, Vec<u8>)> {
    if change.rm != RM_SYSTEM {
        return None;
    }
    let (kind, id) = match change.kind {
        // An index is not added by a transaction, only restored.
        ADD => {
            let table = Entry::decode_all(change.body)?[0].id;
            (DROP, Some(table).filter(|id| id.index.is_none())?)
        }
        DROP => (RESTORE, TreeId::decode(change.body)?),
        RESTORE => (DROP, TreeId::decode(change.body)?),
        _ => return None,
    };
    Some((kind, id.encode()))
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
        let mut bytes = Vec::new();
        page.copy_to(TABLES..end, &mut bytes);
        if bytes.len() != usize::from(page.count()) * TREE {
            return None;
        }
        let mut this = Self {
            tables: Vec::new(),
            next_table: 1,
            next_index: 1,
        };
        let (mut roots, mut indexes) = (BTreeSet::new(), BTreeSet::new());
        for tree in bytes.chunks(TREE) {
            let tree = Entry::decode(tree)?;
            let is_new = tree.id.index.is_none_or(|index| indexes.insert(index));
            if !is_new || !roots.insert(tree.root) {
                return None;
            }
            this.add(tree)?;
        }
        let (table, index) = (page.u32_at(NEXT_TABLE), page.u32_at(NEXT_INDEX));
        // So the next ones never overflow (broad review B1 of milestone 2A).
        let given = (this.next_table..=MAX_NEXT, this.next_index..=MAX_NEXT);
        if !given.0.contains(&table) || !given.1.contains(&index) {
            return None;
        }
        (this.next_table, this.next_index) = (table, index);
        Some(this)
    }

    /// The trees of a table.
    #[must_use]
    pub fn table(&self, id: TableId) -> Option<&Roots> {
        let place = self.tables.binary_search_by_key(&id, |roots| roots.table);
        self.tables.get(place.ok()?)
    }

    /// The trees whose pages are to be given back: dropped tables, each for
    /// all of its trees, and dropped indexes of the others.
    pub(crate) fn dead(&self) -> Vec<TreeId> {
        let mut dead = Vec::new();
        for roots in &self.tables {
            let id = |index| TreeId {
                table: roots.table,
                index,
            };
            if roots.dropped {
                dead.push(id(None));
                continue;
            }
            let indexes = roots.indexes.iter().filter(|index| index.dropped);
            dead.extend(indexes.map(|index| id(Some(index.id))));
        }
        dead
    }

    /// All trees that are there, also dropped ones.
    pub(crate) fn trees(&self) -> impl Iterator<Item = TreeId> {
        self.tables.iter().flat_map(|roots| {
            let table = roots.table;
            let indexes = roots.indexes.iter().map(|index| Some(index.id));
            let trees = std::iter::once(None).chain(indexes);
            trees.map(move |index| TreeId { table, index })
        })
    }

    /// The owners whose pages are in use after an opening (P2-A14). An index
    /// of a dropped table is dead, but not marked.
    pub(crate) fn live_owners(&self) -> Vec<Owner> {
        let tables = self.tables.iter().filter(|roots| !roots.dropped);
        let owners = tables.flat_map(|roots| {
            let live = roots.indexes.iter().filter(|index| !roots.is_dead(index));
            let live = live.map(|index| Owner::index(index.id));
            std::iter::once(Owner::table(roots.table)).chain(live)
        });
        owners.flatten().collect()
    }

    /// The root of a tree that is there.
    pub(crate) fn root(&self, id: TreeId) -> Option<PageId> {
        let roots = self.table(id.table)?;
        let Some(id) = id.index else {
            return Some(roots.rows);
        };
        let index = roots.indexes.iter().find(|index| index.id == id)?;
        Some(index.root)
    }

    /// Whether nobody can use a tree that is there, and it is not the rows
    /// of a table that still has an index.
    pub(crate) fn can_remove(&self, id: TreeId) -> bool {
        self.table(id.table).is_some_and(|roots| match id.index {
            None => roots.dropped && roots.indexes.is_empty(),
            Some(id) => {
                let mut indexes = roots.indexes.iter();
                indexes.any(|index| index.id == id && roots.is_dead(index))
            }
        })
    }

    /// Adds a tree of the page. The IDs of tables rise, and a table comes
    /// before its indexes.
    fn add(&mut self, tree: Entry) -> Option<()> {
        let Some(id) = tree.id.index else {
            let table = tree.id.table;
            if table.get() < self.next_table {
                return None;
            }
            self.next_table = table.get() + 1;
            self.tables.push(Roots {
                table,
                rows: tree.root,
                indexes: Vec::new(),
                dropped: tree.dropped,
            });
            return Some(());
        };
        self.next_index = self.next_index.max(id.get() + 1);
        let table = &tree.id.table;
        let place = self.tables.binary_search_by_key(table, |roots| roots.table);
        self.tables[place.ok()?].indexes.push(IndexRoot {
            id,
            root: tree.root,
            dropped: tree.dropped,
        });
        Some(())
    }
}

/// The next ID when all are given out: `Owner` allows those below it.
const MAX_NEXT: u32 = 1 << 31;

/// `true` if the page has room for so many trees.
pub(crate) fn has_room(page: Page<'_>, trees: usize) -> bool {
    usize::from(page.free()) + trees * TREE <= BODY.end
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
        (RM_SYSTEM, REMOVE) => remove(change.body, page).is_some(),
        _ => false,
    }
}

fn add(body: &[u8], page: &mut PageMut<'_>) -> Option<()> {
    let (trees, next_table, next_index) = added(body, page.as_page())?;
    let (at, count) = (page.as_page().free(), page.as_page().count());
    page.put(at.into(), body);
    page.put_u32(NEXT_TABLE, next_table);
    page.put_u32(NEXT_INDEX, next_index);
    page.set_count(count + trees);
    page.set_free(at + u16::try_from(body.len()).ok()?);
    Some(())
}

/// `true` if [`ADD`] fits to the page. Ask before it is logged: the root of a
/// tree comes from the list of free pages, which can be damaged, and a record
/// that does not fit would stop the server.
pub(crate) fn can_add(body: &[u8], page: Page<'_>) -> bool {
    added(body, page).is_some()
}

/// What [`ADD`] would do.
///
/// # Returns
/// The number of new trees, and the next IDs of a table and of an index then.
fn added(body: &[u8], page: Page<'_>) -> Option<(u16, u32, u32)> {
    let system = System::read(page)?;
    let new = Entry::decode_all(body)?;
    let (first, more) = new.split_first()?;
    let table = first.id.table;
    let indexes = if first.id.index.is_some() {
        // One index of a table that is there. It is not filled yet.
        if !more.is_empty() || !first.dropped || system.table(table)?.dropped {
            return None;
        }
        &new[..]
    } else {
        let is_new = table.get() == system.next_table && more.len() <= MAX_INDEXES;
        if !is_new || new.iter().any(|tree| tree.dropped) {
            return None;
        }
        more
    };
    // They get the next IDs, all of them.
    let mut given = (system.next_index..).zip(indexes);
    let fits = given.all(|(next, tree)| {
        tree.id.table == table && tree.id.index.map(IndexId::get) == Some(next)
    });
    if !fits || !has_room(page, new.len()) {
        return None;
    }
    let old = system.tables.iter().flat_map(|roots| {
        let indexes = roots.indexes.iter().map(|index| index.root);
        indexes.chain([roots.rows])
    });
    let mut roots: BTreeSet<PageId> = old.collect();
    if !new.iter().all(|tree| roots.insert(tree.root)) {
        return None;
    }
    let next = system.next_index + u32::try_from(indexes.len()).ok()?;
    let table = system.next_table.max(table.get() + 1);
    Some((u16::try_from(new.len()).ok()?, table, next))
}

/// Where a tree is on the page.
fn find(id: TreeId, page: Page<'_>) -> Option<usize> {
    let index = id.index.map_or(0, IndexId::get);
    let mut trees = (TABLES..page.free().into()).step_by(TREE);
    trees.find(|&at| page.u32_at(at) == id.table.get() && page.u32_at(at + 4) & !DROPPED == index)
}

/// Takes the entry of a dropped tree away. The next IDs stay.
fn remove(body: &[u8], page: &mut PageMut<'_>) -> Option<()> {
    let id = TreeId::decode(body)?;
    if !System::read(page.as_page())?.can_remove(id) {
        return None;
    }
    let (at, end) = (
        find(id, page.as_page())?,
        usize::from(page.as_page().free()),
    );
    let last: usize = end - TREE;
    let free = last.try_into().ok()?;
    page.copy_within(at + TREE..end, at);
    page.fill(last..end, 0);
    page.set_count(page.as_page().count() - 1);
    page.set_free(free);
    Some(())
}

/// Drops a tree that is there, or restores one that is dropped.
fn mark(body: &[u8], dropped: bool, page: &mut PageMut<'_>) -> Option<()> {
    System::read(page.as_page())?;
    let at = find(TreeId::decode(body)?, page.as_page())? + 4;
    let old = page.as_page().u32_at(at);
    if (old & DROPPED != 0) == dropped {
        return None;
    }
    page.put_u32(at, old ^ DROPPED);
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

    const fn index(id: u32, dropped: bool) -> IndexRoot {
        IndexRoot {
            id: IndexId::new(id),
            root: PageId::new(id as u64 + 200),
            dropped,
        }
    }

    fn roots(table: u32, first_index: u32, indexes: u32) -> Roots {
        Roots {
            table: TableId::new(table),
            rows: PageId::new(u64::from(table) + 100_000),
            indexes: (first_index..first_index + indexes)
                .map(|n| index(n, false))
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
                assert!(!has_room(page.as_page(), 1 + next.indexes.len()));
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
        // Type, flags, owner, count, end, reserved, table ID, index ID of the
        // rows, a root, table and index ID of an index, a byte after the end.
        for at in [4, 5, 24, 28, 30, 31, 44, 64, 68, 79, 80, 84, 112] {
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
        let id = |table: u32| {
            let table = TableId::new(table);
            TreeId { table, index: None }.encode()
        };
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
        let id = TreeId {
            table: table.table,
            index: None,
        };
        let id = id.encode();
        // Redo and undo see bodies with the padding of a record.
        assert_eq!((id.len() % 8, table.encode().len() % 8), (0, 0));
        let add = table.encode();
        assert_eq!(compensation(change(ADD, &add)), Some((DROP, id.clone())));
        assert_eq!(compensation(change(DROP, &id)), Some((RESTORE, id.clone())));
        assert_eq!(compensation(change(RESTORE, &id)), Some((DROP, id.clone())));
        // An index comes with the record that restores it.
        let single = &add[TREE..2 * TREE];
        assert_eq!(compensation(change(ADD, single)), None);
        for (kind, body) in [(INIT, &id), (RESTORE, &add), (ADD, &id), (DROP, &add)] {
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
        page.put_u32(second + TREE + 4, 10);
        assert_eq!(System::read(page.as_page()), None);
    }

    /// An index comes to a table that is there, dropped until it is filled.
    /// Dropped ones do not count, and need not be beside their table.
    #[test]
    fn indexes_come_and_go() {
        let mut bytes = vec![0; PAGE_SIZE];
        let mut page = PageMut::empty(&mut bytes, SYSTEM_ROOT).unwrap();
        assert!(apply(change(INIT, &[]), &mut page));
        let mut tables = vec![roots(1, 1, 1), roots(2, 2, 0)];
        for table in &tables {
            assert!(apply(change(ADD, &table.encode()), &mut page));
        }
        let tree = |table: u32, index: u32| TreeId {
            table: TableId::new(table),
            index: Some(IndexId::new(index)),
        };
        let single = |table, id: u32, dropped| {
            let id = tree(table, id);
            let root = PageId::new(u64::from(id.index.unwrap().get()) + 200);
            Entry { id, root, dropped }.encode()
        };
        // Not dropped; another ID than the next; no such table; two at once.
        let two = [single(1, 2, true), single(1, 3, true)].concat();
        for wrong in [
            single(1, 2, false),
            single(1, 3, true),
            single(3, 2, true),
            two,
        ] {
            assert!(!apply(change(ADD, &wrong), &mut page));
        }
        for id in 2..30 {
            let table = 1 + id % 2;
            assert!(apply(change(ADD, &single(table, id, true)), &mut page));
            tables[table as usize - 1].indexes.push(index(id, true));
            assert_eq!(System::read(page.as_page()).unwrap().tables, tables);
        }
        for (place, id) in [(0, 1), (3, 6), (14, 28)] {
            let body = tree(1, id).encode();
            let is_dropped = tables[0].indexes[place].dropped;
            let kinds = [DROP, RESTORE];
            assert!(!apply(
                change(kinds[usize::from(!is_dropped)], &body),
                &mut page
            ));
            assert!(apply(
                change(kinds[usize::from(is_dropped)], &body),
                &mut page
            ));
            tables[0].indexes[place].dropped = !is_dropped;
            assert_eq!(System::read(page.as_page()).unwrap().tables, tables);
        }
        // It is an index of the other table.
        assert!(!apply(change(RESTORE, &tree(2, 28).encode()), &mut page));
        // A table that is dropped gets none, and all of its trees are dead.
        let table = TreeId {
            table: TableId::new(1),
            index: None,
        };
        assert!(apply(change(DROP, &table.encode()), &mut page));
        assert!(!apply(change(ADD, &single(1, 30, true)), &mut page));
        let system = System::read(page.as_page()).unwrap();
        let dropped = system.table(TableId::new(1)).unwrap();
        assert!(dropped.indexes.iter().all(|index| dropped.is_dead(index)));
        let other = system.table(TableId::new(2)).unwrap();
        assert!(!other.is_dead(&index(1, false)) && other.is_dead(&index(1, true)));
        assert_eq!(system.table(TableId::new(3)), None);
    }

    /// Dead trees leave the page, the rows of a table after its indexes. The
    /// IDs are not used again.
    #[test]
    fn dead_trees_are_removed() {
        let mut bytes = vec![0; PAGE_SIZE];
        let mut page = PageMut::empty(&mut bytes, SYSTEM_ROOT).unwrap();
        assert!(apply(change(INIT, &[]), &mut page));
        let mut tables = vec![roots(1, 1, 2), roots(2, 3, 1), roots(3, 4, 0)];
        for table in &tables {
            assert!(apply(change(ADD, &table.encode()), &mut page));
        }
        let tree = |table: u32, index: u32| TreeId {
            table: TableId::new(table),
            index: (index > 0).then(|| IndexId::new(index)),
        };
        let mut step = |kind, id: TreeId| apply(change(kind, &id.encode()), &mut page);
        // They are in use, or not there.
        for id in [tree(1, 1), tree(1, 0), tree(3, 0), tree(4, 0), tree(2, 1)] {
            assert!(!step(REMOVE, id));
        }
        // An index alone.
        assert!(step(DROP, tree(1, 1)) && step(REMOVE, tree(1, 1)));
        assert!(!step(REMOVE, tree(1, 1)) && !step(RESTORE, tree(1, 1)));
        // A table: its index is dead with it, and goes first.
        assert!(step(DROP, tree(2, 0)) && !step(REMOVE, tree(2, 0)));
        assert!(step(REMOVE, tree(2, 3)) && step(REMOVE, tree(2, 0)));
        tables[0].indexes.remove(0);
        tables.remove(1);
        let system = System::read(page.as_page()).unwrap();
        assert_eq!(system.tables, tables);
        assert_eq!((system.next_table, system.next_index), (4, 4));
        assert_eq!(system.root(tree(1, 2)), Some(PageId::new(202)));
        assert_eq!(system.root(tree(3, 0)), Some(PageId::new(100_003)));
        assert_eq!(
            (system.root(tree(1, 1)), system.root(tree(2, 0))),
            (None, None)
        );
        assert!(apply(change(ADD, &roots(4, 4, 1).encode()), &mut page));
        assert_eq!(compensation(change(REMOVE, &tree(1, 2).encode())), None);
    }

    #[test]
    fn roots_and_init_are_checked() {
        // A root that is no page after the system root.
        for root in [0, 1] {
            let mut bad = roots(1, 1, 1);
            bad.indexes[0].root = PageId::new(root);
            assert!(Entry::decode_all(&bad.encode()).is_none());
            bad = roots(1, 1, 0);
            bad.rows = PageId::new(root);
            assert!(Entry::decode_all(&bad.encode()).is_none());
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
        twice.indexes[1].root = twice.indexes[0].root;
        let mut old = roots(2, 3, 1);
        old.rows = PageId::new(201);
        let mut far = roots(2, 3, 1);
        far.indexes[0].root = PageId::new(mapping::END);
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
            indexes: vec![IndexRoot {
                id: IndexId::new(1),
                root: PageId::ZERO,
                dropped: false,
            }],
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
