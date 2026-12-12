// SPDX-License-Identifier: AGPL-3.0-only

//! Checks a whole database that nobody changes, for tests and for
//! `columnitectl check`.

use columnite_base::id::PageId;
use columnite_btree::check::{Fault, Stopped, check as check_tree};
use columnite_buffer::access::Page;
use columnite_buffer::page::Owner;
use columnite_hot::page::{HotPage, State};

use crate::system::{SYSTEM_ROOT, System};
use crate::table::{FIRST_ROW, decode_target};

/// What was found in a database without faults.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    /// Tables.
    pub tables: u64,
    /// Indexes.
    pub indexes: u64,
    /// Rows that are not deleted.
    pub rows: u64,
    /// Pages that are in use, without those of the mapping.
    pub pages: u64,
}

const fn fault<X>(page: PageId, problem: &'static str) -> Stopped<X> {
    Stopped::Fault(Fault { page, problem })
}

/// Checks the system root, all trees and all pages of rows: each one alone,
/// that the row IDs of a table have no gaps, and that every index has as many
/// entries as the table has rows.
///
/// Whether an entry agrees with its row needs the schema, which is not known
/// here.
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
/// Reads every page once. Memory for the IDs of the row pages of a table.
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
        let (mut next, mut rows) = (FIRST_ROW, 0);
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
            next = (next.get() + hot.count() as u64).into();
            let live = |&slot: &usize| hot.state(slot) == Some(Some(State::Live));
            rows += (0..hot.count()).filter(live).count() as u64;
            seen(id);
        }
        for &(index, root) in &table.indexes {
            let owner = Owner::index(index).unwrap_or(Owner::SYSTEM);
            let found = check_tree(root, owner, &mut read, |id, _| seen(id)).await?;
            if found.entries != rows {
                return Err(fault(root, "the index has not one entry per row"));
            }
        }
        summary.tables += 1;
        summary.indexes += table.indexes.len() as u64;
        summary.rows += rows;
    }
    Ok(summary)
}
