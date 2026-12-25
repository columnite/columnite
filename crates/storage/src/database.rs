// SPDX-License-Identifier: AGPL-3.0-only

//! An open database with its tables.

use std::collections::BTreeSet;
use std::rc::Rc;

use columnite_base::id::{IndexId, Lsn, PageId, TableId, Ts};
use columnite_btree::node;
use columnite_btree::tree::{INIT_LOG, init_root};
use columnite_buffer::access::{Page, PageMut};
use columnite_buffer::change::{Change, TXN_LEN, change_len};
use columnite_buffer::page::{Owner, PageType};
use columnite_buffer::pool::{ALLOCATION_PINS, Permit, Pin, PoolError};
use columnite_hot::page as hot;
use columnite_sys::Env;

use crate::store::{Config, Store};
use crate::system::{self, IndexRoot, RM_SYSTEM, Roots, SYSTEM_ROOT, System, TreeId};
use crate::table::{IndexSchema, MAX_PINS, Schema, Table, TableError};
use crate::transaction::{
    BASE, Call, Filling, Level, Tables, Transaction, Transactions, VersionCounts,
};
use crate::turn::{Turn, Turns};
use crate::versions::{self, Index, LOCK_CHARGE, MAX_CHARGE};

/// Least `log_buffer`: the records of any operation fit into it. The largest
/// is an update that moves a row of a table with 16 indexes, which changes 18
/// pages (287 KiB of images).
pub const MIN_LOG_BUFFER: u64 = 1 << 20;

/// Least `versions`: what one call can need fits.
pub const MIN_VERSIONS: usize = 128 << 10;
// The hint of `TableError::Limits` names it.
const _: () = assert!(MAX_CHARGE + BASE <= MIN_VERSIONS);

/// An open database.
///
/// It must be closed with [`Database::close`] before it is opened again in the
/// same process, also after an error.
pub struct Database<E: Env> {
    store: Store<E>,
    transactions: Transactions<E>,
    /// One object per table, because it knows the next row ID and gives the
    /// turns of those who change it.
    tables: Rc<Tables<E>>,
    /// For creating and opening tables.
    turns: Turns,
}

/// What the page file is used for, without the pages of the mapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpaceCounts {
    /// Pages that were given out once, with those that are free.
    pub pages: u64,
    /// Pages that are free and will be used before the file grows.
    pub free: u64,
    /// Dropped trees whose pages are still to be given back. A table counts
    /// as one, with its indexes.
    pub dead_trees: usize,
    /// Dropped trees that are damaged or cannot be read. They stay until the next opening tries
    /// again.
    pub damaged_trees: usize,
    /// Allocations since the opening that found a page on the list of free pages
    /// that is in use or not intact in its slot, and took theirs from the end of
    /// the file (P2-A14). The list or the mapping is damaged then, or that page.
    pub distrusted: u64,
    /// The same because of an I/O error when such a page was read. If this
    /// rises again and again, free pages are not used any more.
    pub unread: u64,
}

/// Applies the records of all resource managers above the pool.
fn apply(change: Change<'_>, page: &mut PageMut<'_>) -> bool {
    match change.rm {
        node::RM_BTREE => node::apply(change, page),
        hot::RM_HOT => hot::apply(change, page),
        RM_SYSTEM => system::apply(change, page),
        _ => false,
    }
}

/// What reverses a change of a transaction: of rows or of tables.
fn undo(change: Change<'_>) -> Option<(u8, Vec<u8>)> {
    match change.rm {
        RM_SYSTEM => system::compensation(change),
        _ => hot::compensation(change),
    }
}

