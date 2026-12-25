// SPDX-License-Identifier: AGPL-3.0-only

//! A B+tree on a database: concurrent operations, splits, checkpoints,
//! crashes and recovery (P1-A21).
//!
//! Several tasks write, remove, read and scan the same few keys, whose
//! lengths go up to the longest allowed. The checker demands:
//!
//! 1. every answer agrees with a map that is changed in the order of the
//!    log;
//! 2. after an opening the tree holds the map after some prefix of the
//!    operations, which includes every acknowledged one;
//! 3. the tree is without faults then (`columnite_btree::check`).

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::Duration;

use columnite_base::error::{SqlError, SqlState};
use columnite_base::id::{Lsn, PageId, TableId};
use columnite_base::memory::{Limit, MemoryBudget};
use columnite_btree::check::{Stopped, check};
use columnite_btree::node::{MAX_ENTRY, MAX_KEY, Node, RM_BTREE, apply};
use columnite_btree::tree::{INIT_LOG, SPLIT_PINS, Tree, TreeError, init_root};
use columnite_buffer::access::Page;
use columnite_buffer::page::{Owner, PAGE_SIZE, PageType};
use columnite_buffer::pool::{ALLOCATION_PINS, PoolError};
use columnite_storage::create::create;
use columnite_storage::store::{Config, Store, StoreError};
use columnite_sys::Env;
use columnite_sys::rng::Rng;
use columnite_sys::sim::{DiskFaults, SimConfig, SimEnv};
use columnite_wal::segment::Geometry;

use crate::Failure;

const SCENARIO: &str = "tree";
const SEGMENT: u32 = 256 << 10;
/// Different keys.
const KEYS: u64 = 120;
const ROOT: PageId = PageId::new(1);

type Map = BTreeMap<Vec<u8>, Vec<u8>>;

/// The engine's check of the pages of a B+tree; others pass.
fn whole(page: Page<'_>) -> Option<&'static str> {
    match page.page_type()? {
        PageType::BtreeInner | PageType::BtreeLeaf => {
            Node::open(page).map_or(Some("not a node"), |node| node.problem())
        }
        _ => None,
    }
}

fn owner() -> Owner {
    Owner::table(TableId::new(1)).unwrap_or(Owner::SYSTEM)
}

/// Scenario parameters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Params {
    /// Seed of the environment.
    pub seed: u64,
    /// Rounds before the last one, which has no faults.
    pub rounds: u32,
    /// Tasks at the same time.
    pub tasks: u64,
    /// Most operations of a task in a round.
    pub ops: u32,
}

impl Params {
    /// Default parameters for `seed`.
    pub const fn new(seed: u64) -> Self {
        Self {
            seed,
            rounds: 3,
            tasks: 5,
            ops: 40,
        }
    }
}

/// Counts of what happened, to prove that the scenario reaches it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Coverage {
    /// Openings that succeeded.
    pub opened: u32,
    /// Changes acknowledged.
    pub acked: u32,
    /// Changes that an opening did not find.
    pub lost: u32,
    /// Checkpoints completed.
    pub checkpoints: u32,
    /// Most levels of a tree.
    pub levels: u32,
    /// Nodes of all trees at their openings.
    pub nodes: u32,
}

/// A key that was written or removed.
struct Change {
    end: Lsn,
    key: Vec<u8>,
    value: Option<Vec<u8>>,
}

struct World {
    env: SimEnv,
    config: Config,
    now: RefCell<Map>,
    base: RefCell<Map>,
    since: RefCell<Vec<Change>>,
    acked: Cell<Lsn>,
    ascending: Cell<u64>,
    coverage: Cell<Coverage>,
}

/// Why something ended.
enum Trouble {
    /// An error that the faults explain.
    Fault,
    /// A violation.
    Wrong(String),
}

impl From<TreeError> for Trouble {
    fn from(e: TreeError) -> Self {
        match e.sqlstate() {
            SqlState::IO_ERROR => Self::Fault,
            _ => Self::Wrong(e.to_string()),
        }
    }
}

impl From<PoolError> for Trouble {
    fn from(e: PoolError) -> Self {
        TreeError::Pool(e).into()
    }
}

fn change(map: &mut Map, change: &Change) {
    match &change.value {
        Some(value) => map.insert(change.key.clone(), value.clone()),
        None => map.remove(&change.key),
    };
}

impl World {
    fn count(&self, f: impl FnOnce(&mut Coverage)) {
        let mut c = self.coverage.get();
        f(&mut c);
        self.coverage.set(c);
    }

