// SPDX-License-Identifier: AGPL-3.0-only

//! One node of a tree (`docs/format/btree.md`).
//!
//! Everything here is a pure function of a page. [`Node`] checks what it
//! reads, so a damaged page is noticed and never causes a panic.
//!
//! [`Node::open`] checks only the header, for every visit; [`Node::problem`]
//! checks all of a page. A record is applied only if it keeps a page that
//! opens openable, and the tree asks the same questions before it logs one
//! ([`Node::fits`], [`Node::removable`]), so a live change never fails.

use std::cmp::Ordering;
use std::ops::Range;

use columnite_base::id::PageId;
use columnite_buffer::access::{Page, PageMut};
use columnite_buffer::change::Change;
use columnite_buffer::page::{BODY, Owner, PageType};

/// The resource manager of the records of trees.
pub const RM_BTREE: u8 = 2;
/// Record: the page becomes the node in the body.
pub(crate) const REBUILD: u8 = 1;
/// Record: a new entry.
pub(crate) const INSERT: u8 = 2;
/// Record: an entry goes.
pub(crate) const REMOVE: u8 = 3;
/// Record: only the first entries stay.
pub(crate) const CUT: u8 = 4;

/// The longest key.
pub const MAX_KEY: usize = 2040;
/// The longest key and value together.
pub const MAX_ENTRY: usize = 2048;

/// The highest level. No tree gets there, because every node has two children
/// at least, except while a dead tree is cut from its right end.
const MAX_LEVEL: u16 = 63;

const SIBLING: usize = 32;
const LEVEL: usize = 40;
const GARBAGE: usize = 42;
const LOW: usize = 44;
const HIGH: usize = 48;
const SLOTS: usize = 64;
const END: usize = BODY.end;
/// Bytes before the key of an entry.
const ENTRY: usize = 4;

/// Space that an entry takes in a node.
#[must_use]
pub const fn entry_space(key: usize, value: usize) -> usize {
    2 + ENTRY + key + value
}

/// Where an entry is in its page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Its key.
    pub key: Range<usize>,
    /// Its value.
    pub value: Range<usize>,
}

impl Entry {
    const fn all(&self) -> Range<usize> {
        self.key.start - ENTRY..self.value.end
    }
}

/// Where a key belongs, seen from a node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    /// Before its range.
    Left,
    /// Into this node.
    Here,
    /// Into a node to the right.
    Right,
}

/// A node that can be read. Its methods return `None` if it is damaged.
#[derive(Clone)]
pub struct Node<'a> {
    page: Page<'a>,
    count: usize,
    heap: usize,
    low: Range<usize>,
    high: Range<usize>,
}

impl<'a> Node<'a> {
    /// Looks at the header of a node.
    ///
    /// # Returns
    /// `None` if the page is no node or its header is damaged.
    #[must_use]
    pub fn open(page: Page<'a>) -> Option<Self> {
        let leaf = match page.page_type()? {
            PageType::BtreeLeaf => true,
            PageType::BtreeInner => false,
            _ => return None,
        };
        let (count, heap) = (usize::from(page.count()), usize::from(page.free()));
        let valid = leaf == (page.u16_at(LEVEL) == 0)
            && page.u16_at(LEVEL) <= MAX_LEVEL
            && SLOTS + 2 * count <= heap
            && heap <= END
            && usize::from(page.u16_at(GARBAGE)) <= END - heap;
        let fence = |at: usize| {
            let (start, len) = (page.u16_at(at).into(), usize::from(page.u16_at(at + 2)));
            let inside = if len == 0 {
                start == 0
            } else {
                start >= heap && start + len <= END
            };
            inside.then_some(start..start + len)
        };
        let (low, high) = (fence(LOW)?, fence(HIGH)?);
        // A high fence is greater than some key, so it is not empty.
        (valid && high.is_empty() == (page.u64_at(SIBLING) == 0)).then_some(Self {
            page,
            count,
            heap,
            low,
            high,
        })
    }

    /// Number of entries.
    #[must_use]
    pub const fn count(&self) -> usize {
        self.count
    }

