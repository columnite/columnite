// SPDX-License-Identifier: AGPL-3.0-only

//! Pages, log and manifest together: concurrent operations, checkpoints,
//! crashes and recovery (P1-D12, P1-A19).
//!
//! The pages hold cells with numbers. Several tasks change a few pages at a
//! time, allocate some through the mapping, or give some back, in a pool that holds only some of
//! them. A checkpoint runs now and then. A round ends with a crash, a kill, an I/O error or a
//! clean end; then the database is opened again. The checker demands:
//!
//! 1. every read sees the pages as the last operations left them;
//! 2. after an opening all pages are in the state after some prefix of the
//!    operations, which includes every acknowledged one;
//! 3. every page ID that was given out is in use once or free, also after a
//!    crash, and no new one is given out while a page is free;
//! 4. an opening fails only because of an I/O error in this round.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::time::Duration;

use columnite_base::error::{SqlError, SqlState};
use columnite_base::id::{Lsn, PageId};
use columnite_base::memory::{Limit, MemoryBudget};
use columnite_buffer::access::{Page, PageMut};
use columnite_buffer::change::{Change, change_len};
use columnite_buffer::mapping::{FANOUT, initial};
use columnite_buffer::page::{FileHeader, Owner, PAGE_SIZE, PageCodec, PageType};
use columnite_buffer::pool::{
    ALLOCATION_PINS, Allocation, Permit, Pin, PoolError, RELEASE_PINS, Writer,
};
use columnite_storage::create::create;
use columnite_storage::manifests::PAGE_FILE;
use columnite_storage::store::{Config, Store, StoreError};
use columnite_sys::buf::AlignedBuf;
use columnite_sys::io::write_all;
use columnite_sys::rng::Rng;
use columnite_sys::sim::{DiskFaults, FaultKind, InjectedFault, SimConfig, SimEnv};
use columnite_sys::{Disk, Env, SysError};
use columnite_wal::segment::Geometry;

use crate::Failure;

const SCENARIO: &str = "pages";
const SEGMENT: u32 = 128 << 10;
/// Numbers on a page, spread over all of it, so that a torn page shows.
const CELLS: usize = 8;
/// Pins of an operation: three pages, and three new ones.
const OPERATION_PINS: usize = 6 + ALLOCATION_PINS;
const MAX_PAGES: u64 = 40;
/// IDs on a list page: as many as an operation allocates or gives back.
const LIST_IDS: usize = 3;
const RM: u8 = 9;
const INIT: u8 = 1;
const SET: u8 = 2;

type Cells = [u64; CELLS];
type Store_ = Store<SimEnv>;

/// Scenario parameters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Params {
    /// Seed of the environment.
    pub seed: u64,
    /// Rounds before the last one, which has no faults.
    pub rounds: u32,
    /// Tasks that change pages at the same time.
    pub tasks: u64,
    /// Most operations of a task in a round.
    pub ops: u32,
}

impl Params {
    /// Default parameters for `seed`.
    pub const fn new(seed: u64) -> Self {
        Self {
            seed,
            rounds: 4,
            tasks: 4,
            ops: 12,
        }
    }
}

/// Counts of what happened, to prove that the scenario reaches it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Coverage {
    /// Openings that succeeded.
    pub opened: u32,
    /// Openings that failed.
    pub not_opened: u32,
    /// Operations acknowledged.
    pub acked: u32,
    /// Operations that had to start again.
    pub restarted: u32,
    /// Checkpoints completed.
    pub checkpoints: u32,
    /// Acknowledged operations that allocated pages.
    pub allocated: u32,
    /// Pages that came from the list of free pages.
    pub reused: u32,
    /// Acknowledged operations that gave pages back.
    pub freed: u32,
    /// Openings after a crash that found free pages.
    pub found_free: u32,
    /// Operations refused because the disk was full.
    pub full: u32,
    /// Operations that an opening did not find.
    pub lost: u32,
}

fn cell(index: usize) -> usize {
    // The first and the last lie at the ends of the body.
    32 + index * ((16_320 - 32 - 8) / 7 / 8 * 8)
}

fn apply(change: Change<'_>, page: &mut PageMut<'_>) -> bool {
    let number = |at: usize| {
        let b = change.body.get(at..at + 8)?;
        Some(b.iter().rev().fold(0, |n, &b| n << 8 | u64::from(b)))
    };
    match (change.rm, change.kind) {
        (RM, INIT) => page.set_kind(PageType::HotRow, Owner::SYSTEM),
        (RM, SET) if page.as_page().page_type() == Some(PageType::HotRow) => {
            let (Some(index), Some(value)) = (number(0), number(8)) else {
                return false;
            };
            let index = index_of(index);
            if index >= CELLS {
                return false;
            }
            page.put_u64(cell(index), value);
        }
        _ => return false,
    }
    true
}

fn index_of(n: u64) -> usize {
    usize::try_from(n).unwrap_or(0)
}

fn cells(page: Page<'_>) -> Cells {
    std::array::from_fn(|i| page.u64_at(cell(i)))
}

/// The pages in use.
type Pages = BTreeMap<u64, Cells>;

/// What an operation did: the pages that changed, with all their cells, or
/// `None` for one that was given back.
struct Operation {
    end: Lsn,
    pages: Vec<(u64, Option<Cells>)>,
}

