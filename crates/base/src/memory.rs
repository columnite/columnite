// SPDX-License-Identifier: AGPL-3.0-only

//! Hierarchical memory budget.
//!
//! All memory the server uses hangs off one `memory_limit` (see "Memory
//! management" in `docs/design/02-architecture-and-rules.md`). The budget is a
//! tree: the root is the server limit, children are the buffer pool, version
//! store, query memory (with one child per query) and so on. A reservation is
//! charged to its node *and every ancestor*; it succeeds at all of them or at
//! none.
//!
//! Allocations above 64 KiB go through a [`MemoryReservation`] (rule M6),
//! which returns its bytes when dropped.
//!
//! # Algorithm
//! Walk from the node to the root; at each node a compare-and-swap loop adds
//! the bytes only if `used + bytes <= limit`. If an ancestor refuses, the
//! bytes already added below it are released and [`OutOfBudget`] is returned.
//! Cost: O(depth) atomic operations, no locks, no allocation. The counters
//! guard no other data, so `Relaxed` ordering is sufficient.
//!
//! # Examples
//! ```
//! use columnite_base::memory::{Limit, MemoryBudget};
//! let root = MemoryBudget::root("server", Limit::Bytes(1024));
//! let queries = root.child("queries", Limit::Bytes(512));
//! let mut r = queries.try_reserve(256).unwrap();
//! assert_eq!(root.used(), 256);
//! assert!(r.try_grow(512).is_err()); // would exceed the 512-byte child limit
//! drop(r);
//! assert_eq!(root.used(), 0);
//! ```

use core::fmt;

use crate::error::{SqlError, SqlState};
use crate::sync::{Arc, AtomicUsize, Ordering};

/// Limit of a budget node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Limit {
    /// No limit of its own; only ancestors constrain it.
    Unlimited,
    /// At most this many bytes, including all descendants.
    Bytes(usize),
}

impl Limit {
    const fn to_raw(self) -> usize {
        match self {
            Self::Unlimited => usize::MAX,
            Self::Bytes(b) => b,
        }
    }

    const fn from_raw(raw: usize) -> Self {
        if raw == usize::MAX {
            Self::Unlimited
        } else {
            Self::Bytes(raw)
        }
    }
}

#[derive(Debug)]
struct Node {
    name: &'static str,
    limit: AtomicUsize,
    used: AtomicUsize,
    peak: AtomicUsize,
    parent: Option<Arc<Node>>,
}

impl Node {
    /// Adds `bytes` if it fits under this node's limit.
    fn try_add(&self, bytes: usize) -> Result<(), (usize, usize)> {
        let limit = self.limit.load(Ordering::Relaxed);
        let mut used = self.used.load(Ordering::Relaxed);
        loop {
            let new = match used.checked_add(bytes) {
                Some(n) if n <= limit => n,
                _ => return Err((limit, used)),
            };
            match self
                .used
                .compare_exchange_weak(used, new, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => {
                    self.peak.fetch_max(new, Ordering::Relaxed);
                    return Ok(());
                }
                Err(actual) => used = actual,
            }
        }
    }

    fn sub(&self, bytes: usize) {
        let prev = self.used.fetch_sub(bytes, Ordering::Relaxed);
        // Releasing more than was reserved is an accounting bug (rule C4).
        assert!(
            prev >= bytes,
            "memory budget `{}` released more than it held",
            self.name
        );
    }
}

/// Charges `bytes` to `node` and all its ancestors, or to none of them.
fn acquire(node: &Arc<Node>, bytes: usize) -> Result<(), OutOfBudget> {
    if bytes == 0 {
        return Ok(());
    }
    let mut cur: Option<&Arc<Node>> = Some(node);
    while let Some(n) = cur {
        if let Err((limit, used)) = n.try_add(bytes) {
            // Roll back the nodes below `n` that were already charged.
            let mut undo: Option<&Arc<Node>> = Some(node);
            while let Some(u) = undo {
                if Arc::ptr_eq(u, n) {
                    break;
                }
                u.sub(bytes);
                undo = u.parent.as_ref();
            }
            return Err(OutOfBudget {
                budget: n.name,
                requested: bytes,
                limit,
                used,
            });
        }
        cur = n.parent.as_ref();
    }
    Ok(())
}