    /// Its level; leaves have 0.
    #[must_use]
    pub const fn level(&self) -> u16 {
        self.page.u16_at(LEVEL)
    }

    /// The next node on its level.
    #[must_use]
    pub const fn sibling(&self) -> Option<PageId> {
        match self.page.u64_at(SIBLING) {
            0 => None,
            id => Some(PageId::new(id)),
        }
    }

    /// The smallest key that may be in it.
    #[must_use]
    pub fn low(&self) -> Vec<u8> {
        self.bytes(self.low.clone())
    }

    /// The smallest key that is too great for it; `None` in the last node.
    #[must_use]
    pub fn high(&self) -> Option<Vec<u8>> {
        (!self.high.is_empty()).then(|| self.bytes(self.high.clone()))
    }

    /// Copies a part of the page.
    #[must_use]
    pub fn bytes(&self, at: Range<usize>) -> Vec<u8> {
        let mut out = Vec::with_capacity(at.len());
        self.page.copy_to(at, &mut out);
        out
    }

    /// Where a key belongs.
    #[must_use]
    pub fn side(&self, key: &[u8]) -> Side {
        if self.page.compare(self.low.clone(), key) == Ordering::Greater {
            Side::Left
        } else if !self.high.is_empty()
            && self.page.compare(self.high.clone(), key) != Ordering::Greater
        {
            Side::Right
        } else {
            Side::Here
        }
    }

    /// The entry at `index`.
    #[must_use]
    pub fn entry(&self, index: usize) -> Option<Entry> {
        if index >= self.count {
            return None;
        }
        let at = usize::from(self.page.u16_at(SLOTS + 2 * index));
        if at < self.heap || at + ENTRY > END {
            return None;
        }
        let key = at + ENTRY..at + ENTRY + usize::from(self.page.u16_at(at));
        let value = key.end..key.end + usize::from(self.page.u16_at(at + 2));
        (value.end <= END).then_some(Entry { key, value })
    }

    /// Looks for a key.
    ///
    /// # Returns
    /// `Ok` with its index, or `Err` with the index that it would get.
    ///
    /// # Complexity
    /// O(log n) comparisons.
    #[must_use]
    pub fn search(&self, key: &[u8]) -> Option<Result<usize, usize>> {
        let (mut from, mut to) = (0, self.count);
        while from < to {
            let middle = usize::midpoint(from, to);
            match self.page.compare(self.entry(middle)?.key, key) {
                Ordering::Less => from = middle + 1,
                Ordering::Equal => return Some(Ok(middle)),
                Ordering::Greater => to = middle,
            }
        }
        Some(Err(from))
    }

    /// Index of the last entry whose key is not greater; `Some(None)` if there
    /// is none.
    #[must_use]
    pub fn floor(&self, key: &[u8]) -> Option<Option<usize>> {
        Some(match self.search(key)? {
            Ok(index) => Some(index),
            Err(index) => index.checked_sub(1),
        })
    }

    /// The child at `index` of an inner node.
    #[must_use]
    pub fn child(&self, index: usize) -> Option<PageId> {
        let value = self.entry(index)?.value;
        if self.level() == 0 || value.len() != 8 {
            return None;
        }
        // Page 0 is never allocated.
        match self.page.u64_at(value.start) {
            0 => None,
            id => Some(PageId::new(id)),
        }
    }

    /// `true` if the low fence is below the high one, or there is no high
    /// one. Fences that do not rise could make a descent go round in circles.
    #[must_use]
    pub fn fences_rise(&self) -> bool {
        self.high.is_empty()
            || self
                .page
                .compare(self.low.clone(), &self.bytes(self.high.clone()))
                == Ordering::Less
    }

    /// Bytes of the fences and entries, if they and the unused bytes add up
    /// to the heap.
    ///
    /// # Complexity
    /// O(n), without allocation.
    fn used(&self) -> Option<usize> {
        let mut used = self.low.len() + self.high.len();
        for index in 0..self.count {
            used += self.entry(index)?.all().len();
        }
        (used + usize::from(self.page.u16_at(GARBAGE)) == END - self.heap).then_some(used)
    }