    /// Key number `n`. Long ones differ only in their last bytes.
    fn key(n: u64) -> Vec<u8> {
        let len = match n % 5 {
            0..=2 => MAX_KEY - 2,
            3 => 700,
            _ => 0,
        };
        let mut key = vec![b'k'; len];
        key.extend([u8::try_from(n % 251).unwrap_or(0), b'x']);
        key
    }

    /// One operation: most change the tree.
    async fn operate(&self, store: &Store<SimEnv>) -> Result<(), Trouble> {
        let (env, pool) = (&self.env, store.pool());
        let tree = Tree::new(pool.clone(), ROOT, owner());
        let mut key = Self::key(env.below(KEYS));
        let what = env.below(10);
        if what == 0 {
            // At the end of the tree, always further.
            self.ascending.set(self.ascending.get() + 1);
            key = [vec![b'z'; 300], self.ascending.get().to_be_bytes().to_vec()].concat();
        }
        match what {
            0..=5 => {
                let permit = pool.permit(SPLIT_PINS).await?;
                let most = (MAX_ENTRY - key.len()).min(900) as u64;
                let mut value = vec![0; usize::try_from(env.below(most + 1)).unwrap_or(0)];
                env.fill(&mut value);
                let end = tree.put(&permit, &key, &value).await?;
                self.changed(store, end, key, Some(value)).await
            }
            6..=7 => {
                let permit = pool.permit(1).await?;
                let (found, end) = tree.delete(&permit, &key).await?;
                let expected = self.now.borrow().contains_key(&key);
                if found != expected {
                    return Err(Trouble::Wrong(format!("delete found {found}")));
                }
                if found {
                    return self.changed(store, end, key, None).await;
                }
                self.certain(|k| k == key.as_slice(), end)?;
                let durable = store.wal().wait_durable(end).await;
                Ok(durable.map_err(PoolError::Log)?)
            }
            8 => {
                let permit = pool.permit(1).await?;
                let (value, lsn) = tree.get(&permit, &key).await?;
                if value.as_ref() != self.now.borrow().get(&key) {
                    return Err(Trouble::Wrong(format!("get of {key:?}")));
                }
                self.certain(|k| k == key.as_slice(), lsn)
            }
            _ => {
                let permit = pool.permit(1).await?;
                let mut from = Some(key);
                while let Some(key) = from {
                    let batch = tree.scan(&permit, &key).await?;
                    let now = self.now.borrow();
                    let expected = now
                        .range(key.clone()..)
                        .take_while(|(k, _)| batch.next.as_ref().is_none_or(|next| *k < next));
                    if !expected.eq(batch.entries.iter().map(|(k, v)| (k, v))) {
                        return Err(Trouble::Wrong("a scan differs".into()));
                    }
                    drop(now);
                    let next = batch.next.as_deref();
                    let within = |k: &[u8]| k >= key.as_slice() && next.is_none_or(|next| k < next);
                    self.certain(within, batch.lsn)?;
                    from = batch.next;
                }
                Ok(())
            }
        }
    }

    /// Checks the position that a read returned: the answer is certain once
    /// the log is durable up to there, so every change that it may have seen
    /// lies before. Called right after the read, before any other task runs.
    fn certain(&self, within: impl Fn(&[u8]) -> bool, lsn: Lsn) -> Result<(), Trouble> {
        let since = self.since.borrow();
        match since.iter().find(|c| within(&c.key) && c.end > lsn) {
            Some(c) => Err(Trouble::Wrong(format!(
                "a read is certain at {} before a change it saw, which ends at {}",
                lsn.get(),
                c.end.get()
            ))),
            None => Ok(()),
        }
    }

    /// Notes a change, right after it was made, and waits until it is
    /// durable.
    async fn changed(
        &self,
        store: &Store<SimEnv>,
        end: Lsn,
        key: Vec<u8>,
        value: Option<Vec<u8>>,
    ) -> Result<(), Trouble> {
        let done = Change { end, key, value };
        change(&mut self.now.borrow_mut(), &done);
        self.since.borrow_mut().push(done);
        let durable = store.wal().wait_durable(end).await;
        durable.map_err(PoolError::Log)?;
        self.acked.set(self.acked.get().max(end));
        self.count(|c| c.acked += 1);
        Ok(())
    }

