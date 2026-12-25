// SPDX-License-Identifier: AGPL-3.0-only

//! The versions of the rows of a table, in memory (P2-A3, "Versions").
//!
//! A page has the newest state of each row. What was there before is here,
//! as long as a snapshot or undo may need it: for each row a chain of
//! changes, each with what it takes to go back. Who has written a change
//! tells whether it is seen, so a commit changes nothing here. A row whose
//! newest entry is of an active transaction is locked by that one, so the
//! entries of a chain are in the order in which their transactions end.
//!
//! Everything happens in one step. A page and its entries have to change in
//! the same one, and a reader has to look at both in one.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::ops::Range;
use std::rc::Rc;

use columnite_base::id::{IndexId, PageId, RowId, Ts};
use columnite_btree::node::MAX_KEY;
use columnite_buffer::page::PAGE_SIZE;
use columnite_hot::page::{MAX_COLUMNS, variable_bytes};
use columnite_txn::manager::{Snapshot, Status, Txn, Writer};
use columnite_types::Datum;

use crate::stale::{IndexKey, Queues, Stale};
use crate::system::{MAX_INDEXES, TreeId};
use crate::table::{IndexSchema, Row, Schema};
use crate::transaction::{ITEM, POINT};

/// The row that stands for the table itself: whether there is one (P2-A6).
/// The others begin at 1.
pub(crate) const TABLE: RowId = RowId::ZERO;

/// What an entry takes beside its values: itself, its item in the undo list,
/// a savepoint after it, a hold on a page, and their places in two maps. Lists and the nodes of
/// maps can be half empty.
const ENTRY: usize = 2
    * (size_of::<Entry>()
        + ITEM
        + POINT
        + size_of::<Hold>()
        + size_of::<(RowId, VecDeque<Entry>)>()
        + size_of::<(PageId, Vec<Hold>)>());

/// The capacity that a list should shrink to, if it should: [`ENTRY`] and the
/// like pay for lists that are half empty, not for more. The rest leaves room, so
/// that a list which goes up and down is not copied each time.
pub(crate) fn smaller(length: usize, capacity: usize) -> Option<usize> {
    (2 * length < capacity).then_some(length + length / 2)
}

/// What a lock takes.
pub(crate) const LOCK_CHARGE: usize = ENTRY;

/// The most that one call can take: an update of all columns and all indexes,
/// or one that moves the row, after a lock.
pub(crate) const MAX_CHARGE: usize = 3 * ENTRY
    + MAX_COLUMNS * size_of::<(usize, Datum<'_>)>()
    + PAGE_SIZE
    + MAX_INDEXES * 2 * (size_of::<IndexKey>() + MAX_KEY);

/// What a transaction did to a row, and what was there before.
#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    /// There was no row.
    Inserted,
    /// Other values.
    Updated {
        /// The old values of the columns that it changed.
        old: Vec<(usize, Datum<'static>)>,
        /// The old keys in the indexes in which it changed the key.
        keys: Vec<IndexKey>,
    },
    /// The row, and its new ID if an update has moved it.
    Deleted {
        /// All its values.
        row: Row,
        /// Where it is now.
        moved: Option<RowId>,
    },
    /// The row is as it was, but nobody else may change it. With the number
    /// of the statement that has seen it so, or was told of it.
    Locked(u64),
    /// There was no such table or index. Only of the row `TABLE`, like the
    /// next one.
    Created(TreeId),
    /// There was this one.
    Dropped(TreeId),
}

impl Change {
    /// Bytes that it takes in memory, with its item in the undo list.
    pub(crate) fn charge(&self) -> usize {
        let kept = match self {
            Self::Inserted | Self::Locked(_) | Self::Created(_) | Self::Dropped(_) => 0,
            Self::Updated { old, keys } => {
                let values: usize = old.iter().map(|(_, value)| variable_bytes(value)).sum();
                let bytes: usize = keys.iter().map(|(_, key)| key.capacity()).sum();
                old.capacity() * size_of::<(usize, Datum<'_>)>()
                    + values
                    + keys.capacity() * size_of::<IndexKey>()
                    + bytes
            }
            Self::Deleted { row, .. } => {
                let values: usize = row.iter().map(variable_bytes).sum();
                row.capacity() * size_of::<Datum<'_>>() + values
            }
        };
        ENTRY + kept
    }

    /// Goes back to what was there before.
    fn reverse(&self, row: &mut Option<Row>) {
        match self {
            Self::Inserted => *row = None,
            Self::Updated { old, .. } => {
                for (column, value) in old {
                    // The table has checked that the row has the column.
                    if let Some(place) = row.as_mut().and_then(|row| row.get_mut(*column)) {
                        place.clone_from(value);
                    }
                }
            }
            Self::Deleted { row: old, .. } => *row = Some(old.clone()),
            // The table is no row of a page.
            Self::Locked(_) | Self::Created(_) | Self::Dropped(_) => {}
        }
    }
}

/// An entry of a chain.
#[derive(Debug)]
struct Entry {
    writer: Writer,
    /// Its place in the writer's undo list.
    number: usize,
    change: Change,
    /// See [`Change::charge`]. It is given back when the entry goes.
    charge: usize,
}

/// What a statement sees: what its snapshot has, and what its transaction
/// did before the statement began.
#[derive(Clone, Copy, Debug)]
pub struct View<'a> {
    /// The snapshot of the statement.
    pub snapshot: &'a Snapshot,
    /// Its transaction.
    pub txn: &'a Txn,
    /// The length of the transaction's undo list when the statement began.
    pub before: usize,
    /// Its number, which no other statement of the transaction has.
    pub statement: u64,
}

impl View<'_> {
    fn sees(&self, entry: &Entry) -> bool {
        if self.txn.is(&entry.writer) {
            entry.number < self.before
        } else {
            self.snapshot.sees(&entry.writer)
        }
    }
}