    /// Whether an entry that takes `space` (see [`entry_space`]) fits in.
    ///
    /// # Returns
    /// `None` if the sizes in the page do not add up, which an insert would
    /// find when it lays out the heap again.
    ///
    /// # Complexity
    /// O(1) if the free bytes in one piece suffice; else O(n), like the
    /// compaction that the insert does then.
    #[must_use]
    pub fn fits(&self, space: usize) -> Option<bool> {
        if self.gap() >= space {
            return Some(true);
        }
        self.used()?;
        Some(self.room() >= space)
    }

    /// The entry at `index`, if removing it keeps the page whole. An inner
    /// node keeps its first one, so it is never empty.
    ///
    /// A removal leaves the bytes of the entry as they are, as garbage, so
    /// that a damaged page whose parts share bytes loses no other part.
    #[must_use]
    pub fn removable(&self, index: usize) -> Option<Entry> {
        let entry = self.entry(index)?;
        let garbage = usize::from(self.page.u16_at(GARBAGE)) + entry.all().len();
        ((self.level() == 0 || index > 0) && garbage <= END - self.heap).then_some(entry)
    }

    /// Space for more entries, see [`entry_space`].
    #[must_use]
    pub fn room(&self) -> usize {
        self.gap() + usize::from(self.page.u16_at(GARBAGE))
    }

    const fn gap(&self) -> usize {
        self.heap - (SLOTS + 2 * self.count)
    }

    /// Where to split a full node.
    ///
    /// # Arguments
    /// * `key` - the one that needs room.
    ///
    /// # Returns
    /// Index of the first entry of the right half, at least 1.
    #[must_use]
    pub(crate) fn split_point(&self, key: &[u8]) -> Option<usize> {
        let last = self.count.checked_sub(1).filter(|&n| n > 0)?;
        if self.sibling().is_none() && self.search(key)? == Err(self.count) {
            // Keys arrive in order: the left half stays full. One entry must
            // go, to make room for the new fence.
            return Some(last);
        }
        let mut sizes = Vec::with_capacity(self.count);
        for index in 0..self.count {
            sizes.push(2 + self.entry(index)?.all().len());
        }
        let half = sizes.iter().sum::<usize>() / 2;
        let mut left = 0;
        let point = sizes.iter().position(|size| {
            left += size;
            left > half
        });
        Some(point.unwrap_or(last).clamp(1, last))
    }

    /// Checks everything that concerns this page alone.
    ///
    /// # Returns
    /// What is wrong, if anything.
    ///
    /// # Complexity
    /// O(n log n) for the n entries.
    #[must_use]
    pub fn problem(&self) -> Option<&'static str> {
        if self.page.flags() != 0 {
            return Some("the flags are not zero");
        }
        if self.low.len() > MAX_KEY || self.high.len() > MAX_KEY {
            return Some("a fence is too long");
        }
        if !self.fences_rise() || self.sibling() == Some(self.page.page_id()) {
            return Some("the fences do not rise");
        }
        let mut ranges = vec![self.low.clone(), self.high.clone()];
        let mut last: Option<Vec<u8>> = None;
        for index in 0..self.count {
            let Some(entry) = self.entry(index) else {
                return Some("an entry lies outside of the node");
            };
            if self.level() > 0 && self.child(index).is_none() {
                return Some("an entry has no child");
            }
            if entry.key.len() > MAX_KEY || entry.key.len() + entry.value.len() > MAX_ENTRY {
                return Some("an entry is too long");
            }
            ranges.push(entry.all());
            let key = self.bytes(entry.key);
            if last.is_some_and(|last| last >= key) {
                return Some("the keys are not in order");
            }
            if self.side(&key) != Side::Here {
                return Some("a key is outside of the fences");
            }
            last = Some(key);
        }
        if self.level() > 0 && (self.count == 0 || self.search(&self.low())? != Ok(0)) {
            return Some("the first child does not begin at the low fence");
        }
        if self.used().is_none() {
            return Some("the sizes do not add up");
        }
        // Each byte of the heap belongs to one thing at most, so that a
        // change of one cannot change another.
        ranges.retain(|range| !range.is_empty());
        ranges.sort_unstable_by_key(|range| range.start);
        let mut at = self.heap;
        for range in ranges {
            if range.start < at {
                return Some("parts of the heap overlap");
            }
            at = range.end;
        }
        // Garbage in the heap may hold what was removed; the gap is zero.
        let gap = self.bytes(SLOTS + 2 * self.count..self.heap);
        let unused = gap.iter().any(|&b| b != 0);
        (self.page.u64_at(52) != 0 || self.page.u32_at(60) != 0 || unused)
            .then_some("unused bytes are not zero")
    }
}

