// SPDX-License-Identifier: AGPL-3.0-only

//! Finding, changing and splitting (P1-A21).
//!
//! A descent holds one page at a time. While it waits for the next one,
//! nodes may be split, but a split only moves keys to the right, and no page
//! of a tree in use is ever freed: it follows the siblings until the key belongs into the
//! node. The root keeps its page ID for ever.
//!
//! A split is an atomic group of its own, made before the insert that needs
//! the room. So an operation on several trees changes one leaf of each.

use std::fmt;

use columnite_base::error::{SqlError, SqlState};
use columnite_base::id::{Lsn, PageId};
use columnite_buffer::access::Page;
use columnite_buffer::change::change_len;
use columnite_buffer::page::{BODY, Owner};
use columnite_buffer::pool::{ALLOCATION_PINS, Permit, Pin, Pool, PoolError, Writer};
use columnite_sys::Env;

use crate::node::{
    CUT, Contents, INSERT, MAX_ENTRY, MAX_KEY, Node, REBUILD, REMOVE, RM_BTREE, Side, cut_body,
    encode_entry, entries, entry_space, insert_body, remove_body,
};

/// Pins that [`Tree::leaf_with_room`] needs at most: a node and its parent or
/// second half, one more new page, and those of the allocation.
pub const SPLIT_PINS: usize = 3 + ALLOCATION_PINS;

/// Why an operation on a tree failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TreeError {
    /// The pool or the log.
    Pool(PoolError),
    /// This page is not the node that it should be.
    Damaged(PageId),
    /// The key or the entry is longer than a node can hold.
    TooLong,
}

impl fmt::Display for TreeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pool(e) => e.fmt(f),
            Self::Damaged(id) => write!(f, "B+tree page {} is damaged", id.get()),
            Self::TooLong => write!(
                f,
                "an index key is longer than {MAX_KEY} bytes, or a key and value longer than {MAX_ENTRY}"
            ),
        }
    }
}

impl std::error::Error for TreeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Pool(e) => Some(e),
            _ => None,
        }
    }
}

impl SqlError for TreeError {
    fn sqlstate(&self) -> SqlState {
        match self {
            Self::Pool(e) => e.sqlstate(),
            Self::Damaged(_) => SqlState::DATA_CORRUPTED,
            Self::TooLong => SqlState::PROGRAM_LIMIT_EXCEEDED,
        }
    }

    fn hint(&self) -> Option<&str> {
        match self {
            Self::Pool(e) => e.hint(),
            Self::Damaged(_) => Some(
                "run columnitectl check on the stopped database; restore from a backup if it finds damage",
            ),
            Self::TooLong => Some("shorten the indexed values"),
        }
    }
}

impl From<PoolError> for TreeError {
    fn from(e: PoolError) -> Self {
        Self::Pool(e)
    }
}

/// Why a change cannot be made to a page that was found earlier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// The node was split or filled meanwhile: look for it again.
    Restart,
    /// The page is damaged.
    Damaged(PageId),
}

/// Where an entry is or belongs in a leaf. It is right until the next change
/// of that leaf.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Place {
    index: usize,
    found: bool,
    page: PageId,
}

impl Place {
    /// `true` if the leaf has the key.
    #[must_use]
    pub const fn found(&self) -> bool {
        self.found
    }
}

/// A key and its value.
pub type KeyValue = (Vec<u8>, Vec<u8>);

/// Some entries in key order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Batch {
    /// Keys and values.
    pub entries: Vec<KeyValue>,
    /// Where to continue; `None` after the last entry of the tree.
    pub next: Option<Vec<u8>>,
    /// What was read is certain once the log is durable up to here.
    pub lsn: Lsn,
}

/// A split that did not happen.
enum Blocked {
    /// Somebody was faster, or there is room now.
    Restart,
    /// The parent has no room for an entry of this size.
    Parent(usize),
    Damaged(PageId),
}

