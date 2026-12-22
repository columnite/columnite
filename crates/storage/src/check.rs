// SPDX-License-Identifier: AGPL-3.0-only

//! Checks a whole database that nobody changes, for tests and for
//! `columnitectl check`.

use std::ops::Range;

use columnite_base::id::{IndexId, PageId};
use columnite_btree::check::{Fault, Stopped, check as check_tree};
use columnite_buffer::access::Page;
use columnite_buffer::page::Owner;
use columnite_hot::page::{HotPage, State};

use crate::system::{SYSTEM_ROOT, System};
use crate::table::{FIRST_ROW, decode_target};

/// What was found in a database without faults.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    /// Tables. What is below counts only those that are not dropped, except
    /// for the pages.
    pub tables: u64,
    /// Tables that were dropped, or whose creation was undone, and that
    /// still have their pages.
    pub dropped: u64,
    /// Indexes.
    pub indexes: u64,
    /// Rows that are not deleted.
    pub rows: u64,
    /// Index entries that are left over: of deleted rows, and of keys that
    /// rows had before (P2-D7).
    pub stale: u64,
    /// Pages that are in use, without those of the mapping.
    pub pages: u64,
}

/// A set of small numbers.
#[derive(Default)]
pub(crate) struct Bits {
    words: Vec<u64>,
    pub(crate) len: u64,
}

impl Bits {
    fn place(n: u64) -> (usize, u64) {
        (usize::try_from(n / 64).unwrap_or(usize::MAX), 1 << (n % 64))
    }

    pub(crate) fn contains(&self, n: u64) -> bool {
        let (at, bit) = Self::place(n);
        self.words.get(at).is_some_and(|word| word & bit != 0)
    }

    /// Returns `false` if it is there already.
    pub(crate) fn insert(&mut self, n: u64) -> bool {
        let (at, bit) = Self::place(n);
        if at >= self.words.len() {
            self.words.resize(at + 1, 0);
        }
        let new = self.words[at] & bit == 0;
        self.words[at] |= bit;
        self.len += u64::from(new);
        new
    }
}

const fn fault<X>(page: PageId, problem: &'static str) -> Stopped<X> {
    Stopped::Fault(Fault { page, problem })
}