/// Checks a page of any type above the pool as it comes into memory, so
/// that its owner never meets one that is broken (broad review B1).
///
/// # Complexity
/// O(n log n) for n entries or values of the page.
fn check(page: Page<'_>) -> Option<&'static str> {
    let kind = page.page_type()?;
    // The system root is one page (broad review A2).
    if (kind == PageType::SystemRoot) != (page.page_id() == SYSTEM_ROOT) {
        return Some("only the system root has its type");
    }
    match kind {
        PageType::BtreeInner | PageType::BtreeLeaf => match node::Node::open(page) {
            Some(node) => node.problem(),
            None => Some("not a node of a B+tree"),
        },
        PageType::HotRow => match hot::HotPage::open(page) {
            Some(hot) => hot.problem(),
            None => Some("not a page of rows"),
        },
        PageType::SystemRoot => System::read(page)
            .is_none()
            .then_some("the system root is damaged"),
        // The buffer pool checks the pages of the mapping itself.
        PageType::Mapping | PageType::Space | PageType::FreeList => None,
    }
}

/// Where the first tables of a new database are, right behind the system root.
fn first_tables(system: &[usize]) -> Vec<Roots> {
    let mut pages = (SYSTEM_ROOT.get() + 1..).map(PageId::new);
    let mut ids = (1..).map(IndexId::new);
    let tables = (1..).map(TableId::new).zip(system);
    let tables = tables.map(|(table, &indexes)| Roots {
        table,
        rows: pages.next().unwrap_or_default(),
        indexes: ids
            .by_ref()
            .zip(pages.by_ref())
            .take(indexes)
            .map(|(id, root)| IndexRoot {
                id,
                root,
                dropped: false,
            })
            .collect(),
        dropped: false,
    });
    tables.collect()
}

impl<E: Env + Clone + 'static> Database<E> {
    /// Opens a database that [`crate::create::create`] has made, see
    /// [`Store::open`].
    ///
    /// # Arguments
    /// * `config` - its `apply`, `undo` and `check` are replaced.
    ///
    /// # Errors
    /// [`TableError::Limits`] if the log buffer, the pool or the memory for
    /// versions is too small; [`TableError::Store`], also if the budget has not
    /// enough for all of them; [`TableError::Damaged`]. Everything is closed
    /// then.
    pub async fn open(env: E, config: Config) -> Result<Self, TableError> {
        Self::open_with(env, config, &[]).await
    }

    /// Opens a database that has tables of its own from the beginning: those
    /// of the catalog (P2-A9). The first opening makes them together with the
    /// system root, so there is no database without them, and they always
    /// have the same IDs: 1, 2, and so on, as have their indexes.
    ///
    /// # Arguments
    /// * `config` - as for [`Database::open`].
    /// * `system` - how many indexes each of these tables has.
    ///
    /// # Errors
    /// Those of [`Database::open`]; [`TableError::Damaged`] also if one of the
    /// tables or indexes is missing, or there is one more index.
    pub async fn open_with(
        env: E,
        mut config: Config,
        system: &[usize],
    ) -> Result<Self, TableError> {
        if config.log_buffer < MIN_LOG_BUFFER
            || config.max_frames < MAX_PINS
            || config.versions < MIN_VERSIONS
        {
            return Err(TableError::Limits);
        }
        config.apply = apply;
        config.check = check;
        config.undo = undo;
        let memory = Transactions::<E>::reserve(&config.budget, config.versions)?;
        let free_trees = config.free_trees;
        let store = Store::open(env.clone(), config).await?;
        match Self::prepare(&store, system).await {
            Ok(system) => {
                store.pool().begin_owners(system.live_owners());
                let transactions = Transactions::new(env, &store, apply, memory);
                let tables = Rc::default();
                transactions.inherit(&tables, system.dead(), free_trees);
                Ok(Self {
                    store,
                    transactions,
                    tables,
                    turns: Turns::default(),
                })
            }
            Err(e) => {
                // The first error counts.
                let _ = store.close().await;
                Err(e)
            }
        }
    }

    /// Makes the system root in a new database, and the first tables with
    /// it. In another one they have to be there.
    ///
    /// # Returns
    /// What the system root says.
    async fn prepare(store: &Store<E>, system: &[usize]) -> Result<System, TableError> {
        let pool = store.pool();
        let first = first_tables(system);
        let trees: usize = first.iter().map(|roots| 1 + roots.indexes.len()).sum();
        let permit = pool.permit(1 + trees + ALLOCATION_PINS).await?;
        match permit.page(SYSTEM_ROOT).await {
            Ok(pin) => {
                let there = pin.read(System::read)?;
                let there = there.filter(|there| {
                    let mut tables = there.tables.iter();
                    first.iter().all(|new| {
                        tables.next().is_some_and(|old| {
                            let is_whole = !old.dropped && old.indexes.iter().all(|i| !i.dropped);
                            is_whole && old.table == new.table && old.index_ids() == new.index_ids()
                        })
                    })
                });
                return there.ok_or(TableError::Damaged(SYSTEM_ROOT));
            }
            Err(PoolError::Unmapped(_)) => {}
            Err(e) => return Err(e.into()),
        }
        let new = permit.allocate(1 + trees).await?;
        if new.id(0) != SYSTEM_ROOT {
            // There are other pages already: it was lost.
            return Err(TableError::Damaged(SYSTEM_ROOT));
        }
        let bodies: Vec<_> = first.iter().map(Roots::encode).collect();
        let lens = bodies.iter().map(|body| change_len(body.len()));
        let lens: Option<usize> = lens.chain([change_len(0)]).sum();
        let bytes = trees * INIT_LOG + lens.ok_or(TableError::Schema)?;
        let owners: Option<Vec<Owner>> = first
            .iter()
            .flat_map(|roots| {
                let indexes = roots.indexes.iter().map(|index| Owner::index(index.id));
                std::iter::once(Owner::table(roots.table)).chain(indexes)
            })
            .collect();
        let owners = owners.ok_or(TableError::Schema)?;
        let credit = pool.credit_new(bytes, 0, &new);
        let credit = credit.await?;
        let done = pool.with_new(&[], new, credit, |w| {
            w.init(0, RM_SYSTEM, system::INIT, &[]);
            for (index, &owner) in owners.iter().enumerate() {
                init_root(w, 1 + index, owner);
            }
            for body in &bodies {
                w.change(0, RM_SYSTEM, system::ADD, body);
            }
            Ok::<_, TableError>(())
        })?;
        let ((), end) = done?;
        let durable = store.wal().wait_durable(end.unwrap_or_default()).await;
        durable.map_err(PoolError::Log)?;
        let there = permit.page(SYSTEM_ROOT).await?.read(System::read)?;
        there.ok_or(TableError::Damaged(SYSTEM_ROOT))
    }

    /// What is below the tables.
    pub const fn store(&self) -> &Store<E> {
        &self.store
    }

    /// Begins a transaction.
    pub fn begin(&self, level: Level) -> Transaction<E> {
        self.transactions.begin(level)
    }

    /// Waits until nothing is done in the background any more: no rollback,
    /// no old version to be freed, no index entry to be removed, no tree to
    /// be given back. For checks;
    /// on a full disk it may never return.
    pub async fn quiet(&self) {
        self.transactions.quiet().await;
    }

    /// Counts the memory of all versions again and compares it with what the
    /// transactions know, for checks. It is so between any two steps.
    ///
    /// # Errors
    /// The difference.
    ///
    /// # Complexity
    /// O(versions of all tables).
    pub fn check_versions(&self) -> Result<(), String> {
        let tables = self.tables.borrow();
        let there = tables.values().map(Table::charges);
        let there = there.fold((0, 0), |sum, one| (sum.0 + one.0, sum.1 + one.1));
        self.transactions.check_room(there)
    }

    /// What the bounded memory for old versions has led to since the opening.
    pub fn version_counts(&self) -> VersionCounts {
        self.transactions.version_counts()
    }

    /// What the page file is used for.
    ///
    /// # Errors
    /// [`TableError::Store`].
    pub async fn space(&self) -> Result<SpaceCounts, TableError> {
        let permit = self.store.pool().permit(1).await?;
        let (next, _) = permit.counters().await?;
        let free = permit.free_count().await?;
        let (dead_trees, damaged_trees) = self.transactions.dead_trees();
        Ok(SpaceCounts {
            pages: next - 1,
            free,
            dead_trees,
            damaged_trees,
            distrusted: self.store.pool().distrusted(),
            unread: self.store.pool().unread(),
        })
    }

    /// Compares the owners whose pages the pool protects (P2-A14) with the
    /// system root and the trees that were handed over, for checks.
    ///
    /// # Returns
    /// The difference, if there is one.
    ///
    /// # Errors
    /// Those of reading the system root.
    pub async fn check_owners(&self) -> Result<Option<String>, TableError> {
        let permit = self.store.pool().permit(1).await?;
        let system = permit.page(SYSTEM_ROOT).await?.read(System::read)?;
        let system = system.ok_or(TableError::Damaged(SYSTEM_ROOT))?;
        let is_used = |tree| !self.transactions.is_handed_over(tree);
        let wanted = system.trees().filter(|&tree| is_used(tree));
        let wanted: BTreeSet<u32> = wanted.filter_map(TreeId::owner).map(Owner::raw).collect();
        let found = self.store.pool().owners();
        Ok((found != wanted).then(|| format!("owners in use are {found:?}, not {wanted:?}")))
    }

    /// All transactions.
    #[cfg(test)]
    pub(crate) const fn transactions(&self) -> &Transactions<E> {
        &self.transactions
    }

    /// The turns of those who create and open tables.
    #[cfg(test)]
    pub(crate) const fn turns(&self) -> &Turns {
        &self.turns
    }

    /// The tables that are committed and their indexes, also those that
    /// somebody is about to drop.
    ///
    /// # Returns
    /// They stay so after a crash.
    ///
    /// # Errors
    /// [`TableError::Store`], [`TableError::Damaged`].
    pub async fn tables(&self) -> Result<Vec<Roots>, TableError> {
        let permit = self.store.pool().permit(1).await?;
        let root = permit.page(SYSTEM_ROOT).await?;
        let (there, seen) = {
            // The page and the versions of the tables, in one step.
            let system = root.read(System::read)?;
            let system = system.ok_or(TableError::Damaged(SYSTEM_ROOT))?;
            let mut transaction = self.begin(Level::ReadCommitted);
            let statement = transaction.statement()?;
            let mut there = Vec::new();
            for mut roots in system.tables {
                // Without an object nothing has happened to it since the
                // opening.
                let table = self.tables.borrow().get(&roots.table).cloned();
                let is_there = table.as_ref().map(|table| table.is_there(&statement));
                if is_there.unwrap_or(Ok(!roots.dropped))? {
                    let usable = table.map(|table| table.indexes(&statement)).transpose()?;
                    roots.indexes.retain(|index| match &usable {
                        Some(usable) => usable.iter().any(|(id, _)| *id == index.id),
                        None => !index.dropped,
                    });
                    for index in &mut roots.indexes {
                        index.dropped = false;
                    }
                    roots.dropped = false;
                    there.push(roots);
                }
            }
            (there, transaction.txn().depends_on())
        };
        drop((root, permit));
        self.durable(seen).await?;
        Ok(there)
    }

    async fn durable(&self, end: Lsn) -> Result<(), TableError> {
        let durable = self.store.wal().wait_durable(end).await;
        Ok(durable.map_err(PoolError::Log)?)
    }

    /// Creates an empty table, in a transaction of its own.
    ///
    /// # Returns
    /// The table, when it is durable.
    ///
    /// # Errors
    /// Those of [`Database::create_table_in`]. There is no table then, unless
    /// the log has stopped: nobody knows then what the next opening finds.
    pub async fn create_table(&self, schema: Schema) -> Result<Table<E>, TableError> {
        let mut transaction = self.begin(Level::ReadCommitted);
        match self.create_table_in(&mut transaction, schema).await {
            Ok(table) => {
                let end = transaction.commit().await?.end;
                self.durable(end).await?;
                Ok(table)
            }
            Err(e) => {
                // The first error counts.
                let _ = transaction.rollback().await;
                Err(e)
            }
        }
    }

    /// Creates an empty table. Others cannot see it before the transaction
    /// has committed, and wait if they change something in it.
    ///
    /// # Errors
    /// [`TableError::Schema`]; [`TableError::TooManyTables`];
    /// [`TableError::Transaction`]; [`TableError::Store`],
    /// [`TableError::Damaged`]. The transaction has failed then.
    pub async fn create_table_in(
        &self,
        transaction: &mut Transaction<E>,
        schema: Schema,
    ) -> Result<Table<E>, TableError> {
        let mut call = transaction.call()?;
        let done = self.try_create_table(&mut call, schema).await;
        match done {
            Ok(table) => {
                call.done();
                Ok(table)
            }
            Err(e) => {
                // Rolled back in the meantime, it may have seen anything.
                call.check()?;
                if e.is_disk_full() {
                    self.transactions.make_room();
                }
                Err(e)
            }
        }
    }

    /// Goes to the system root when it has room for more trees. If it is
    /// full, this waits for trees that are being given back, but not for
    /// those that somebody can still see.
    ///
    /// # Arguments
    /// * `memory` - for versions, that the call has then; 0 for none.
    ///
    /// # Returns
    /// The turn, a permit with pins for as many new pages, the pinned page
    /// and what it says. While it is this one's turn, others may set or clear
    /// "dropped" and take entries away, which leaves the room and the next
    /// IDs.
    ///
    /// # Errors
    /// [`TableError::TooManyTables`]; those of [`Call::check`].
    async fn system_root(
        &self,
        call: &mut Call<'_, E>,
        trees: usize,
        memory: usize,
    ) -> Result<(Turn<'_>, Permit<E>, Pin<E>, System), TableError> {
        loop {
            // Not with the turn: others may have a grant and wait for that.
            if memory > 0 && !call.has_memory(memory) {
                call.wait_for_memory(memory).await?;
            }
            let before = self.transactions.removed_trees();
            let seen = {
                let turn = self.turns.take().await;
                let pool = self.store.pool();
                let permit = pool.permit(1 + trees + ALLOCATION_PINS).await?;
                let pin = permit.page(SYSTEM_ROOT).await?;
                let (system, fits, seen) = pin.read(|page| {
                    let fits = system::has_room(page, trees);
                    (System::read(page), fits, page.page_lsn())
                })?;
                let system = system.ok_or(TableError::Damaged(SYSTEM_ROOT))?;
                if fits {
                    return Ok((turn, permit, pin, system));
                }
                seen
            };
            // That may last, and others can use it.
            call.return_memory();
            if !self.transactions.wait_for_room(call, before).await? {
                // The tables that fill the page may not be durable yet, if a
                // caller gave up waiting for its own (broad review A1).
                self.durable(seen).await?;
                return Err(TableError::TooManyTables);
            }
        }
    }

    async fn try_create_table(
        &self,
        call: &mut Call<'_, E>,
        schema: Schema,
    ) -> Result<Table<E>, TableError> {
        schema.check()?;
        let pool = self.store.pool();
        let trees = 1 + schema.indexes.len();
        let (_turn, permit, pin, system) = self.system_root(call, trees, LOCK_CHARGE).await?;
        let id = TableId::new(system.next_table);
        let first = system.next_index;
        let ids = (0..).take(trees - 1).map(|n| IndexId::new(first + n));
        let owners = std::iter::once(Owner::table(id)).chain(ids.clone().map(Owner::index));
        let owners: Option<Vec<Owner>> = owners.collect();
        let owners = owners.ok_or(TableError::TooManyTables)?;
        let new = permit.allocate(trees).await?;
        let mut pages = new.ids().iter().copied();
        let roots = Roots {
            table: id,
            rows: pages.next().unwrap_or_default(),
            indexes: ids
                .zip(pages)
                .map(|(id, root)| IndexRoot {
                    id,
                    root,
                    dropped: false,
                })
                .collect(),
            dropped: false,
        };
        let body = roots.encode();
        let len = change_len(body.len()).ok_or(TableError::Schema)?;
        let bytes = trees * INIT_LOG + len + TXN_LEN;
        let undo = call.undo_need(&[(SYSTEM_ROOT, len)]);
        let credit = pool.credit_new_in(call.space(), bytes, 1, &new, undo);
        let credit = credit.await?;
        // From here on in one step.
        call.check()?;
        let fields = call.txn().forward()?;
        let done = pool.with_new_in(&[&pin], new, credit, |w| {
            if !system::can_add(&body, w.page(0)) {
                return Err(TableError::Damaged(SYSTEM_ROOT));
            }
            for (index, &owner) in owners.iter().enumerate() {
                init_root(w, 1 + index, owner);
            }
            let change = Change {
                rm: RM_SYSTEM,
                kind: system::ADD,
                body: &body,
            };
            Ok(w.change_in(0, change, fields))
        })?;
        let (record, placed) = done?;
        pool.begin_owners(owners);
        let wal = self.store.wal().clone();
        let ids = roots.index_ids();
        let table = Table::new(pool, wal, &self.transactions, &roots, schema, &ids);
        if let Some(placed) = placed {
            let created = table.whole(
                versions::Change::Created(TreeId {
                    table: id,
                    index: None,
                }),
                record,
                len,
            );
            call.changed(&placed, vec![created]);
        }
        // Now, since its versions count from now on.
        self.tables.borrow_mut().insert(id, table.clone());
        Ok(table)
    }

    /// Drops a table, in a transaction of its own.
    ///
    /// # Returns
    /// When that is durable.
    ///
    /// # Errors
    /// Those of [`Database::drop_table_in`]. The table is as it was then,
    /// unless the log has stopped, as for [`Database::create_table`].
    pub async fn drop_table(&self, table: &Table<E>) -> Result<(), TableError> {
        let done = table.alone(async |t| table.drop_in(t).await).await?;
        table.confirm(done).await
    }

    /// Drops a table. Waits until no other transaction that has changed or
    /// locked something in it is active; others that want to do so wait from
    /// now on. Statements that began before can still read it, those of
    /// others until they see the commit.
    ///
    /// Its pages are given back in the background, when nobody can see it any
    /// more.
    ///
    /// # Errors
    /// [`TableError::NoTable`] if it was dropped, which does not fail the
    /// transaction; [`TableError::Serialization`] if somebody else has dropped
    /// it and the snapshot of the transaction still has it;
    /// [`TableError::Transaction`], for example
    /// after a deadlock; [`TableError::Store`], [`TableError::Damaged`].
    pub async fn drop_table_in(
        &self,
        transaction: &mut Transaction<E>,
        table: &Table<E>,
    ) -> Result<(), TableError> {
        table.drop_in(transaction).await
    }

    /// Creates an index on a table, in a transaction of its own.
    ///
    /// # Returns
    /// Its ID, when it is durable.
    ///
    /// # Errors
    /// Those of [`Database::create_index_in`]. There is no index then, unless
    /// the log has stopped, as for [`Database::create_table`].
    pub async fn create_index(
        &self,
        table: &Table<E>,
        schema: IndexSchema,
    ) -> Result<IndexId, TableError> {
        let create = async |t: &mut Transaction<E>| self.create_index_in(t, table, schema).await;
        let done = table.alone(create).await?;
        table.confirm(done).await
    }

    /// Creates an index on a table, which can have rows. Waits until no other
    /// transaction that has changed or locked something in the table is
    /// active; others that want to do so wait from now on until this one has
    /// ended. Others can read meanwhile.
    ///
    /// Until the transaction has committed, only its own statements can use
    /// the index. If the snapshot of the transaction is older than what
    /// others have changed, not even those: see [`Table::indexes`].
    ///
    /// # Errors
    /// [`TableError::NoTable`] and [`TableError::TooManyIndexes`] do not fail
    /// the transaction. All others do: [`TableError::Schema`];
    /// [`TableError::Unique`] if two rows have the same key;
    /// [`TableError::TooLong`] if a row has a key that is too long;
    /// [`TableError::TooManyTables`]; [`TableError::Serialization`] if
    /// somebody else has dropped the table and the snapshot of the
    /// transaction still has it; [`TableError::Transaction`], for example
    /// after a deadlock; [`TableError::Store`], [`TableError::Damaged`].
    ///
    /// # Complexity
    /// O(n log n) for n rows.
    pub async fn create_index_in(
        &self,
        transaction: &mut Transaction<E>,
        table: &Table<E>,
        schema: IndexSchema,
    ) -> Result<IndexId, TableError> {
        let mut call = transaction.call()?;
        if !table.schema().allows(&schema) {
            return Err(TableError::Schema);
        }
        let locked = table.lock_for_index(&mut call).await;
        let since = match table.heed(locked, &call) {
            Ok(since) => since,
            Err(TableError::NoTable(_)) => return Err(table.no_table(call)),
            Err(TableError::TooManyIndexes) => {
                call.txn().met_commits();
                call.done();
                return Err(TableError::TooManyIndexes);
            }
            Err(e) => return Err(e),
        };
        let done = self.build(&mut call, table, schema, since).await;
        let id = table.heed(done, &call)?;
        call.done();
        Ok(id)
    }

    /// Creates an index on a table that is locked.
    async fn build(
        &self,
        call: &mut Call<'_, E>,
        table: &Table<E>,
        schema: IndexSchema,
        since: Ts,
    ) -> Result<IndexId, TableError> {
        // Whatever ends this early hands the tree over.
        let (IndexRoot { id, root, .. }, filling) = self.new_tree(call, table.id()).await?;
        let index = Index {
            id,
            schema: Rc::new(schema),
            dropped: false,
            since,
        };
        table.add_tree(id, root);
        table.fill(call, &index).await?;
        table.switch_on(call, index, filling).await?;
        Ok(id)
    }

    /// Adds an empty tree for an index, which is dropped until it is filled.
    /// This is no change of the transaction.
    async fn new_tree(
        &self,
        call: &mut Call<'_, E>,
        table: TableId,
    ) -> Result<(IndexRoot, Filling<E>), TableError> {
        let pool = self.store.pool();
        let (_turn, permit, pin, system) = self.system_root(call, 1, 0).await?;
        let id = IndexId::new(system.next_index);
        let owner = Owner::index(id).ok_or(TableError::TooManyTables)?;
        let new = permit.allocate(1).await?;
        let index = IndexRoot {
            id,
            root: new.id(0),
            dropped: true,
        };
        let body = index.encode(table);
        let len = change_len(body.len()).ok_or(TableError::Schema)?;
        let credit = pool.credit_new(INIT_LOG + len, 1, &new).await?;
        // From here on in one step.
        call.check()?;
        let done = pool.with_new(&[&pin], new, credit, |w| {
            if !system::can_add(&body, w.page(0)) {
                return Err(TableError::Damaged(SYSTEM_ROOT));
            }
            init_root(w, 1, owner);
            w.change(0, RM_SYSTEM, system::ADD, &body);
            Ok(())
        })?;
        done?;
        pool.begin_owners([owner]);
        let tree = TreeId {
            table,
            index: Some(id),
        };
        Ok((index, self.transactions.filling(tree)))
    }

    /// Drops an index, in a transaction of its own.
    ///
    /// # Returns
    /// When that is durable.
    ///
    /// # Errors
    /// Those of [`Database::drop_index_in`]. The index is as it was then,
    /// unless the log has stopped, as for [`Database::create_table`].
    pub async fn drop_index(&self, table: &Table<E>, index: IndexId) -> Result<(), TableError> {
        let done = table.alone(async |t| table.drop_index_in(t, index).await);
        table.confirm(done.await?).await
    }

    /// Drops an index. Waits as [`Database::drop_table_in`]. Statements that
    /// began before can still use it, as [`Table::indexes`] says.
    ///
    /// Its pages are given back in the background, when nobody can see it any
    /// more.
    ///
    /// # Errors
    /// [`TableError::NoIndex`] and [`TableError::NoTable`] if it or the table
    /// was dropped, which does not fail the transaction;
    /// [`TableError::Serialization`] if somebody else has done that and the
    /// snapshot of the transaction still has it; [`TableError::Transaction`],
    /// for example after a deadlock; [`TableError::Store`],
    /// [`TableError::Damaged`].
    pub async fn drop_index_in(
        &self,
        transaction: &mut Transaction<E>,
        table: &Table<E>,
        index: IndexId,
    ) -> Result<(), TableError> {
        table.drop_index_in(transaction, index).await
    }

    /// Opens a table. Whether a transaction can see it is said when that
    /// reads or changes something: it may be of one that has not committed.
    ///
    /// # Arguments
    /// * `schema` - the one that it was created with. The caller has to know
    ///   it; what the pages tell about it is checked.
    /// * `indexes` - the IDs of the schema's indexes, in the same order. It
    ///   can have more than there are, but none may be missing. If the table
    ///   is open already, one can be missing: it may be of a transaction that
    ///   has not committed.
    ///
    /// # Errors
    /// [`TableError::NoTable`] if nobody can see it any more;
    /// [`TableError::Schema`] if it has another schema;
    /// [`TableError::Store`]; [`TableError::Damaged`].
    pub async fn table(
        &self,
        id: TableId,
        schema: &Schema,
        indexes: &[IndexId],
    ) -> Result<Table<E>, TableError> {
        schema.check_all()?;
        if schema.indexes.len() != indexes.len() {
            return Err(TableError::Schema);
        }
        match self.find_table(id, schema, indexes).await {
            // Without the turn: this waits for the log.
            Err(TableError::NoTable(_)) => Err(self.no_table(id).await),
            found => found,
        }
    }

    /// [`Database::table`] for tests that name the indexes by their places on
    /// the system root. Without such a place an index gets an unused ID.
    #[cfg(test)]
    pub(crate) async fn reopen(
        &self,
        id: TableId,
        schema: &Schema,
    ) -> Result<Table<E>, TableError> {
        let mut ids = Vec::new();
        if let Ok(permit) = self.store.pool().permit(1).await
            && let Ok(root) = permit.page(SYSTEM_ROOT).await
            && let Ok(Some(system)) = root.read(System::read)
            && let Some(roots) = system.table(id)
        {
            ids = roots.index_ids();
        }
        ids.extend((1 << 30..).map(IndexId::new).take(schema.indexes.len()));
        ids.truncate(schema.indexes.len());
        self.table(id, schema, &ids).await
    }

    /// A table that is open already.
    fn open_table(
        &self,
        id: TableId,
        schema: &Schema,
        indexes: &[IndexId],
    ) -> Option<Result<Table<E>, TableError>> {
        let table = self.tables.borrow().get(&id).cloned()?;
        Some(if table.is_gone() {
            Err(TableError::NoTable(id))
        } else if !table.has(schema, indexes) {
            Err(TableError::Schema)
        } else {
            Ok(table)
        })
    }

    /// The trees of a table, unless it is dropped on the system root. Has to
    /// be compared with the open tables in the same step.
    async fn find_roots(&self, id: TableId) -> Result<Option<Roots>, TableError> {
        let permit = self.store.pool().permit(1).await?;
        let root = permit.page(SYSTEM_ROOT).await?;
        let system = root.read(System::read)?;
        let system = system.ok_or(TableError::Damaged(SYSTEM_ROOT))?;
        let mut tables = system.tables.into_iter();
        Ok(tables.find(|roots| roots.table == id && !roots.dropped))
    }

    async fn find_table(
        &self,
        id: TableId,
        schema: &Schema,
        indexes: &[IndexId],
    ) -> Result<Table<E>, TableError> {
        // Whoever creates a table can have the turn for long.
        if let Some(found) = self.open_table(id, schema, indexes) {
            return found;
        }
        // One that is gone has no object any more, so this looks first.
        let there = self.find_roots(id).await?;
        if let Some(found) = self.open_table(id, schema, indexes) {
            return found;
        }
        if there.is_none() {
            return Err(TableError::NoTable(id));
        }
        let _turn = self.turns.take().await;
        let roots = self.find_roots(id).await?;
        if let Some(found) = self.open_table(id, schema, indexes) {
            return found;
        }
        // Nothing has happened to it since the opening, or it would be there.
        let roots = roots.ok_or(TableError::NoTable(id))?;
        let mut there = roots.indexes.iter().filter(|index| !index.dropped);
        if !there.all(|index| indexes.contains(&index.id)) {
            return Err(TableError::Schema);
        }
        let (pool, wal) = (self.store.pool(), self.store.wal());
        let all = &self.transactions;
        let table = Table::new(pool, wal.clone(), all, &roots, schema.clone(), indexes);
        table.find_end().await?;
        self.tables.borrow_mut().insert(id, table.clone());
        Ok(table)
    }

    /// Says that there is no such table, when the last commit is durable: it
    /// may be the one that has dropped the table.
    async fn no_table(&self, id: TableId) -> TableError {
        let seen = {
            let transaction = self.begin(Level::ReadCommitted);
            transaction.txn().met_commits();
            transaction.txn().depends_on()
        };
        match self.durable(seen).await {
            Ok(()) => TableError::NoTable(id),
            Err(e) => e,
        }
    }

    /// Takes a checkpoint, see [`Store::checkpoint`].
    ///
    /// # Errors
    /// [`TableError::Store`].
    pub async fn checkpoint(&self) -> Result<(), TableError> {
        Ok(self.store.checkpoint().await?)
    }

    /// Closes it, see [`Store::close`]. Tables fail from now on. A rollback
    /// under way is finished first; a transaction that is still held is
    /// undone by the next opening.
    ///
    /// # Errors
    /// [`TableError::Store`]. Everything is closed in any case.
    pub async fn close(self) -> Result<(), TableError> {
        let undone = self.transactions.close().await;
        let closed = self.store.close().await;
        Ok(undone.and(closed)?)
    }
}

#[cfg(test)]
mod tests;