    /// Makes the tree if there is none, checks it and compares it.
    async fn compare(&self, store: &Store<SimEnv>) -> Result<(), Trouble> {
        let pool = store.pool();
        let permit = pool.permit(1 + ALLOCATION_PINS).await?;
        let exists = match permit.page(ROOT).await {
            Ok(_) => true,
            Err(PoolError::Unmapped(_)) => false,
            Err(e) => return Err(e.into()),
        };
        if !exists {
            let new = permit.allocate(1).await?;
            let credit = pool.credit_new(INIT_LOG, 0, &new).await?;
            let made = pool.with_new(&[], new, credit, |w| {
                init_root(w, 0, owner());
                Ok::<_, ()>(())
            })?;
            let end = made.ok().and_then(|made| made.1).unwrap_or_default();
            let durable = store.wal().wait_durable(end).await;
            durable.map_err(PoolError::Log)?;
        }
        let read = async |id| {
            permit.page(id).await?.read(|page| {
                let mut bytes = Vec::with_capacity(PAGE_SIZE);
                page.copy_to(0..PAGE_SIZE, &mut bytes);
                bytes
            })
        };
        let summary = match check(ROOT, owner(), read, |_, _| {}).await {
            Ok(summary) => summary,
            Err(Stopped::Fault(fault)) => return Err(Trouble::Wrong(fault.to_string())),
            Err(Stopped::Read(e)) => return Err(e.into()),
        };
        let tree = Tree::new(pool.clone(), ROOT, owner());
        let (mut found, mut from) = (Map::new(), Some(Vec::new()));
        while let Some(key) = from {
            let batch = tree.scan(&permit, &key).await?;
            found.extend(batch.entries);
            from = batch.next;
        }
        if summary.entries != found.len() as u64 {
            return Err(Trouble::Wrong("a scan misses entries".into()));
        }
        // The state after each prefix that has all that was acknowledged.
        let mut state = self.base.borrow().clone();
        let since = std::mem::take(&mut *self.since.borrow_mut());
        let acked = since.iter().take_while(|c| c.end <= self.acked.get());
        let acked = acked.count();
        for done in &since[..acked] {
            change(&mut state, done);
        }
        let mut lost = since.len() - acked;
        for done in &since[acked..] {
            if state == found {
                break;
            }
            change(&mut state, done);
            lost -= 1;
        }
        if state != found {
            return Err(Trouble::Wrong(format!(
                "{} entries are as after no prefix with the {acked} acknowledged changes",
                found.len()
            )));
        }
        self.count(|c| {
            c.opened += 1;
            c.lost += u32::try_from(lost).unwrap_or(0);
            c.levels = c.levels.max(summary.levels.into());
            c.nodes += u32::try_from(summary.nodes).unwrap_or(0);
        });
        self.base.borrow_mut().clone_from(&found);
        *self.now.borrow_mut() = found;
        self.acked.set(Lsn::ZERO);
        Ok(())
    }

    /// The faults of one round.
    fn faults(&self) -> DiskFaults {
        let env = &self.env;
        let crash = (env.below(4) != 0).then(|| env.sim_disk().io_count() + 1 + env.below(700));
        DiskFaults {
            crash_after_io: crash,
            torn_ppm: 600_000,
            io_error_ppm: if env.below(6) == 0 { 3_000 } else { 0 },
            ..DiskFaults::default()
        }
    }
}

