// SPDX-License-Identifier: AGPL-3.0-only

//! Finding and allocating pages through the mapping (P1-A20).

use std::future::poll_fn;
use std::rc::Rc;
use std::task::Poll;

use columnite_base::id::{PageId, Slot};
use columnite_sys::Env;
use columnite_wal::writer::{UndoSpace, WalCredit};

use super::{Permit, Permitted, Pin, Pool, PoolError, Waiter};
use crate::change::change_len;
use crate::mapping::{
    self, END, END_SLOT, FANOUT, ROOT_LEVEL, SPACE, counters, counters_body, entry, node,
    root_slot, set_body, space_slot,
};
use crate::page::PAGE_SIZE;

/// The most pages that an operation can allocate.
pub const MAX_NEW: usize = 64;
/// Pins that [`Permit::allocate`] needs in addition to those of the new
/// pages: the space page, and on each level of the mapping up to two.
pub const ALLOCATION_PINS: usize = 6;

/// The right to allocate, for one at a time.
struct Turn<E: Env>(Pool<E>, Rc<Permitted<E>>);

impl<E: Env> Drop for Turn<E> {
    fn drop(&mut self) {
        self.1.allocating.set(false);
        self.0.with(|state| {
            state.allocating = false;
            state.wake.extend(state.turns.first());
        });
    }
}

/// A mapping page that an allocation changes.
pub(super) struct Node<E: Env> {
    id: PageId,
    pub(super) pin: Pin<E>,
    pub(super) fresh: bool,
    /// Bodies of its records.
    pub(super) runs: Vec<[u8; 8]>,
}

/// New pages for one operation ([`Permit::allocate`]). Nothing has happened
/// to the database until [`Pool::with_new`]. Dropping it frees the IDs.
pub struct Allocation<E: Env> {
    first: u64,
    pub(super) pages: Vec<Pin<E>>,
    pub(super) space: Pin<E>,
    pub(super) counters: [u8; 16],
    pub(super) nodes: Vec<Node<E>>,
    /// Ends last, when the new pages have vanished from the pool.
    _turn: Turn<E>,
}

impl<E: Env> Allocation<E> {
    /// The IDs of the new pages are this one and those that follow.
    #[must_use]
    pub const fn first(&self) -> PageId {
        PageId::new(self.first)
    }

    /// How many new pages there are.
    #[must_use]
    #[expect(clippy::len_without_is_empty, reason = "there is at least one")]
    pub const fn len(&self) -> usize {
        self.pages.len()
    }

    /// Bytes of its records, and the number of existing pages they change.
    fn cost(&self) -> (usize, usize) {
        let len = |body| change_len(body).unwrap_or(0);
        let nodes = self.nodes.iter().map(|node| {
            let init = if node.fresh { len(0) } else { 0 };
            init + node.runs.len() * len(8)
        });
        let old = self.nodes.iter().filter(|node| !node.fresh).count();
        (len(16) + nodes.sum::<usize>(), 1 + old)
    }
}

impl<E: Env> Pool<E> {
    /// Like [`Pool::credit`], for an operation that also allocates pages.
    ///
    /// # Errors
    /// Those of [`Pool::credit`].
    pub async fn credit_new(
        &self,
        bytes: usize,
        pages: usize,
        new: &Allocation<E>,
    ) -> Result<WalCredit<E>, PoolError> {
        let (more, old) = new.cost();
        self.credit(bytes + more, pages + old).await
    }

    /// Like [`Pool::credit_in`], for an operation that also allocates pages.
    /// Only the records of the operation itself can be reversed.
    ///
    /// # Errors
    /// Those of [`Pool::credit_in`].
    pub async fn credit_new_in(
        &self,
        space: &UndoSpace<E>,
        bytes: usize,
        pages: usize,
        new: &Allocation<E>,
        undo: u64,
    ) -> Result<WalCredit<E>, PoolError> {
        let (more, old) = new.cost();
        self.credit_in(space, bytes + more, pages + old, undo).await
    }

