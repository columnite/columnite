// SPDX-License-Identifier: AGPL-3.0-only

//! The storage checker's oracle (decision P1-D12).
//!
//! Two parts:
//!
//! * [`History`] — the reference model. Operations are recorded in commit
//!   order (the order of their WAL groups) and marked acknowledged when the
//!   engine reported them durable. After a crash and recovery the observed
//!   key-value state must equal the model after *some* prefix of the
//!   operations that contains every acknowledged one: acknowledged writes
//!   survive, and every operation is wholly present or wholly absent.
//! * [`expect`] — the fault oracle. Given the faults the simulated disk
//!   injected, it says which outcomes are correct: whether the engine may
//!   refuse to open with a corruption error, and how strictly the recovered
//!   state is checked.

use std::collections::BTreeMap;

use columnite_sys::sim::{FaultKind, InjectedFault};

/// Keys and values of the reference model.
pub type Key = u64;
/// See [`Key`].
pub type Value = u64;

/// One write to the model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    /// Sets `key` to `value`.
    Put(Key, Value),
    /// Removes `key`.
    Delete(Key),
}

impl Op {
    fn key(self) -> Key {
        match self {
            Self::Put(k, _) | Self::Delete(k) => k,
        }
    }

    fn apply(self, map: &mut BTreeMap<Key, Value>) {
        match self {
            Self::Put(k, v) => {
                map.insert(k, v);
            }
            Self::Delete(k) => {
                map.remove(&k);
            }
        }
    }
}

/// Operations in commit order, with acknowledgements.
#[derive(Clone, Debug, Default)]
pub struct History {
    /// State before the first recorded operation (after earlier rounds).
    base: BTreeMap<Key, Value>,
    ops: Vec<Op>,
    /// Number of leading operations that must be present: one past the
    /// last acknowledged operation.
    must: usize,
}

/// Why a recovered state is wrong.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mismatch {
    /// Number of operations that had to be present.
    pub acknowledged: usize,
    /// Number of operations recorded.
    pub recorded: usize,
    /// The first key, in order, where the observed state differs from the
    /// state after every acknowledged operation.
    pub first_key: Key,
    /// Observed value at that key.
    pub observed: Option<Value>,
    /// Model value at that key after the acknowledged prefix.
    pub expected: Option<Value>,
}

impl History {
    /// An empty history over an empty database.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records the next operation in commit order and returns its index.
    pub fn commit(&mut self, op: Op) -> usize {
        self.ops.push(op);
        self.ops.len() - 1
    }

    /// Marks operation `index` acknowledged; every operation before it in
    /// commit order is then required too (the WAL is a prefix).
    ///
    /// # Panics
    /// If `index` was never recorded.
    pub fn acknowledge(&mut self, index: usize) {
        assert!(index < self.ops.len(), "acknowledged an unknown operation");
        self.must = self.must.max(index + 1);
    }

    /// Number of operations that must survive.
    pub fn acknowledged(&self) -> usize {
        self.must
    }

    /// [`History::check`] without the acknowledgement requirement: any
    /// prefix is accepted, but each operation must still be wholly present
    /// or absent ([`StateCheck::AnyPrefix`]).
    ///
    /// # Errors
    /// A [`Mismatch`] if no prefix produces `observed`.
    pub fn check_any_prefix(&mut self, observed: &BTreeMap<Key, Value>) -> Result<(), Mismatch> {
        let must = std::mem::take(&mut self.must);
        let result = self.check(observed);
        if result.is_err() {
            self.must = must;
        }
        result
    }