/// Whether a statement may change a row (P2-A3, "Changing a row").
#[derive(Clone, Debug)]
pub enum Verdict {
    /// It may, and the row on the page is the one that it saw or has locked.
    Free,
    /// It is locked by this transaction, for which the statement has to wait
    /// before it looks again.
    Locked(Writer),
    /// The statement has changed it already.
    Done,
    /// The row was changed after the snapshot, and is not locked.
    Changed,
    /// The row was moved to this ID after the snapshot.
    Moved(RowId),
    /// The row was deleted. If the flag is set, after the snapshot.
    Gone {
        /// The snapshot does not show it.
        unseen: bool,
    },
}

/// What the undo of a transaction needs on a page.
#[derive(Debug)]
struct Hold {
    writer: Writer,
    /// Its changes on the page that are not undone.
    changes: usize,
    bytes: usize,
}

/// The versions of the rows of one table, and the room on its pages that
/// undo needs.
#[derive(Debug, Default)]
pub struct Versions {
    /// By row, the newest entry first. No chain is empty.
    chains: BTreeMap<RowId, VecDeque<Entry>>,
    /// For each page the bytes that the undo of each transaction needs on
    /// it. Only those of active ones count, so a commit need not come here.
    holds: BTreeMap<PageId, Vec<Hold>>,
    /// Index entries that may be stale.
    stale: Stale,
    /// The last commit of which a change was freed.
    freed: Ts,
    /// The indexes that a change has to maintain, or an undo may bring back,
    /// in the order in which they were created.
    indexes: Vec<Index>,
    /// `None` until the table tells it.
    columns: Option<Columns>,
    /// What the system root says of the table now. For the row [`TABLE`] it
    /// is what a page is for others.
    dropped: bool,
}

/// An index of a table, as all who have the table open know it (P2-A7).
#[derive(Clone, Debug)]
pub struct Index {
    /// Its ID.
    pub id: IndexId,
    /// Its columns.
    pub schema: Rc<IndexSchema>,
    /// What the system root says of it.
    pub dropped: bool,
    /// The last commit of others among the changes that it was filled over.
    /// It lacks what an older snapshot sees.
    pub since: Ts,
}

/// What a table tells its versions.
struct Columns {
    schema: Rc<Schema>,
    /// Called when there is something in the queue. The versions are borrowed
    /// then.
    wake: Box<dyn Fn()>,
}

impl fmt::Debug for Columns {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.schema.columns.fmt(f)
    }
}

impl Versions {
    /// Those of a table that has none yet.
    ///
    /// # Arguments
    /// * `queues` - of its database.
    #[must_use]
    pub fn new(queues: Rc<Queues>) -> Self {
        Self {
            stale: Stale::new(queues),
            ..Self::default()
        }
    }

