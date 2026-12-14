// SPDX-License-Identifier: AGPL-3.0-only

//! The isolation anomaly checker of Phase 2 (P2-D14): the oracle that comes
//! before the transaction manager (rules S5 and T4).
//!
//! It judges a history of the list-append workload (Kingsbury and Alvaro,
//! "Elle", 2020): every key holds a list of unique elements, transactions
//! append to lists and read them. Because elements are unique and lists only
//! grow, the order of versions of each key follows from what was read, and
//! with it the dependencies between transactions:
//!
//! * write-write: the writers of consecutive elements of a key;
//! * write-read: the writer of the last element a read saw, to the reader;
//! * read-write (anti-dependency): a reader to the writer of the element after
//!   the last one it saw. It counts only if the reader ran at REPEATABLE READ,
//!   as in Adya's mixed graph: READ COMMITTED allows those cycles.
//!
//! Each anomaly is searched over its own edges, so an allowed cycle cannot
//! hide a forbidden one: G0 over write-write edges, G1c over write-write and
//! write-read edges, G-single as a read-write edge closed by a path of the
//! other two. G2 (write skew) is allowed at both levels and not reported.
//!
//! Durability is judged first, against the states read after each recovery:
//! acknowledged appends survive, so does every element a returned result
//! showed, an unknown transaction survives whole or not at all, survivors are
//! closed under the reads they made, and a later recovery never shows less.
//!
//! The checker uses only the standard library and knows nothing of the
//! engine: the simulator, and later the embedded and wire clients, record the
//! history.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt;

/// An isolation level of Phase 2 (P2-D3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    /// A snapshot per statement; read-write cycles are allowed.
    ReadCommitted,
    /// A snapshot per transaction (snapshot isolation).
    RepeatableRead,
}

/// How a transaction ended, as its client knows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The commit was acknowledged, at this logical time.
    Committed {
        /// When the client received the acknowledgement.
        acked: u64,
    },
    /// The transaction rolled back, or its commit was refused.
    Aborted,
    /// No answer came: a crash or a lost connection. It may have committed.
    Unknown,
}

/// One operation of a transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Op {
    /// Appends `elem`, unique in the whole history, to the list of `key`.
    Append {
        /// The key.
        key: u64,
        /// The element.
        elem: u64,
    },
    /// Reads the list of `key`.
    Read {
        /// The key.
        key: u64,
        /// What the read returned, oldest element first.
        seen: Vec<u64>,
        /// The logical time of the read's snapshot point: the statement's
        /// start at READ COMMITTED, the transaction's at REPEATABLE READ.
        snapshot: u64,
        /// The logical time at which the client received the result, if it
        /// did; a result never received proves nothing about durability.
        returned: Option<u64>,
    },
}

/// One transaction of a history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Txn {
    /// Its isolation level.
    pub level: Level,
    /// Its operations, in order.
    pub ops: Vec<Op>,
    /// How it ended.
    pub outcome: Outcome,
}

/// The state read after a recovery: every key's list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recovery {
    /// The logical time of the recovery: after every operation before it.
    pub at: u64,
    /// The list of each key; a key not here is empty.
    pub lists: BTreeMap<u64, Vec<u64>>,
}

/// A history: transactions, and the states found after recoveries, in order.
/// The last recovery may be a final read without a crash.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct History {
    /// The transactions; a transaction is named by its index.
    pub txns: Vec<Txn>,
    /// The recoveries, oldest first.
    pub recoveries: Vec<Recovery>,
}

