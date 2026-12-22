// SPDX-License-Identifier: AGPL-3.0-only

//! An open database with its tables.

use std::cell::RefCell;
use std::collections::BTreeMap;

use columnite_base::id::{IndexId, Lsn, PageId, TableId};
use columnite_btree::node;
use columnite_btree::tree::{INIT_LOG, init_root};
use columnite_buffer::access::{Page, PageMut};
use columnite_buffer::change::{Change, change_len};
use columnite_buffer::page::{Owner, PageType};
use columnite_buffer::pool::{ALLOCATION_PINS, PoolError};
use columnite_hot::page as hot;
use columnite_sys::Env;

use crate::store::{Config, Store};
use crate::system::{self, RM_SYSTEM, Roots, SYSTEM_ROOT, System};
use crate::table::{MAX_PINS, Schema, Table, TableError};
use crate::transaction::{Level, Transaction, Transactions, VersionCounts};
use crate::turn::Turns;
use crate::versions::MAX_CHARGE;

/// Least `log_buffer`: the records of any operation fit into it. The largest
/// is an update that moves a row of a table with 16 indexes, which changes 18
/// pages (287 KiB of images).
pub const MIN_LOG_BUFFER: u64 = 1 << 20;

/// Least `versions`: what one call can need fits.
pub const MIN_VERSIONS: usize = 128 << 10;
// The hint of `TableError::Limits` names it.
const _: () = assert!(MAX_CHARGE <= MIN_VERSIONS);