    /// Lets index entries be noted that may be stale from now on.
    ///
    /// # Arguments
    /// * `wake` - called when there are some. It must not use the versions.
    pub fn watch(&mut self, schema: Rc<Schema>, wake: Box<dyn Fn()>) {
        self.columns = Some(Columns { schema, wake });
    }

    /// Adds an index that is filled. Changes maintain it from this step on.
    pub fn add_index(&mut self, index: Index) {
        self.indexes.push(index);
    }

    /// All indexes, also those that are dropped but may come back.
    #[must_use]
    pub fn indexes(&self) -> &[Index] {
        &self.indexes
    }

    /// One of them. If there is none any more, nobody can see it.
    #[must_use]
    pub fn index(&self, id: IndexId) -> Option<&Index> {
        self.indexes.iter().find(|index| index.id == id)
    }

    /// Those that a change has to maintain, whoever can see them.
    #[must_use]
    pub fn current_indexes(&self) -> Vec<Index> {
        let indexes = self.indexes.iter().filter(|index| !index.dropped);
        indexes.cloned().collect()
    }

    /// The last commit of another transaction among the changes of the rows.
    ///
    /// # Complexity
    /// O(versions of the table).
    #[must_use]
    pub fn last_change(&self, txn: &Txn) -> Ts {
        let rows = self.chains.range(RowId::new(TABLE.get() + 1)..);
        let entries = rows.flat_map(|(_, chain)| chain);
        let others = entries
            .filter(|entry| !txn.is(&entry.writer) && !matches!(entry.change, Change::Locked(_)));
        let commits = others.filter_map(|entry| match entry.writer.status() {
            Status::Committed { ts } => Some(ts),
            _ => None,
        });
        commits.max().unwrap_or_default()
    }

    /// The last commit of which a change was freed. An older snapshot may
    /// lack a version.
    #[must_use]
    pub const fn freed(&self) -> Ts {
        self.freed
    }

    /// The queue of index entries that may be stale.
    pub const fn stale(&mut self) -> &mut Stale {
        &mut self.stale
    }

    /// Whether the oldest version of a row may be freed now, or the queue
    /// is too full for its keys.
    #[must_use]
    pub fn takes_keys(&self) -> bool {
        self.stale.takes()
    }

    /// The indexes in which the newest version of a row has a key that no
    /// other version need have, if its last change is undone.
    ///
    /// Also those that are dropped, which the change has not maintained: the
    /// entry may be of an older version with the same key, for which it was
    /// kept only because of this one.
    #[must_use]
    pub fn new_keys(&self, change: &Change) -> Vec<IndexId> {
        let changes = |index: &&Index| match change {
            Change::Inserted => true,
            Change::Updated { old, keys } => {
                let mut columns = index.schema.columns.iter();
                let is_old = |&(column, _): &(usize, bool)| old.iter().any(|o| o.0 == column);
                keys.iter().any(|key| key.0 == index.id) || index.dropped && columns.any(is_old)
            }
            _ => false,
        };
        let indexes = self.indexes.iter().filter(changes);
        indexes.map(|index| index.id).collect()
    }

    /// Notes the keys of a version that has gone in this step.
    pub fn gone(&mut self, id: RowId, row: &Row, indexes: &[IndexId]) {
        let Some(Columns { schema, .. }) = &self.columns else {
            return;
        };
        // A key that cannot be made was never in the index.
        let key = |&id: &IndexId| {
            let index = self.index(id)?;
            Some((id, schema.index_key(&index.schema, row).ok()?))
        };
        let keys: Vec<_> = indexes.iter().filter_map(key).collect();
        self.note(id, keys);
    }

    /// Notes an entry that a reader has met, if the row has only the version
    /// on its page, and that has another key or is deleted.
    pub fn met(&mut self, id: RowId, index: IndexId, key: &[u8]) {
        // Otherwise it is noted when the version with the key goes.
        if !self.chains.contains_key(&id) {
            self.note(id, vec![(index, key.to_vec())]);
        }
    }

