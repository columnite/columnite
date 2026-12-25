// SPDX-License-Identifier: AGPL-3.0-only

//! Finding and allocating pages through the mapping (P1-A20), and giving them
//! back (P2-A10).

use std::future::poll_fn;
use std::rc::Rc;
use std::task::Poll;

use columnite_base::id::{PageId, Slot};
use columnite_sys::Env;
use columnite_wal::writer::{UndoSpace, WalCredit};

use super::{Frame, Permit, Permitted, Pin, Pool, PoolError, Waiter};
use crate::access::Page;
use crate::change::change_len;
use crate::mapping::{
    self, COUNTERS, END, END_SLOT, FANOUT, FreeList, GIVE, INIT, LIST, LIST_IDS, POP, PUSH,
    ROOT_LEVEL, SET, SPACE, TAKE, counters, counters_body, entry, first_list, node, numbers,
    root_slot, set_body, space_slot,
};
use crate::page::{PAGE_SIZE, PageError, PageType};

/// The most pages that an operation can allocate.
pub const MAX_NEW: usize = 64;
/// Pins that [`Permit::allocate`] needs in addition to those of the new
/// pages: the space page, and on each level of the mapping up to two. An
/// allocation from the list of free pages needs fewer.
pub const ALLOCATION_PINS: usize = 6;
/// Pins that [`Permit::give_back`] needs: the space page, the first list page
/// and a new one.
pub const RELEASE_PINS: usize = 3;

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
struct Node<E: Env> {
    id: PageId,
    pin: Pin<E>,
    fresh: bool,
    /// Bodies of its records.
    runs: Vec<[u8; 8]>,
}

/// A record of the mapping.
pub(super) struct Step {
    /// Its page, in [`Mapped::pins`].
    pub(super) page: usize,
    pub(super) kind: u8,
    pub(super) body: Vec<u8>,
    /// The page starts from empty.
    pub(super) init: bool,
}

/// What an operation changes in the mapping and the list of free pages.
pub(super) struct Mapped<E: Env> {
    /// The space page is the first one.
    pub(super) pins: Vec<Pin<E>>,
    /// In the order of the log.
    pub(super) steps: Vec<Step>,
    /// Ends last, when the new pages have vanished from the pool.
    _turn: Turn<E>,
}

impl<E: Env> Mapped<E> {
    /// Whether a page becomes one of the mapping or the list by this.
    pub(super) fn is_new(&self, page: usize) -> bool {
        self.steps.iter().any(|step| step.page == page && step.init)
    }

    fn step(&mut self, page: usize, kind: u8, body: Vec<u8>) {
        let init = matches!(kind, INIT | LIST);
        let step = Step {
            page,
            kind,
            body,
            init,
        };
        self.steps.push(step);
    }

    /// Bytes of the records, and the number of existing pages they change.
    fn cost(&self) -> (usize, usize) {
        let lens = self.steps.iter().map(|step| change_len(step.body.len()));
        let old =
            |&page: &usize| self.steps.iter().any(|step| step.page == page) && !self.is_new(page);
        let old = (0..self.pins.len()).filter(old).count();
        (lens.map(|len| len.unwrap_or(0)).sum(), old)
    }
}

/// New pages for one operation ([`Permit::allocate`]). Nothing has happened
/// to the database until [`Pool::with_new`]. Dropping it frees the IDs.
pub struct Allocation<E: Env> {
    ids: Vec<PageId>,
    pub(super) pages: Vec<Pin<E>>,
    pub(super) mapped: Mapped<E>,
}

impl<E: Env> Allocation<E> {
    /// The ID of a new page. They are in no order.
    ///
    /// # Panics
    /// If there are not so many.
    #[must_use]
    pub fn id(&self, index: usize) -> PageId {
        self.ids[index]
    }

    /// The IDs of all new pages.
    #[must_use]
    pub fn ids(&self) -> &[PageId] {
        &self.ids
    }