impl Operation {
    fn apply(&self, state: &mut Pages) {
        for &(id, cells) in &self.pages {
            match cells {
                Some(cells) => state.insert(id, cells),
                None => state.remove(&id),
            };
        }
    }
}

struct World {
    env: SimEnv,
    config: Config,
    /// ID of the first page.
    first: u64,
    /// The pages after all operations so far.
    now: RefCell<Pages>,
    /// The pages as the last opening found them.
    base: RefCell<Pages>,
    /// Operations since then, in the order of the log.
    since: RefCell<Vec<Operation>>,
    /// Free pages after all operations so far.
    free: RefCell<BTreeSet<u64>>,
    /// End of the last acknowledged one.
    acked: Cell<Lsn>,
    values: Cell<u64>,
    coverage: Cell<Coverage>,
}

impl World {
    fn count(&self, f: impl FnOnce(&mut Coverage)) {
        let mut c = self.coverage.get();
        f(&mut c);
        self.coverage.set(c);
    }

    /// Opens the database and compares it with the model.
    async fn open(&self, may_fail: bool) -> Result<Option<Store_>, String> {
        let store = match Store::open(self.env.clone(), self.config.clone()).await {
            Ok(store) => store,
            Err(e) if may_fail && is_fault(&e) => {
                self.count(|c| c.not_opened += 1);
                return Ok(None);
            }
            Err(e) => return Err(format!("did not open: {e}")),
        };
        self.count(|c| c.opened += 1);
        match self.compare(&store).await {
            Ok(()) => Ok(Some(store)),
            Err(Trouble::Io | Trouble::Full) if may_fail => {
                let _ = store.close().await;
                Ok(None)
            }
            Err(Trouble::Io | Trouble::Full) => Err("pages cannot be read without faults".into()),
            Err(Trouble::Wrong(e)) => Err(e),
        }
    }

    /// The states after each prefix of the operations.
    ///
    /// # Returns
    /// Also the number of the first that has all that was acknowledged.
    fn states(&self) -> (Vec<Pages>, usize) {
        let mut state = self.base.borrow().clone();
        let mut states = vec![state.clone()];
        let mut first = 0;
        for (n, operation) in self.since.borrow().iter().enumerate() {
            operation.apply(&mut state);
            states.push(state.clone());
            if operation.end <= self.acked.get() {
                first = n + 1;
            }
        }
        (states, first)
    }

    /// Reads all pages that are not free. One that is neither free nor in use
    /// is found too, and then the state is that of no prefix.
    ///
    /// # Returns
    /// Also the free ones.
    async fn found(&self, store: &Store_) -> Result<(Pages, BTreeSet<u64>), PoolError> {
        let permit = store.pool().permit(1).await?;
        let (next_id, _) = permit.counters().await?;
        let list = permit.free_pages().await?;
        let free: BTreeSet<u64> = list.iter().map(|id| id.get()).collect();
        let is_given_out = |id: &u64| (self.first..next_id).contains(id);
        // Not an error of the engine, so nothing may count it as one.
        assert!(
            free.len() == list.len() && free.iter().all(is_given_out),
            "free pages twice, or that were not given out: {list:?}"
        );
        let mut found = Pages::new();
        for id in (self.first..next_id).filter(|id| !free.contains(id)) {
            let pin = permit.page(PageId::new(id)).await?;
            found.insert(id, pin.read(cells)?);
        }
        Ok((found, free))
    }

    /// Goes on from what an opening has found.
    fn settle(&self, found: Pages, free: BTreeSet<u64>) {
        self.since.borrow_mut().clear();
        self.base.borrow_mut().clone_from(&found);
        *self.now.borrow_mut() = found;
        *self.free.borrow_mut() = free;
        self.acked.set(Lsn::ZERO);
    }

    async fn compare(&self, store: &Store_) -> Result<(), Trouble> {
        store.pool().limit_list(LIST_IDS);
        let (states, first) = self.states();
        let (found, free) = self.found(store).await?;
        // Every slot that the log has given out, to pages and to the mapping,
        // survives a crash (review 7A).
        let (_, next_slot) = store.pool().permit(1).await?.counters().await?;
        let disk = self.env.disk();
        let file = disk.open(PAGE_FILE).await?;
        let len = disk.len(file).await;
        disk.close(file).await?;
        if len? < next_slot * PAGE_SIZE as u64 {
            return Err(Trouble::Wrong("the page file is too short".into()));
        }
        let matching = states.iter().rposition(|s| *s == found);
        match matching {
            Some(n) if n >= first => {
                let lost = u32::try_from(states.len() - 1 - n).unwrap_or(0);
                self.count(|c| c.lost += lost);
                self.count(|c| c.found_free += u32::from(!free.is_empty()));
                self.settle(found, free);
                Ok(())
            }
            Some(n) => Err(Trouble::Wrong(format!(
                "{first} operations were acknowledged, the pages are as after {n}"
            ))),
            None => Err(Trouble::Wrong(format!(
                "the pages are as after no prefix: {found:?}, expected {:?}",
                states[first]
            ))),
        }
    }