/// What the checker found wrong. Transactions are named by their index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Anomaly {
    /// An element was appended twice: the history is not list-append.
    DuplicateElement {
        /// The element.
        elem: u64,
    },
    /// A list contains an element that nobody appended to that key.
    UnknownElement {
        /// The key.
        key: u64,
        /// The element.
        elem: u64,
    },
    /// Two lists of one key are not prefixes of each other.
    IncompatibleOrder {
        /// The key.
        key: u64,
    },
    /// An acknowledged append is missing after a recovery.
    LostAppend {
        /// The key.
        key: u64,
        /// The element.
        elem: u64,
    },
    /// An element that a returned result showed is missing after a later
    /// recovery (P2-D5: nothing returned reads an undurable write).
    LostDurable {
        /// The key.
        key: u64,
        /// The element.
        elem: u64,
    },
    /// A transaction that aborted left an element.
    AbortedSurvived {
        /// The transaction.
        txn: usize,
        /// The key.
        key: u64,
        /// The element.
        elem: u64,
    },
    /// A recovery shows some appends of a transaction and not others.
    PartialTxn {
        /// The transaction.
        txn: usize,
    },
    /// A recovery shows an element that an earlier one showed no more.
    Regressed {
        /// The key.
        key: u64,
        /// The element.
        elem: u64,
    },
    /// A recovery keeps a transaction but not one it read from.
    UnclosedSurvivors {
        /// The survivor.
        reader: usize,
        /// The transaction it read from, which did not survive.
        writer: usize,
    },
    /// A read missed an append acknowledged before its snapshot point.
    StaleRead {
        /// The reader.
        txn: usize,
        /// The key.
        key: u64,
        /// The element it missed.
        elem: u64,
    },
    /// A transaction did not see its own earlier append.
    OwnWriteMissing {
        /// The transaction.
        txn: usize,
        /// The key.
        key: u64,
        /// The element.
        elem: u64,
    },
    /// G1a: a committed transaction read an element of an aborted one.
    AbortedRead {
        /// The reader.
        reader: usize,
        /// The aborted writer.
        writer: usize,
        /// The element.
        elem: u64,
    },
    /// G1b: a read ended at an element its writer later appended after, to
    /// the same key.
    IntermediateRead {
        /// The reader.
        reader: usize,
        /// The writer.
        writer: usize,
        /// The key.
        key: u64,
    },
    /// G0: a cycle of write-write dependencies.
    DirtyWrite {
        /// The transactions of the cycle.
        cycle: Vec<usize>,
    },
    /// G1c: a cycle of write-write and write-read dependencies.
    CircularInformationFlow {
        /// The transactions of the cycle.
        cycle: Vec<usize>,
    },
    /// G-single: one read-write anti-dependency of a REPEATABLE READ reader,
    /// closed by write-write and write-read dependencies (read skew, lost
    /// update).
    ReadSkew {
        /// The transactions of the cycle, the reader first.
        cycle: Vec<usize>,
    },
}

impl fmt::Display for Anomaly {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

/// The writer of each element: transaction, key, and the position of the
/// append among that transaction's appends to the key.
#[derive(Clone, Copy)]
struct Writer {
    txn: usize,
    key: u64,
    nth: usize,
}

/// Judges a history.
///
/// # Arguments
/// * `history` - what the clients recorded and the recoveries found.
///
/// # Returns
/// Every anomaly found; empty if the history is allowed. Structural problems
/// (duplicate or unknown elements, incompatible orders) end the check early,
/// since the dependencies would be meaningless.
///
/// # Complexity
/// O(E + T · (T + D)) for E elements read, T transactions and D
/// dependencies: one breadth-first search per read-write edge.
///
/// # Examples
/// ```
/// use columnite_sim::anomaly::{check, History, Level, Op, Outcome, Txn};
/// let append = Txn {
///     level: Level::RepeatableRead,
///     ops: vec![Op::Append { key: 1, elem: 10 }],
///     outcome: Outcome::Committed { acked: 1 },
/// };
/// let history = History { txns: vec![append], recoveries: vec![] };
/// assert!(check(&history).is_empty());
/// ```
#[must_use]
pub fn check(history: &History) -> Vec<Anomaly> {
    let mut found = Vec::new();
    let writers = match writers(history) {
        Ok(writers) => writers,
        Err(anomaly) => return vec![anomaly],
    };
    let orders = match orders(history, &writers) {
        Ok(orders) => orders,
        Err(anomaly) => return vec![anomaly],
    };
    durability(history, &writers, &mut found);
    reads(history, &writers, &mut found);
    graph(history, &writers, &orders, &mut found);
    found
}

/// The writer of every appended element.
fn writers(history: &History) -> Result<HashMap<u64, Writer>, Anomaly> {
    let mut writers = HashMap::new();
    for (txn, t) in history.txns.iter().enumerate() {
        let mut per_key: HashMap<u64, usize> = HashMap::new();
        for op in &t.ops {
            if let Op::Append { key, elem } = *op {
                let nth = per_key.entry(key).or_default();
                let writer = Writer {
                    txn,
                    key,
                    nth: *nth,
                };
                *nth += 1;
                if writers.insert(elem, writer).is_some() {
                    return Err(Anomaly::DuplicateElement { elem });
                }
            }
        }
    }
    Ok(writers)
}

/// Every list that a client received, and the lists after recoveries. A
/// result never returned may show a version that a crash then took away,
/// which is allowed (P2-D5), so it takes no part in the order of versions
/// nor in the dependencies.
fn observed(history: &History) -> impl Iterator<Item = (u64, &[u64])> {
    let reads = history.txns.iter().flat_map(move |t| {
        t.ops.iter().filter_map(move |op| match op {
            Op::Read {
                key,
                seen,
                returned: Some(_),
                ..
            } => Some((*key, received(t, seen))),
            _ => None,
        })
    });
    let recovered = history
        .recoveries
        .iter()
        .flat_map(|r| r.lists.iter().map(|(k, l)| (*k, l.as_slice())));
    reads.chain(recovered)
}

/// What a read shows of other transactions: a reader that did not commit
/// may have read its own appends, which a crash or its rollback took away;
/// they come last, and are left out.
fn received<'a>(t: &Txn, seen: &'a [u64]) -> &'a [u64] {
    if matches!(t.outcome, Outcome::Committed { .. }) {
        return seen;
    }
    let own: BTreeSet<u64> = appends(t).map(|(_, e)| e).collect();
    let keep = seen
        .iter()
        .rposition(|e| !own.contains(e))
        .map_or(0, |at| at + 1);
    &seen[..keep]
}