fn short(n: usize) -> u16 {
    u16::try_from(n).unwrap_or(u16::MAX)
}

fn push(out: &mut Vec<u8>, n: usize) {
    out.extend(short(n).to_le_bytes());
}

/// What a new node contains.
pub(crate) struct Contents<'a> {
    pub owner: Owner,
    pub level: u16,
    pub sibling: Option<PageId>,
    pub low: &'a [u8],
    pub high: &'a [u8],
    /// Encoded entries.
    pub entries: Vec<Vec<u8>>,
}

impl Contents<'_> {
    /// The body of the [`REBUILD`] record.
    pub(crate) fn body(&self) -> Vec<u8> {
        let mut out = self.owner.raw().to_le_bytes().to_vec();
        out.extend(self.level.to_le_bytes());
        push(&mut out, self.entries.len());
        out.extend(self.sibling.map_or(0, PageId::get).to_le_bytes());
        push(&mut out, self.low.len());
        push(&mut out, self.high.len());
        out.extend([0; 4]);
        out.extend(self.low);
        out.extend(self.high);
        self.entries.iter().for_each(|entry| out.extend(entry));
        out
    }
}

/// An entry as it is in nodes and records.
pub(crate) fn encode_entry(key: &[u8], value: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(ENTRY + key.len() + value.len());
    push(&mut out, key.len());
    push(&mut out, value.len());
    out.extend(key);
    out.extend(value);
    out
}

/// Copies the encoded entries from `range`.
pub(crate) fn entries(node: &Node<'_>, range: Range<usize>) -> Option<Vec<Vec<u8>>> {
    range
        .map(|index| node.entry(index).map(|entry| node.bytes(entry.all())))
        .collect()
}

pub(crate) fn insert_body(index: usize, key: &[u8], value: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + key.len() + value.len());
    push(&mut out, index);
    push(&mut out, 0);
    out.extend(encode_entry(key, value));
    out
}

pub(crate) fn remove_body(index: usize) -> [u8; 8] {
    (index as u64).to_le_bytes()
}

pub(crate) fn cut_body(count: usize, sibling: PageId, high: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + high.len());
    push(&mut out, count);
    push(&mut out, high.len());
    out.extend([0; 4]);
    out.extend(sibling.get().to_le_bytes());
    out.extend(high);
    out
}

/// Takes the body of a record apart.
struct Body<'a>(&'a [u8]);

impl<'a> Body<'a> {
    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        let (taken, rest) = self.0.split_at_checked(len)?;
        self.0 = rest;
        Some(taken)
    }

    fn u16(&mut self) -> Option<usize> {
        let b = self.take(2)?;
        Some(usize::from(u16::from_le_bytes([b[0], b[1]])))
    }

    fn u64(&mut self) -> Option<u64> {
        let b = self.take(8)?;
        Some(b.iter().rev().fold(0, |n, &b| n << 8 | u64::from(b)))
    }

    /// The next entry, encoded.
    fn entry(&mut self) -> Option<&'a [u8]> {
        let mut lengths = Body(self.0);
        let len = ENTRY + lengths.u16()? + lengths.u16()?;
        self.take(len)
    }

    fn zeros(&mut self, len: usize) -> Option<()> {
        self.take(len)?.iter().all(|&b| b == 0).then_some(())
    }

    /// Nothing may be left but the padding of the log.
    fn end(mut self) -> Option<()> {
        let len = self.0.len();
        if len < 8 { self.zeros(len) } else { None }
    }
}