    fn note(&mut self, id: RowId, keys: Vec<IndexKey>) {
        if keys.is_empty() {
            return;
        }
        self.stale.add(id, keys);
        if let Some(columns) = self.columns.as_ref().filter(|_| !self.stale.is_empty()) {
            (columns.wake)();
        }
    }

    /// Whether any version of a row is as asked: the one on its page, or one
    /// that somebody may still see or go back to.
    ///
    /// # Arguments
    /// * `row` - what is on the page now: `None` if it is deleted.
    ///
    /// # Complexity
    /// O(length of the chain).
    #[must_use]
    pub fn has_version(
        &self,
        id: RowId,
        mut row: Option<Row>,
        wanted: impl Fn(&Row) -> bool,
    ) -> bool {
        if row.as_ref().is_some_and(&wanted) {
            return true;
        }
        self.chains.get(&id).into_iter().flatten().any(|entry| {
            entry.change.reverse(&mut row);
            row.as_ref().is_some_and(&wanted)
        })
    }

    /// Whether any row of a page has a version. If not, everybody sees the
    /// page as it is.
    ///
    /// # Arguments
    /// * `rows` - the IDs of the page's rows.
    ///
    /// # Complexity
    /// O(log n) for n rows with versions.
    #[must_use]
    pub fn any(&self, rows: Range<RowId>) -> bool {
        !rows.is_empty() && self.chains.range(rows).next().is_some()
    }

    /// The row as a statement sees it.
    ///
    /// # Arguments
    /// * `row` - what is on the page now: `None` if it is deleted.
    ///
    /// # Returns
    /// `None` if the statement sees no such row.
    ///
    /// # Complexity
    /// O(changes that it does not see).
    #[must_use]
    pub fn see(&self, id: RowId, view: View<'_>, mut row: Option<Row>) -> Option<Row> {
        for entry in self.chains.get(&id).into_iter().flatten() {
            if matches!(entry.change, Change::Locked(_)) {
                continue;
            }
            if view.sees(entry) {
                break;
            }
            entry.change.reverse(&mut row);
        }
        row
    }

    /// Whether a statement may change a row. Rules 1 to 3 of P2-A3; what
    /// follows from the answer depends on the isolation level.
    ///
    /// # Complexity
    /// O(length of the chain).
    #[must_use]
    pub fn judge(&self, id: RowId, view: View<'_>) -> Verdict {
        let Some(chain) = self.chains.get(&id) else {
            return Verdict::Free;
        };
        let Some(newest) = chain.front() else {
            return Verdict::Free;
        };
        let own = view.txn.is(&newest.writer);
        if !own && newest.writer.status() == Status::Active {
            return Verdict::Locked(newest.writer.clone());
        }
        let mut changes = chain
            .iter()
            .filter(|entry| !matches!(entry.change, Change::Locked(_)));
        // Nothing of others is above its own, since it has the lock.
        let by_statement = |e: &Entry| view.txn.is(&e.writer) && e.number >= view.before;
        let Some(change) = changes.next() else {
            return Verdict::Free;
        };
        if by_statement(change) {
            return Verdict::Done;
        }
        // Its own lock is on what it has seen, or has been told of. A lock of
        // another statement, of whatever transaction, says nothing about it.
        let mut locks = chain.iter().map_while(|entry| match entry.change {
            Change::Locked(statement) => Some((&entry.writer, statement)),
            _ => None,
        });
        let told = locks.any(|(writer, by)| by == view.statement && view.txn.is(writer));
        let unseen = !told && !view.sees(change);
        match change.change {
            Change::Deleted {
                moved: Some(to), ..
            } if unseen => Verdict::Moved(to),
            Change::Deleted { .. } => Verdict::Gone { unseen },
            _ if unseen => Verdict::Changed,
            _ => Verdict::Free,
        }
    }

    /// Whether there is a table for a statement, as its snapshot and its
    /// place in its transaction say.
    ///
    /// # Complexity
    /// O(creates, drops and locks of the table that it does not see).
    #[must_use]
    pub fn has_table(&self, view: View<'_>) -> bool {
        let mut there = !self.dropped;
        for entry in self.chains.get(&TABLE).into_iter().flatten() {
            let was = match entry.change {
                Change::Created(tree) if tree.index.is_none() => false,
                Change::Dropped(tree) if tree.index.is_none() => true,
                // It tells nothing about the table, seen or not.
                _ => continue,
            };
            if view.sees(entry) {
                break;
            }
            there = was;
        }
        there
    }

