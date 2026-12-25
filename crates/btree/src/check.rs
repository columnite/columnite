// SPDX-License-Identifier: AGPL-3.0-only

//! Checks a whole tree, for tests and for `columnitectl check`.

use std::fmt;

use columnite_base::id::PageId;
use columnite_buffer::access::Page;
use columnite_buffer::page::Owner;

use crate::node::Node;

/// What was found in a tree without faults.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    /// Levels.
    pub levels: u16,
    /// Pages.
    pub nodes: u64,
    /// Entries of the leaves.
    pub entries: u64,
}

/// A contradiction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fault {
    /// The page where it shows.
    pub page: PageId,
    /// What is wrong.
    pub problem: &'static str,
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "page {}: {}", self.page.get(), self.problem)
    }
}

/// Why a check ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stopped<X> {
    /// The tree is damaged.
    Fault(Fault),
    /// A page could not be read.
    Read(X),
}

/// A node that is to be visited, as its parent describes it.
struct Expected {
    id: PageId,
    level: Option<u16>,
    low: Vec<u8>,
    high: Option<Vec<u8>>,
    /// It is the last one of its level.
    is_last: bool,
}

/// Checks every node of a tree that nobody changes: what [`Node::problem`]
/// finds, that the fences of a node are the separators in its parent, that
/// the levels fall by one, and that the siblings of a level are the children
/// of the level above, in order.
///
/// # Arguments
/// * `read` - reads a page that was verified.
/// * `visit` - sees each page, the leaves in key order.
///
/// # Errors
/// The first fault, or the error of `read`.
///
/// # Complexity
/// Reads every page once. Memory for one path from the root to a leaf.
pub async fn check<X>(
    root: PageId,
    owner: Owner,
    read: impl AsyncFnMut(PageId) -> Result<Vec<u8>, X>,
    visit: impl FnMut(PageId, &Node<'_>),
) -> Result<Summary, Stopped<X>> {
    walk((root, owner, false), read, visit).await
}

/// [`check`] for a tree that is being given back from its right end on
/// (P2-A10): the last node of each level may name a sibling and a high fence
/// of nodes that are gone.
///
/// # Errors
/// Those of [`check`].
pub async fn check_cut<X>(
    root: PageId,
    owner: Owner,
    read: impl AsyncFnMut(PageId) -> Result<Vec<u8>, X>,
    visit: impl FnMut(PageId, &Node<'_>),
) -> Result<Summary, Stopped<X>> {
    walk((root, owner, true), read, visit).await
}

async fn walk<X>(
    (root, owner, is_cut): (PageId, Owner, bool),
    mut read: impl AsyncFnMut(PageId) -> Result<Vec<u8>, X>,
    mut visit: impl FnMut(PageId, &Node<'_>),
) -> Result<Summary, Stopped<X>> {
    let mut summary = Summary::default();
    // For each level the sibling of the last node seen.
    let mut siblings: Vec<Option<PageId>> = Vec::new();
    let mut stack = vec![Expected {
        id: root,
        level: None,
        low: Vec::new(),
        high: None,
        is_last: true,
    }];
    while let Some(next) = stack.pop() {
        let fault = |problem| {
            Stopped::Fault(Fault {
                page: next.id,
                problem,
            })
        };
        let bytes = read(next.id).await.map_err(Stopped::Read)?;
        let page = Page::from_bytes(&bytes).ok_or_else(|| fault("not a page"))?;
        let node = Node::open(page).ok_or_else(|| fault("not a node"))?;
        if page.page_id() != next.id || page.owner() != owner.raw() {
            return Err(fault("it belongs to something else"));
        }
        if let Some(problem) = node.problem() {
            return Err(fault(problem));
        }
        let level = node.level();
        if next.level.is_some_and(|expected| expected != level) {
            return Err(fault("it has the wrong level"));
        }
        let has_high = node.high() == next.high || is_cut && next.is_last;
        if node.low() != next.low || !has_high {
            return Err(fault("its fences are not those of its parent"));
        }
        if next.level.is_none() {
            siblings = vec![None; usize::from(level) + 1];
            summary.levels = level + 1;
        }
        let last = &mut siblings[usize::from(level)];
        // The first node of a level has no low fence, and only that one.
        if *last != (!next.low.is_empty()).then_some(next.id) {
            return Err(fault("the node before it has another sibling"));
        }
        *last = node.sibling();
        summary.nodes += 1;
        visit(next.id, &node);
        if level == 0 {
            summary.entries += node.count() as u64;
            continue;
        }
        // From right to left, because the stack turns them around.
        let mut high = next.high.clone();
        let mut is_last = next.is_last;
        for index in (0..node.count()).rev() {
            let (Some(entry), Some(id)) = (node.entry(index), node.child(index)) else {
                return Err(fault("an entry has no child"));
            };
            let low = node.bytes(entry.key);
            stack.push(Expected {
                id,
                level: Some(level - 1),
                low: low.clone(),
                high: high.replace(low),
                is_last: std::mem::take(&mut is_last),
            });
        }
    }
    Ok(summary)
}