    /// Checks a recovered state and, when it is correct, rebases the history
    /// on it: the operations it contains become the base and later ones are
    /// forgotten (they were lost with the crash).
    ///
    /// # Errors
    /// A [`Mismatch`] if no allowed prefix produces `observed`.
    ///
    /// # Complexity
    /// O((keys + operations) · log keys): the state after the acknowledged
    /// prefix is built once, then each further operation updates a count of
    /// differing keys in O(log keys).
    pub fn check(&mut self, observed: &BTreeMap<Key, Value>) -> Result<(), Mismatch> {
        let mut model = self.base.clone();
        for op in &self.ops[..self.must] {
            op.apply(&mut model);
        }
        let differs = |k: Key, model: &BTreeMap<Key, Value>| model.get(&k) != observed.get(&k);
        let mut diff = model
            .keys()
            .chain(observed.keys())
            .filter(|k| differs(**k, &model))
            .collect::<std::collections::BTreeSet<_>>()
            .len();
        let first = model
            .keys()
            .chain(observed.keys())
            .copied()
            .filter(|k| differs(*k, &model))
            .min();
        let mut end = self.must;
        while diff != 0 && end < self.ops.len() {
            let op = self.ops[end];
            let before = differs(op.key(), &model);
            op.apply(&mut model);
            let after = differs(op.key(), &model);
            diff = diff + usize::from(after) - usize::from(before);
            end += 1;
        }
        if diff != 0 {
            let mut at_must = self.base.clone();
            for op in &self.ops[..self.must] {
                op.apply(&mut at_must);
            }
            let k = first.unwrap_or_default();
            return Err(Mismatch {
                acknowledged: self.must,
                recorded: self.ops.len(),
                first_key: k,
                observed: observed.get(&k).copied(),
                expected: at_must.get(&k).copied(),
            });
        }
        self.base = model;
        self.ops.clear();
        self.must = 0;
        Ok(())
    }
}

/// Which file of the database a fault hit (P1-D2 to P1-D5 layout).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileClass {
    /// `pages/…`
    Pages,
    /// `wal/…`
    Wal,
    /// `MANIFEST.a`, `MANIFEST.b` (or their temporary names)
    Manifest,
    /// Anything else.
    Other,
}

/// Classifies a path.
pub fn file_class(path: Option<&str>) -> FileClass {
    match path {
        Some(p) if p.starts_with("pages/") => FileClass::Pages,
        Some(p) if p.starts_with("wal/") => FileClass::Wal,
        Some(p) if p.starts_with("MANIFEST") => FileClass::Manifest,
        _ => FileClass::Other,
    }
}

/// How strictly the recovered state is checked.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum StateCheck {
    /// The recovered state is the state after a prefix of the operations
    /// that holds every acknowledged one. Each scenario checks this against
    /// its own model; [`History::check`] is the generic form, kept for the
    /// scenarios of transactions (Phase 2).
    Exact,
    /// Every operation must be wholly present or absent, but acknowledged
    /// ones may be missing: the fault is outside what Phase 1 detects
    /// (P1-D12: a lost write of the last durable WAL batch). A page written
    /// after that batch can hold a part of it, so a scenario with pages has
    /// to look for one that is ahead of the log (P2-A8).
    AnyPrefix,
    /// Not checked: the fault is out of scope in Phase 1 (a lost write in
    /// the page file, P1-A7).
    Skip,
}

/// Correct outcomes for a round, given the faults injected in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Expectation {
    /// The engine may refuse to open with a corruption error (`XX001`).
    pub may_refuse: bool,
    /// How the recovered state is checked if it opens.
    pub state: StateCheck,
}

/// The fault oracle: the P1-D12 table as a function.
///
/// | File | Fault | Behaviour |
/// | --- | --- | --- |
/// | pages | bit rot, or another file's write landed in it | detected or repaired: may refuse, state exact if it opens |
/// | pages | lost, dropped or misdirected write | out of scope: may refuse, state not checked |
/// | WAL | any | detected unless it hit the last durable batch: may refuse, any prefix |
/// | manifest | one copy hit | tolerated: must open, state exact |
/// | manifest | both copies hit | may refuse |
/// | any | disk full | writes refused, nothing else: state exact |
///
/// A misdirected write hits up to two places. The one it was meant for keeps
/// its old contents, as after a lost write. Where it landed was overwritten:
/// in the page file that is detected (the page was sealed for another slot,
/// or is not a page), in a manifest copy it is a copy hit, unless the write
/// was itself a manifest copy: then that file holds a valid copy, and only
/// the copy it was meant for is stale (P1-A18). A dropped write is noticed
/// when the manifest is read back, so it destroys no copy.
///
/// Faults before `since` (the count of faults at the last successful
/// opening) no longer hit the manifest, which that opening made good, and
/// cannot cost acknowledged records: what that opening found was the end of
/// the log, and later records overwrite what lay beyond it. Pages and
/// refusals of the log still count them: damage there can be read later.
///
/// Torn writes, fsync and I/O errors need no entry: they are tolerated with
/// the exact check (fsync errors stop the engine before an acknowledgement).
pub fn expect(faults: &[InjectedFault], since: usize) -> Expectation {
    let mut e = Expectation {
        may_refuse: false,
        state: StateCheck::Exact,
    };
    let mut manifest_copies = std::collections::BTreeSet::new();
    for (i, f) in faults.iter().enumerate() {
        let recent = i >= since;
        let source = file_class(f.path.as_deref());
        let target = f.landed_in.as_deref().map(|p| (p, file_class(Some(p))));
        match (source, f.kind) {
            // A stray write lands where it was meant to as well: only its
            // copy, judged below, can hurt (broad review A2).
            (_, FaultKind::DiskFull | FaultKind::StrayWrite)
            | (FileClass::Other, _)
            | (FileClass::Manifest, FaultKind::DroppedWrite) => {}
            (FileClass::Manifest, _) => {
                if recent {
                    manifest_copies.insert(copy_of(f.path.as_deref()));
                }
            }
            (FileClass::Pages, FaultKind::BitRot) => e.may_refuse = true,
            (FileClass::Pages, _) => {
                e.may_refuse = true;
                e.state = e.state.max(StateCheck::Skip);
            }
            (FileClass::Wal, _) => {
                e.may_refuse = true;
                if recent {
                    e.state = e.state.max(StateCheck::AnyPrefix);
                }
            }
        }
        match target {
            None | Some((_, FileClass::Other)) => {}
            Some((_, FileClass::Manifest)) if source == FileClass::Manifest => {}
            Some((to, FileClass::Manifest)) => {
                if recent {
                    manifest_copies.insert(copy_of(Some(to)));
                }
            }
            Some((_, FileClass::Pages)) => e.may_refuse = true,
            Some((_, FileClass::Wal)) => {
                e.may_refuse = true;
                if recent {
                    e.state = e.state.max(StateCheck::AnyPrefix);
                }
            }
        }
    }
    if manifest_copies.len() >= 2 {
        e.may_refuse = true;
    }
    e
}