fn release(node: &Arc<Node>, bytes: usize) {
    if bytes == 0 {
        return;
    }
    let mut cur: Option<&Arc<Node>> = Some(node);
    while let Some(n) = cur {
        n.sub(bytes);
        cur = n.parent.as_ref();
    }
}

/// A node in the memory budget tree. Cheap to clone (one reference count).
#[derive(Clone, Debug)]
pub struct MemoryBudget {
    node: Arc<Node>,
}

impl MemoryBudget {
    /// Creates a root budget.
    ///
    /// # Arguments
    /// * `name` - label used in errors and metrics.
    /// * `limit` - total bytes allowed for the whole tree.
    pub fn root(name: &'static str, limit: Limit) -> Self {
        Self::with_parent(name, limit, None)
    }

    /// Creates a child budget. The child's usage also counts against `self`
    /// and all ancestors.
    ///
    /// # Complexity
    /// O(1); allocates one node.
    #[must_use]
    pub fn child(&self, name: &'static str, limit: Limit) -> Self {
        Self::with_parent(name, limit, Some(Arc::clone(&self.node)))
    }

    fn with_parent(name: &'static str, limit: Limit, parent: Option<Arc<Node>>) -> Self {
        Self {
            node: Arc::new(Node {
                name,
                limit: AtomicUsize::new(limit.to_raw()),
                used: AtomicUsize::new(0),
                peak: AtomicUsize::new(0),
                parent,
            }),
        }
    }

    /// Reserves `bytes`.
    ///
    /// # Errors
    /// [`OutOfBudget`] if this node or an ancestor would exceed its limit.
    /// Nothing is charged in that case.
    ///
    /// # Complexity
    /// O(depth) atomic operations.
    pub fn try_reserve(&self, bytes: usize) -> Result<MemoryReservation, OutOfBudget> {
        acquire(&self.node, bytes)?;
        Ok(MemoryReservation {
            budget: self.clone(),
            bytes,
        })
    }

    /// Bytes currently reserved at this node, including descendants.
    pub fn used(&self) -> usize {
        self.node.used.load(Ordering::Relaxed)
    }

    /// Highest value [`Self::used`] has reached.
    pub fn peak(&self) -> usize {
        self.node.peak.load(Ordering::Relaxed)
    }

    /// This node's own limit.
    pub fn limit(&self) -> Limit {
        Limit::from_raw(self.node.limit.load(Ordering::Relaxed))
    }

    /// Changes this node's limit. Lowering it below current usage reclaims
    /// nothing; later reservations fail until usage drops.
    pub fn set_limit(&self, limit: Limit) {
        self.node.limit.store(limit.to_raw(), Ordering::Relaxed);
    }

    /// The node's label.
    pub fn name(&self) -> &'static str {
        self.node.name
    }
}

/// Bytes reserved from a [`MemoryBudget`]; returned when dropped.
#[derive(Debug)]
#[must_use = "dropping a reservation immediately releases its bytes"]
pub struct MemoryReservation {
    budget: MemoryBudget,
    bytes: usize,
}

impl MemoryReservation {
    /// Bytes held.
    pub fn size(&self) -> usize {
        self.bytes
    }

    /// The budget this reservation draws from.
    pub fn budget(&self) -> &MemoryBudget {
        &self.budget
    }

    /// Grows the reservation by `bytes`.
    ///
    /// # Errors
    /// [`OutOfBudget`] if the budget cannot supply the extra bytes; the
    /// reservation keeps its previous size.
    ///
    /// # Complexity
    /// O(depth) atomic operations.
    pub fn try_grow(&mut self, bytes: usize) -> Result<(), OutOfBudget> {
        acquire(&self.budget.node, bytes)?;
        self.bytes += bytes;
        Ok(())
    }

    /// Returns `bytes` to the budget, keeping the rest.
    ///
    /// # Panics
    /// Panics if `bytes` exceeds the reserved size (an accounting bug).
    pub fn shrink(&mut self, bytes: usize) {
        assert!(
            bytes <= self.bytes,
            "shrink by {bytes} exceeds reservation of {}",
            self.bytes
        );
        release(&self.budget.node, bytes);
        self.bytes -= bytes;
    }