/// A tree.
pub struct Tree<E: Env> {
    pool: Pool<E>,
    root: PageId,
    owner: Owner,
}

impl<E: Env> Clone for Tree<E> {
    fn clone(&self) -> Self {
        Self {
            pool: self.pool.clone(),
            ..*self
        }
    }
}

/// Rounds of [`Tree::leaf_with_room`] before it gives up. Each one splits,
/// or finds that another task did; a correct tree needs one per task that
/// takes the room first. A backstop for damage that no check foresaw.
const MAX_ROUNDS: usize = 1024;

/// Bytes of a [`REBUILD`] record besides the entries and fences.
const REBUILD_HEAD: usize = 24;

const fn log_len(body: usize) -> usize {
    match change_len(body) {
        Some(len) => len,
        None => 0,
    }
}

/// Log space of [`init_root`].
pub const INIT_LOG: usize = log_len(REBUILD_HEAD);

/// Log space of [`Tree::cut_end`].
pub const CUT_LOG: usize = log_len(8);

/// Log space of [`Tree::write`] and [`Tree::erase`] for an entry.
#[must_use]
pub const fn write_log(key: usize, value: usize) -> usize {
    log_len(8) + log_len(8 + key + value)
}

/// Makes a new page the root of an empty tree.
///
/// # Arguments
/// * `index` - the page's number in `w`.
pub fn init_root<E: Env>(w: &mut Writer<E>, index: usize, owner: Owner) {
    let empty = Contents {
        owner,
        level: 0,
        sibling: None,
        low: &[],
        high: &[],
        entries: Vec::new(),
    };
    w.init(index, RM_BTREE, REBUILD, &empty.body());
}

impl<E: Env> Tree<E> {
    /// A tree whose root [`init_root`] has made.
    #[must_use]
    pub const fn new(pool: Pool<E>, root: PageId, owner: Owner) -> Self {
        Self { pool, root, owner }
    }

    /// The page of its root.
    #[must_use]
    pub const fn root(&self) -> PageId {
        self.root
    }