/// The copy a manifest file holds: the creation's mark becomes copy a.
fn copy_of(path: Option<&str>) -> String {
    match path.map_or("", |p| p.trim_end_matches(".tmp")) {
        "MANIFEST.new" => "MANIFEST.a".to_owned(),
        copy => copy.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expect0(faults: &[InjectedFault]) -> Expectation {
        expect(faults, 0)
    }

    fn map(pairs: &[(Key, Value)]) -> BTreeMap<Key, Value> {
        pairs.iter().copied().collect()
    }

    fn history(ops: &[Op], acked: Option<usize>) -> History {
        let mut h = History::new();
        for op in ops {
            h.commit(*op);
        }
        if let Some(i) = acked {
            h.acknowledge(i);
        }
        h
    }

    const OPS: [Op; 4] = [
        Op::Put(1, 10),
        Op::Put(2, 20),
        Op::Delete(1),
        Op::Put(2, 21),
    ];

    #[test]
    fn every_prefix_from_the_acknowledged_one_is_accepted() {
        let states = [map(&[(1, 10), (2, 20)]), map(&[(2, 20)]), map(&[(2, 21)])];
        for s in &states {
            let mut h = history(&OPS, Some(1));
            assert_eq!(h.acknowledged(), 2);
            h.check(s).unwrap();
        }
        // With nothing acknowledged even the empty state is fine.
        history(&OPS, None).check(&map(&[])).unwrap();
    }

    #[test]
    fn a_lost_acknowledged_write_is_reported() {
        let mut h = history(&OPS, Some(1));
        let m = h.check(&map(&[(1, 10)])).unwrap_err();
        assert_eq!((m.acknowledged, m.recorded, m.first_key), (2, 4, 2));
        assert_eq!((m.observed, m.expected), (None, Some(20)));
    }

    #[test]
    fn a_partial_or_foreign_state_is_reported() {
        // Key 2's later value without key 1's deletion is no prefix.
        let mut h = history(&OPS, Some(0));
        assert!(h.check(&map(&[(1, 10), (2, 21)])).is_err());
        // A value never written.
        let mut h = history(&OPS, None);
        let m = h.check(&map(&[(7, 1)])).unwrap_err();
        assert_eq!((m.first_key, m.observed, m.expected), (7, Some(1), None));
    }

    #[test]
    fn any_prefix_ignores_acknowledgements_but_not_atomicity() {
        let mut h = history(&OPS, Some(3));
        h.check_any_prefix(&map(&[])).unwrap();
        let mut h = history(&OPS, Some(3));
        assert!(h.check_any_prefix(&map(&[(1, 10), (2, 21)])).is_err());
        // A failed relaxed check keeps the acknowledgements.
        assert_eq!(h.acknowledged(), 4);
    }

    #[test]
    fn check_rebases_on_the_recovered_state() {
        let mut h = history(&OPS, Some(0));
        h.check(&map(&[(2, 20)])).unwrap();
        assert_eq!(h.acknowledged(), 0);
        // The next round starts from {2: 20}.
        h.commit(Op::Put(3, 30));
        h.acknowledge(0);
        h.check(&map(&[(2, 20), (3, 30)])).unwrap();
        assert!(h.check(&map(&[(3, 30)])).is_err());
    }

    #[test]
    #[should_panic(expected = "unknown operation")]
    fn acknowledging_an_unknown_operation_panics() {
        History::new().acknowledge(0);
    }

    fn fault(kind: FaultKind, path: &str) -> InjectedFault {
        InjectedFault {
            kind,
            path: Some(path.to_owned()),
            sector: 0,
            sectors: 1,
            landed: None,
            landed_in: None,
        }
    }

    #[test]
    fn oracle_follows_the_table() {
        use FaultKind::{BitRot, DiskFull, LostWrite, MisdirectedWrite};
        let exact = Expectation {
            may_refuse: false,
            state: StateCheck::Exact,
        };
        assert_eq!(expect0(&[]), exact);
        assert_eq!(expect0(&[fault(DiskFull, "wal/1.wal")]), exact);
        assert_eq!(expect0(&[fault(BitRot, "other")]), exact);
        let detected = Expectation {
            may_refuse: true,
            state: StateCheck::Exact,
        };
        assert_eq!(expect0(&[fault(BitRot, "pages/main.db")]), detected);
        let refused = |state| Expectation {
            may_refuse: true,
            state,
        };
        assert_eq!(
            expect0(&[fault(MisdirectedWrite, "pages/main.db")]),
            refused(StateCheck::Skip)
        );
        for kind in [BitRot, LostWrite, MisdirectedWrite] {
            assert_eq!(
                expect0(&[fault(kind, "wal/0000000000000001.wal")]),
                refused(StateCheck::AnyPrefix)
            );
        }
        // The weakest check wins when faults combine.
        assert_eq!(
            expect0(&[
                fault(LostWrite, "pages/main.db"),
                fault(LostWrite, "wal/1.wal")
            ])
            .state,
            StateCheck::Skip
        );
        // One manifest copy is tolerated, both are not.
        assert_eq!(expect0(&[fault(BitRot, "MANIFEST.a")]), exact);
        assert_eq!(
            expect0(&[fault(BitRot, "MANIFEST.a"), fault(LostWrite, "MANIFEST.a")]),
            exact
        );
        assert!(expect0(&[fault(BitRot, "MANIFEST.a"), fault(BitRot, "MANIFEST.b")]).may_refuse);
        // The creation mark becomes copy a; a write that went into the other
        // copy hits both.
        assert_eq!(
            expect0(&[
                fault(LostWrite, "MANIFEST.new"),
                fault(BitRot, "MANIFEST.a")
            ]),
            exact
        );
        // A copy that went into the other file is still a copy there.
        let mut stray = fault(MisdirectedWrite, "MANIFEST.a");
        stray.landed_in = Some("MANIFEST.b".into());
        assert_eq!(expect0(&[stray.clone()]), exact);
        // Anything else that lands in a copy destroys it.
        let mut page = fault(MisdirectedWrite, "pages/main.db");
        page.landed_in = Some("MANIFEST.b".into());
        let both = expect0(&[page.clone(), fault(BitRot, "MANIFEST.a")]);
        assert_eq!(both, refused(StateCheck::Skip));
        // What lands in the page file is detected, not out of scope.
        stray.landed_in = Some("pages/main.db".into());
        assert_eq!(expect0(&[stray]), refused(StateCheck::Exact));
        assert_eq!(
            expect0(&[InjectedFault {
                kind: BitRot,
                path: None,
                sector: 3,
                sectors: 1,
                landed: None,
                landed_in: None,
            }]),
            exact
        );
    }

    /// Dropped writes are read back; what an opening made good, or found
    /// as the end of the log, no longer counts (review 1B).
    #[test]
    fn dropped_writes_and_faults_before_an_opening() {
        use FaultKind::{BitRot, DroppedWrite, LostWrite, MisdirectedWrite};
        let exact = Expectation {
            may_refuse: false,
            state: StateCheck::Exact,
        };
        let dropped = [
            fault(DroppedWrite, "MANIFEST.a"),
            fault(DroppedWrite, "MANIFEST.b"),
        ];
        assert_eq!(expect(&dropped, 0), exact);
        let rounds = [
            fault(BitRot, "MANIFEST.a"),
            fault(LostWrite, "wal/0000000000000001.wal"),
            fault(BitRot, "MANIFEST.b"),
        ];
        assert!(expect(&rounds, 0).may_refuse);
        assert_eq!(expect(&rounds, 0).state, StateCheck::AnyPrefix);
        // After an opening between the first two and the last: the log may
        // still refuse, but nothing acknowledged may be missing.
        let later = expect(&rounds, 2);
        assert_eq!((later.may_refuse, later.state), (true, StateCheck::Exact));
        // Pages keep what hit them.
        let pages = [fault(MisdirectedWrite, "pages/main.db")];
        assert_eq!(expect(&pages, 1).state, StateCheck::Skip);
        let mut stray = fault(MisdirectedWrite, "pages/main.db");
        stray.landed_in = Some("wal/0000000000000002.wal".into());
        assert_eq!(expect(&[stray.clone()], 0).state, StateCheck::Skip);
        stray.path = Some("MANIFEST.b".into());
        assert_eq!(expect(&[stray.clone()], 0).state, StateCheck::AnyPrefix);
        assert_eq!(
            expect(&[stray], 1),
            Expectation {
                may_refuse: true,
                ..exact
            }
        );
    }

    #[test]
    fn file_classes() {
        assert_eq!(file_class(Some("pages/main.db")), FileClass::Pages);
        assert_eq!(file_class(Some("wal/1.wal")), FileClass::Wal);
        assert_eq!(file_class(Some("MANIFEST.b")), FileClass::Manifest);
        assert_eq!(file_class(Some("tmp/x")), FileClass::Other);
        assert_eq!(file_class(None), FileClass::Other);
    }

    #[test]
    fn a_key_written_back_to_its_old_value() {
        let mut h = History::new();
        let a = h.commit(Op::Put(1, 10));
        let b = h.commit(Op::Put(2, 20));
        h.acknowledge(a);
        h.acknowledge(b);
        h.check(&map(&[(1, 10), (2, 20)])).unwrap();

        // Round 2: overwrite key 1, delete key 2 (both acknowledged), then
        // unacknowledged op writes key 1 back to its original value 10.
        let c0 = h.commit(Op::Put(1, 99));
        let c1 = h.commit(Op::Delete(2));
        let _c2 = h.commit(Op::Put(1, 10));
        let _c3 = h.commit(Op::Put(3, 30));
        h.acknowledge(c0);
        h.acknowledge(c1);

        // Stale base state (before Delete(2)) must be rejected.
        let err = h.check(&map(&[(1, 10), (2, 20)])).unwrap_err();
        assert_eq!(
            (err.first_key, err.observed, err.expected),
            (1, Some(10), Some(99))
        );
        // Prefix 0..=2 restores key 1 to 10 after Delete(2) and must be found.
        h.check(&map(&[(1, 10)])).unwrap();
        // Rebasing on {1: 10} must carry into Round 3.
        let d0 = h.commit(Op::Put(4, 40));
        h.acknowledge(d0);
        h.check(&map(&[(1, 10), (4, 40)])).unwrap();
    }

    #[test]
    fn where_a_write_landed_and_dropped_copies() {
        let mut manifest_misdirect = fault(FaultKind::MisdirectedWrite, "MANIFEST.a");
        manifest_misdirect.landed = Some(0);
        manifest_misdirect.landed_in = Some("MANIFEST.b".to_owned());
        let cross_manifest = expect0(&[manifest_misdirect]);

        let mut stray_into_pages = fault(FaultKind::MisdirectedWrite, "MANIFEST.a");
        stray_into_pages.landed = Some(4);
        stray_into_pages.landed_in = Some("pages/main.db".to_owned());
        let foreign_into_pages = expect0(&[stray_into_pages]);

        let dropped_both_manifests = expect0(&[
            fault(FaultKind::DroppedWrite, "MANIFEST.a"),
            fault(FaultKind::DroppedWrite, "MANIFEST.b"),
        ]);

        assert!(
            !cross_manifest.may_refuse
                && foreign_into_pages.state == StateCheck::Exact
                && !dropped_both_manifests.may_refuse,
            "expect accepted forbidden outcomes: cross_manifest={cross_manifest:?}, \
             foreign_into_pages={foreign_into_pages:?}, \
             dropped_both_manifests={dropped_both_manifests:?}"
        );
    }
}