    /// Makes sure that the file has durable space for this many bytes. Only
    /// the one whose turn it is may call it.
    async fn reserve(&self, bytes: u64) -> Result<(), PoolError> {
        let target = bytes.next_multiple_of(self.0.config.grow_by);
        self.with(|state| state.growth.failed = None);
        poll_fn(|cx| {
            self.with(|state| {
                if let Err(e) = state.check() {
                    return Poll::Ready(Err(e));
                }
                if state.growth.durable >= bytes {
                    return Poll::Ready(Ok(()));
                }
                // A growth that a dropped call asked for, and that was larger,
                // does not answer this one.
                if state.growth.failed.take().is_some_and(|to| to <= target) {
                    state.growth.wanted = None;
                    // A file that is too large is a limit, like the format's
                    // (review 7B).
                    return Poll::Ready(Err(if state.growth.too_large {
                        PoolError::NoMorePages
                    } else {
                        PoolError::Full
                    }));
                }
                state.growth.wanted = Some(target);
                state.growth.waiting = Some(cx.waker().clone());
                state.wake.append(&mut state.writers);
                Poll::Pending
            })
        })
        .await
    }
}

impl<E: Env + Clone + 'static> Permit<E> {
    /// Pins a page, and reads it if it is not in memory. Needs one pin.
    ///
    /// # Errors
    /// [`PoolError::Unmapped`] if there is no such page;
    /// [`PoolError::Mapping`], [`PoolError::Page`], [`PoolError::AheadOfLog`]
    /// and [`PoolError::Io`] if it cannot be read; [`PoolError`] of a pool
    /// that has stopped.
    ///
    /// # Panics
    /// If the permit has no pin left.
    pub async fn page(&self, id: PageId) -> Result<Pin<E>, PoolError> {
        if !(1..END).contains(&id.get()) {
            return Err(PoolError::Unmapped(id));
        }
        let found = self.find(0, id.get()).await?;
        found.ok_or(PoolError::Unmapped(id))
    }

    /// Pins page `number` of a level of the mapping; those of level 0 are the
    /// pages that are mapped. `None` if it does not exist.
    ///
    /// Holds one pin at a time. A slot stays right without it, because
    /// entries never change.
    async fn find(&self, level: u8, number: u64) -> Result<Option<Pin<E>>, PoolError> {
        let id = |l: u8| match (l, number / FANOUT.pow(u32::from(l - level))) {
            (0, number) => PageId::new(number),
            (l, number) => node(l, number),
        };
        // The lowest one on the path that is in memory.
        let mut at = level;
        let mut pin = loop {
            if let Some(pin) = self.pin_cached(id(at)) {
                break pin;
            }
            if at == ROOT_LEVEL {
                break self.load(id(at), root_slot()).await?;
            }
            at += 1;
        };
        while at > level {
            let parent = id(at);
            at -= 1;
            let index = number / FANOUT.pow(u32::from(at - level)) % FANOUT;
            let found = pin.read(|page| entry(page, index))?;
            let Some(slot) = found.map_err(|()| PoolError::Mapping(parent))? else {
                return Ok(None);
            };
            drop(pin);
            pin = self.load(id(at), slot).await?;
        }
        Ok(Some(pin))
    }

    /// The slot that the mapping gives a page, also one of the mapping.
    /// Holds one pin at a time.
    ///
    /// # Returns
    /// `None` if it is not mapped.
    ///
    /// # Errors
    /// [`PoolError::Mapping`] if a page of the mapping is not intact; those
    /// of reading.
    pub(crate) async fn mapped(&self, id: PageId) -> Result<Option<Slot>, PoolError> {
        if id == SPACE {
            return Ok(Some(space_slot()));
        }
        let (level, number) = match mapping::parse_node(id) {
            Some((ROOT_LEVEL, 0)) => return Ok(Some(root_slot())),
            Some((level, number)) if level < ROOT_LEVEL => (level, number),
            None if (1..END).contains(&id.get()) => (0, id.get()),
            Some(_) | None => return Ok(None),
        };
        let Some(parent) = self.find(level + 1, number / FANOUT).await? else {
            return Ok(None);
        };
        let parent_id = node(level + 1, number / FANOUT);
        let found = parent.read(|page| entry(page, number % FANOUT))?;
        found.map_err(|()| PoolError::Mapping(parent_id))
    }

    /// The first page ID and the first slot that are not given out yet, from
    /// the space page. Takes one pin while it reads.
    ///
    /// # Errors
    /// [`PoolError::Mapping`] if the space page is not intact; those of
    /// reading it.
    ///
    /// # Panics
    /// If the permit has no pin left.
    pub async fn counters(&self) -> Result<(u64, u64), PoolError> {
        let space = match self.pin_cached(SPACE) {
            Some(pin) => pin,
            None => self.load(SPACE, space_slot()).await?,
        };
        space.read(counters)?.ok_or(PoolError::Mapping(SPACE))
    }

    /// Creates pages with consecutive IDs, for [`Pool::with_new`].
    ///
    /// Waits until nobody else allocates. So an operation allocates once, for
    /// everything that it needs, before it takes credit. It may hold pins,
    /// but must look again whether those pages have changed.
    ///
    /// # Arguments
    /// * `count` - 1 to [`MAX_NEW`]. The permit needs as many pins and
    ///   [`ALLOCATION_PINS`] more.
    ///
    /// # Errors
    /// [`PoolError::Full`] if the disk is full, [`PoolError::NoMorePages`] if
    /// the IDs or slots are used up; otherwise those
    /// of [`Permit::page`].
    ///
    /// # Panics
    /// If `count` is out of range or the permit has too few pins left.
    pub async fn allocate(&self, count: usize) -> Result<Allocation<E>, PoolError> {
        assert!((1..=MAX_NEW).contains(&count), "{count} new pages");
        // It would wait for itself for ever (review 7B).
        assert!(
            !self.0.allocating.get(),
            "a second allocation while the permit's first one lives"
        );
        let pool = &self.0.pool;
        let mut waiter = Waiter::new(pool, |state| &mut state.turns);
        poll_fn(|cx| {
            waiter.poll(cx, |state, _| {
                (!std::mem::replace(&mut state.allocating, true)).then_some(Ok(()))
            })
        })
        .await?;
        let turn = Turn(pool.clone(), Rc::clone(&self.0));
        self.0.allocating.set(true);

        let space = match self.pin_cached(SPACE) {
            Some(pin) => pin,
            None => self.load(SPACE, space_slot()).await?,
        };
        let found = space.read(counters)?;
        let (first, first_slot) = found.ok_or(PoolError::Mapping(SPACE))?;
        // A space page that passes its checksum may still give out a slot in
        // use, which a new page would overwrite (broad review B1).
        if first > 1 && self.highest(first - 1).await? >= first_slot {
            return Err(PoolError::Mapping(SPACE));
        }
        let end = first + count as u64;
        if end > END || first_slot + count as u64 > END_SLOT {
            return Err(PoolError::NoMorePages);
        }
        // The new pages get the first slots, and new mapping pages the next.
        let mut slot = first_slot + count as u64;
        let mut nodes = Vec::new();
        let mut id = first;
        while id < end {
            let leaf = self.node(&mut nodes, id / FANOUT, &mut slot).await?;
            let index = id % FANOUT;
            let run = (FANOUT - index).min(end - id);
            map(&mut nodes[leaf], index, run, first_slot + (id - first))?;
            id += run;
        }
        if slot > END_SLOT {
            return Err(PoolError::NoMorePages);
        }
        pool.reserve(slot * PAGE_SIZE as u64).await?;
        let mut pages = Vec::with_capacity(count);
        for n in 0..count as u64 {
            pages.push(self.fresh(PageId::new(first + n), first_slot + n).await?);
        }
        Ok(Allocation {
            first,
            pages,
            space,
            counters: counters_body(end, slot),
            nodes,
            _turn: turn,
        })
    }

    /// The highest slot in use, given the last page that was allocated.
    ///
    /// Slots are given out in order, and the new pages of the mapping get
    /// the slots after the new pages; so it is the slot of that page, of its
    /// leaf or of the page above that. A part of the path that is not mapped
    /// counts nothing: a database made for tests may begin at a high ID.
    /// Holds one pin at a time.
    ///
    /// # Errors
    /// [`PoolError::Mapping`] if a page of the mapping is not intact; those
    /// of reading.
    ///
    /// # Complexity
    /// Three entries, on pages that the allocation reads anyway.
    async fn highest(&self, last: u64) -> Result<u64, PoolError> {
        let root = node(ROOT_LEVEL, 0);
        let mut pin = match self.pin_cached(root) {
            Some(pin) => pin,
            None => self.load(root, root_slot()).await?,
        };
        let mut high = 0;
        for level in (0..ROOT_LEVEL).rev() {
            let below = FANOUT.pow(u32::from(level));
            let parent = node(level + 1, last / (below * FANOUT));
            let found = pin.read(|page| entry(page, last / below % FANOUT))?;
            let Some(slot) = found.map_err(|()| PoolError::Mapping(parent))? else {
                break;
            };
            high = high.max(slot.get());
            if level == 0 {
                break;
            }
            drop(pin);
            let child = node(level, last / below);
            pin = match self.pin_cached(child) {
                Some(pin) => pin,
                None => self.load(child, slot).await?,
            };
        }
        Ok(high)
    }

    async fn fresh(&self, id: PageId, slot: u64) -> Result<Pin<E>, PoolError> {
        let slot = Slot::new(slot).ok_or(PoolError::NoMorePages)?;
        match self.create(id, slot).await {
            // An unused ID is in use.
            Err(PoolError::InUse(id)) => Err(PoolError::Mapping(id)),
            created => created,
        }
    }

    /// Finds or creates a leaf of the mapping.
    ///
    /// # Returns
    /// Its place in `nodes`.
    async fn node(
        &self,
        nodes: &mut Vec<Node<E>>,
        leaf: u64,
        slot: &mut u64,
    ) -> Result<usize, PoolError> {
        // The lowest one on the path that exists.
        let (mut level, mut number) = (1, leaf);
        let mut missing = Vec::new();
        let mut at = loop {
            let id = node(level, number);
            if let Some(at) = nodes.iter().position(|n| n.id == id) {
                break at;
            }
            if let Some(pin) = self.find(level, number).await? {
                nodes.push(Node {
                    id,
                    pin,
                    fresh: false,
                    runs: Vec::new(),
                });
                break nodes.len() - 1;
            }
            missing.push((id, number));
            level += 1;
            number /= FANOUT;
        };
        while let Some((id, number)) = missing.pop() {
            if *slot >= END_SLOT {
                return Err(PoolError::NoMorePages);
            }
            map(&mut nodes[at], number % FANOUT, 1, *slot)?;
            nodes.push(Node {
                id,
                pin: self.fresh(id, *slot).await?,
                fresh: true,
                runs: Vec::new(),
            });
            *slot += 1;
            at = nodes.len() - 1;
        }
        Ok(at)
    }
}

/// Plans entries of a mapping page, which must be free.
fn map<E: Env>(node: &mut Node<E>, index: u64, count: u64, slot: u64) -> Result<(), PoolError> {
    let free = node.fresh
        || node
            .pin
            .read(|page| (index..index + count).all(|i| mapping::entry(page, i) == Ok(None)))?;
    if !free {
        return Err(PoolError::Mapping(node.id));
    }
    node.runs.push(set_body(index, count, slot));
    Ok(())
}