    /// Resizes to exactly `new_size` bytes.
    ///
    /// # Errors
    /// [`OutOfBudget`] when growing fails; the size is then unchanged.
    pub fn try_resize(&mut self, new_size: usize) -> Result<(), OutOfBudget> {
        if new_size >= self.bytes {
            self.try_grow(new_size - self.bytes)
        } else {
            self.shrink(self.bytes - new_size);
            Ok(())
        }
    }
}

impl Drop for MemoryReservation {
    fn drop(&mut self) {
        release(&self.budget.node, self.bytes);
    }
}

/// A reservation was refused because a budget would exceed its limit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutOfBudget {
    /// Name of the budget node that refused.
    pub budget: &'static str,
    /// Bytes requested.
    pub requested: usize,
    /// That node's limit.
    pub limit: usize,
    /// That node's usage when it refused.
    pub used: usize,
}

impl fmt::Display for OutOfBudget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "memory budget `{}` exhausted: requested {} bytes with {} of {} in use",
            self.budget, self.requested, self.used, self.limit
        )
    }
}

impl std::error::Error for OutOfBudget {}

impl SqlError for OutOfBudget {
    fn sqlstate(&self) -> SqlState {
        SqlState::OUT_OF_MEMORY
    }

    fn hint(&self) -> Option<&str> {
        Some("reduce the query's working set or raise memory_limit")
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn reserve_and_release_up_the_tree() {
        let root = MemoryBudget::root("server", Limit::Bytes(1000));
        let q = root.child("queries", Limit::Unlimited);
        let a = q.child("a", Limit::Bytes(300));
        assert_eq!(a.name(), "a");
        assert_eq!(q.limit(), Limit::Unlimited);
        assert_eq!(a.limit(), Limit::Bytes(300));

        let r1 = a.try_reserve(200).unwrap();
        assert_eq!((a.used(), q.used(), root.used()), (200, 200, 200));
        assert_eq!(r1.size(), 200);
        assert_eq!(r1.budget().name(), "a");

        let err = a.try_reserve(200).unwrap_err();
        assert_eq!(err.budget, "a");
        assert_eq!((err.requested, err.limit, err.used), (200, 300, 200));
        assert_eq!(root.used(), 200, "failed reservation must not leak");

        drop(r1);
        assert_eq!((a.used(), q.used(), root.used()), (0, 0, 0));
        assert_eq!(root.peak(), 200);
    }

    #[test]
    fn ancestor_refusal_rolls_back_children() {
        let root = MemoryBudget::root("server", Limit::Bytes(100));
        let c = root.child("c", Limit::Unlimited);
        let g = c.child("g", Limit::Unlimited);
        let _hold = root.try_reserve(60).unwrap();
        let err = g.try_reserve(50).unwrap_err();
        assert_eq!(err.budget, "server");
        assert_eq!((g.used(), c.used(), root.used()), (0, 0, 60));
    }

    #[test]
    fn grow_shrink_resize() {
        let root = MemoryBudget::root("r", Limit::Bytes(100));
        let mut r = root.try_reserve(10).unwrap();
        r.try_grow(40).unwrap();
        assert_eq!((r.size(), root.used()), (50, 50));
        assert!(r.try_grow(51).is_err());
        assert_eq!(r.size(), 50);
        r.shrink(20);
        assert_eq!((r.size(), root.used()), (30, 30));
        r.try_resize(90).unwrap();
        assert_eq!(root.used(), 90);
        r.try_resize(5).unwrap();
        assert_eq!(root.used(), 5);
        assert!(r.try_resize(101).is_err());
        assert_eq!(root.used(), 5);
        drop(r);
        assert_eq!(root.used(), 0);
    }

    #[test]
    fn zero_byte_reservations_are_free() {
        let root = MemoryBudget::root("r", Limit::Bytes(0));
        let mut r = root.try_reserve(0).unwrap();
        r.try_grow(0).unwrap();
        r.shrink(0);
        assert!(root.try_reserve(1).is_err());
    }

    #[test]
    fn overflow_is_refused() {
        let root = MemoryBudget::root("r", Limit::Unlimited);
        let _a = root.try_reserve(usize::MAX - 1).unwrap();
        assert!(root.try_reserve(2).is_err());
    }

    #[test]
    fn set_limit_below_usage() {
        let root = MemoryBudget::root("r", Limit::Bytes(100));
        let _a = root.try_reserve(80).unwrap();
        root.set_limit(Limit::Bytes(50));
        assert_eq!(root.limit(), Limit::Bytes(50));
        assert!(root.try_reserve(1).is_err());
        root.set_limit(Limit::Unlimited);
        assert!(root.try_reserve(1).is_ok());
    }

    #[test]
    #[should_panic(expected = "exceeds reservation")]
    fn shrink_too_much_panics() {
        let root = MemoryBudget::root("r", Limit::Unlimited);
        let mut r = root.try_reserve(1).unwrap();
        r.shrink(2);
    }

    #[test]
    fn error_contract() {
        let e = OutOfBudget {
            budget: "q",
            requested: 5,
            limit: 4,
            used: 1,
        };
        assert_eq!(e.sqlstate(), SqlState::OUT_OF_MEMORY);
        assert!(e.hint().is_some());
        assert_eq!(
            e.to_string(),
            "memory budget `q` exhausted: requested 5 bytes with 1 of 4 in use"
        );
    }

    #[test]
    fn concurrent_reservations_never_exceed_limit() {
        let root = MemoryBudget::root("r", Limit::Bytes(1000));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let child = root.child("t", Limit::Unlimited);
                std::thread::Builder::new()
                    .spawn(move || {
                        let mut held = Vec::new();
                        for i in 0..2000 {
                            if let Ok(r) = child.try_reserve(7) {
                                held.push(r);
                            }
                            if i % 3 == 0 {
                                held.pop();
                            }
                            assert!(child.used() <= 1000);
                        }
                    })
                    .unwrap()
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(root.used(), 0);
        assert!(root.peak() <= 1000);
    }

    proptest! {
        /// Model check: random reserve/grow/shrink/drop sequences keep every
        /// node's usage equal to the sum of live reservations beneath it.
        #[test]
        fn matches_model(ops in proptest::collection::vec((0u8..4, 0usize..3, 0usize..80), 1..200)) {
            let root = MemoryBudget::root("root", Limit::Bytes(200));
            let kids = [root.child("a", Limit::Bytes(120)), root.child("b", Limit::Unlimited), root.child("c", Limit::Bytes(50))];
            let mut live: Vec<(usize, MemoryReservation)> = Vec::new();
            for (op, k, n) in ops {
                match op {
                    0 => if let Ok(r) = kids[k].try_reserve(n) { live.push((k, r)); },
                    1 => if let Some((_, r)) = live.last_mut() { let _ = r.try_grow(n); },
                    2 => if let Some((_, r)) = live.last_mut() { let s = r.size().min(n); r.shrink(s); },
                    _ => { live.pop(); }
                }
                let mut sums = [0usize; 3];
                for (k, r) in &live { sums[*k] += r.size(); }
                for i in 0..3 { prop_assert_eq!(kids[i].used(), sums[i]); }
                prop_assert_eq!(root.used(), sums.iter().sum::<usize>());
                prop_assert!(root.used() <= 200 && kids[0].used() <= 120 && kids[2].used() <= 50);
            }
        }
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    use super::*;

    /// Two threads race for a root that fits only one of them, through
    /// different children; the loser's child must be rolled back.
    #[test]
    fn racing_reservations_roll_back() {
        loom::model(|| {
            let root = MemoryBudget::root("r", Limit::Bytes(10));
            let a = root.child("a", Limit::Unlimited);
            let b = root.child("b", Limit::Unlimited);
            let ta = loom::thread::spawn(move || a.try_reserve(6));
            let tb = loom::thread::spawn(move || b.try_reserve(6));
            let ra = ta.join().unwrap();
            let rb = tb.join().unwrap();
            assert!(ra.is_ok() != rb.is_ok(), "exactly one reservation fits");
            assert_eq!(root.used(), 6, "the loser must not leave bytes behind");
            drop((ra, rb));
            assert_eq!(root.used(), 0);
        });
    }
}