/// The order of versions of each key: its longest observed list, of which
/// every other observation must be a prefix.
fn orders(
    history: &History,
    writers: &HashMap<u64, Writer>,
) -> Result<BTreeMap<u64, Vec<u64>>, Anomaly> {
    for t in &history.txns {
        for op in &t.ops {
            if let Op::Read { key, seen, .. } = op
                && let Some(&elem) = seen
                    .iter()
                    .find(|e| writers.get(e).is_none_or(|w| w.key != *key))
            {
                return Err(Anomaly::UnknownElement { key: *key, elem });
            }
        }
    }
    let mut longest: BTreeMap<u64, &[u64]> = BTreeMap::new();
    for (key, list) in observed(history) {
        for &elem in list {
            if writers.get(&elem).is_none_or(|w| w.key != key) {
                return Err(Anomaly::UnknownElement { key, elem });
            }
        }
        let best = longest.entry(key).or_insert(list);
        if list.len() > best.len() {
            *best = list;
        }
    }
    for (key, list) in observed(history) {
        if !longest[&key].starts_with(list) {
            return Err(Anomaly::IncompatibleOrder { key });
        }
    }
    Ok(longest.into_iter().map(|(k, l)| (k, l.to_vec())).collect())
}

/// The appends of a transaction, as (key, element).
fn appends(t: &Txn) -> impl Iterator<Item = (u64, u64)> + '_ {
    t.ops.iter().filter_map(|op| match *op {
        Op::Append { key, elem } => Some((key, elem)),
        Op::Read { .. } => None,
    })
}