    /// How many new pages there are.
    #[must_use]
    #[expect(clippy::len_without_is_empty, reason = "there is at least one")]
    pub const fn len(&self) -> usize {
        self.pages.len()
    }
}

/// Pages that an operation gives back ([`Permit::give_back`]). Nothing has
/// happened to the database until [`Pool::with_release`].
pub struct Release<E: Env> {
    pub(super) mapped: Mapped<E>,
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
        let (more, old) = new.mapped.cost();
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
        let (more, old) = new.mapped.cost();
        self.credit_in(space, bytes + more, pages + old, undo).await
    }

    /// Like [`Pool::credit`], for an operation that also gives pages back.
    ///
    /// # Errors
    /// Those of [`Pool::credit`].
    pub async fn credit_release(
        &self,
        bytes: usize,
        pages: usize,
        release: &Release<E>,
    ) -> Result<WalCredit<E>, PoolError> {
        let (more, old) = release.mapped.cost();
        self.credit(bytes + more, pages + old).await
    }

    /// Puts fewer IDs on each list page, so that a test reaches a second one.
    ///
    /// # Arguments
    /// * `ids` - at least as many as an operation allocates, at most
    ///   [`LIST_IDS`]. The same for the whole life of the database, or more.
    pub fn limit_list(&self, ids: usize) {
        self.with(|state| state.list_ids = ids.clamp(1, LIST_IDS));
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
        let space = self.space().await?;
        space.read(counters)?.ok_or(PoolError::Mapping(SPACE))
    }

    async fn space(&self) -> Result<Pin<E>, PoolError> {
        match self.pin_cached(SPACE) {
            Some(pin) => Ok(pin),
            None => self.load(SPACE, space_slot()).await,
        }
    }

    /// How many pages are free. Holds one pin at a time.
    ///
    /// # Errors
    /// [`PoolError::Mapping`] if the space page or the first list page is
    /// damaged; those of reading.
    ///
    /// # Panics
    /// If the permit has no pin left.
    pub async fn free_count(&self) -> Result<u64, PoolError> {
        // Others may use the list meanwhile, and the first page of it for
        // something else.
        loop {
            let first = self.space().await?.read(first_list)?;
            let Some(id) = first.map(PageId::new) else {
                return Ok(0);
            };
            let count = match self.list_page(id).await {
                Ok(list) => list.read(|page| {
                    let list = FreeList::open(page)?;
                    Some(1 + list.count() as u64 + list.behind())
                })?,
                Err(PoolError::Mapping(_) | PoolError::InUse(_)) => None,
                Err(e) => return Err(e),
            };
            if self.space().await?.read(first_list)? == first {
                return count.ok_or(PoolError::Mapping(id));
            }
        }
    }

    /// The IDs of all free pages, for tests and tools. Nobody may allocate or
    /// give back meanwhile. Holds one pin at a time.
    ///
    /// # Errors
    /// [`PoolError::Mapping`] if the list is damaged; those of reading.
    ///
    /// # Complexity
    /// O(free pages), and one page read for each 2,000 of them.
    pub async fn free_pages(&self) -> Result<Vec<PageId>, PoolError> {
        let space = self.space().await?;
        let mut next = space.read(first_list)?;
        drop(space);
        let (mut ids, mut left) = (Vec::new(), None);
        while let Some(id) = next {
            let id = PageId::new(id);
            let list = self.list_page(id).await?;
            let behind;
            (next, behind) = list.read(|page| {
                let list = FreeList::open(page);
                ids.push(id);
                ids.extend(list.iter().flat_map(|l| l.ids(0)).map(PageId::new));
                list.map_or((None, 0), |l| (l.next(), ids.len() as u64 + l.behind()))
            })?;
            // Also ends a list that is a ring.
            if *left.get_or_insert(behind) != behind {
                return Err(PoolError::Mapping(id));
            }
        }
        Ok(ids)
    }

    /// Pins an intact page of the list of free pages.
    async fn list_page(&self, id: PageId) -> Result<Pin<E>, PoolError> {
        let pin = match self.page(id).await {
            Err(PoolError::Unmapped(_)) => return Err(PoolError::Mapping(id)),
            found => found?,
        };
        let is_list = pin.read(|page| FreeList::open(page).is_some())?;
        is_list.then_some(pin).ok_or(PoolError::Mapping(id))
    }

    /// Waits until nobody else allocates or gives back.
    async fn turn(&self) -> Result<Turn<E>, PoolError> {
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
        Ok(turn)
    }

    /// Pins a free page, whatever is in it, so that it can start from empty.
    /// It stays as it is until the group.
    async fn reuse(&self, id: PageId, slot: Slot) -> Result<Pin<E>, PoolError> {
        loop {
            if let Some(pin) = self.pin_cached(id) {
                return Ok(pin);
            }
            match self.create(id, slot).await {
                // Somebody who has given up had asked for it, and it is still
                // being read. Whether that succeeds does not matter.
                Err(PoolError::InUse(_)) => {
                    if let Err(PoolError::InUse(id)) = self.load(id, slot).await {
                        return Err(PoolError::Mapping(id));
                    }
                }
                created => return created,
            }
        }
    }

    /// Whether a page that the list of free pages names, or a dropped tree,
    /// can be what they say. It is not if its owner is in use, or if it is a
    /// list page (P2-A14). One that was never written or is torn may be free,
    /// but not if its slot is that of another page: the mapping is damaged
    /// then.
    ///
    /// # Arguments
    /// * `end` - the next slot to be given out.
    ///
    /// # Errors
    /// [`PoolError::Io`], which says nothing about the page; those of a pool
    /// that has stopped or has no memory;
    /// [`PoolError::Mapping`] if somebody is creating the page.
    async fn seems_free(&self, id: PageId, slot: Slot, end: u64) -> Result<bool, PoolError> {
        if slot.get() >= end {
            return Ok(false);
        }
        let pin = match self.pin_cached(id) {
            Some(pin) => pin,
            None => match self.load(id, slot).await {
                Ok(pin) => pin,
                Err(PoolError::Page {
                    error: PageError::WrongPage { .. },
                    ..
                }) => return Ok(false),
                Err(PoolError::Page { .. } | PoolError::AheadOfLog { .. }) => {
                    // Another page there may not be written yet. This is rare,
                    // so all frames may be looked at.
                    let is_other = |frame: &Frame| frame.slot == slot && frame.id != id;
                    return Ok(self.0.pool.with(|state| {
                        let mut frames = state.table.values().map(|&at| &state.frames[at]);
                        !frames.any(is_other)
                    }));
                }
                Err(PoolError::InUse(id)) => return Err(PoolError::Mapping(id)),
                Err(e) => return Err(e),
            },
        };
        let found = |page: Page<'_>| (page.owner(), page.page_type());
        let (owner, kind) = pin.read(found)?;
        let is_used = self.0.pool.with(|state| state.owners.contains(&owner));
        Ok(!is_used && kind != Some(PageType::FreeList))
    }

    /// Takes pages from the list of free pages.
    ///
    /// # Arguments
    /// * `count` - how many are wanted.
    ///
    /// # Returns
    /// Their IDs and slots: fewer than wanted only if the list is empty then.
    async fn take(
        &self,
        mapped: &mut Mapped<E>,
        count: usize,
    ) -> Result<Vec<(PageId, Slot)>, PoolError> {
        let mut ids = Vec::new();
        let space = |page: Page<'_>| (counters(page), first_list(page));
        let (counters, mut next) = mapped.pins[0].read(space)?;
        let (end, _) = counters.ok_or(PoolError::Mapping(SPACE))?;
        while let Some(first) = next.filter(|_| ids.len() < count) {
            let first = PageId::new(first);
            // The second one has enough: all but the first are full.
            let damaged = PoolError::Mapping(first);
            let list = self.list_page(first).await?;
            let wanted = count - ids.len();
            let (found, behind) = list
                .read(|page| {
                    let list = FreeList::open(page)?;
                    let from = list.count().saturating_sub(wanted);
                    Some((list.ids(from).collect::<Vec<_>>(), list.next()))
                })?
                .ok_or_else(|| damaged.clone())?;
            // Nothing twice, or one frame would be two pages.
            let is_free = |id: u64| (2..end).contains(&id) && !ids.contains(&PageId::new(id));
            let mut all = found.clone();
            all.push(first.get());
            all.sort_unstable();
            let uses_all = found.len() < wanted;
            if !all.iter().all(|&id| is_free(id))
                || all.windows(2).any(|pair| pair[0] == pair[1])
                || uses_all && !ids.is_empty()
            {
                return Err(damaged);
            }
            ids.extend(found.iter().map(|&id| PageId::new(id)));
            if uses_all {
                ids.push(first);
                let body = numbers([behind.unwrap_or(0)].into_iter().chain(found));
                mapped.step(0, POP, body);
                next = behind;
            } else {
                mapped.pins.push(list);
                mapped.step(mapped.pins.len() - 1, TAKE, numbers(found));
            }
        }
        let mut pages = Vec::with_capacity(ids.len());
        for id in ids {
            let slot = self.mapped(id).await?;
            pages.push((id, slot.ok_or(PoolError::Mapping(id))?));
        }
        Ok(pages)
    }

    /// Prepares to give pages back, for [`Pool::with_release`]. They can be
    /// allocated again afterwards.
    ///
    /// Waits for its turn like [`Permit::allocate`], so all that is said
    /// there about the order holds here too.
    ///
    /// # Arguments
    /// * `ids` - 1 to [`LIST_IDS`] pages that are in use. Nobody may use
    ///   them any more, or hold a pin of one. One that is free already is
    ///   noticed only if the first list page names it.
    ///
    /// The permit needs [`RELEASE_PINS`] pins.
    ///
    /// # Errors
    /// [`PoolError::Mapping`] if the mapping or the list is damaged, or a page
    /// is free already;
    /// [`PoolError::Unmapped`] for an ID that is not given out or not an
    /// ordinary one; otherwise those of [`Permit::page`].
    ///
    /// # Panics
    /// If there are too many or too few IDs, or one twice, or the permit has
    /// too few pins left or an allocation or release that lives.
    pub async fn give_back(&self, ids: &[PageId]) -> Result<Release<E>, PoolError> {
        let mut sorted = ids.to_vec();
        sorted.sort_unstable_by_key(|id| id.get());
        assert!(
            sorted.windows(2).all(|pair| pair[0] != pair[1]),
            "a page is given back twice"
        );
        let turn = self.turn().await?;
        let limit = self.0.pool.with(|state| state.list_ids);
        assert!(
            (1..=limit).contains(&ids.len()),
            "{} pages are given back",
            ids.len()
        );
        let mut mapped = Mapped {
            pins: vec![self.space().await?],
            steps: Vec::new(),
            _turn: turn,
        };
        let space = |page: Page<'_>| (counters(page), first_list(page));
        let (counters, first) = mapped.pins[0].read(space)?;
        let (end, end_slot) = counters.ok_or(PoolError::Mapping(SPACE))?;
        if let Some(&id) = ids.iter().find(|id| !(2..end).contains(&id.get())) {
            return Err(PoolError::Unmapped(id));
        }
        let body = |ids: &[PageId]| numbers(ids.iter().map(|id| id.get()));
        let (mut rest, mut behind) = (ids, 0);
        if let Some(first) = first {
            let list = self.list_page(PageId::new(first)).await?;
            let new: Vec<u64> = ids.iter().map(|id| id.get()).collect();
            let found = list.read(|page| {
                let list = FreeList::open(page).filter(|list| list.can_add(&new))?;
                Some((list.count(), list.behind()))
            })?;
            let (count, others) = found.ok_or(PoolError::Mapping(PageId::new(first)))?;
            let old;
            (old, rest) = ids.split_at(limit.saturating_sub(count).min(ids.len()));
            behind = others + (count + old.len() + 1) as u64;
            if !old.is_empty() {
                mapped.pins.push(list);
                mapped.step(1, GIVE, body(old));
            }
        }
        if let Some((&new, more)) = rest.split_first() {
            let slot = self.mapped(new).await?.ok_or(PoolError::Mapping(new))?;
            // A damaged node can name a page in use.
            if !self.seems_free(new, slot, end_slot).await? {
                return Err(PoolError::Mapping(new));
            }
            mapped.pins.push(self.reuse(new, slot).await?);
            let page = mapped.pins.len() - 1;
            mapped.step(0, PUSH, body(&[new]));
            mapped.step(page, LIST, numbers([first.unwrap_or(0), behind]));
            if !more.is_empty() {
                mapped.step(page, GIVE, body(more));
            }
        }
        Ok(Release { mapped })
    }

    /// Creates pages, for [`Pool::with_new`]: from the list of free pages, and
    /// then from the end of the file. If the list names a page in use, all of
    /// them come from the end of the file (P2-A14).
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
    /// If `count` is out of range, or the permit has too few pins left or an
    /// allocation or release that lives.
    pub async fn allocate(&self, count: usize) -> Result<Allocation<E>, PoolError> {
        assert!((1..=MAX_NEW).contains(&count), "{count} new pages");
        let mut mapped = Mapped {
            _turn: self.turn().await?,
            pins: vec![self.space().await?],
            steps: Vec::new(),
        };
        let space = |page: Page<'_>| (counters(page), first_list(page));
        let (counters, first) = mapped.pins[0].read(space)?;
        let (_, end) = counters.ok_or(PoolError::Mapping(SPACE))?;
        let first = first.map(PageId::new);
        let mut found = self.take(&mut mapped, count).await?;
        let mut is_read = true;
        for n in 0..found.len() {
            let (id, slot) = found[n];
            // The first list page may be used up itself.
            // Two free pages of one slot can both be torn, and the first one is
            // not in memory yet.
            let is_free = !found[..n].iter().any(|other| other.1 == slot)
                && (Some(id) == first
                    || match self.seems_free(id, slot, end).await {
                        // The next allocation asks again.
                        Err(PoolError::Io { .. }) => {
                            is_read = false;
                            false
                        }
                        found => found?,
                    });
            if !is_free {
                self.0.pool.with(|state| {
                    let count = if is_read {
                        &mut state.distrusted
                    } else {
                        &mut state.unread
                    };
                    *count += 1;
                });
                found.clear();
                // The list stays as it is.
                mapped.steps.clear();
                mapped.pins.truncate(1);
                break;
            }
        }
        let new = count - found.len();
        if new > 0 {
            found.extend(self.extend(&mut mapped, new).await?);
        }
        let mut pages = Vec::with_capacity(count);
        for (n, &(id, slot)) in found.iter().enumerate() {
            pages.push(if n < count - new {
                self.reuse(id, slot).await?
            } else {
                self.fresh(id, slot.get()).await?
            });
        }
        Ok(Allocation {
            ids: found.into_iter().map(|(id, _)| id).collect(),
            pages,
            mapped,
        })
    }

    /// Maps new page IDs to the slots at the end of the file.
    ///
    /// # Returns
    /// These IDs and slots.
    async fn extend(
        &self,
        mapped: &mut Mapped<E>,
        count: usize,
    ) -> Result<Vec<(PageId, Slot)>, PoolError> {
        let pool = &self.0.pool;
        let found = mapped.pins[0].read(counters)?;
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
        mapped.step(0, COUNTERS, counters_body(end, slot).to_vec());
        for node in nodes {
            mapped.pins.push(node.pin);
            let page = mapped.pins.len() - 1;
            if node.fresh {
                mapped.step(page, INIT, Vec::new());
            }
            for run in node.runs {
                mapped.step(page, SET, run.to_vec());
            }
        }
        let slots = (first_slot..).map_while(Slot::new);
        Ok((first..end).map(PageId::new).zip(slots).collect())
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