    fn node<'a>(&self, page: Page<'a>) -> Result<Node<'a>, PageId> {
        let node = Node::open(page).filter(|_| page.owner() == self.owner.raw());
        node.ok_or(page.page_id())
    }

    /// Finds the place of a key in a leaf, when it is about to be changed.
    ///
    /// All places are found before the first change, because then nothing can
    /// fail any more.
    ///
    /// # Arguments
    /// * `page` - the page that [`Tree::leaf`] or [`Tree::leaf_with_room`]
    ///   found. Others may have changed it since.
    /// * `space` - what is needed, see [`entry_space`]; 0 to remove one.
    ///
    /// # Errors
    /// [`Refused::Restart`] if the page is not the leaf for this key any
    /// more, or has too little room; [`Refused::Damaged`] if a record that
    /// it allows would not apply.
    pub fn place(&self, page: Page<'_>, key: &[u8], space: usize) -> Result<Place, Refused> {
        let damaged = Refused::Damaged(page.page_id());
        let node = self.node(page).map_err(Refused::Damaged)?;
        // The root may have got a level more.
        if node.level() != 0 || node.side(key) != Side::Here {
            return Err(Refused::Restart);
        }
        // The questions that the records ask, see `node::apply`.
        if !node.fits(space).ok_or(damaged)? {
            return Err(Refused::Restart);
        }
        let found = node.search(key).ok_or(damaged)?;
        Ok(match found {
            Ok(index) => {
                node.removable(index).ok_or(damaged)?;
                Place {
                    index,
                    found: true,
                    page: page.page_id(),
                }
            }
            Err(index) => Place {
                index,
                found: false,
                page: page.page_id(),
            },
        })
    }

    /// Writes an entry, instead of one with the same key if there is one.
    ///
    /// # Arguments
    /// * `place` - of this key, with room for the entry, and no change of the
    ///   leaf since.
    ///
    /// # Panics
    /// If the key or the entry is longer than [`MAX_KEY`] or [`MAX_ENTRY`]
    /// bytes, if the place was found in another page or tree, or if the key
    /// is not where the place says. Nothing is logged then by this call.
    pub fn write(&self, w: &mut Writer<E>, index: usize, place: Place, key: &[u8], value: &[u8]) {
        assert!(
            key.len() <= MAX_KEY && key.len() + value.len() <= MAX_ENTRY,
            "an entry is longer than a tree allows"
        );
        self.check_place(w.page(index), place, Some(key));
        if place.found {
            self.erase(w, index, place);
        }
        let body = insert_body(place.index, key, value);
        w.change(index, RM_BTREE, INSERT, &body);
    }

    /// Removes the entry at a place that was found.
    ///
    /// # Panics
    /// If the key of the place was not found, or the place was found in
    /// another page or tree; also if the leaf has changed since, unless the
    /// entry at the place can still be removed.
    pub fn erase(&self, w: &mut Writer<E>, index: usize, place: Place) {
        assert!(place.found, "there is nothing to erase");
        self.check_place(w.page(index), place, None);
        w.change(index, RM_BTREE, REMOVE, &remove_body(place.index));
    }

    /// Stops a caller that mixed up places, before it logs anything.
    ///
    /// # Arguments
    /// * `key` - the key of the place.
    ///
    /// # Panics
    /// If `page` is not the one of the place or not of this tree, or `key`
    /// is not or does not belong where the place says.
    ///
    /// # Complexity
    /// O(log n) with a key.
    fn check_place(&self, page: Page<'_>, place: Place, key: Option<&[u8]>) {
        let node = self
            .node(page)
            .ok()
            .filter(|_| page.page_id() == place.page);
        let node = node.unwrap_or_else(|| panic!("a place of another page or tree"));
        if let Some(key) = key {
            let at = if place.found {
                Ok(place.index)
            } else {
                Err(place.index)
            };
            assert_eq!(node.search(key), Some(at), "the place is of another key");
        }
    }
}

/// The page that an entry of a leaf refers to, or `None` if it is damaged.
pub type Target = fn(&[u8], &[u8]) -> Option<PageId>;

/// The right end of a tree that nobody uses any more (P2-A10).
pub struct RightEnd<E: Env> {
    /// The lowest right node, all its children, and the nodes above that had
    /// nothing else. Each is there once.
    pub pages: Vec<PageId>,
    /// The node that stays, and where it has the entry of the end; `None` if
    /// the root is one of the pages.
    parent: Option<(Pin<E>, usize)>,
}

impl<E: Env> RightEnd<E> {
    /// The node that stays, to be changed by [`Tree::cut_end`]; `None` if
    /// nothing is left of the tree.
    #[must_use]
    pub fn parent(&self) -> Option<&Pin<E>> {
        self.parent.as_ref().map(|(pin, _)| pin)
    }
}

/// What a node on the way to the right end says.
enum Last {
    /// The number of its children, and the last one.
    Down(usize, PageId),
    /// All pages that it refers to.
    End(Vec<PageId>),
}

/// What to do next in a descent.
enum Step {
    Here,
    /// To this page on the same level, whose low fence is this.
    Right(PageId, Vec<u8>),
    Down(PageId),
}