/// Applies the records of trees ([`columnite_buffer::change::Apply`]).
///
/// # Returns
/// `false` if the record does not fit the page; then the page may be half
/// changed.
///
/// # Panics
/// In debug builds, if a record that it accepts breaks a node that
/// [`Node::problem`] found whole: the checks of the records are incomplete.
#[must_use]
pub fn apply(change: Change<'_>, page: &mut PageMut<'_>) -> bool {
    // The checks of each record keep a page whole, without the cost of
    // `problem`; debug builds prove it.
    #[cfg(debug_assertions)]
    let whole = Node::open(page.as_page()).is_some_and(|node| node.problem().is_none());
    let body = Body(change.body);
    let applied = match change.kind {
        REBUILD => rebuild(body, page, true),
        INSERT => insert(body, page),
        REMOVE => remove(body, page),
        CUT => cut(body, page),
        _ => None,
    };
    #[cfg(debug_assertions)]
    if applied.is_some() && whole {
        let problem = Node::open(page.as_page()).map(|node| node.problem());
        assert_eq!(
            problem,
            Some(None),
            "record {} broke a whole node",
            change.kind
        );
    }
    applied.is_some()
}

/// Like [`apply`], but [`REBUILD`] lays out any node, for tests that need a
/// damaged one.
#[cfg(test)]
pub(crate) fn apply_unchecked(change: Change<'_>, page: &mut PageMut<'_>) -> bool {
    match change.kind {
        REBUILD => rebuild(Body(change.body), page, false).is_some(),
        _ => apply(change, page),
    }
}

fn rebuild(mut body: Body<'_>, page: &mut PageMut<'_>, checked: bool) -> Option<()> {
    let first = body.u64()?;
    let owner = u32::try_from(first & 0xFFFF_FFFF).ok()?;
    let owner = Owner::from_raw(owner)?;
    let level = short(usize::try_from(first >> 32 & 0xFFFF).ok()?);
    let count = first >> 48;
    let sibling = body.u64()?;
    let (low, high) = (body.u16()?, body.u16()?);
    body.zeros(4)?;
    let (low, high) = (body.take(low)?, body.take(high)?);
    let mut entries = Vec::new();
    for _ in 0..count {
        entries.push(body.entry()?);
    }
    body.end()?;
    let found = page.as_page();
    // A new page, or the root when it is split: it had no fences and gets
    // none, and two children one level below it had.
    if checked && found.page_type().is_some() {
        let old = Node::open(found)?;
        let children: Vec<u64> = entries
            .iter()
            .filter_map(|entry| entry.get(entry.len().checked_sub(8)?..))
            .map(|id| Body(id).u64().unwrap_or(0))
            .collect();
        let root = found.owner() == owner.raw()
            && old.low.is_empty()
            && old.high.is_empty()
            && low.is_empty()
            && high.is_empty()
            && sibling == 0
            && level == old.level() + 1
            && children.len() == 2
            && children[0] != children[1]
            && !children.contains(&found.page_id().get());
        if !root {
            return None;
        }
    }
    let kind = if level == 0 {
        PageType::BtreeLeaf
    } else {
        PageType::BtreeInner
    };
    page.set_kind(kind, owner);
    page.set_flags(0);
    lay(page, level, sibling, (low, high), entries.into_iter())?;
    let node = Node::open(page.as_page())?;
    (!checked || node.problem().is_none()).then_some(())
}

fn insert(mut body: Body<'_>, page: &mut PageMut<'_>) -> Option<()> {
    let index = body.u16()?;
    body.zeros(2)?;
    let entry = body.entry()?;
    body.end()?;
    let node = Node::open(page.as_page())?;
    let key = &entry[ENTRY..ENTRY + Body(entry).u16()?];
    // A misplaced entry would be durable damage.
    if node.search(key)? != Err(index)
        || node.side(key) != Side::Here
        || key.len() > MAX_KEY
        || entry.len() > ENTRY + MAX_ENTRY
        || !node.fits(2 + entry.len())?
        || node.level() > 0 && entry.len() != ENTRY + key.len() + 8
        // No page has ID 0, so no child either (broad review B1).
        || node.level() > 0 && entry[entry.len() - 8..].iter().all(|&b| b == 0)
    {
        return None;
    }
    if node.gap() < 2 + entry.len() {
        compact(page)?;
    }
    let node = Node::open(page.as_page())?;
    if node.gap() < 2 + entry.len() {
        return None;
    }
    let (count, at) = (node.count, node.heap.checked_sub(entry.len())?);
    page.put(at, entry);
    let slots = SLOTS + 2 * index..SLOTS + 2 * count;
    page.copy_within(slots.clone(), slots.start + 2);
    page.put_u16(slots.start, short(at));
    page.set_count(short(count + 1));
    page.set_free(short(at));
    Some(())
}