/// The durability rules, against each recovery.
fn durability(history: &History, writers: &HashMap<u64, Writer>, found: &mut Vec<Anomaly>) {
    let mut before: BTreeSet<u64> = BTreeSet::new();
    for recovery in &history.recoveries {
        let present: BTreeSet<u64> = recovery.lists.values().flatten().copied().collect();
        for &elem in &before {
            if !present.contains(&elem) {
                let key = writers[&elem].key;
                found.push(Anomaly::Regressed { key, elem });
            }
        }
        for (txn, t) in history.txns.iter().enumerate() {
            let mine: Vec<(u64, u64)> = appends(t).collect();
            let kept = mine.iter().filter(|(_, e)| present.contains(e)).count();
            match t.outcome {
                Outcome::Committed { acked } if acked < recovery.at => {
                    for &(key, elem) in mine.iter().filter(|(_, e)| !present.contains(e)) {
                        found.push(Anomaly::LostAppend { key, elem });
                    }
                }
                Outcome::Aborted => {
                    for &(key, elem) in mine.iter().filter(|(_, e)| present.contains(e)) {
                        found.push(Anomaly::AbortedSurvived { txn, key, elem });
                    }
                }
                _ if kept != 0 && kept != mine.len() => found.push(Anomaly::PartialTxn { txn }),
                _ => {}
            }
            // A survivor read only what survived.
            if kept == 0 {
                continue;
            }
            for op in &t.ops {
                if let Op::Read { seen, .. } = op
                    && let Some(&last) = seen.last()
                    && !present.contains(&last)
                {
                    let writer = writers[&last].txn;
                    found.push(Anomaly::UnclosedSurvivors {
                        reader: txn,
                        writer,
                    });
                }
            }
        }
        // Whatever a returned result showed before the recovery survives it.
        for t in &history.txns {
            let own: BTreeSet<u64> = appends(t).map(|(_, e)| e).collect();
            for op in &t.ops {
                if let Op::Read {
                    key,
                    seen,
                    returned: Some(at),
                    ..
                } = op
                    && *at < recovery.at
                {
                    // Its own appends are the acknowledgement's business.
                    let lost = seen
                        .iter()
                        .filter(|e| !present.contains(e) && !own.contains(e));
                    for &elem in lost {
                        found.push(Anomaly::LostDurable { key: *key, elem });
                    }
                }
            }
        }
        before = present;
    }
}

/// The rules of single reads: no stale snapshot, no aborted or intermediate
/// read, a transaction's own appends visible to it.
fn reads(history: &History, writers: &HashMap<u64, Writer>, found: &mut Vec<Anomaly>) {
    for (txn, t) in history.txns.iter().enumerate() {
        let mut own: HashMap<u64, Vec<u64>> = HashMap::new();
        for op in &t.ops {
            match op {
                Op::Append { key, elem } => own.entry(*key).or_default().push(*elem),
                Op::Read {
                    key,
                    seen,
                    snapshot,
                    ..
                } => {
                    for &elem in own.get(key).into_iter().flatten() {
                        if !seen.contains(&elem) {
                            found.push(Anomaly::OwnWriteMissing {
                                txn,
                                key: *key,
                                elem,
                            });
                        }
                    }
                    stale(history, txn, *key, seen, *snapshot, found);
                    if !matches!(t.outcome, Outcome::Committed { .. }) {
                        continue;
                    }
                    for &elem in seen {
                        let writer = writers[&elem].txn;
                        if writer != txn && history.txns[writer].outcome == Outcome::Aborted {
                            found.push(Anomaly::AbortedRead {
                                reader: txn,
                                writer,
                                elem,
                            });
                        }
                    }
                    if let Some(&last) = seen.last() {
                        let w = writers[&last];
                        let later = appends(&history.txns[w.txn]).filter(|(k, _)| *k == w.key);
                        if w.txn != txn && later.count() > w.nth + 1 {
                            found.push(Anomaly::IntermediateRead {
                                reader: txn,
                                writer: w.txn,
                                key: w.key,
                            });
                        }
                    }
                }
            }
        }
    }
}

/// A read misses an append acknowledged before its snapshot point.
fn stale(
    history: &History,
    txn: usize,
    key: u64,
    seen: &[u64],
    snapshot: u64,
    found: &mut Vec<Anomaly>,
) {
    for (writer, t) in history.txns.iter().enumerate() {
        let Outcome::Committed { acked } = t.outcome else {
            continue;
        };
        if writer == txn || acked >= snapshot {
            continue;
        }
        for (_, elem) in appends(t).filter(|(k, _)| *k == key) {
            if !seen.contains(&elem) {
                found.push(Anomaly::StaleRead { txn, key, elem });
            }
        }
    }
}

/// Dependency kinds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    WriteWrite,
    WriteRead,
    ReadWrite,
}

