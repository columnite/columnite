// SPDX-License-Identifier: AGPL-3.0-only

//! Hand-written histories, each with its verdict: the checker's proof that
//! it reports what is forbidden and nothing that is allowed.

use super::*;

const RC: Level = Level::ReadCommitted;
const RR: Level = Level::RepeatableRead;

fn append(key: u64, elem: u64) -> Op {
    Op::Append { key, elem }
}

/// A read whose snapshot point and return are at `at`.
fn read(key: u64, seen: &[u64], at: u64) -> Op {
    Op::Read {
        key,
        seen: seen.to_vec(),
        snapshot: at,
        returned: Some(at),
    }
}

fn committed(level: Level, acked: u64, ops: Vec<Op>) -> Txn {
    Txn {
        level,
        ops,
        outcome: Outcome::Committed { acked },
    }
}

fn txn(level: Level, outcome: Outcome, ops: Vec<Op>) -> Txn {
    Txn {
        level,
        ops,
        outcome,
    }
}

fn history(txns: Vec<Txn>) -> History {
    History {
        txns,
        recoveries: Vec::new(),
    }
}

fn recovery(at: u64, lists: &[(u64, &[u64])]) -> Recovery {
    Recovery {
        at,
        lists: lists.iter().map(|(k, l)| (*k, l.to_vec())).collect(),
    }
}

#[test]
fn a_serial_history_is_allowed() {
    let h = history(vec![
        committed(RR, 1, vec![append(1, 10)]),
        committed(RR, 3, vec![read(1, &[10], 2), append(1, 11)]),
        committed(RC, 5, vec![read(1, &[10, 11], 4)]),
    ]);
    assert_eq!(check(&h), []);
}

#[test]
fn dirty_write_is_g0() {
    // Each overwrites the other on one key: a cycle of write-write edges.
    let h = history(vec![
        committed(RC, 9, vec![append(1, 10), append(2, 21)]),
        committed(RC, 9, vec![append(1, 11), append(2, 20)]),
        committed(RC, 10, vec![read(1, &[10, 11], 10), read(2, &[20, 21], 10)]),
    ]);
    let found = check(&h);
    assert!(
        matches!(found[..], [Anomaly::DirtyWrite { .. }]),
        "{found:?}"
    );
}

#[test]
fn reading_an_aborted_write_is_g1a() {
    let h = history(vec![
        txn(RR, Outcome::Aborted, vec![append(1, 10)]),
        committed(RR, 2, vec![read(1, &[10], 1)]),
    ]);
    assert_eq!(
        check(&h),
        [Anomaly::AbortedRead {
            reader: 1,
            writer: 0,
            elem: 10
        }]
    );
}

#[test]
fn reading_an_intermediate_state_is_g1b() {
    let h = history(vec![
        committed(RR, 5, vec![append(1, 10), append(1, 11)]),
        committed(RR, 6, vec![read(1, &[10], 1)]),
    ]);
    let found = check(&h);
    assert!(found.contains(&Anomaly::IntermediateRead {
        reader: 1,
        writer: 0,
        key: 1
    }));
}

#[test]
fn reading_each_other_is_g1c() {
    let h = history(vec![
        committed(RC, 5, vec![append(1, 10), read(2, &[20], 3)]),
        committed(RC, 5, vec![append(2, 20), read(1, &[10], 3)]),
    ]);
    let found = check(&h);
    assert!(
        matches!(found[..], [Anomaly::CircularInformationFlow { .. }]),
        "{found:?}"
    );
}

/// Both read the empty list and append: one update is lost.
fn lost_update(level: Level) -> History {
    history(vec![
        committed(level, 5, vec![read(1, &[], 1), append(1, 10)]),
        committed(level, 5, vec![read(1, &[], 1), append(1, 11)]),
        committed(level, 7, vec![read(1, &[10, 11], 6)]),
    ])
}

#[test]
fn a_lost_update_is_g_single_at_repeatable_read_only() {
    let found = check(&lost_update(RR));
    assert!(matches!(found[..], [Anomaly::ReadSkew { .. }]), "{found:?}");
    assert_eq!(check(&lost_update(RC)), []);
}