    /// Takes the pages of an operation into the model; the first `old` were
    /// there before, and the others must be new (review 7B). No page may be
    /// new while another one is free, unless an I/O error or a crash has
    /// `hidden` a free one.
    fn record(
        &self,
        pages: &[(u64, Option<Cells>)],
        old: usize,
        hidden: bool,
    ) -> Result<(), Trouble> {
        let (mut now, mut free) = (self.now.borrow_mut(), self.free.borrow_mut());
        for (i, &(id, cells)) in pages.iter().enumerate() {
            let Some(cells) = cells else {
                now.remove(&id);
                free.insert(id);
                continue;
            };
            if now.insert(id, cells).is_some() && i >= old {
                return Err(Trouble::Wrong(format!("page {id} was given out twice")));
            }
            if i >= old && !free.is_empty() {
                if !free.remove(&id) {
                    if hidden {
                        continue;
                    }
                    return Err(Trouble::Wrong(format!("page {id} is new, but not free")));
                }
                self.count(|c| c.reused += 1);
            }
        }
        Ok(())
    }

    /// Reads up to three pages, some of `used`, and compares them with the
    /// model.
    ///
    /// # Returns
    /// Their pins, IDs and positions in the log.
    async fn pick(
        &self,
        permit: &Permit<SimEnv>,
        used: &[u64],
    ) -> Result<(Vec<Pin<SimEnv>>, Vec<u64>, Vec<Lsn>), Trouble> {
        let env = &self.env;
        let (mut pins, mut ids, mut seen) = (Vec::new(), Vec::new(), Vec::new());
        for _ in 0..=env.below(2) {
            let Some(&id) = used.get(index_of(env.below(used.len().max(1) as u64))) else {
                break;
            };
            if ids.contains(&id) {
                continue;
            }
            let read = async {
                let pin = permit.page(PageId::new(id)).await?;
                // No wait in between: the model is in step with the page.
                let read = pin.read(|page| (cells(page), page.page_lsn()))?;
                Ok::<_, PoolError>((pin, read))
            };
            let read = read.await;
            // Somebody gives it back or creates it again. Outside of this
            // scenario nobody may ask for it any more then.
            if matches!(read, Err(PoolError::InUse(_))) {
                continue;
            }
            // It was given back since. What was read means nothing.
            let Some(expected) = self.now.borrow().get(&id).copied() else {
                read?;
                continue;
            };
            let (pin, (found, lsn)) = read?;
            if expected != found {
                return Err(Trouble::Wrong(format!(
                    "page {id} has {found:?} instead of {expected:?}"
                )));
            }
            seen.push(lsn);
            ids.push(id);
            pins.push(pin);
        }
        Ok((pins, ids, seen))
    }

    /// One operation: changes up to three pages, and may allocate some or
    /// give some of them back.
    #[expect(clippy::too_many_lines, reason = "one operation, step by step")]
    async fn operate(&self, store: &Store_) -> Result<(), Trouble> {
        let env = &self.env;
        let pool = store.pool();
        loop {
            let used: Vec<u64> = self.now.borrow().keys().copied().collect();
            let count = used.len() as u64;
            let allocates = count == 0 || count < MAX_PAGES && env.below(4) == 0;
            let frees = !allocates && env.below(4) == 0;
            let permit = pool
                .permit(match (allocates, frees) {
                    (true, _) => OPERATION_PINS,
                    (_, true) => 3 + RELEASE_PINS,
                    _ => 3,
                })
                .await?;
            let (mut pins, mut ids, seen) = self.pick(&permit, &used).await?;
            // Those that go are not changed, and nobody holds them.
            let kept = if frees {
                index_of(env.below(ids.len() as u64))
            } else {
                ids.len()
            };
            let mut gone = ids.split_off(kept);
            // The system root is never free.
            gone.retain(|&id| id != 1);
            pins.truncate(kept);
            if frees && gone.is_empty() {
                continue;
            }
            let old = pins.len();
            let refused = pool.unread() + pool.distrusted();
            let new = if allocates {
                Some(permit.allocate(index_of(env.below(3) + 1)).await?)
            } else {
                None
            };
            let hidden = pool.unread() + pool.distrusted() > refused;
            // Only silent damage of the file can make a free page suspicious.
            let is_silent = |f: &InjectedFault| {
                f.path.as_deref() == Some(PAGE_FILE) && f.kind != FaultKind::DiskFull
            };
            if pool.distrusted() > 0 && !env.sim_disk().injected().iter().any(is_silent) {
                return Err(Trouble::Wrong("a free page seems to be in use".into()));
            }
            let release = if frees {
                let pages: Vec<_> = gone.iter().map(|&id| PageId::new(id)).collect();
                match permit.give_back(&pages).await {
                    // Another task was faster.
                    Err(PoolError::Mapping(_))
                        if gone.iter().any(|id| self.free.borrow().contains(id)) =>
                    {
                        self.count(|c| c.restarted += 1);
                        continue;
                    }
                    release => Some(release?),
                }
            } else {
                None
            };
            // Whoever frees a page has to wait for those who hold it. Here
            // nobody does. With the turn to allocate, it is known which of
            // them are free: one can be new now, or a list page.
            let is_free = |id: &u64| !self.now.borrow().contains_key(id);
            if (allocates || frees) && ids.iter().chain(&gone).any(is_free) {
                self.count(|c| c.restarted += 1);
                continue;
            }
            let created = new.as_ref().map_or(0, Allocation::len);
            ids.extend(new.iter().flat_map(Allocation::ids).map(|id| id.get()));
            let bytes = change_len(16).unwrap_or(0) * 3 * ids.len();
            let credit = match (&new, &release) {
                (Some(new), _) => pool.credit_new(bytes, old, new).await?,
                (_, Some(release)) => pool.credit_release(bytes, old, release).await?,
                _ => pool.credit(bytes, old).await?,
            };
            let refs: Vec<_> = pins.iter().collect();
            let change = |w: &mut Writer<SimEnv>| {
                let is_used = |id: &u64| self.now.borrow().contains_key(id);
                if (0..old).any(|i| w.page(i).page_lsn() != seen[i])
                    || !ids[..old].iter().chain(&gone).all(is_used)
                {
                    return Err(());
                }
                let mut pages = Vec::new();
                for (i, &id) in ids.iter().enumerate() {
                    if i >= old {
                        w.init(i, RM, INIT, &[]);
                    }
                    for _ in 0..=env.below(1 + u64::from(i == 0)) {
                        self.values.set(self.values.get() + 1);
                        let mut body = [0; 16];
                        body[..8].copy_from_slice(&env.below(CELLS as u64).to_le_bytes());
                        body[8..].copy_from_slice(&self.values.get().to_le_bytes());
                        w.change(i, RM, SET, &body);
                    }
                    pages.push((id, Some(cells(w.page(i)))));
                }
                pages.extend(gone.iter().map(|&id| (id, None)));
                Ok(pages)
            };
            let done = match (new, release) {
                (Some(new), _) => pool.with_new(&refs, new, credit, change)?,
                (_, Some(release)) => pool.with_release(&refs, release, credit, change)?,
                _ => pool.with_write(&refs, credit, change)?,
            };
            drop(pins);
            let Ok((pages, Some(end))) = done else {
                self.count(|c| c.restarted += 1);
                continue;
            };
            self.record(&pages, old, hidden)?;
            self.since.borrow_mut().push(Operation { end, pages });
            drop(permit);
            store
                .wal()
                .wait_durable(end)
                .await
                .map_err(PoolError::Log)?;
            self.acked.set(self.acked.get().max(end));
            self.count(|c| {
                c.acked += 1;
                c.allocated += u32::from(created > 0);
                c.freed += u32::from(frees);
            });
            return Ok(());
        }
    }

