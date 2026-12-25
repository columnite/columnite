// SPDX-License-Identifier: AGPL-3.0-only

//! Gives back the pages of trees that nobody uses any more (P2-A10).
//!
//! A tree is handed over here in the step after which no new use of it can
//! begin. Uses under way hold a permit of the pool, so one task waits until
//! the permits of that time are gone. Then it takes the trees apart from
//! their right ends, a group at a time. What is left to do is on the system
//! root as well, so a crash forgets nothing.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::future::poll_fn;
use std::pin::pin;
use std::rc::{Rc, Weak};
use std::task::Poll;
use std::time::Duration;

use columnite_base::error::{SqlError, SqlState};
use columnite_base::id::TableId;
use columnite_btree::tree::{CUT_LOG, Target, Tree};
use columnite_buffer::change::change_len;
use columnite_buffer::pool::RELEASE_PINS;
use columnite_sys::Env;

use super::{Call, Cleaning, TransactionError, Transactions};
use crate::store::yield_now;
use crate::system::{REMOVE, RM_SYSTEM, SYSTEM_ROOT, System, TreeId};
use crate::table::{Table, TableError, decode_target};

/// Until the next attempt if there is no log space or no memory, and how long
/// a new tree waits while no page is given back.
const RETRY: Duration = Duration::from_secs(1);
/// Pins of a step: the system root and a node beside those for giving back.
const PINS: usize = 2 + RELEASE_PINS;

/// The open tables of a database.
pub(crate) type Tables<E> = RefCell<BTreeMap<TableId, Table<E>>>;

/// What the task does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    /// It does not run.
    #[default]
    Idle,
    /// It waits for those who may still use a tree.
    Waiting,
    /// It gives pages back.
    Working,
    /// Something is missing, and it will try again.
    Stuck,
}

/// The trees that were handed over.
pub(super) struct Dead<E: Env> {
    /// Gone if the database was dropped without being closed: then nothing
    /// is handed over any more.
    tables: RefCell<Weak<Tables<E>>>,
    /// A table stands for its indexes too.
    trees: RefCell<BTreeSet<TreeId>>,
    /// Those that are damaged or cannot be read. They stay as they are until
    /// the next opening.
    damaged: RefCell<BTreeSet<TreeId>>,
    state: Cell<State>,
    /// Entries that have left the system root since the opening.
    removed: Cell<u64>,
    /// Groups that have given pages back since the opening.
    groups: Cell<u64>,
    /// `Config::free_trees`.
    is_on: Cell<bool>,
}

impl<E: Env> Default for Dead<E> {
    fn default() -> Self {
        Self {
            tables: RefCell::default(),
            trees: RefCell::default(),
            damaged: RefCell::default(),
            state: Cell::default(),
            removed: Cell::default(),
            groups: Cell::default(),
            is_on: Cell::default(),
        }
    }
}

/// Hands the tree of a new index over unless it was filled, also if the
/// future that fills it is dropped.
pub(crate) struct Filling<E: Env + Clone + 'static> {
    all: Transactions<E>,
    /// `None` when it is filled.
    tree: Option<TreeId>,
}

impl<E: Env + Clone + 'static> Filling<E> {
    /// The index is there. Has to be said in the step in which that was
    /// logged: from now on its undo hands it over.
    pub(crate) fn done(mut self) {
        self.tree = None;
    }
}

impl<E: Env + Clone + 'static> Drop for Filling<E> {
    fn drop(&mut self) {
        if let Some(tree) = self.tree {
            self.all.bury(tree);
        }
    }
}