/// One reads key 1 before and key 2 after the other's commit. The order of
/// versions comes only from reads, so histories end with a final read.
fn read_skew(level: Level) -> History {
    history(vec![
        committed(level, 2, vec![append(1, 10), append(2, 20)]),
        txn(
            level,
            Outcome::Committed { acked: 4 },
            vec![
                read(1, &[], 1),
                Op::Read {
                    key: 2,
                    seen: vec![20],
                    snapshot: if level == RR { 1 } else { 3 },
                    returned: Some(3),
                },
            ],
        ),
        // The final read that every history ends with: it gives the order.
        committed(level, 6, vec![read(1, &[10], 5), read(2, &[20], 5)]),
    ])
}

#[test]
fn read_skew_is_forbidden_at_repeatable_read_and_allowed_at_read_committed() {
    let found = check(&read_skew(RR));
    assert!(matches!(found[..], [Anomaly::ReadSkew { .. }]), "{found:?}");
    assert_eq!(check(&read_skew(RC)), []);
}

#[test]
fn write_skew_is_allowed_at_both_levels() {
    for level in [RR, RC] {
        let h = history(vec![
            committed(
                level,
                5,
                vec![read(1, &[], 1), read(2, &[], 1), append(1, 10)],
            ),
            committed(
                level,
                5,
                vec![read(1, &[], 1), read(2, &[], 1), append(2, 20)],
            ),
            committed(level, 7, vec![read(1, &[10], 6), read(2, &[20], 6)]),
        ]);
        assert_eq!(check(&h), []);
    }
}

#[test]
fn a_mixed_cycle_counts_only_a_repeatable_read_reader() {
    // The lost update with one reader at each level: the edge of the
    // READ COMMITTED reader does not count; the other one closes a cycle.
    let mut h = lost_update(RC);
    h.txns[1].level = RR;
    let found = check(&h);
    assert!(
        matches!(found[..], [Anomaly::ReadSkew { ref cycle }] if cycle[0] == 1),
        "{found:?}"
    );
    let mut h = lost_update(RC);
    h.txns[0].level = RR;
    assert_eq!(check(&h), []);
}

#[test]
fn a_snapshot_behind_an_acknowledged_commit_is_stale() {
    let h = history(vec![
        committed(RR, 1, vec![append(1, 10)]),
        committed(RR, 6, vec![read(1, &[], 5)]),
    ]);
    assert_eq!(
        check(&h),
        [Anomaly::StaleRead {
            txn: 1,
            key: 1,
            elem: 10
        }]
    );
}

#[test]
fn a_transaction_sees_its_own_appends() {
    let h = history(vec![committed(RR, 3, vec![append(1, 10), read(1, &[], 2)])]);
    assert_eq!(
        check(&h),
        [Anomaly::OwnWriteMissing {
            txn: 0,
            key: 1,
            elem: 10
        }]
    );
}

#[test]
fn lists_that_disagree_are_not_one_order() {
    let h = history(vec![
        committed(RR, 1, vec![append(1, 10)]),
        committed(RR, 2, vec![append(1, 11)]),
        committed(RR, 4, vec![read(1, &[10, 11], 3)]),
        committed(RR, 4, vec![read(1, &[11], 3)]),
    ]);
    assert_eq!(check(&h), [Anomaly::IncompatibleOrder { key: 1 }]);
}

#[test]
fn elements_are_unique_and_known() {
    let twice = history(vec![committed(RR, 1, vec![append(1, 10), append(2, 10)])]);
    assert_eq!(check(&twice), [Anomaly::DuplicateElement { elem: 10 }]);
    let unknown = history(vec![committed(RR, 1, vec![read(1, &[99], 1)])]);
    assert_eq!(
        check(&unknown),
        [Anomaly::UnknownElement { key: 1, elem: 99 }]
    );
    let wrong_key = history(vec![
        committed(RR, 1, vec![append(1, 10)]),
        committed(RR, 3, vec![read(2, &[10], 2)]),
    ]);
    assert_eq!(
        check(&wrong_key),
        [Anomaly::UnknownElement { key: 2, elem: 10 }]
    );
}

#[test]
fn an_acknowledged_append_survives_recovery() {
    let mut h = history(vec![committed(RR, 1, vec![append(1, 10)])]);
    h.recoveries.push(recovery(2, &[]));
    assert_eq!(check(&h), [Anomaly::LostAppend { key: 1, elem: 10 }]);
    // Acknowledged after the crash: it may be gone.
    h.txns[0].outcome = Outcome::Committed { acked: 3 };
    assert_eq!(check(&h), []);
}