    /// Whether there is an index for a statement. The table is there.
    ///
    /// Besides, the index has to lead to all rows that the statement sees.
    ///
    /// # Arguments
    /// * `changes` - whether the statement sees a change of a row of this
    ///   table by its own transaction. Asked only if it matters.
    ///
    /// # Returns
    /// `None` if it cannot use one. This never changes for a statement.
    ///
    /// # Complexity
    /// O(entries about the table and its indexes).
    #[must_use]
    pub fn index_for(
        &self,
        view: View<'_>,
        id: IndexId,
        changes: impl FnOnce() -> bool,
    ) -> Option<&Index> {
        let index = self.index(id)?;
        let (mut there, mut dropper) = (!index.dropped, None);
        for entry in self.chains.get(&TABLE).into_iter().flatten() {
            let was = match entry.change {
                Change::Created(tree) if tree.index == Some(id) => false,
                Change::Dropped(tree) if tree.index == Some(id) => true,
                // It tells nothing about this index, seen or not.
                _ => continue,
            };
            if view.sees(entry) {
                break;
            }
            there = was;
            dropper = was.then_some(&entry.writer);
        }
        // Whoever has dropped it has waited for all who had changed rows. So
        // what its own transaction has changed came later, without entries.
        let is_foreign = dropper.is_some_and(|dropper| !view.txn.is(dropper));
        let is_whole = view.snapshot.ts() >= index.since && !(is_foreign && changes());
        (there && is_whole).then_some(index)
    }

    /// Whether there is a table that a transaction can change now.
    ///
    /// # Errors
    /// The other transaction that has created it, drops it or waits to do so,
    /// and has not ended.
    pub fn table_for(&self, txn: &Txn) -> Result<bool, Writer> {
        let newest = self.chains.get(&TABLE).and_then(|chain| chain.front());
        match newest {
            Some(e) if !txn.is(&e.writer) && e.writer.status() == Status::Active => {
                Err(e.writer.clone())
            }
            _ => Ok(!self.dropped),
        }
    }

    /// Whether nobody can see the table any more, whatever the snapshot.
    #[must_use]
    pub fn is_gone(&self) -> bool {
        self.dropped && !self.chains.contains_key(&TABLE)
    }

    /// What the system root says of the table now.
    #[must_use]
    pub const fn is_dropped(&self) -> bool {
        self.dropped
    }

    /// Another active transaction that has changed or locked a row.
    ///
    /// # Complexity
    /// O(rows with versions).
    #[must_use]
    pub fn user(&self, txn: &Txn) -> Option<Writer> {
        let rows = self.chains.range(RowId::new(TABLE.get() + 1)..);
        // An active one is always the newest.
        let mut newest = rows.filter_map(|(_, chain)| chain.front());
        let is_other = |e: &&Entry| !txn.is(&e.writer) && e.writer.status() == Status::Active;
        newest.find(is_other).map(|entry| entry.writer.clone())
    }

    /// Whether a transaction has a row locked, by a change or a lock.
    #[must_use]
    pub fn is_locked_by(&self, id: RowId, txn: &Txn) -> bool {
        let newest = self.chains.get(&id).and_then(|chain| chain.front());
        newest.is_some_and(|newest| txn.is(&newest.writer))
    }

    /// The active transaction whose change of a row is not decided yet, for
    /// the check of a unique key: a lock alone does not matter there.
    #[must_use]
    pub fn changing(&self, id: RowId, txn: &Txn) -> Option<Writer> {
        let mut chain = self.chains.get(&id)?.iter();
        let change = chain.find(|entry| !matches!(entry.change, Change::Locked(_)))?;
        let undecided = !txn.is(&change.writer) && change.writer.status() == Status::Active;
        undecided.then(|| change.writer.clone())
    }