    /// The faults of one round.
    fn faults(&self) -> DiskFaults {
        let env = &self.env;
        let chance = |ppm| if env.below(5) == 0 { ppm } else { 0 };
        let crash = (env.below(4) != 0).then(|| env.sim_disk().io_count() + 1 + env.below(400));
        DiskFaults {
            crash_after_io: crash,
            torn_ppm: 600_000,
            short_io_ppm: chance(100_000),
            fsync_error_ppm: chance(20_000),
            io_error_ppm: chance(5_000),
            capacity: (env.below(5) == 0).then(|| (40 + env.below(120)) << 14),
            strict_dir_sync: env.below(2) == 0,
            ..DiskFaults::default()
        }
    }
}

fn is_fault(e: &StoreError) -> bool {
    matches!(e.sqlstate(), SqlState::IO_ERROR | SqlState::DISK_FULL)
}

/// Why an operation ended.
enum Trouble {
    /// An error that the faults explain.
    Io,
    /// The disk is full. Nothing has happened.
    Full,
    /// A violation.
    Wrong(String),
}

impl From<SysError> for Trouble {
    fn from(_: SysError) -> Self {
        Self::Io
    }
}

impl From<PoolError> for Trouble {
    fn from(e: PoolError) -> Self {
        match e.sqlstate() {
            SqlState::IO_ERROR => Self::Io,
            SqlState::DISK_FULL => Self::Full,
            _ => Self::Wrong(format!("an operation failed: {e}")),
        }
    }
}

/// Lets a new database give out the page IDs from `first` on.
async fn start_at(env: SimEnv, first: u64) -> Result<(), SysError> {
    let disk = env.disk();
    let file = disk.open(PAGE_FILE).await?;
    let (read, header) = disk.read_at(file, 0, AlignedBuf::zeroed(PAGE_SIZE)).await;
    read?;
    let header = FileHeader::decode(&header).map_err(|_| SysError::Io)?;
    let pages = initial(&PageCodec::new(header.cluster_id), first);
    let buf = AlignedBuf::from_slice(&pages);
    let written = write_all(disk, &|| Ok(file), &|e| e, PAGE_SIZE as u64, buf).await;
    written.0?;
    disk.fsync(file).await?;
    disk.close(file).await
}

