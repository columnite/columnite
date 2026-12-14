// SPDX-License-Identifier: AGPL-3.0-only

use super::*;

/// The first anomaly of the model with `bug` within `seeds` seeds of
/// `level`, if any.
fn first(bug: Bug, level: Level, seeds: u64) -> Option<(u64, Vec<Anomaly>)> {
    (0..seeds).find_map(|seed| {
        let p = Params {
            level,
            bug,
            ..Params::new(seed)
        };
        let found = anomaly::check(&history(&p));
        (!found.is_empty()).then_some((seed, found))
    })
}

#[test]
fn the_correct_model_has_no_anomaly() {
    for seed in 0..2000 {
        if let Err(f) = run(&Params::new(seed)) {
            panic!("seed {seed}: {}", f.message);
        }
    }
}

#[test]
fn the_model_reaches_every_case() {
    let (mut waits, mut aborts, mut crashes, mut unknown, mut returned) = (0, 0, 0, 0, 0);
    for seed in 0..200 {
        let h = history(&Params::new(seed));
        crashes += h.recoveries.len() - 1;
        for t in &h.txns {
            match t.outcome {
                Outcome::Aborted => aborts += 1,
                Outcome::Unknown => unknown += 1,
                Outcome::Committed { .. } => {}
            }
            for op in &t.ops {
                if let Op::Read {
                    returned: Some(_),
                    seen,
                    ..
                } = op
                    && !seen.is_empty()
                {
                    returned += 1;
                }
            }
        }
        let p = Params::new(seed);
        let mut m = Model::new(p);
        for _ in 0..m.p.steps {
            let c = usize::try_from(m.rng.below(3)).unwrap_or(0);
            m.step(c);
            waits += m
                .clients
                .iter()
                .filter(|c| matches!(c.state, State::Waiting(_)))
                .count();
        }
    }
    assert!(waits > 0 && aborts > 0 && crashes > 0 && unknown > 0 && returned > 0);
}

/// Every bug is reported within this many seeds.
const BOUND: u64 = 500;

#[test]
fn every_bug_is_caught() {
    let cases = [
        (Bug::DirtyRead, Level::RepeatableRead),
        (Bug::DirtyRead, Level::ReadCommitted),
        (Bug::LostUpdate, Level::RepeatableRead),
        (Bug::StaleSnapshot, Level::RepeatableRead),
        (Bug::WrongReevaluation, Level::ReadCommitted),
        (Bug::EarlyReturn, Level::RepeatableRead),
        (Bug::EarlyReturn, Level::ReadCommitted),
        (Bug::PartialRollback, Level::ReadCommitted),
        (Bug::UndoLostByCrash, Level::RepeatableRead),
    ];
    for (bug, level) in cases {
        let found = first(bug, level, BOUND);
        assert!(
            found.is_some(),
            "{bug:?} at {level:?} not caught in {BOUND} seeds"
        );
    }
}

#[test]
fn a_failure_names_the_scenario() {
    let (seed, _) = first(Bug::LostUpdate, Level::RepeatableRead, BOUND).unwrap();
    let p = Params {
        level: Level::RepeatableRead,
        bug: Bug::LostUpdate,
        ..Params::new(seed)
    };
    let failure = run(&p).unwrap_err();
    assert_eq!(failure.scenario, "isolation");
    assert!(
        failure.message.contains("RepeatableRead"),
        "{}",
        failure.message
    );
}