    /// Adds a change that was made in this step, or a lock.
    ///
    /// # Arguments
    /// * `number` - its place in the writer's undo list.
    ///
    /// # Returns
    /// The bytes that it takes. They are told again when it goes.
    ///
    /// # Panics
    /// If somebody else has the row locked.
    pub fn push(&mut self, id: RowId, writer: Writer, number: usize, change: Change) -> usize {
        // Most rows have one entry; the first one would make room for four.
        let one = || VecDeque::with_capacity(1);
        let chain = self.chains.entry(id).or_insert_with(one);
        if let Some(newest) = chain.front() {
            let own = newest.writer.is(&writer);
            assert!(
                own && newest.number < number || !own && newest.writer.status() != Status::Active,
                "row {id} is locked by {:?}, not {writer:?}",
                newest.writer
            );
        }
        let dropped = match change {
            Change::Dropped(tree) => Some(tree),
            _ => None,
        };
        let bytes = change.charge();
        chain.push_front(Entry {
            writer,
            number,
            change,
            charge: bytes,
        });
        if let Some(tree) = dropped {
            self.set_dropped(tree, true);
        }
        bytes
    }

    /// What undo has to reverse next in a row.
    ///
    /// # Returns
    /// The newest change, if it is this one.
    #[must_use]
    pub fn last(&self, id: RowId, writer: &Writer, number: usize) -> Option<&Change> {
        let newest = self.chains.get(&id)?.front()?;
        (newest.writer.is(writer) && newest.number == number).then_some(&newest.change)
    }

    /// Takes the newest entry of a row away, in the step in which its change
    /// was reversed.
    ///
    /// # Returns
    /// The bytes that it took, and the tree whose creation it was: nobody can
    /// see that any more.
    ///
    /// # Panics
    /// If it is another one.
    pub fn undone(&mut self, id: RowId, writer: &Writer, number: usize) -> (usize, Option<TreeId>) {
        assert!(
            self.last(id, writer, number).is_some(),
            "change {number} of row {id} is not the last one of {writer:?}"
        );
        let Some(entry) = self.remove(id, VecDeque::pop_front) else {
            return (0, None);
        };
        let mut dead = None;
        match entry.change {
            Change::Created(tree) => {
                self.dropped |= tree.index.is_none();
                self.forget(tree);
                dead = Some(tree);
            }
            Change::Dropped(tree) => self.set_dropped(tree, false),
            _ => {}
        }
        (entry.charge, dead)
    }

    /// Takes the oldest entry of a row away, which nobody needs any more:
    /// its transaction has ended, and every snapshot sees that. The keys of
    /// the version before it are noted.
    ///
    /// # Returns
    /// The bytes that it took, and the tree that was dropped by it: nobody can
    /// see that any more.
    ///
    /// # Panics
    /// If it is another one.
    pub fn free(&mut self, id: RowId, writer: &Writer, number: usize) -> (usize, Option<TreeId>) {
        let oldest = self.chains.get(&id).and_then(|chain| chain.back());
        assert!(
            oldest.is_some_and(|e| e.writer.is(writer) && e.number == number)
                && writer.status() != Status::Active,
            "row {id} has older versions than {number} of {writer:?}"
        );
        let Some(entry) = self.remove(id, VecDeque::pop_back) else {
            return (0, None);
        };
        let mut dead = None;
        if let Status::Committed { ts } = writer.status()
            && !matches!(entry.change, Change::Locked(_))
        {
            self.freed = self.freed.max(ts);
        }
        match entry.change {
            Change::Updated { keys, .. } => self.note(id, keys),
            Change::Deleted { row, .. } => {
                let indexes: Vec<_> = self.indexes.iter().map(|index| index.id).collect();
                self.gone(id, &row, &indexes);
            }
            // Nobody sees it any more, and nobody can go back to it.
            Change::Dropped(tree) => {
                self.forget(tree);
                dead = Some(tree);
            }
            Change::Inserted | Change::Locked(_) | Change::Created(_) => {}
        }
        (entry.charge, dead)
    }

    fn set_dropped(&mut self, tree: TreeId, dropped: bool) {
        let Some(id) = tree.index else {
            self.dropped = dropped;
            return;
        };
        for index in self.indexes.iter_mut().filter(|index| index.id == id) {
            index.dropped = dropped;
        }
    }

    /// Takes an index out of the list. The table itself stays dropped.
    fn forget(&mut self, tree: TreeId) {
        self.indexes.retain(|index| Some(index.id) != tree.index);
    }