/// The dependency graph over committed transactions and unknown ones that
/// some observation shows, and the cycle searches.
fn graph(
    history: &History,
    writers: &HashMap<u64, Writer>,
    orders: &BTreeMap<u64, Vec<u64>>,
    found: &mut Vec<Anomaly>,
) {
    let seen_writers: BTreeSet<usize> = orders.values().flatten().map(|e| writers[e].txn).collect();
    let member = |txn: usize| match history.txns[txn].outcome {
        Outcome::Committed { .. } => true,
        Outcome::Unknown => seen_writers.contains(&txn),
        Outcome::Aborted => false,
    };
    let mut edges: BTreeSet<(usize, usize, u8)> = BTreeSet::new();
    let mut add = |from: usize, to: usize, kind: Kind| {
        if from != to && member(from) && member(to) {
            edges.insert((from, to, kind as u8));
        }
    };
    for order in orders.values() {
        for pair in order.windows(2) {
            add(
                writers[&pair[0]].txn,
                writers[&pair[1]].txn,
                Kind::WriteWrite,
            );
        }
    }
    for (reader, t) in history.txns.iter().enumerate() {
        for op in &t.ops {
            let Op::Read {
                key,
                seen,
                returned: Some(_),
                ..
            } = op
            else {
                continue;
            };
            let seen = received(t, seen);
            if let Some(last) = seen.last() {
                add(writers[last].txn, reader, Kind::WriteRead);
            }
            let next = orders.get(key).and_then(|o| o.get(seen.len()));
            if let (Some(next), Level::RepeatableRead) = (next, t.level) {
                add(reader, writers[next].txn, Kind::ReadWrite);
            }
        }
    }
    let ww = |k: u8| k == Kind::WriteWrite as u8;
    let flow = |k: u8| k == Kind::WriteWrite as u8 || k == Kind::WriteRead as u8;
    let n = history.txns.len();
    if let Some(cycle) = any_cycle(n, &edges, ww) {
        found.push(Anomaly::DirtyWrite { cycle });
    } else if let Some(cycle) = any_cycle(n, &edges, flow) {
        found.push(Anomaly::CircularInformationFlow { cycle });
    }
    for &(a, b, kind) in &edges {
        if kind == Kind::ReadWrite as u8
            && let Some(path) = path(n, &edges, flow, b, a)
        {
            let mut cycle = vec![a];
            cycle.extend(path.iter().take(path.len() - 1));
            found.push(Anomaly::ReadSkew { cycle });
        }
    }
}

/// The adjacency lists of the edges whose kind passes `keep`.
fn adjacency(
    n: usize,
    edges: &BTreeSet<(usize, usize, u8)>,
    keep: impl Fn(u8) -> bool,
) -> Vec<Vec<usize>> {
    let mut adj = vec![Vec::new(); n];
    for &(a, b, kind) in edges {
        if keep(kind) {
            adj[a].push(b);
        }
    }
    adj
}

/// A shortest path from `from` to `to` over the edges that pass `keep`, both
/// ends included.
fn path(
    n: usize,
    edges: &BTreeSet<(usize, usize, u8)>,
    keep: impl Fn(u8) -> bool,
    from: usize,
    to: usize,
) -> Option<Vec<usize>> {
    let adj = adjacency(n, edges, keep);
    let mut parent = vec![usize::MAX; n];
    let mut queue = VecDeque::from([from]);
    parent[from] = from;
    while let Some(at) = queue.pop_front() {
        if at == to {
            let mut path = vec![to];
            let mut back = to;
            while back != from {
                back = parent[back];
                path.push(back);
            }
            path.reverse();
            return Some(path);
        }
        for &next in &adj[at] {
            if parent[next] == usize::MAX {
                parent[next] = at;
                queue.push_back(next);
            }
        }
    }
    None
}

/// Some cycle over the edges that pass `keep`, as its transactions in order.
fn any_cycle(
    n: usize,
    edges: &BTreeSet<(usize, usize, u8)>,
    keep: impl Fn(u8) -> bool + Copy,
) -> Option<Vec<usize>> {
    for &(a, b, kind) in edges {
        if keep(kind)
            && let Some(path) = path(n, edges, keep, b, a)
        {
            let mut cycle = vec![a];
            cycle.extend(path.iter().take(path.len() - 1));
            return Some(cycle);
        }
    }
    None
}

#[cfg(test)]
mod tests;