/// Opens the database, works with it and closes it.
async fn round(world: Rc<World>, p: Params, faults: Option<DiskFaults>) -> Result<(), String> {
    let env = world.env.clone();
    let may_fail = faults.is_some();
    env.sim_disk().set_faults(faults.unwrap_or_default());
    let Some(store) = world.open(may_fail).await? else {
        return Ok(());
    };
    let store = Rc::new(store);
    let mut tasks = Vec::new();
    for _ in 0..p.tasks {
        let (world, store) = (Rc::clone(&world), Rc::clone(&store));
        let ops = world.env.below(u64::from(p.ops) + 1);
        tasks.push(env.spawn(async move {
            for _ in 0..ops {
                match world.operate(&store).await {
                    Ok(()) => {}
                    Err(Trouble::Full) if may_fail => {
                        world.count(|c| c.full += 1);
                        world.env.sleep(Duration::from_micros(100)).await;
                    }
                    Err(Trouble::Io) if may_fail => return Ok(()),
                    Err(Trouble::Io | Trouble::Full) => {
                        return Err("an I/O error without faults".into());
                    }
                    Err(Trouble::Wrong(e)) => return Err(e),
                }
            }
            Ok(())
        }));
    }
    for _ in 0..env.below(4) {
        env.sleep(Duration::from_micros(env.below(3000))).await;
        match store.checkpoint().await {
            Ok(()) => world.count(|c| c.checkpoints += 1),
            Err(e) if may_fail && e.sqlstate() == SqlState::DISK_FULL => {}
            Err(e) if may_fail && is_fault(&e) => break,
            Err(e) => return Err(format!("checkpoint: {e}")),
        }
    }
    for task in tasks {
        task.await?;
    }
    let Ok(store) = Rc::try_unwrap(store) else {
        return Err("a task still holds the database".into());
    };
    // Faults explain an I/O error or a full disk, nothing else (review 6B).
    match store.close().await {
        Err(e) if may_fail && is_fault(&e) => Ok(()),
        Err(e) => Err(format!("close: {e}")),
        Ok(()) => Ok(()),
    }
}

/// Runs the scenario for one seed.
///
/// # Errors
/// The violation found.
pub fn run(p: &Params) -> Result<(), Failure> {
    run_counted(p).map(|_| ())
}