    /// Takes a lock of a row away whose transaction has ended. No reader needs
    /// it, wherever it is in the chain.
    ///
    /// # Returns
    /// The bytes that it took.
    ///
    /// # Panics
    /// If there is no such lock.
    ///
    /// # Complexity
    /// O(newer entries of the row).
    pub fn unlocked(&mut self, id: RowId, writer: &Writer, number: usize) -> usize {
        let lock = self.remove(id, |chain| {
            let at = chain
                .iter()
                .position(|e| e.writer.is(writer) && e.number == number);
            chain.remove(at?)
        });
        assert!(
            lock.as_ref()
                .is_some_and(|e| matches!(e.change, Change::Locked(_)))
                && writer.status() != Status::Active,
            "{number} of {writer:?} is not a lock of row {id} that has ended"
        );
        lock.map_or(0, |lock| lock.charge)
    }

    fn remove(
        &mut self,
        id: RowId,
        end: impl FnOnce(&mut VecDeque<Entry>) -> Option<Entry>,
    ) -> Option<Entry> {
        let chain = self.chains.get_mut(&id)?;
        let entry = end(chain);
        if chain.is_empty() {
            self.chains.remove(&id);
        } else if let Some(capacity) = smaller(chain.len(), chain.capacity()) {
            chain.shrink_to(capacity);
        }
        entry
    }

    /// Counts the bytes of all entries again, for a check.
    ///
    /// # Returns
    /// Those of active transactions, and those of the others.
    ///
    /// # Complexity
    /// O(entries).
    #[must_use]
    pub fn charges(&self) -> (usize, usize) {
        let entries = self.chains.values().flatten();
        entries.fold((0, 0), |(active, ended), entry| {
            let charge = entry.change.charge();
            if entry.writer.status() == Status::Active {
                (active + charge, ended)
            } else {
                (active, ended + charge)
            }
        })
    }

    /// Bytes on a page that undo of active transactions needs (P2-A2).
    ///
    /// # Complexity
    /// O(transactions with changes on the page).
    #[must_use]
    pub fn held(&self, page: PageId) -> usize {
        let holds = self.holds.get(&page).into_iter().flatten();
        let active = holds.filter(|hold| hold.writer.status() == Status::Active);
        active.map(|hold| hold.bytes).sum()
    }

    /// Whether an active transaction has a change on a page that is not
    /// undone: the page cannot be freed then, also if nothing is held.
    #[must_use]
    pub fn in_use(&self, page: PageId) -> bool {
        let mut holds = self.holds.get(&page).into_iter().flatten();
        holds.any(|hold| hold.writer.status() == Status::Active)
    }

    /// Notes what the undo of a change needs on its page, in the step of the
    /// change.
    pub fn hold(&mut self, page: PageId, writer: &Writer, bytes: usize) {
        self.settle(page);
        let holds = self.holds.entry(page).or_default();
        if let Some(hold) = holds.iter_mut().find(|hold| hold.writer.is(writer)) {
            hold.changes += 1;
            hold.bytes += bytes;
        } else {
            holds.push(Hold {
                writer: writer.clone(),
                changes: 1,
                bytes,
            });
        }
    }

    /// Ends a hold in the step in which its change was reversed.
    ///
    /// # Panics
    /// If it holds less, or something is left without a change.
    pub fn unhold(&mut self, page: PageId, writer: &Writer, bytes: usize) {
        let holds = self.holds.get_mut(&page);
        let hold = holds.and_then(|holds| holds.iter_mut().find(|hold| hold.writer.is(writer)));
        let done = hold.and_then(|hold| {
            hold.changes = hold.changes.checked_sub(1)?;
            hold.bytes = hold.bytes.checked_sub(bytes)?;
            Some(hold.changes > 0 || hold.bytes == 0)
        });
        assert!(
            done == Some(true),
            "{writer:?} does not hold {bytes} bytes on page {page}"
        );
        self.settle(page);
    }

    /// Forgets the holds on a page that are over.
    pub fn settle(&mut self, page: PageId) {
        if let Some(holds) = self.holds.get_mut(&page) {
            holds.retain(|hold| hold.changes > 0 && hold.writer.status() == Status::Active);
            if holds.is_empty() {
                self.holds.remove(&page);
            }
        }
    }

    /// Whether nothing is kept.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.chains.is_empty() && self.holds.is_empty()
    }
}

#[cfg(test)]
mod tests;