impl<E: Env + Clone + 'static> Tree<E> {
    /// Finds the leaf for a key. Needs one pin.
    ///
    /// # Errors
    /// [`TreeError`], except [`TreeError::TooLong`].
    pub async fn leaf(&self, permit: &Permit<E>, key: &[u8]) -> Result<Pin<E>, TreeError> {
        self.descend(permit, key, 0).await
    }

    /// Finds the node of a level that a key belongs to.
    async fn descend(
        &self,
        permit: &Permit<E>,
        key: &[u8],
        target: u16,
    ) -> Result<Pin<E>, TreeError> {
        let root = permit.page(self.root).await?;
        self.descend_from(permit, root, key, target).await
    }

    /// Like [`Tree::descend`], from a node at or to the left of the path.
    async fn descend_from(
        &self,
        permit: &Permit<E>,
        mut pin: Pin<E>,
        key: &[u8],
        target: u16,
    ) -> Result<Pin<E>, TreeError> {
        let mut id = pin.read(|page| page.page_id())?;
        // Known but for the root: the level, and after a step to the right
        // the low fence. The fences of each node it steps right from rise,
        // and levels only fall, so no page comes twice.
        let (mut level, mut low) = (None, None);
        loop {
            let step = pin.read(|page| {
                let node = self.node(page).ok()?;
                let here = node.level();
                if here < target
                    || level.is_some_and(|level| level != here)
                    || low.as_ref().is_some_and(|low| *low != node.low())
                {
                    return None;
                }
                level = Some(here);
                match node.side(key) {
                    Side::Right if node.fences_rise() => {
                        Some(Step::Right(node.sibling()?, node.high()?))
                    }
                    Side::Left | Side::Right => None,
                    Side::Here if here == target => Some(Step::Here),
                    Side::Here => Some(Step::Down(node.child(node.floor(key)??)?)),
                }
            })?;
            match step.ok_or(TreeError::Damaged(id))? {
                Step::Here => return Ok(pin),
                Step::Right(next, fence) => (id, low) = (next, Some(fence)),
                Step::Down(next) => {
                    (id, low) = (next, None);
                    level = level.map(|level| level - 1);
                }
            }
            drop(pin);
            pin = permit.page(id).await?;
        }
    }

    /// Finds the leaf for a key and splits it until it has room. Needs
    /// [`SPLIT_PINS`].
    ///
    /// It allocates pages and takes credit, so the caller must hold neither
    /// an allocation nor credit. Others may take the room before the caller
    /// uses it: [`Tree::place`] tells.
    ///
    /// # Arguments
    /// * `key`, `value` - the key and the length of the value.
    ///
    /// # Errors
    /// [`TreeError`].
    pub async fn leaf_with_room(
        &self,
        permit: &Permit<E>,
        key: &[u8],
        value: usize,
    ) -> Result<Pin<E>, TreeError> {
        if key.len() > MAX_KEY || key.len() + value > MAX_ENTRY {
            return Err(TreeError::TooLong);
        }
        let space = entry_space(key.len(), value);
        let mut last = self.root;
        for _ in 0..MAX_ROUNDS {
            let pin = self.leaf(permit, key).await?;
            match pin.read(|page| (page.page_id(), self.place(page, key, space)))? {
                (_, Ok(_)) => return Ok(pin),
                // A split would find room and leave it as it is, for ever.
                (_, Err(Refused::Damaged(id))) => return Err(TreeError::Damaged(id)),
                (id, Err(Refused::Restart)) => last = id,
            }
            drop(pin);
            // From the leaf up to the lowest parent that has room.
            let (mut level, mut space) = (0, space);
            while let Some(more) = self.split(permit, key, level, space).await? {
                (level, space) = (level + 1, more);
            }
        }
        Err(TreeError::Damaged(last))
    }

    /// Splits the node of a level that a key belongs to, if it has too little
    /// room.
    ///
    /// # Returns
    /// The space that the parent needs first, if it is full as well.
    async fn split(
        &self,
        permit: &Permit<E>,
        key: &[u8],
        level: u16,
        space: usize,
    ) -> Result<Option<usize>, TreeError> {
        let left = self.descend(permit, key, level).await?;
        // The root stays the root.
        let is_root = left.read(|page| page.page_id())? == self.root;
        let (new, parent, bytes);
        if is_root {
            new = permit.allocate(2).await?;
            parent = None;
            bytes = 2 * log_len(REBUILD_HEAD + BODY.len())
                + log_len(REBUILD_HEAD + 2 * entry_space(MAX_KEY, 8));
        } else {
            new = permit.allocate(1).await?;
            // It covers all keys of the left node.
            parent = Some(self.descend(permit, key, level + 1).await?);
            bytes = log_len(REBUILD_HEAD + BODY.len())
                + log_len(16 + MAX_KEY)
                + log_len(8 + entry_space(MAX_KEY, 8));
        }
        let pins: Vec<_> = std::iter::once(&left).chain(&parent).collect();
        let credit = self.pool.credit_new(bytes, pins.len(), &new).await?;
        let ids = new.ids().to_vec();
        let done = self.pool.with_new(&pins, new, credit, |w| {
            // Others may have split it meanwhile, so all is decided now.
            let node = self.node(w.page(0)).map_err(Blocked::Damaged)?;
            let damaged = Blocked::Damaged(w.page(0).page_id());
            if node.level() != level || node.side(key) != Side::Here {
                return Err(Blocked::Restart);
            }
            // The same question as `place`'s, or they would disagree for ever.
            match node.fits(space) {
                Some(true) => return Err(Blocked::Restart),
                Some(false) => {}
                None => return Err(damaged),
            }
            // Its halves are new nodes, which must be whole. Splits are rare
            // and copy the node anyway.
            if node.problem().is_some() {
                return Err(damaged);
            }
            let Some(half) = Half::new(&node, key) else {
                return Err(damaged);
            };
            if is_root {
                let Some(kept) = entries(&node, 0..half.count) else {
                    return Err(damaged);
                };
                self.grow(w, level, &half, kept, (ids[0], ids[1]));
                Ok(())
            } else {
                self.split_below(w, level, &half, ids[0].get())
            }
        })?;
        match done {
            Ok(_) | Err(Blocked::Restart) => Ok(None),
            Err(Blocked::Damaged(id)) => Err(TreeError::Damaged(id)),
            Err(Blocked::Parent(space)) => Ok(Some(space)),
        }
    }

    /// Moves the halves of the root into two new pages, and makes it their
    /// parent.
    fn grow(
        &self,
        w: &mut Writer<E>,
        level: u16,
        half: &Half,
        kept: Vec<Vec<u8>>,
        (left, right): (PageId, PageId),
    ) {
        let left_node = Contents {
            owner: self.owner,
            level,
            sibling: Some(right),
            low: &[],
            high: &half.separator,
            entries: kept,
        };
        let root = Contents {
            owner: self.owner,
            level: level + 1,
            sibling: None,
            low: &[],
            high: &[],
            entries: vec![
                encode_entry(&[], &left.get().to_le_bytes()),
                encode_entry(&half.separator, &right.get().to_le_bytes()),
            ],
        };
        w.init(1, RM_BTREE, REBUILD, &left_node.body());
        w.init(2, RM_BTREE, REBUILD, &half.right(self.owner, level).body());
        w.change(0, RM_BTREE, REBUILD, &root.body());
    }

    /// Splits a node that has a parent, page 1 of `w`.
    fn split_below(
        &self,
        w: &mut Writer<E>,
        level: u16,
        half: &Half,
        first: u64,
    ) -> Result<(), Blocked> {
        let separator = &half.separator;
        let left = w.page(0).page_id();
        let parent = self.node(w.page(1)).map_err(Blocked::Damaged)?;
        let damaged = Blocked::Damaged(w.page(1).page_id());
        // Only splits change a range, and each holds the pool's turn to
        // allocate from before it looks for the parent until its group is
        // written. So the parent found under that turn covers the left node,
        // unless the tree is damaged. Merging or freeing nodes would have to
        // take the turn as well.
        if parent.level() != level + 1
            || parent.side(separator) != Side::Here
            || parent.problem().is_some()
        {
            return Err(damaged);
        }
        // The new entry comes right after that of the left node.
        let at = match parent.search(separator) {
            Some(Err(at)) if at > 0 && parent.child(at - 1) == Some(left) => at,
            _ => return Err(damaged),
        };
        let space = entry_space(separator.len(), 8);
        if !parent.fits(space).ok_or(damaged)? {
            return Err(Blocked::Parent(space));
        }
        let cut = cut_body(half.count, PageId::new(first), separator);
        w.init(2, RM_BTREE, REBUILD, &half.right(self.owner, level).body());
        w.change(0, RM_BTREE, CUT, &cut);
        let entry = insert_body(at, separator, &first.to_le_bytes());
        w.change(1, RM_BTREE, INSERT, &entry);
        Ok(())
    }

    /// Finds the right end of a tree that nobody uses any more, so that its
    /// pages can be given back. Needs one pin.
    ///
    /// # Arguments
    /// * `target` - if the entries of the leaves refer to pages, which are of
    ///   the same owner. These are given back with their leaf.
    ///
    /// # Errors
    /// [`TreeError`], except [`TreeError::TooLong`]. The pages at the end are
    /// only looked at if they are in memory.
    ///
    /// # Complexity
    /// Reads one node of each level.
    pub async fn right_end(
        &self,
        permit: &Permit<E>,
        target: Option<Target>,
    ) -> Result<RightEnd<E>, TreeError> {
        // Leaves without targets are not read: their parent names them.
        let lowest = u16::from(target.is_none());
        let (mut path, mut id, mut expected) = (Vec::new(), self.root, None);
        let mut pages = loop {
            let pin = permit.page(id).await?;
            let found = pin.read(|page| {
                let node = self.node(page).ok()?;
                let level = node.level();
                if expected.is_some_and(|expected| expected != level) {
                    return None;
                }
                expected = level.checked_sub(1);
                let last = if level > lowest {
                    let last = node.count().checked_sub(1)?;
                    Last::Down(node.count(), node.child(last)?)
                } else {
                    let refers = |index| match target {
                        _ if level > 0 => node.child(index),
                        None => None,
                        Some(target) => {
                            let entry = node.entry(index)?;
                            target(&node.bytes(entry.key), &node.bytes(entry.value))
                        }
                    };
                    let count = if level == 0 && target.is_none() {
                        0
                    } else {
                        node.count()
                    };
                    Last::End((0..count).map(refers).collect::<Option<_>>()?)
                };
                Some(last)
            })?;
            match found.ok_or(TreeError::Damaged(id))? {
                Last::Down(count, next) => {
                    path.push((id, count));
                    id = next;
                }
                Last::End(pages) => break pages,
            }
        };
        for &page in &pages {
            // One that is not in memory is believed.
            if let Some(pin) = permit.try_pin(page)
                && pin.read(|page| page.owner())? != self.owner.raw()
            {
                return Err(TreeError::Damaged(id));
            }
        }
        pages.push(id);
        let mut parent = None;
        while let Some((id, count)) = path.pop() {
            if count > 1 {
                parent = Some((permit.page(id).await?, count - 1));
                break;
            }
            pages.push(id);
        }
        let kept = path.iter().map(|&(id, _)| id);
        let mut all: Vec<u64> = kept.chain(pages.iter().copied()).map(PageId::get).collect();
        all.sort_unstable();
        // Page 1 is no page of a tree.
        if all[0] <= 1 || all.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(TreeError::Damaged(id));
        }
        Ok(RightEnd { pages, parent })
    }

    /// Takes the right end off the node that stays, in the group that gives
    /// the pages back.
    ///
    /// # Arguments
    /// * `index` - the number of [`RightEnd::parent`] in `w`.
    ///
    /// # Errors
    /// [`TreeError::Damaged`] if the end is not there. Nothing is logged then.
    pub fn cut_end(
        &self,
        w: &mut Writer<E>,
        index: usize,
        end: &RightEnd<E>,
    ) -> Result<(), TreeError> {
        let Some((_, at)) = end.parent else {
            return Ok(());
        };
        let page = w.page(index);
        let node = self.node(page).map_err(TreeError::Damaged)?;
        if at == 0 || node.count() != at + 1 || node.removable(at).is_none() {
            return Err(TreeError::Damaged(page.page_id()));
        }
        w.change(index, RM_BTREE, REMOVE, &remove_body(at));
        Ok(())
    }

    /// Looks for a key. Needs one pin.
    ///
    /// # Returns
    /// The value, and the position up to which the log must be durable before
    /// the answer is certain.
    ///
    /// # Errors
    /// [`TreeError`], except [`TreeError::TooLong`].
    pub async fn get(
        &self,
        permit: &Permit<E>,
        key: &[u8],
    ) -> Result<(Option<Vec<u8>>, Lsn), TreeError> {
        let pin = self.leaf(permit, key).await?;
        let read = pin.read(|page| {
            let node = Node::open(page)?;
            let value = match node.search(key)? {
                Ok(index) => Some(node.bytes(node.entry(index)?.value)),
                Err(_) => None,
            };
            Some((value, page.page_lsn()))
        })?;
        read.ok_or_else(|| damaged(&pin))
    }

    /// Reads a part of the entries from a key on, those of one leaf, in one
    /// step. Needs one pin.
    ///
    /// # Returns
    /// A batch. It can be empty although there is more: the leaf may be, or
    /// `from` lies behind its last entry. Only [`Batch::next`] tells the end.
    ///
    /// # Errors
    /// [`TreeError`], except [`TreeError::TooLong`].
    pub async fn scan(&self, permit: &Permit<E>, from: &[u8]) -> Result<Batch, TreeError> {
        let pin = self.leaf(permit, from).await?;
        let read = pin.read(|page| {
            let node = Node::open(page)?;
            let (Ok(first) | Err(first)) = node.search(from)?;
            let mut entries = Vec::with_capacity(node.count() - first);
            for index in first..node.count() {
                let entry = node.entry(index)?;
                entries.push((node.bytes(entry.key), node.bytes(entry.value)));
            }
            Some(Batch {
                entries,
                next: node.high(),
                lsn: page.page_lsn(),
            })
        })?;
        read.ok_or_else(|| damaged(&pin))
    }

    /// Looks for the first entry whose key is not less. Needs one pin.
    ///
    /// # Returns
    /// The entry, and the position up to which the log must be durable before
    /// the answer is certain.
    ///
    /// # Errors
    /// [`TreeError`], except [`TreeError::TooLong`].
    pub async fn ceiling(
        &self,
        permit: &Permit<E>,
        key: &[u8],
    ) -> Result<(Option<KeyValue>, Lsn), TreeError> {
        let (mut from, mut lsn) = (key.to_vec(), Lsn::ZERO);
        loop {
            let pin = self.leaf(permit, &from).await?;
            let read = pin.read(|page| {
                let node = Node::open(page)?;
                let (Ok(index) | Err(index)) = node.search(&from)?;
                lsn = lsn.max(page.page_lsn());
                if index == node.count() {
                    return Some((None, node.high()));
                }
                let entry = node.entry(index)?;
                Some((Some((node.bytes(entry.key), node.bytes(entry.value))), None))
            })?;
            match read.ok_or_else(|| damaged(&pin))? {
                // Nothing more in this leaf.
                (None, Some(next)) => from = next,
                (found, _) => return Ok((found, lsn)),
            }
        }
    }

    /// Looks for the last entry whose key is not greater. Needs one pin.
    ///
    /// Only for a tree from which nothing is ever removed: it looks into one
    /// leaf, and there is no way back to the one before.
    ///
    /// # Returns
    /// The entry, and the position up to which the log must be durable before
    /// the answer is certain.
    ///
    /// # Errors
    /// [`TreeError`], except [`TreeError::TooLong`].
    pub async fn floor(
        &self,
        permit: &Permit<E>,
        key: &[u8],
    ) -> Result<(Option<KeyValue>, Lsn), TreeError> {
        let pin = self.leaf(permit, key).await?;
        let read = pin.read(|page| {
            let node = Node::open(page)?;
            let found = match node.floor(key)? {
                Some(index) => {
                    let entry = node.entry(index)?;
                    Some((node.bytes(entry.key), node.bytes(entry.value)))
                }
                None => None,
            };
            Some((found, page.page_lsn()))
        })?;
        read.ok_or_else(|| damaged(&pin))
    }

    /// Writes an entry, instead of one with the same key if there is one.
    /// Needs [`SPLIT_PINS`].
    ///
    /// # Returns
    /// The end of its records. It is acknowledged when the log is durable up
    /// to there.
    ///
    /// # Errors
    /// [`TreeError`].
    pub async fn put(
        &self,
        permit: &Permit<E>,
        key: &[u8],
        value: &[u8],
    ) -> Result<Lsn, TreeError> {
        let space = entry_space(key.len(), value.len());
        loop {
            let pin = self.leaf_with_room(permit, key, value.len()).await?;
            let bytes = write_log(key.len(), value.len());
            let credit = self.pool.credit(bytes, 1).await?;
            let done = self.pool.with_write(&[&pin], credit, |w| {
                let place = self.place(w.page(0), key, space)?;
                self.write(w, 0, place, key, value);
                Ok(())
            })?;
            match done {
                Ok(((), end)) => return Ok(end.unwrap_or_default()),
                Err(Refused::Restart) => {}
                Err(Refused::Damaged(id)) => return Err(TreeError::Damaged(id)),
            }
        }
    }

    /// Removes an entry. Needs one pin.
    ///
    /// # Returns
    /// Whether there was one, and the position up to which the log must be
    /// durable before the answer is certain.
    ///
    /// # Errors
    /// [`TreeError`], except [`TreeError::TooLong`].
    pub async fn delete(&self, permit: &Permit<E>, key: &[u8]) -> Result<(bool, Lsn), TreeError> {
        loop {
            let pin = self.leaf(permit, key).await?;
            let credit = self.pool.credit(log_len(8), 1).await?;
            let done = self.pool.with_write(&[&pin], credit, |w| {
                let place = self.place(w.page(0), key, 0)?;
                if place.found {
                    self.erase(w, 0, place);
                }
                // Without a change its absence rests on the last one.
                Ok((place.found, w.page(0).page_lsn()))
            })?;
            match done {
                Ok(((found, lsn), end)) => return Ok((found, end.unwrap_or(lsn))),
                Err(Refused::Restart) => {}
                Err(Refused::Damaged(id)) => return Err(TreeError::Damaged(id)),
            }
        }
    }
}

fn damaged<E: Env>(pin: &Pin<E>) -> TreeError {
    pin.read(|page| page.page_id())
        .map_or_else(TreeError::Pool, TreeError::Damaged)
}

/// The right half of a node.
struct Half {
    /// Entries that stay in the left one.
    count: usize,
    separator: Vec<u8>,
    entries: Vec<Vec<u8>>,
    sibling: Option<PageId>,
    high: Vec<u8>,
}

impl Half {
    /// Decides how to split a node, see [`Node::split_point`].
    fn new(node: &Node<'_>, key: &[u8]) -> Option<Self> {
        let count = node.split_point(key)?;
        Some(Self {
            count,
            separator: node.bytes(node.entry(count)?.key),
            entries: entries(node, count..node.count())?,
            sibling: node.sibling(),
            high: node.high().unwrap_or_default(),
        })
    }

    fn right(&self, owner: Owner, level: u16) -> Contents<'_> {
        Contents {
            owner,
            level,
            sibling: self.sibling,
            low: &self.separator,
            high: &self.high,
            entries: self.entries.clone(),
        }
    }
}

#[cfg(test)]
mod tests;