impl<E: Env + Clone + 'static> Transactions<E> {
    /// Takes over what an earlier run has left. Nobody can use it, so it can
    /// begin at once.
    ///
    /// # Arguments
    /// * `tables` - the open tables, from which dead ones are taken.
    /// * `trees` - those that are dropped on the system root.
    /// * `is_on` - see `Config::free_trees`.
    pub(crate) fn inherit(&self, tables: &Rc<Tables<E>>, trees: Vec<TreeId>, is_on: bool) {
        let dead = &self.0.dead;
        *dead.tables.borrow_mut() = Rc::downgrade(tables);
        dead.is_on.set(is_on);
        dead.trees.borrow_mut().extend(trees);
        self.begin_freeing_trees();
    }

    /// Hands a tree over: from this step on nobody finds it any more. The
    /// caller must not have borrowed any versions.
    pub(crate) fn bury(&self, tree: TreeId) {
        let dead = &self.0.dead;
        let Some(tables) = dead.tables.borrow().upgrade() else {
            return;
        };
        let table = match tree.index {
            None => tables.borrow_mut().remove(&tree.table),
            Some(_) => tables.borrow().get(&tree.table).cloned(),
        };
        // Its pages come on the list of free pages from now on (P2-A14).
        self.0.pool.end_owners(tree.owner());
        if let Some(table) = table {
            if tree.index.is_none() {
                // Also of one that is being filled.
                self.0.pool.end_owners(table.index_owners());
            }
            table.give_up(tree.index);
        }
        dead.trees.borrow_mut().insert(tree);
        self.begin_freeing_trees();
        // Those who wait for a queue that is closed now, and for a tree.
        self.wake();
        self.0.room.wake();
    }

    /// Notes that the tree of a new index is on the system root, in the step
    /// in which that was logged.
    pub(crate) fn filling(&self, tree: TreeId) -> Filling<E> {
        Filling {
            all: self.clone(),
            tree: Some(tree),
        }
    }

    /// Trees that were handed over and still have pages, a table counting as
    /// one, and trees that are damaged and stay until the next opening.
    pub(crate) fn dead_trees(&self) -> (usize, usize) {
        let dead = &self.0.dead;
        (dead.trees.borrow().len(), dead.damaged.borrow().len())
    }

    /// Whether a tree was handed over, itself or with its table. Asked only
    /// for those that are still on the system root.
    pub(crate) fn is_handed_over(&self, tree: TreeId) -> bool {
        let dead = &self.0.dead;
        let (trees, damaged) = (dead.trees.borrow(), dead.damaged.borrow());
        let table = TreeId {
            index: None,
            ..tree
        };
        [tree, table]
            .iter()
            .any(|id| trees.contains(id) || damaged.contains(id))
    }

    /// Entries that have left the system root since the opening.
    pub(crate) fn removed_trees(&self) -> u64 {
        self.0.dead.removed.get()
    }

    /// Waits until there is more room on the system root, if that can be
    /// soon. The caller holds neither a turn nor a permit nor memory.
    ///
    /// # Arguments
    /// * `before` - [`Transactions::removed_trees`] from before it looked.
    ///
    /// # Returns
    /// Whether to look again.
    ///
    /// # Errors
    /// Those of [`Call::check`].
    pub(crate) async fn wait_for_room(
        &self,
        call: &Call<'_, E>,
        before: u64,
    ) -> Result<bool, TransactionError> {
        let dead = &self.0.dead;
        let is_coming = || {
            let works = matches!(dead.state.get(), State::Waiting | State::Working);
            // Versions that go hand trees over.
            dead.is_on.get() && !self.0.closing.get() && (works || self.can_free())
        };
        loop {
            let groups = dead.groups.get();
            {
                let news = || dead.removed.get() != before || !is_coming() || call.check().is_err();
                let mut news = pin!(self.until(news));
                let mut pause = pin!(self.0.env.sleep(RETRY));
                poll_fn(|cx| {
                    if news.as_mut().poll(cx).is_ready() {
                        return Poll::Ready(());
                    }
                    pause.as_mut().poll(cx)
                })
                .await;
            }
            call.check()?;
            if dead.removed.get() != before {
                return Ok(true);
            }
            // A client may wait for this call and hold a permit that the
            // task waits for: then no group comes.
            if !is_coming() || dead.groups.get() == groups {
                return Ok(false);
            }
        }
    }

    fn begin_freeing_trees(&self) {
        let dead = &self.0.dead;
        let is_idle = dead.state.get() == State::Idle;
        if !dead.is_on.get() || !is_idle || dead.trees.borrow().is_empty() {
            return;
        }
        if let Some(cleaning) = self.clean() {
            dead.state.set(State::Waiting);
            // Dropped, the handle leaves the task alone.
            drop(self.0.env.spawn(self.clone().free_trees(cleaning)));
        }
    }

    async fn free_trees(self, cleaning: Cleaning<E>) {
        let dead = &self.0.dead;
        // It changes something only in the last step of each group, so it can
        // be dropped at any wait.
        let _ = cleaning.unless_over(self.free_all()).await;
        // In the step in which there was nothing left.
        dead.state.set(State::Idle);
        self.wake();
    }

    /// Ends when nothing is left to do, or the log or the pool has stopped.
    async fn free_all(&self) {
        let dead = &self.0.dead;
        loop {
            // Both in one step: what is handed over later has its own number.
            let trees: Vec<TreeId> = dead.trees.borrow().iter().copied().collect();
            let number = self.0.pool.newest_permit();
            if trees.is_empty() {
                return;
            }
            dead.state.set(State::Waiting);
            if self.0.pool.passed(number).await.is_err() {
                return;
            }
            dead.state.set(State::Working);
            for tree in trees {
                if !self.free_whole(tree).await {
                    return;
                }
                // Here, not before: it may be handed over twice.
                dead.trees.borrow_mut().remove(&tree);
                self.wake();
            }
        }
    }

    /// Gives a tree back, and with a table its indexes.
    ///
    /// # Returns
    /// `false` if the log or the pool has stopped.
    async fn free_whole(&self, tree: TreeId) -> bool {
        let dead = &self.0.dead;
        loop {
            let mut at = tree;
            match self.free_step(&mut at).await {
                Ok(true) => return true,
                Ok(false) => yield_now().await,
                Err(_) if self.0.wal.check().is_err() => return false,
                Err(e)
                    if !matches!(e.sqlstate(), SqlState::DISK_FULL | SqlState::OUT_OF_MEMORY) =>
                {
                    // Damaged, or it cannot be read: the others go on.
                    // The rows of a table stay with an index that stays.
                    dead.damaged.borrow_mut().insert(at);
                    if at == tree {
                        return true;
                    }
                }
                Err(_) => {
                    dead.state.set(State::Stuck);
                    // Nobody should wait for it now.
                    self.wake();
                    self.0.env.sleep(RETRY).await;
                    dead.state.set(State::Working);
                }
            }
        }
    }

    /// Gives the right end of a tree back, in one group.
    ///
    /// # Arguments
    /// * `tree` - becomes the index that comes before the rows of a table.
    ///
    /// # Returns
    /// Whether there was nothing left of it.
    async fn free_step(&self, tree: &mut TreeId) -> Result<bool, TableError> {
        let pool = &self.0.pool;
        let permit = pool.permit(PINS).await?;
        let system_root = permit.page(SYSTEM_ROOT).await?;
        let system = system_root.read(System::read)?;
        let system = system.ok_or(TableError::Damaged(SYSTEM_ROOT))?;
        if tree.index.is_none()
            && let Some(roots) = system.table(tree.table)
        {
            let damaged = self.0.dead.damaged.borrow();
            let ids = roots.index_ids().into_iter().map(|id| TreeId {
                index: Some(id),
                ..*tree
            });
            let mut left = ids.filter(|id| !damaged.contains(id));
            if let Some(index) = left.next() {
                *tree = index;
            }
        }
        let tree = *tree;
        let Some(root) = system.root(tree) else {
            return Ok(true);
        };
        // Also if only damaged indexes are left of a table.
        if !system.can_remove(tree) {
            return Err(TableError::Damaged(root));
        }
        let owner = tree.owner().ok_or(TableError::Damaged(SYSTEM_ROOT))?;
        let nodes = Tree::new(pool.clone(), root, owner);
        let target: Target = |key, value| Some(decode_target(key, value)?.1);
        let target = tree.index.is_none().then_some(target);
        let end = nodes.right_end(&permit, target).await?;
        let release = permit.give_back(&end.pages).await?;
        let body = tree.encode();
        let bytes = CUT_LOG.max(change_len(body.len()).unwrap_or(0));
        let credit = pool.credit_release(bytes, 1, &release).await?;
        let pin = end.parent().unwrap_or(&system_root);
        let is_last = end.parent().is_none();
        let done = pool.with_release(&[pin], release, credit, |w| {
            if !is_last {
                return Ok(nodes.cut_end(w, 0, &end)?);
            }
            // A record that does not fit would stop the server.
            let system = System::read(w.page(0));
            if !system.is_some_and(|system| system.can_remove(tree)) {
                return Err(TableError::Damaged(SYSTEM_ROOT));
            }
            w.change(0, RM_SYSTEM, REMOVE, &body);
            Ok(())
        })?;
        done?;
        self.0.dead.groups.set(self.0.dead.groups.get() + 1);
        if is_last {
            self.0.dead.removed.set(self.0.dead.removed.get() + 1);
            self.wake();
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests;