fn remove(mut body: Body<'_>, page: &mut PageMut<'_>) -> Option<()> {
    let index = body.u16()?;
    body.zeros(6)?;
    body.end()?;
    let node = Node::open(page.as_page())?;
    let (count, entry) = (node.count, node.removable(index)?.all());
    let garbage = usize::from(page.as_page().u16_at(GARBAGE)) + entry.len();
    page.copy_within(
        SLOTS + 2 * (index + 1)..SLOTS + 2 * count,
        SLOTS + 2 * index,
    );
    page.put_u16(SLOTS + 2 * (count - 1), 0);
    page.set_count(short(count - 1));
    page.put_u16(GARBAGE, short(garbage));
    Some(())
}

fn cut(mut body: Body<'_>, page: &mut PageMut<'_>) -> Option<()> {
    let (count, high) = (body.u16()?, body.u16()?);
    body.zeros(4)?;
    let sibling = body.u64()?;
    let high = body.take(high)?;
    body.end()?;
    let node = Node::open(page.as_page())?;
    let first = node.entry(count)?.key;
    // The right half lives on in a new sibling. Its low fence is a key of
    // this node, above the low fence.
    if count == 0
        || sibling == 0
        || sibling == node.page.page_id().get()
        || high.len() > MAX_KEY
        || node.page.compare(first, high) != Ordering::Equal
        || node.side(high) != Side::Here
        || node.page.compare(node.low.clone(), high) != Ordering::Less
    {
        return None;
    }
    relay(page, count, sibling, Some(high))
}

/// Puts the free space together.
fn compact(page: &mut PageMut<'_>) -> Option<()> {
    let node = Node::open(page.as_page())?;
    let (count, sibling) = (node.count, node.sibling().map_or(0, PageId::get));
    relay(page, count, sibling, None)
}

/// Lays out the first `count` entries again.
///
/// # Arguments
/// * `high` - a new high fence.
fn relay(page: &mut PageMut<'_>, count: usize, sibling: u64, high: Option<&[u8]>) -> Option<()> {
    let node = Node::open(page.as_page())?;
    let old = node.bytes(0..END);
    let (level, low) = (node.level(), &old[node.low.clone()]);
    let high = high.unwrap_or(&old[node.high.clone()]);
    let kept: Option<Vec<_>> = (0..count).map(|i| node.entry(i).map(|e| e.all())).collect();
    let kept = kept?;
    let entries = kept.into_iter().map(|at| &old[at]);
    lay(page, level, sibling, (low, high), entries)
}

/// Writes all of a node but the page header's type and owner.
fn lay<'a>(
    page: &mut PageMut<'_>,
    level: u16,
    sibling: u64,
    (low, high): (&[u8], &[u8]),
    entries: impl Iterator<Item = &'a [u8]>,
) -> Option<()> {
    page.fill(BODY, 0);
    page.put_u64(SIBLING, sibling);
    page.put_u16(LEVEL, level);
    let mut heap = END;
    for (field, fence) in [(LOW, low), (HIGH, high)] {
        if !fence.is_empty() {
            heap = heap.checked_sub(fence.len()).filter(|&at| at >= SLOTS)?;
            page.put(heap, fence);
            page.put_u16(field, short(heap));
            page.put_u16(field + 2, short(fence.len()));
        }
    }
    let mut slot = SLOTS;
    for entry in entries {
        heap = heap.checked_sub(entry.len()).filter(|&at| at >= slot + 2)?;
        page.put(heap, entry);
        page.put_u16(slot, short(heap));
        slot += 2;
    }
    page.set_count(short((slot - SLOTS) / 2));
    page.set_free(short(heap));
    Some(())
}

#[cfg(test)]
mod tests;