/// Checks the system root, all trees and all pages of rows: each one alone,
/// that the row IDs of a table have no gaps, that every index has an entry for
/// each live row, and that no entry is of a row that never was.
///
/// Whether the key of an entry agrees with its row needs the schema, which is
/// not known here. So a live row whose entry is missing is not noticed if it
/// has a stale one.
///
/// # Arguments
/// * `read` - reads a page that was verified.
/// * `visit` - sees the ID of each page. One that is seen twice is a fault
///   which only the caller can notice.
///
/// # Errors
/// The first fault, or the error of `read`.
///
/// # Complexity
/// Reads every page once. Memory for the IDs of the row pages of a table, and
/// two bits for each of its row IDs.
pub async fn check<X>(
    mut read: impl AsyncFnMut(PageId) -> Result<Vec<u8>, X>,
    mut visit: impl FnMut(PageId),
) -> Result<Summary, Stopped<X>> {
    let mut summary = Summary::default();
    let mut seen = |id| {
        summary.pages += 1;
        visit(id);
    };
    let bytes = read(SYSTEM_ROOT).await.map_err(Stopped::Read)?;
    let system = Page::from_bytes(&bytes).and_then(System::read);
    let system = system.ok_or_else(|| fault(SYSTEM_ROOT, "the system root is damaged"))?;
    seen(SYSTEM_ROOT);
    for table in &system.tables {
        let owner = Owner::table(table.table).unwrap_or(Owner::SYSTEM);
        let mut targets = Vec::new();
        let mut unknown = None;
        check_tree(table.rows, owner, &mut read, |id, node| {
            seen(id);
            for index in (0..node.count()).filter(|_| node.level() == 0) {
                let target = node.entry(index).and_then(|entry| {
                    decode_target(&node.bytes(entry.key), &node.bytes(entry.value))
                });
                match target {
                    Some(target) => targets.push(target),
                    None => unknown = Some(id),
                }
            }
        })
        .await?;
        if let Some(id) = unknown {
            return Err(fault(id, "an entry of the row ID tree is damaged"));
        }
        let (mut next, mut live) = (FIRST_ROW, Bits::default());
        // A table has one schema in Phase 1: the server refuses a table
        // whose pages disagree on it (broad review A2).
        let mut schema: Option<(u32, Vec<_>)> = None;
        for (base, id) in targets {
            let bytes = read(id).await.map_err(Stopped::Read)?;
            let page = Page::from_bytes(&bytes).ok_or_else(|| fault(id, "not a page"))?;
            let hot = HotPage::open(page).ok_or_else(|| fault(id, "not a page of rows"))?;
            if page.page_id() != id || page.owner() != owner.raw() {
                return Err(fault(id, "it belongs to something else"));
            }
            if let Some(problem) = hot.problem() {
                return Err(fault(id, problem));
            }
            if hot.base() != base || base != next {
                return Err(fault(id, "it has the wrong row IDs"));
            }
            let columns = (0..hot.columns())
                .map(|c| (hot.column(c), hot.column_id(c)))
                .collect();
            let this = (hot.schema_version(), columns);
            if schema.get_or_insert_with(|| this.clone()) != &this {
                return Err(fault(id, "its schema differs from the table's first page"));
            }
            for slot in 0..hot.count() {
                if hot.state(slot) == Some(Some(State::Live)) {
                    live.insert(next.get() + slot as u64);
                }
            }
            next = (next.get() + hot.count() as u64).into();
            seen(id);
        }
        let mut stale = 0;
        for &(index, root) in &table.indexes {
            let rows = (&live, FIRST_ROW.get()..next.get());
            stale += check_index((index, root), rows, &mut read, &mut seen).await?;
        }
        if table.dropped {
            summary.dropped += 1;
            continue;
        }
        summary.stale += stale;
        summary.tables += 1;
        summary.indexes += table.indexes.len() as u64;
        summary.rows += live.len;
    }
    Ok(summary)
}

/// Checks an index: its tree, and its entries against the rows of the table.
///
/// # Arguments
/// * `live` - the rows that are not deleted.
/// * `given` - the row IDs that were given out.
///
/// # Returns
/// How many entries are stale.
async fn check_index<X>(
    (index, root): (IndexId, PageId),
    (live, given): (&Bits, Range<u64>),
    read: &mut impl AsyncFnMut(PageId) -> Result<Vec<u8>, X>,
    seen: &mut impl FnMut(PageId),
) -> Result<u64, Stopped<X>> {
    let owner = Owner::index(index).unwrap_or(Owner::SYSTEM);
    let (mut rows, mut wrong, mut damaged) = (Bits::default(), None, None);
    let found = check_tree(root, owner, read, |id, node| {
        seen(id);
        for index in (0..node.count()).filter(|_| node.level() == 0) {
            let Some(entry) = node.entry(index) else {
                damaged = Some(id);
                continue;
            };
            // A key of at least one byte and the row ID; no value.
            if entry.key.len() <= 8 || !entry.value.is_empty() {
                damaged = Some(id);
            }
            let key = node.bytes(entry.key);
            let row = key.last_chunk::<8>().map(|id| u64::from_be_bytes(*id));
            match row {
                // Before anything is stored for it: a damaged one
                // may be any number.
                Some(row) if given.contains(&row) => {
                    if live.contains(row) {
                        rows.insert(row);
                    }
                }
                _ => wrong = Some(id),
            }
        }
    })
    .await?;
    if let Some(id) = damaged {
        return Err(fault(id, "an entry of the index is damaged"));
    }
    if let Some(id) = wrong {
        return Err(fault(id, "an entry of the index belongs to no row"));
    }
    if rows.len != live.len {
        return Err(fault(root, "the index lacks the entry of a row"));
    }
    // Each live row needs one.
    Ok(found.entries - live.len)
}