/// Opens the database, works with it and closes it.
async fn round(world: Rc<World>, p: Params, faults: Option<DiskFaults>) -> Result<(), String> {
    let env = world.env.clone();
    let may_fail = faults.is_some();
    env.sim_disk().set_faults(faults.unwrap_or_default());
    let is_fault = |e: &StoreError| may_fail && e.sqlstate() == SqlState::IO_ERROR;
    let store = match Store::open(env.clone(), world.config.clone()).await {
        Ok(store) => store,
        Err(e) if is_fault(&e) => return Ok(()),
        Err(e) => return Err(format!("did not open: {e}")),
    };
    match world.compare(&store).await {
        Ok(()) => {}
        Err(Trouble::Fault) if may_fail => {
            let _ = store.close().await;
            return Ok(());
        }
        Err(Trouble::Fault) => return Err("an I/O error without faults".into()),
        Err(Trouble::Wrong(e)) => return Err(e),
    }
    let store = Rc::new(store);
    let mut tasks = Vec::new();
    for _ in 0..p.tasks {
        let (world, store) = (Rc::clone(&world), Rc::clone(&store));
        let ops = world.env.below(u64::from(p.ops) + 1);
        tasks.push(env.spawn(async move {
            for _ in 0..ops {
                match world.operate(&store).await {
                    Ok(()) => {}
                    Err(Trouble::Fault) if may_fail => return Ok(()),
                    Err(Trouble::Fault) => return Err("an I/O error without faults".into()),
                    Err(Trouble::Wrong(e)) => return Err(e),
                }
            }
            Ok(())
        }));
    }
    for _ in 0..env.below(3) {
        env.sleep(Duration::from_micros(env.below(9000))).await;
        match store.checkpoint().await {
            Ok(()) => world.count(|c| c.checkpoints += 1),
            Err(e) if is_fault(&e) => break,
            Err(e) => return Err(format!("checkpoint: {e}")),
        }
    }
    for task in tasks {
        task.await?;
    }
    let Ok(store) = Rc::try_unwrap(store) else {
        return Err("a task still holds the database".into());
    };
    match store.close().await {
        Err(e) if !is_fault(&e) => Err(format!("close: {e}")),
        _ => Ok(()),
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
    let spare = usize::try_from(env.below(40)).unwrap_or(0);
    let world = Rc::new(World {
        env: env.clone(),
        config: Config {
            geometry,
            log_buffer: 256 << 10,
            versions: 0,
            budget: MemoryBudget::root("tree", Limit::Unlimited),
            max_frames: SPLIT_PINS + spare,
            grow_by: 16 * PAGE_SIZE as u64,
            apply: |change, page| change.rm == RM_BTREE && apply(change, page),
            check: whole,
            undo: |_| None,
            checkpoints: crate::checkpoints(&env),
            free_trees: true,
        },
        now: RefCell::default(),
        base: RefCell::default(),
        since: RefCell::default(),
        acked: Cell::new(Lsn::ZERO),
        ascending: Cell::new(0),
        coverage: Cell::default(),
    });
    let (e, budget) = (env.clone(), world.config.budget.clone());
    let created = env.block_on(async move { create(e, geometry, &budget).await });
    created.map_err(stuck)?.map_err(|e| fail(e.to_string()))?;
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
    fn trees_survive_and_every_case_is_reached() {
        let mut sum = Coverage::default();
        for seed in 0..150 {
            let c = run_counted(&Params::new(seed)).unwrap_or_else(|f| panic!("{f}"));
            sum.opened += c.opened;
            sum.acked += c.acked;
            sum.lost += c.lost;
            sum.checkpoints += c.checkpoints;
            sum.levels = sum.levels.max(c.levels);
            sum.nodes += c.nodes;
        }
        println!("{sum:?}");
        assert!(sum.opened > 400 && sum.acked > 10_000, "{sum:?}");
        assert!(sum.lost > 30 && sum.checkpoints > 100, "{sum:?}");
        assert!(sum.levels >= 3 && sum.nodes > 4000, "{sum:?}");
    }

    #[test]
    fn a_read_tells_how_far_to_wait_for_what_it_saw() {
        let cfg = SimConfig {
            max_io_latency_ns: 5_000_000,
            ..SimConfig::default()
        };
        let env = SimEnv::new(7, cfg);
        let geometry = Geometry::new(SEGMENT).unwrap();
        let world = Rc::new(World {
            env: env.clone(),
            config: Config {
                geometry,
                log_buffer: 256 << 10,
                versions: 0,
                budget: MemoryBudget::root("tree-test", Limit::Unlimited),
                max_frames: 2 * SPLIT_PINS,
                grow_by: 16 * PAGE_SIZE as u64,
                apply: |change, page| change.rm == RM_BTREE && apply(change, page),
                check: whole,
                undo: |_| None,
                checkpoints: crate::checkpoints(&env),
                free_trees: true,
            },
            now: RefCell::default(),
            base: RefCell::default(),
            since: RefCell::default(),
            acked: Cell::new(Lsn::ZERO),
            ascending: Cell::new(0),
            coverage: Cell::default(),
        });

        let (e, budget) = (env.clone(), world.config.budget.clone());
        env.block_on(async move { create(e, geometry, &budget).await })
            .unwrap()
            .unwrap();

        // Open store, create empty tree via `compare`, then put a key without waiting for WAL flush,
        // read and accept it via the same logic `World::operate` arm 8 uses, and crash immediately.
        let (w1, e1) = (Rc::clone(&world), env.clone());
        let read_before_crash = env
            .block_on(async move {
                let store = Store::open(e1, w1.config.clone()).await.unwrap();
                assert!(w1.compare(&store).await.is_ok());

                let tree = Tree::new(store.pool().clone(), ROOT, owner());
                let permit = store.pool().permit(SPLIT_PINS).await.unwrap();
                let key = b"uncommitted-key".to_vec();
                let val = b"uncommitted-val".to_vec();
                let end = tree.put(&permit, &key, &val).await.unwrap();

                // As `World::changed` does before `wait_durable(end).await`:
                let done = Change {
                    end,
                    key: key.clone(),
                    value: Some(val.clone()),
                };
                change(&mut w1.now.borrow_mut(), &done);
                w1.since.borrow_mut().push(done);
                assert!(store.wal().durable() < end, "WAL must not be durable yet");

                // What `World::operate` checks after a get:
                let r_permit = store.pool().permit(1).await.unwrap();
                let (got, lsn) = tree.get(&r_permit, &key).await.unwrap();
                assert_eq!(got.as_ref(), w1.now.borrow().get(&key));
                assert_eq!(got, Some(val));
                // The read is certain only once the log is durable up to the
                // put, and the scenario checks that it says so.
                assert!(lsn >= end);
                assert!(w1.certain(|k| k == key.as_slice(), lsn).is_ok());
                got
            })
            .unwrap();
        assert!(read_before_crash.is_some());

        // Power loss before the WAL flush finishes.
        env.crash();

        // After recovery the put is gone. Neither it nor the read was confirmed, as nobody waited
        // for the position that the read returned, so the scenario accepts the loss.
        let (w2, e2) = (Rc::clone(&world), env.clone());
        let (post_crash_val, compare_ok) = env
            .block_on(async move {
                let store = Store::open(e2, w2.config.clone()).await.unwrap();
                let compare_ok = w2.compare(&store).await.is_ok();
                let tree = Tree::new(store.pool().clone(), ROOT, owner());
                let permit = store.pool().permit(1).await.unwrap();
                let (val, _) = tree.get(&permit, b"uncommitted-key").await.unwrap();
                store.close().await.unwrap();
                (val, compare_ok)
            })
            .unwrap();
        assert_eq!(post_crash_val, None);
        assert!(compare_ok);
    }

    #[test]
    fn get_lsn_protects_confirmed_read_across_crash() {
        let cfg = SimConfig {
            max_io_latency_ns: 5_000_000,
            ..SimConfig::default()
        };
        let env = SimEnv::new(11, cfg);
        let geometry = Geometry::new(SEGMENT).unwrap();
        let config = Config {
            geometry,
            log_buffer: 256 << 10,
            versions: 0,
            budget: MemoryBudget::root("tree-lsn", Limit::Unlimited),
            max_frames: 2 * SPLIT_PINS,
            grow_by: 16 * PAGE_SIZE as u64,
            apply: |change, page| change.rm == RM_BTREE && apply(change, page),
            check: whole,
            undo: |_| None,
            checkpoints: crate::checkpoints(&env),
            free_trees: true,
        };
        let (e, budget) = (env.clone(), config.budget.clone());
        env.block_on(async move { create(e, geometry, &budget).await })
            .unwrap()
            .unwrap();

        let (e1, c1) = (env.clone(), config.clone());
        env.block_on(async move {
            let store = Store::open(e1, c1).await.unwrap();
            let pool = store.pool();
            let permit = pool.permit(SPLIT_PINS).await.unwrap();
            let new = permit.allocate(1).await.unwrap();
            let credit = pool.credit_new(INIT_LOG, 0, &new).await.unwrap();
            let made = pool
                .with_new(&[], new, credit, |w| {
                    init_root(w, 0, owner());
                    Ok::<_, ()>(())
                })
                .unwrap()
                .unwrap();
            store.wal().wait_durable(made.1.unwrap()).await.unwrap();

            let tree = Tree::new(pool.clone(), ROOT, owner());
            // Durable baseline value v1 (so Lsn::new(1) is already <= durable).
            let end1 = tree.put(&permit, b"k", b"v1").await.unwrap();
            store.wal().wait_durable(end1).await.unwrap();

            // Write v2 without waiting on `end2`; instead, confirm via `Tree::get`'s returned LSN!
            let end2 = tree.put(&permit, b"k", b"v2").await.unwrap();
            assert!(store.wal().durable() < end2);
            let r_permit = pool.permit(1).await.unwrap();
            let (seen, read_lsn) = tree.get(&r_permit, b"k").await.unwrap();
            assert_eq!(seen.as_deref(), Some(&b"v2"[..]));
            store.wal().wait_durable(read_lsn).await.unwrap();
        })
        .unwrap();

        // Crash right after `wait_durable(read_lsn)` returned!
        env.crash();

        let (e2, c2) = (env.clone(), config);
        let recovered = env
            .block_on(async move {
                let store = Store::open(e2, c2).await.unwrap();
                let tree = Tree::new(store.pool().clone(), ROOT, owner());
                let permit = store.pool().permit(1).await.unwrap();
                let (val, _) = tree.get(&permit, b"k").await.unwrap();
                store.close().await.unwrap();
                val
            })
            .unwrap();
        assert_eq!(recovered.as_deref(), Some(&b"v2"[..]));
    }
}