/// Like [`run`], and tells what happened.
///
/// # Errors
/// The violation found.
pub fn run_counted(p: &Params) -> Result<Coverage, Failure> {
    let env = SimEnv::new(p.seed, SimConfig::default());
    let fail = |message: String| Failure {
        scenario: SCENARIO,
        seed: p.seed,
        rounds: 0,
        message,
    };
    let stuck = |e| fail(format!("the simulator stopped: {e:?}"));
    let geometry = Geometry::new(SEGMENT).ok_or_else(|| fail("bad segment size".into()))?;
    // Near the ends of the mapping's pages, so that the tree grows.
    let first = [1, FANOUT - 9, FANOUT * FANOUT - 9][index_of(env.below(3))];
    let world = Rc::new(World {
        env: env.clone(),
        config: Config {
            geometry,
            log_buffer: 128 << 10,
            versions: 0,
            budget: MemoryBudget::root("pages", Limit::Unlimited),
            max_frames: OPERATION_PINS + index_of(env.below(30)),
            grow_by: 4 * PAGE_SIZE as u64,
            apply,
            // Its pages have a format of their own.
            check: |_| None,
            undo: |_| None,
            checkpoints: crate::checkpoints(&env),
            free_trees: true,
        },
        first,
        now: RefCell::default(),
        base: RefCell::default(),
        since: RefCell::default(),
        free: RefCell::default(),
        acked: Cell::new(Lsn::ZERO),
        values: Cell::new(0),
        coverage: Cell::default(),
    });
    let (e, budget) = (env.clone(), world.config.budget.clone());
    let created = env.block_on(async move { create(e, geometry, &budget).await });
    created.map_err(stuck)?.map_err(|e| fail(e.to_string()))?;
    let started = env.block_on(start_at(env.clone(), first));
    started.map_err(stuck)?.map_err(|e| fail(e.to_string()))?;
    for n in 0..=p.rounds {
        let faults = (n < p.rounds).then(|| world.faults());
        let ended = env.block_on(round(Rc::clone(&world), p.clone(), faults));
        ended
            .map_err(stuck)?
            .map_err(|e| fail(format!("round {n}: {e}")))?;
        if env.below(3) == 0 {
            env.kill();
        } else {
            env.crash();
        }
        env.sim_disk().set_faults(DiskFaults::default());
    }
    // What the last crash left must hold all that was acknowledged.
    let check = Params {
        tasks: 0,
        ..p.clone()
    };
    let ended = env.block_on(round(Rc::clone(&world), check, None));
    ended
        .map_err(stuck)?
        .map_err(|e| fail(format!("after the last round: {e}")))?;
    Ok(world.coverage.get())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_survive_and_every_case_is_reached() {
        let mut sum = Coverage::default();
        for seed in 0..300 {
            let c = run_counted(&Params::new(seed)).unwrap_or_else(|f| panic!("{f}"));
            sum.opened += c.opened;
            sum.not_opened += c.not_opened;
            sum.acked += c.acked;
            sum.restarted += c.restarted;
            sum.checkpoints += c.checkpoints;
            sum.lost += c.lost;
            sum.allocated += c.allocated;
            sum.full += c.full;
            sum.reused += c.reused;
            sum.freed += c.freed;
            sum.found_free += c.found_free;
        }
        println!("{sum:?}");
        assert!(sum.opened > 900 && sum.acked > 5000, "{sum:?}");
        assert!(sum.not_opened > 20 && sum.restarted > 100, "{sum:?}");
        assert!(sum.checkpoints > 200 && sum.lost > 50, "{sum:?}");
        assert!(sum.allocated > 1000 && sum.full > 50, "{sum:?}");
        assert!(
            sum.reused > 1000 && sum.freed > 500 && sum.found_free > 500,
            "{sum:?}"
        );
    }

    /// Brief idea #3 (Q1, Q2, Q5, Q9): bit rot and misdirected writes on `pages/main.db`
    /// must either be repaired by full-page-image redo to an exact prefix of the model
    /// or be refused with SQLSTATE `XX001`, never returning corrupted data.
    #[test]
    #[allow(clippy::too_many_lines)] // one scenario, step by step
    fn bit_rot_and_misdirected_writes_on_page_file_recover_or_refuse_xx001() {
        use columnite_sys::sim::FaultKind;

        let mut clean_or_repaired = 0u32;
        let mut refused_xx001 = 0u32;
        let mut misdirected_hits = 0u32;

        for seed in 0..60 {
            let env = SimEnv::new(9_000 + seed, SimConfig::default());
            let geometry = Geometry::new(SEGMENT).unwrap();
            let world = Rc::new(World {
                env: env.clone(),
                config: Config {
                    geometry,
                    log_buffer: 128 << 10,
                    versions: 0,
                    budget: MemoryBudget::root("pages-faults", Limit::Unlimited),
                    max_frames: OPERATION_PINS + 8,
                    grow_by: 4 * PAGE_SIZE as u64,
                    apply,
                    check: |_| None,
                    undo: |_| None,
                    checkpoints: columnite_storage::store::Checkpoints::OFF,
                    free_trees: true,
                },
                first: 1,
                now: RefCell::default(),
                base: RefCell::default(),
                since: RefCell::default(),
                free: RefCell::default(),
                acked: Cell::new(Lsn::ZERO),
                values: Cell::new(0),
                coverage: Cell::default(),
            });
            let (e, budget) = (env.clone(), world.config.budget.clone());
            env.block_on(async move { create(e, geometry, &budget).await })
                .unwrap()
                .unwrap();

            let mut damaged = false;
            for r in 0..3 {
                let w = Rc::clone(&world);
                let ok = env
                    .block_on(async move {
                        let store = match Store::open(w.env.clone(), w.config.clone()).await {
                            Ok(s) => s,
                            Err(e) => {
                                assert_eq!(
                                    e.sqlstate(),
                                    SqlState::DATA_CORRUPTED,
                                    "seed {seed}: {e}"
                                );
                                return false;
                            }
                        };

                        // Compare with model: every readable state must match an allowed prefix,
                        // and any page error must be `XX001`.
                        store.pool().limit_list(LIST_IDS);
                        let (states, first) = w.states();
                        let (found, free) = match w.found(&store).await {
                            Ok(found) => found,
                            Err(e) => {
                                assert_eq!(
                                    e.sqlstate(),
                                    SqlState::DATA_CORRUPTED,
                                    "seed {seed} round {r}: {e}"
                                );
                                let _ = store.close().await;
                                return false;
                            }
                        };
                        let matched = states.iter().rposition(|s| *s == found);
                        assert!(
                            matched.is_some_and(|n| n >= first),
                            "seed {seed} round {r}: silent corruption {found:?}, first={first}"
                        );
                        w.settle(found, free);

                        for _ in 0..8 {
                            if let Err(t) = w.operate(&store).await {
                                let Trouble::Wrong(msg) = t else {
                                    panic!("unexpected I/O trouble without I/O faults");
                                };
                                assert!(
                                    msg.starts_with("an operation failed:"),
                                    "seed {seed} round {r}: {msg}"
                                );
                                let _ = store.close().await;
                                return false;
                            }
                        }
                        if r < 2 {
                            store.checkpoint().await.unwrap();
                            for _ in 0..3 {
                                if let Err(t) = w.operate(&store).await {
                                    let Trouble::Wrong(msg) = t else {
                                        panic!("unexpected I/O trouble without I/O faults");
                                    };
                                    assert!(
                                        msg.starts_with("an operation failed:"),
                                        "seed {seed} round {r}: {msg}"
                                    );
                                    let _ = store.close().await;
                                    return false;
                                }
                            }
                        }
                        // Inject misdirected writes solely on `pages/main.db` flushes before crashing
                        // (without advancing the manifest, so redo repairs imaged slots and any
                        // overwritten pre-redo slot is detected as `XX001`).
                        w.env.sim_disk().set_faults(DiskFaults {
                            torn_ppm: 600_000,
                            misdirected_write_ppm: 350_000,
                            bit_rot_ppm: 400_000,
                            bit_rot_in: PAGE_FILE,
                            ..DiskFaults::default()
                        });
                        let pos = store.wal().insert_position();
                        let _ = store.pool().flush_before(pos).await;
                        true
                    })
                    .unwrap();

                if !ok {
                    refused_xx001 += 1;
                    damaged = true;
                    break;
                }
                clean_or_repaired += 1;
                env.crash();
                if seed % 5 == 0 {
                    let _ = env
                        .sim_disk()
                        .corrupt(PAGE_FILE, (3 * PAGE_SIZE + 32) as u64, 0);
                }
                misdirected_hits += u32::try_from(
                    env.sim_disk()
                        .injected()
                        .iter()
                        .filter(|f| {
                            f.kind == FaultKind::MisdirectedWrite
                                && f.path.as_deref() == Some(PAGE_FILE)
                        })
                        .count(),
                )
                .unwrap();
                env.sim_disk().set_faults(DiskFaults::default());
            }

            if !damaged {
                let w = Rc::clone(&world);
                let final_ok = env
                    .block_on(async move {
                        let store = match Store::open(w.env.clone(), w.config.clone()).await {
                            Ok(s) => s,
                            Err(e) => {
                                assert_eq!(
                                    e.sqlstate(),
                                    SqlState::DATA_CORRUPTED,
                                    "seed {seed}: {e}"
                                );
                                return false;
                            }
                        };
                        let (states, first) = w.states();
                        let (found, _) = match w.found(&store).await {
                            Ok(found) => found,
                            Err(e) => {
                                assert_eq!(
                                    e.sqlstate(),
                                    SqlState::DATA_CORRUPTED,
                                    "seed {seed}: {e}"
                                );
                                let _ = store.close().await;
                                return false;
                            }
                        };
                        let matched = states.iter().rposition(|s| *s == found);
                        assert!(
                            matched.is_some_and(|n| n >= first),
                            "seed {seed} final: silent corruption {found:?}"
                        );
                        store.close().await.unwrap();
                        true
                    })
                    .unwrap();
                if final_ok {
                    clean_or_repaired += 1;
                } else {
                    refused_xx001 += 1;
                }
            }
        }
        assert!(
            clean_or_repaired > 20 && refused_xx001 > 10 && misdirected_hits > 10,
            "clean_or_repaired={clean_or_repaired} refused_xx001={refused_xx001} misdirected_hits={misdirected_hits}"
        );
    }

    /// Brief idea 3 & Question 9 (`P1-D12`, `P1-A23`): With bit rot on
    /// `pages/main.db` across crashes and checkpoints, every recovery opening
    /// and page comparison must either match the model or refuse with `XX001`.
    #[test]
    fn bit_rot_on_page_file_either_matches_model_or_refuses_xx001() {
        let mut matched = 0u32;
        let mut refused_xx001 = 0u32;
        for seed in 0..80 {
            let env = SimEnv::new(seed, SimConfig::default());
            let geometry = Geometry::new(SEGMENT).unwrap();
            let world = Rc::new(World {
                env: env.clone(),
                config: Config {
                    geometry,
                    log_buffer: 128 << 10,
                    versions: 0,
                    budget: MemoryBudget::root("pages-rot", Limit::Unlimited),
                    max_frames: OPERATION_PINS + 4,
                    grow_by: 4 * PAGE_SIZE as u64,
                    apply,
                    check: |_| None,
                    undo: |_| None,
                    checkpoints: crate::checkpoints(&env),
                    free_trees: true,
                },
                first: 1,
                now: RefCell::default(),
                base: RefCell::default(),
                since: RefCell::default(),
                free: RefCell::default(),
                acked: Cell::new(Lsn::ZERO),
                values: Cell::new(0),
                coverage: Cell::default(),
            });
            let (e, budget) = (env.clone(), world.config.budget.clone());
            env.block_on(async move { create(e, geometry, &budget).await })
                .unwrap()
                .unwrap();

            for _ in 0..3 {
                let faults = DiskFaults {
                    crash_after_io: Some(env.sim_disk().io_count() + 1 + env.below(250)),
                    torn_ppm: 600_000,
                    bit_rot_ppm: 350_000,
                    bit_rot_in: PAGE_FILE,
                    ..DiskFaults::default()
                };
                let _ = env.block_on(round(Rc::clone(&world), Params::new(seed), Some(faults)));
                env.crash();
                env.sim_disk().set_faults(DiskFaults::default());

                let checked: Result<(), SqlState> = env
                    .block_on({
                        let w = Rc::clone(&world);
                        async move {
                            let store = Store::open(w.env.clone(), w.config.clone())
                                .await
                                .map_err(|e| e.sqlstate())?;
                            // Check every candidate page directly so `PoolError`
                            // preserves its `SqlState` (`XX001` on bit rot) while
                            // silent data mismatches panic immediately.
                            let (states, first) = w.states();
                            let read = w.found(&store).await.map_err(|e| e.sqlstate());
                            let closed = store.close().await;
                            let (found, free) = read?;
                            closed.map_err(|e| e.sqlstate())?;
                            let matching = states.iter().rposition(|s| *s == found);
                            match matching {
                                Some(n) if n >= first => {
                                    w.settle(found, free);
                                    Ok(())
                                }
                                other => panic!(
                                    "seed {seed}: silent corruption after bit rot \
                                     (matched={other:?}, first={first})"
                                ),
                            }
                        }
                    })
                    .unwrap();

                match checked {
                    Ok(()) => matched += 1,
                    Err(code) => {
                        assert_eq!(
                            code,
                            SqlState::DATA_CORRUPTED,
                            "seed {seed}: expected XX001 after bit rot in main.db, got {code}"
                        );
                        refused_xx001 += 1;
                        break;
                    }
                }
            }
        }
        assert!(matched > 20, "matched={matched}");
        assert!(refused_xx001 > 10, "refused_xx001={refused_xx001}");
    }

    /// Question 9: In a fault round (`faults.is_some()`), `round` must NOT
    /// accept a `DATA_CORRUPTED` (`XX001`) error returned by `Store::close`,
    /// yet lines 453-457 swallow every close error except `WalError::Corrupt`.
    #[test]
    fn round_rejects_data_corrupted_on_close_in_fault_round() {
        use columnite_storage::manifest::Manifest;
        use columnite_storage::manifests::FILES;

        // Pick a seed where `round`'s explicit checkpoint loop draws 0
        // iterations (`env.below(4) == 0`), so `ManifestError::Exhausted`
        // (`XX001`) reaches `store.close().await` at lines 453-457.
        let seed = (0..50u64)
            .find(|&s| {
                let probe = SimEnv::new(s, SimConfig::default());
                // `create` draws 2 u64s (cluster ID) and `Store::open` draws 1
                // u64 (open-record nonce) before `round` draws `ops` and the
                // explicit checkpoint count.
                for _ in 0..3 {
                    let _ = probe.next_u64();
                }
                probe.below(5) > 0 && probe.below(4) == 0
            })
            .unwrap();
        let env = SimEnv::new(seed, SimConfig::default());
        let geometry = Geometry::new(SEGMENT).unwrap();
        let world = Rc::new(World {
            env: env.clone(),
            config: Config {
                geometry,
                log_buffer: 128 << 10,
                versions: 0,
                budget: MemoryBudget::root("pages-close", Limit::Unlimited),
                max_frames: OPERATION_PINS + 8,
                grow_by: 4 * PAGE_SIZE as u64,
                apply,
                check: |_| None,
                undo: |_| None,
                // Enabled so `Store::close` runs its final checkpoint (`Shared::last`).
                checkpoints: columnite_storage::store::Checkpoints::DEFAULT,
                free_trees: true,
            },
            first: 1,
            now: RefCell::default(),
            base: RefCell::default(),
            since: RefCell::default(),
            free: RefCell::default(),
            acked: Cell::new(Lsn::ZERO),
            values: Cell::new(0),
            coverage: Cell::default(),
        });
        let (e, budget) = (env.clone(), world.config.budget.clone());
        env.block_on(async move { create(e, geometry, &budget).await })
            .unwrap()
            .unwrap();

        // Rewrite both manifests with `sequence = u64::MAX` so `Store::open`
        // succeeds, an operation modifies pages, and `Store::close`'s final
        // checkpoint fails with `ManifestError::Exhausted` (`XX001`).
        let e = env.clone();
        env.block_on(async move {
            let disk = e.disk();
            let file = disk.open(FILES[0]).await.unwrap();
            let (read, buf) = disk.read_at(file, 0, AlignedBuf::zeroed(4096)).await;
            read.unwrap();
            disk.close(file).await.unwrap();
            let mut manifest = Manifest::decode(&buf).unwrap();
            manifest.sequence = u64::MAX;
            let bytes = manifest.encode();
            for name in FILES {
                let file = disk.open(name).await.unwrap();
                let (written, _) = disk.write_at(file, 0, AlignedBuf::from_slice(&bytes)).await;
                written.unwrap();
                disk.fsync(file).await.unwrap();
                disk.close(file).await.unwrap();
            }
        })
        .unwrap();

        let params = Params {
            seed,
            rounds: 1,
            tasks: 1,
            ops: 4,
        };
        // Pass `Some(DiskFaults::default())`: `may_fail` is true (as in rounds
        // `0..p.rounds`), with ZERO injected I/O or disk-full faults.
        let res = env
            .block_on(round(
                Rc::clone(&world),
                params,
                Some(DiskFaults::default()),
            ))
            .unwrap();
        assert!(
            res.is_err(),
            "checker accepted a round whose Store::close failed with XX001 (ManifestError::Exhausted)"
        );
    }

    /// The model refuses a new page whose ID it already holds; a page that
    /// was there before may be changed again (review 7B).
    #[test]
    fn a_page_given_out_twice_is_wrong() {
        let env = SimEnv::new(1, SimConfig::default());
        let world = World {
            env: env.clone(),
            config: Config {
                geometry: Geometry::new(SEGMENT).unwrap(),
                log_buffer: 128 << 10,
                versions: 0,
                budget: MemoryBudget::root("pages-model", Limit::Unlimited),
                max_frames: OPERATION_PINS,
                grow_by: 4 * PAGE_SIZE as u64,
                apply,
                check: |_| None,
                undo: |_| None,
                checkpoints: columnite_storage::store::Checkpoints::OFF,
                free_trees: true,
            },
            first: 1,
            now: RefCell::default(),
            base: RefCell::default(),
            since: RefCell::default(),
            free: RefCell::default(),
            acked: Cell::new(Lsn::ZERO),
            values: Cell::new(0),
            coverage: Cell::default(),
        };
        let cells = Some([0; CELLS]);
        assert!(world.record(&[(1, cells), (2, cells)], 0, false).is_ok());
        assert!(world.record(&[(1, cells)], 1, false).is_ok());
        let again = world.record(&[(1, cells), (2, cells)], 1, false);
        assert!(matches!(again, Err(Trouble::Wrong(text)) if text.contains("page 2")));
        assert!(world.record(&[(1, None)], 1, false).is_ok());
        let new = world.record(&[(3, cells)], 0, false);
        assert!(matches!(new, Err(Trouble::Wrong(text)) if text.contains("not free")));
    }
}