/// An open database.
///
/// It must be closed with [`Database::close`] before it is opened again in the
/// same process, also after an error.
pub struct Database<E: Env> {
    store: Store<E>,
    transactions: Transactions<E>,
    /// One object per table, because it knows the next row ID and gives the
    /// turns of those who change it.
    tables: RefCell<BTreeMap<TableId, Table<E>>>,
    /// For creating and opening tables.
    turns: Turns,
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
        // The mapping checks its pages at every use.
        PageType::Mapping | PageType::Space => None,
    }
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
    pub async fn open(env: E, mut config: Config) -> Result<Self, TableError> {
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
        let store = Store::open(env.clone(), config).await?;
        match Self::prepare(&store).await {
            Ok(()) => Ok(Self {
                transactions: Transactions::new(env, &store, apply, memory),
                store,
                tables: RefCell::default(),
                turns: Turns::default(),
            }),
            Err(e) => {
                // The first error counts.
                let _ = store.close().await;
                Err(e)
            }
        }
    }

    /// Makes the system root in a new database.
    async fn prepare(store: &Store<E>) -> Result<(), TableError> {
        let pool = store.pool();
        let permit = pool.permit(1 + ALLOCATION_PINS).await?;
        match permit.page(SYSTEM_ROOT).await {
            Ok(pin) => {
                let system = pin.read(System::read)?;
                return system.map(|_| ()).ok_or(TableError::Damaged(SYSTEM_ROOT));
            }
            Err(PoolError::Unmapped(_)) => {}
            Err(e) => return Err(e.into()),
        }
        let new = permit.allocate(1).await?;
        if new.first() != SYSTEM_ROOT {
            // There are other pages already: it was lost.
            return Err(TableError::Damaged(SYSTEM_ROOT));
        }
        let credit = pool.credit_new(change_len(0).unwrap_or(0), 0, &new);
        let credit = credit.await?;
        let done = pool.with_new(&[], new, credit, |w| {
            w.init(0, RM_SYSTEM, system::INIT, &[]);
            Ok::<_, TableError>(())
        })?;
        let ((), end) = done?;
        let durable = store.wal().wait_durable(end.unwrap_or_default()).await;
        Ok(durable.map_err(PoolError::Log)?)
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
    /// no old version to be freed, no index entry to be removed. For checks;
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

    /// All transactions.
    #[cfg(test)]
    pub(crate) const fn transactions(&self) -> &Transactions<E> {
        &self.transactions
    }

    /// The tables that there are, when the log of the page that lists them is
    /// durable: a table that [`Database::create_table`] has not yet returned
    /// is not listed before it survives a crash.
    ///
    /// # Errors
    /// [`TableError::Store`], [`TableError::Damaged`].
    pub async fn tables(&self) -> Result<Vec<Roots>, TableError> {
        let permit = self.store.pool().permit(1).await?;
        let root = permit.page(SYSTEM_ROOT).await?;
        let (system, lsn) = root.read(|page| (System::read(page), page.page_lsn()))?;
        drop((root, permit));
        let system = system.ok_or(TableError::Damaged(SYSTEM_ROOT))?;
        let durable = self.store.wal().wait_durable(lsn).await;
        durable.map_err(PoolError::Log)?;
        Ok(system.tables)
    }

    /// Creates an empty table.
    ///
    /// # Returns
    /// The table, when it is durable.
    ///
    /// # Errors
    /// [`TableError::Schema`]; [`TableError::TooManyTables`];
    /// [`TableError::Store`].
    pub async fn create_table(&self, schema: Schema) -> Result<Table<E>, TableError> {
        let done = self.try_create_table(schema).await;
        if done.as_ref().is_err_and(TableError::is_disk_full) {
            self.transactions.make_room();
        }
        done
    }

    async fn try_create_table(&self, schema: Schema) -> Result<Table<E>, TableError> {
        schema.check()?;
        let _turn = self.turns.take().await;
        let pool = self.store.pool();
        let trees = 1 + schema.indexes.len();
        let permit = pool.permit(1 + trees + ALLOCATION_PINS).await?;
        let pin = permit.page(SYSTEM_ROOT).await?;
        let (system, fits, seen) = pin.read(|page| {
            let fits = system::has_room(page, trees - 1);
            (System::read(page), fits, page.page_lsn())
        })?;
        let system = system.ok_or(TableError::Damaged(SYSTEM_ROOT))?;
        let table = TableId::new(system.next_table);
        let first = system.next_index;
        let ids = (0..).take(trees - 1).map(|n| IndexId::new(first + n));
        let owners = std::iter::once(Owner::table(table)).chain(ids.clone().map(Owner::index));
        let owners: Option<Vec<Owner>> = owners.collect();
        let Some(owners) = owners.filter(|_| fits) else {
            // The tables that fill the page may not be durable yet, if a
            // caller gave up waiting for its own (broad review A1).
            drop((pin, permit));
            let durable = self.store.wal().wait_durable(seen).await;
            durable.map_err(PoolError::Log)?;
            return Err(TableError::TooManyTables);
        };
        let new = permit.allocate(trees).await?;
        let mut pages = (new.first().get()..).map(PageId::new);
        let roots = Roots {
            table,
            rows: pages.next().unwrap_or_default(),
            indexes: ids.zip(pages).collect(),
            dropped: false,
        };
        let body = roots.encode();
        let bytes = trees * INIT_LOG + change_len(body.len()).unwrap_or(0);
        let credit = pool.credit_new(bytes, 1, &new).await?;
        let done = pool.with_new(&[&pin], new, credit, |w| {
            for (index, &owner) in owners.iter().enumerate() {
                init_root(w, 1 + index, owner);
            }
            w.change(0, RM_SYSTEM, system::ADD, &body);
            Ok::<_, TableError>(())
        })?;
        let ((), end) = done?;
        drop((pin, permit));
        let wal = self.store.wal();
        let durable = wal.wait_durable(end.unwrap_or(Lsn::ZERO)).await;
        durable.map_err(PoolError::Log)?;
        // Only a table that survives a crash is found by others.
        let opened = Table::new(pool, wal.clone(), &self.transactions, &roots, schema);
        self.tables.borrow_mut().insert(table, opened.clone());
        Ok(opened)
    }

    /// Opens a table.
    ///
    /// # Arguments
    /// * `schema` - the one that it was created with. The caller has to know
    ///   it; what the pages tell about it is checked.
    ///
    /// # Errors
    /// [`TableError::NoTable`]; [`TableError::Schema`] if it has another
    /// schema; [`TableError::Store`]; [`TableError::Damaged`].
    pub async fn table(&self, id: TableId, schema: &Schema) -> Result<Table<E>, TableError> {
        schema.check()?;
        let _turn = self.turns.take().await;
        let open = self.tables.borrow().get(&id).cloned();
        if let Some(table) = open {
            if table.schema() != schema {
                return Err(TableError::Schema);
            }
            return Ok(table);
        }
        let tables = self.tables().await?;
        let roots = tables.into_iter().find(|roots| roots.table == id);
        let roots = roots.ok_or(TableError::NoTable(id))?;
        if roots.indexes.len() != schema.indexes.len() {
            return Err(TableError::Schema);
        }
        let (pool, wal) = (self.store.pool(), self.store.wal());
        let all = &self.transactions;
        let table = Table::new(pool, wal.clone(), all, &roots, schema.clone());
        table.find_end().await?;
        self.tables.borrow_mut().insert(id, table.clone());
        Ok(table)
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