#[test]
fn a_returned_value_survives_whatever_its_writer_heard() {
    let mut h = history(vec![
        txn(RR, Outcome::Unknown, vec![append(1, 10)]),
        txn(RC, Outcome::Unknown, vec![read(1, &[10], 2)]),
    ]);
    h.recoveries.push(recovery(3, &[]));
    assert_eq!(check(&h), [Anomaly::LostDurable { key: 1, elem: 10 }]);
    // Not returned: it proves nothing.
    if let Op::Read { returned, .. } = &mut h.txns[1].ops[0] {
        *returned = None;
    }
    assert_eq!(check(&h), []);
}

#[test]
fn an_unknown_transaction_survives_whole_or_not_at_all() {
    let mut h = history(vec![txn(
        RR,
        Outcome::Unknown,
        vec![append(1, 10), append(2, 20)],
    )]);
    h.recoveries.push(recovery(2, &[(1, &[10])]));
    assert_eq!(check(&h), [Anomaly::PartialTxn { txn: 0 }]);
    h.recoveries[0] = recovery(2, &[(1, &[10]), (2, &[20])]);
    assert_eq!(check(&h), []);
    h.recoveries[0] = recovery(2, &[]);
    assert_eq!(check(&h), []);
}

#[test]
fn an_aborted_append_never_survives() {
    let mut h = history(vec![txn(RR, Outcome::Aborted, vec![append(1, 10)])]);
    h.recoveries.push(recovery(2, &[(1, &[10])]));
    assert_eq!(
        check(&h),
        [Anomaly::AbortedSurvived {
            txn: 0,
            key: 1,
            elem: 10
        }]
    );
}

#[test]
fn a_later_recovery_shows_no_less() {
    let mut h = history(vec![txn(RR, Outcome::Unknown, vec![append(1, 10)])]);
    h.recoveries.push(recovery(2, &[(1, &[10])]));
    h.recoveries.push(recovery(3, &[]));
    assert_eq!(check(&h), [Anomaly::Regressed { key: 1, elem: 10 }]);
}

#[test]
fn survivors_keep_what_they_read() {
    let mut h = history(vec![
        txn(RR, Outcome::Unknown, vec![append(1, 10)]),
        txn(
            RR,
            Outcome::Unknown,
            vec![
                Op::Read {
                    key: 1,
                    seen: vec![10],
                    snapshot: 1,
                    returned: None,
                },
                append(2, 20),
            ],
        ),
    ]);
    h.recoveries.push(recovery(3, &[(2, &[20])]));
    assert_eq!(
        check(&h),
        [Anomaly::UnclosedSurvivors {
            reader: 1,
            writer: 0
        }]
    );
}

#[test]
fn an_unknown_transaction_nobody_saw_is_outside_the_graph() {
    // Its reads would close a read skew if it counted; it may have aborted.
    let mut h = read_skew(RR);
    h.txns[1].outcome = Outcome::Unknown;
    assert_eq!(check(&h), []);
    // Once something shows its write, it committed, and the cycle counts.
    h.txns[1].ops.push(append(3, 30));
    h.txns[2].ops.push(read(3, &[30], 5));
    let found = check(&h);
    assert!(matches!(found[..], [Anomaly::ReadSkew { .. }]), "{found:?}");
}

#[test]
fn anomalies_are_displayed() {
    let text = Anomaly::LostAppend { key: 1, elem: 2 }.to_string();
    assert!(text.contains("LostAppend"), "{text}");
}

#[test]
fn a_reader_that_did_not_commit_may_lose_its_own_appends() {
    // It read its own append, the client got the result, then a crash took
    // the transaction away; a later append took the place.
    let mut h = history(vec![
        committed(RR, 1, vec![append(1, 10)]),
        txn(
            RR,
            Outcome::Unknown,
            vec![append(1, 11), read(1, &[10, 11], 3)],
        ),
        committed(RR, 6, vec![append(1, 12)]),
    ]);
    h.recoveries.push(recovery(4, &[(1, &[10])]));
    h.recoveries.push(recovery(7, &[(1, &[10, 12])]));
    assert_eq!(check(&h), []);
    // Another transaction's value in the same result must survive.
    h.recoveries[0] = recovery(4, &[]);
    let found = check(&h);
    assert!(
        found.contains(&Anomaly::LostDurable { key: 1, elem: 10 }),
        "{found:?}"
    );
}
