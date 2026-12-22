// SPDX-License-Identifier: AGPL-3.0-only

//! An open database with its tables.

use std::cell::RefCell;
use std::collections::BTreeMap;

use columnite_base::id::{IndexId, Lsn, PageId, TableId};
use columnite_btree::node;
use columnite_btree::tree::{INIT_LOG, init_root};
use columnite_buffer::access::{Page, PageMut};
use columnite_buffer::change::{Change, TXN_LEN, change_len, undo_len};
use columnite_buffer::page::{Owner, PageType};
use columnite_buffer::pool::{ALLOCATION_PINS, PoolError};
use columnite_hot::page as hot;
use columnite_sys::Env;

use crate::store::{Config, Store};
use crate::system::{self, IndexRoot, RM_SYSTEM, Roots, SYSTEM_ROOT, System, TreeId};
use crate::table::{MAX_PINS, Schema, Table, TableError};
use crate::transaction::{Call, Level, Transaction, Transactions, VersionCounts};
use crate::turn::Turns;
use crate::versions::{self, LOCK_CHARGE, MAX_CHARGE};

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

    /// The turns of those who create and open tables.
    #[cfg(test)]
    pub(crate) const fn turns(&self) -> &Turns {
        &self.turns
    }

    /// The tables that are committed, also those that somebody is about to
    /// drop.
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
                if table.map_or(Ok(!roots.dropped), |table| table.is_there(&statement))? {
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

    async fn try_create_table(
        &self,
        call: &mut Call<'_, E>,
        schema: Schema,
    ) -> Result<Table<E>, TableError> {
        schema.check()?;
        // Not with the turn: others may have a grant and wait for that.
        if !call.has_memory(LOCK_CHARGE) {
            call.wait_for_memory(LOCK_CHARGE).await?;
        }
        let _turn = self.turns.take().await;
        let pool = self.store.pool();
        let trees = 1 + schema.indexes.len();
        let permit = pool.permit(1 + trees + ALLOCATION_PINS).await?;
        let pin = permit.page(SYSTEM_ROOT).await?;
        // Others may set or clear "dropped" meanwhile, which changes neither
        // the room nor the next IDs.
        let (system, fits, seen) = pin.read(|page| {
            let fits = system::has_room(page, trees);
            (System::read(page), fits, page.page_lsn())
        })?;
        let system = system.ok_or(TableError::Damaged(SYSTEM_ROOT))?;
        let id = TableId::new(system.next_table);
        let first = system.next_index;
        let ids = (0..).take(trees - 1).map(|n| IndexId::new(first + n));
        let owners = std::iter::once(Owner::table(id)).chain(ids.clone().map(Owner::index));
        let owners: Option<Vec<Owner>> = owners.collect();
        let Some(owners) = owners.filter(|_| fits) else {
            // The tables that fill the page may not be durable yet, if a
            // caller gave up waiting for its own (broad review A1).
            drop((pin, permit));
            self.durable(seen).await?;
            return Err(TableError::TooManyTables);
        };
        let new = permit.allocate(trees).await?;
        let mut pages = (new.first().get()..).map(PageId::new);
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
        let credit = pool.credit_new_in(call.space(), bytes, 1, &new, undo_len(len));
        let credit = credit.await?;
        // From here on in one step.
        call.check()?;
        let fields = call.txn().forward()?;
        let done = pool.with_new_in(&[&pin], new, credit, |w| {
            for (index, &owner) in owners.iter().enumerate() {
                init_root(w, 1 + index, owner);
            }
            let change = Change {
                rm: RM_SYSTEM,
                kind: system::ADD,
                body: &body,
            };
            Ok::<_, TableError>(w.change_in(0, change, fields))
        })?;
        let (record, placed) = done?;
        let wal = self.store.wal().clone();
        let table = Table::new(pool, wal, &self.transactions, &roots, schema);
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
    /// Its pages stay in use.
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

    /// Opens a table. Whether a transaction can see it is said when that
    /// reads or changes something: it may be of one that has not committed.
    ///
    /// # Arguments
    /// * `schema` - the one that it was created with. The caller has to know
    ///   it; what the pages tell about it is checked.
    ///
    /// # Errors
    /// [`TableError::NoTable`] if nobody can see it any more;
    /// [`TableError::Schema`] if it has another schema;
    /// [`TableError::Store`]; [`TableError::Damaged`].
    pub async fn table(&self, id: TableId, schema: &Schema) -> Result<Table<E>, TableError> {
        schema.check()?;
        match self.find_table(id, schema).await {
            // Without the turn: this waits for the log.
            Err(TableError::NoTable(_)) => Err(self.no_table(id).await),
            found => found,
        }
    }

    /// A table that is open already.
    fn open_table(&self, id: TableId, schema: &Schema) -> Option<Result<Table<E>, TableError>> {
        let table = self.tables.borrow().get(&id).cloned()?;
        Some(if table.is_gone() {
            Err(TableError::NoTable(id))
        } else if table.schema() != schema {
            Err(TableError::Schema)
        } else {
            Ok(table)
        })
    }

    async fn find_table(&self, id: TableId, schema: &Schema) -> Result<Table<E>, TableError> {
        // Whoever creates a table can have the turn for long.
        if let Some(found) = self.open_table(id, schema) {
            return found;
        }
        let _turn = self.turns.take().await;
        if let Some(found) = self.open_table(id, schema) {
            return found;
        }
        // Nothing has happened to it since the opening, or it would be there.
        let roots = {
            let permit = self.store.pool().permit(1).await?;
            let root = permit.page(SYSTEM_ROOT).await?;
            let system = root.read(System::read)?;
            let system = system.ok_or(TableError::Damaged(SYSTEM_ROOT))?;
            let mut tables = system.tables.into_iter();
            tables.find(|roots| roots.table == id && !roots.dropped)
        };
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
