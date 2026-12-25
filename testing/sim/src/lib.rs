// SPDX-License-Identifier: AGPL-3.0-only

//! Deterministic simulation runner.
//!
//! * [`anomaly`] — the isolation anomaly checker of Phase 2 (P2-D14).
//! * [`isolation`] — a model of Phase 2's transactions with deliberate bugs,
//!   the proof of [`anomaly`].
//! * [`durability`] — the "write, fsync, crash, read" scenario and checker.
//! * [`wal`] — the write-ahead log under crashes, kills and disk errors.
//! * [`manifest`] — the two files of the manifest, also with one silent fault.
//! * [`pages`] — pages, log and manifest: concurrent changes, checkpoints, recovery.
//! * [`tree`] — a B+tree: concurrent operations, splits, crashes, recovery.
//! * [`table`] — a table with indexes: concurrent operations, crashes, recovery.
//! * [`catalog`] — names of tables and indexes: transactional DDL, crashes.
//! * [`lists`] — real tables, judged by [`anomaly`]: transactions, crashes.
//! * [`determinism`] — the same seed must yield the same trace.
//! * [`oracle`] — the storage checker's reference model and fault oracle
//!   (Phase 1, P1-D12).
//! * [`shrink`] — minimizes a failing case (amendment A4).
//! * [`run_seeds`] — runs a scenario over a seed range on several threads
//!   (one independent simulator per seed, rule M7), catching panics so a
//!   failing seed is reported instead of aborting the run.
//! * [`Failure::regression_line`] — the format of `regressions.txt` (rule T2).

#![forbid(unsafe_code)]

pub mod anomaly;
pub mod catalog;
mod chains;
pub mod cli;
pub mod determinism;
pub mod durability;
pub mod isolation;
pub mod lists;
pub mod manifest;
pub mod oracle;
pub mod pages;
pub mod shrink;
pub mod table;
pub mod tree;
pub mod wal;

use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use columnite_storage::store::Checkpoints;
use columnite_sys::rng::{RNG_VERSION, Rng};

/// A failing seed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    /// Scenario name.
    pub scenario: &'static str,
    /// Seed that fails.
    pub seed: u64,
    /// Rounds that fail when replayed, after shrinking; 0 for all. The rest
    /// of the workload and the faults follow from the seed and the commit.
    pub rounds: u32,
    /// What went wrong.
    pub message: String,
}

impl Failure {
    /// The line recorded in `testing/sim/regressions.txt`, without the
    /// commit, which the command line adds.
    pub fn regression_line(&self) -> String {
        format!(
            "{} seed={} rounds={} rng={RNG_VERSION}",
            self.scenario, self.seed, self.rounds
        )
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: {}\n  reproduce: cargo run -p columnite-sim --profile sim -- {} --from {} --seeds 1",
            self.regression_line(),
            self.message,
            self.scenario,
            self.seed
        )?;
        if self.rounds > 0 {
            write!(f, " --rounds {}", self.rounds)?;
        }
        Ok(())
    }
}

/// A parsed regression entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Regression {
    /// Scenario name.
    pub scenario: String,
    /// Seed.
    pub seed: u64,
    /// Rounds to replay; 0 for all.
    pub rounds: u32,
    /// Generator version the seed was recorded with.
    pub rng: u32,
    /// Commit the seed failed on, if recorded.
    pub commit: Option<String>,
}

/// Parses the regression list, skipping blank lines and `#` comments.
/// Entries recorded before review 1B have `ops=` (the size of a task's
/// workload, which follows from the seed) and no commit; they replay all
/// rounds.
///
/// # Errors
/// The 1-based line number and text of a malformed line.
pub fn parse_regressions(text: &str) -> Result<Vec<Regression>, String> {
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let bad = || format!("line {}: malformed regression entry `{line}`", i + 1);
        let mut parts = line.split_whitespace();
        let scenario = parts.next().ok_or_else(bad)?.to_owned();
        let mut field = |key: &str| -> Result<u64, String> {
            parts
                .next()
                .and_then(|p| p.strip_prefix(key))
                .and_then(|v| v.parse().ok())
                .ok_or_else(bad)
        };
        let seed = field("seed=")?;
        let next = parts.next().ok_or_else(bad)?;
        let rounds = match (next.strip_prefix("rounds="), next.strip_prefix("ops=")) {
            (Some(n), _) => n.parse().map_err(|_| bad())?,
            (None, Some(n)) if n.parse::<u32>().is_ok() => 0,
            _ => return Err(bad()),
        };
        let mut field = |key: &str| -> Result<u64, String> {
            parts
                .next()
                .and_then(|p| p.strip_prefix(key))
                .and_then(|v| v.parse().ok())
                .ok_or_else(bad)
        };
        let rng = u32::try_from(field("rng=")?).map_err(|_| bad())?;
        let commit = match parts.next() {
            Some(p) => Some(p.strip_prefix("commit=").ok_or_else(bad)?.to_owned()),
            None => None,
        };
        if parts.next().is_some() {
            return Err(bad());
        }
        out.push(Regression {
            scenario,
            seed,
            rounds,
            rng,
            commit,
        });
    }
    Ok(out)
}

/// Runs `scenario` for every seed in `from..from+count` on `threads` threads.
///
/// # Returns
/// All failures, sorted by seed. A panic inside the scenario is reported as
/// a failure with the panic message.
///
/// # Complexity
/// O(count) scenario runs; seeds are handed out through one atomic counter.
pub fn run_seeds<F>(
    name: &'static str,
    from: u64,
    count: u64,
    threads: usize,
    scenario: F,
) -> Vec<Failure>
where
    F: Fn(u64) -> Result<(), Failure> + Sync,
{
    let next = AtomicU64::new(0);
    let failures = Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..threads.max(1) {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= count {
                        break;
                    }
                    let seed = from.wrapping_add(i);
                    let result =
                        catch_unwind(AssertUnwindSafe(|| scenario(seed))).unwrap_or_else(|panic| {
                            Err(Failure {
                                scenario: name,
                                seed,
                                rounds: 0,
                                message: format!("panicked: {}", panic_message(&*panic)),
                            })
                        });
                    if let Err(f) = result {
                        failures
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push(f);
                    }
                }
            });
        }
    });
    let mut v = failures
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    v.sort_by_key(|f| f.seed);
    v
}

/// Runs one named scenario for one seed.
///
/// # Errors
/// The scenario's failure, or an "unknown scenario" failure.
pub fn run_named(scenario: &str, seed: u64) -> Result<(), Failure> {
    run_rounds(scenario, seed, 0)
}

/// Rounds of a scenario's workload for a seed, if it has rounds that a
/// failure can be shrunk to.
pub fn rounds_of(scenario: &str, seed: u64) -> Option<u32> {
    Some(match scenario {
        "catalog" => catalog::Params::new(seed).rounds,
        "lists" => lists::Params::new(seed).rounds,
        "wal" => wal::Params::new(seed).rounds,
        "manifest" => manifest::Params::new(seed).rounds,
        "pages" => pages::Params::new(seed).rounds,
        "storage" => table::Params::silent(seed).rounds,
        "table" => table::Params::new(seed).rounds,
        "tree" => tree::Params::new(seed).rounds,
        _ => return None,
    })
}

/// Runs one named scenario for one seed with its first `rounds` rounds
/// only; 0 runs all. Later rounds do not change earlier ones, so a failure
/// in round *k* fails with any `rounds` from *k* on.
///
/// # Errors
/// As [`run_named`].
pub fn run_rounds(scenario: &str, seed: u64, rounds: u32) -> Result<(), Failure> {
    let cut = |own: u32| if rounds == 0 { own } else { rounds.min(own) };
    let result = match scenario {
        "crash-durability" => durability::run(&durability::Params::new(seed)),
        "determinism" => determinism::in_process(seed),
        "isolation" => isolation::run(&isolation::Params::new(seed)),
        "wal" => {
            let mut p = wal::Params::new(seed);
            p.rounds = cut(p.rounds);
            wal::run(&p)
        }
        "manifest" => {
            let mut p = manifest::Params::new(seed);
            p.rounds = cut(p.rounds);
            manifest::run(&p)
        }
        "pages" => {
            let mut p = pages::Params::new(seed);
            p.rounds = cut(p.rounds);
            pages::run(&p)
        }
        "catalog" => {
            let mut p = catalog::Params::new(seed);
            p.rounds = cut(p.rounds);
            catalog::run(&p)
        }
        "lists" => {
            let mut p = lists::Params::new(seed);
            p.rounds = cut(p.rounds);
            lists::run(&p)
        }
        "storage" | "table" => {
            let mut p = if scenario == "storage" {
                table::Params::silent(seed)
            } else {
                table::Params::new(seed)
            };
            p.rounds = cut(p.rounds);
            table::run(&p)
        }
        "tree" => {
            let mut p = tree::Params::new(seed);
            p.rounds = cut(p.rounds);
            tree::run(&p)
        }
        _ => Err(Failure {
            scenario: "unknown",
            seed,
            rounds: 0,
            message: format!("unknown scenario `{scenario}`"),
        }),
    };
    result.map_err(|f| Failure { rounds, ..f })
}

/// Shrinks a failure to the fewest rounds that still fail (amendment A4).
/// A panic counts as a failure. Scenarios without rounds are returned as
/// they are.
///
/// # Complexity
/// O(log rounds) runs of the scenario, twice.
pub fn shrink_failure(failure: &Failure) -> Failure {
    let Some(rounds) = rounds_of(failure.scenario, failure.seed) else {
        return failure.clone();
    };
    let attempt = |rounds: u32| {
        catch_unwind(AssertUnwindSafe(|| {
            run_rounds(failure.scenario, failure.seed, rounds)
        }))
        .unwrap_or_else(|panic| {
            Err(Failure {
                rounds,
                message: format!("panicked: {}", panic_message(&*panic)),
                ..failure.clone()
            })
        })
    };
    let case = shrink::Case {
        seed: failure.seed,
        ops: rounds,
        disabled: 0,
    };
    let best = shrink::shrink(case, 0, |c| attempt(c.ops).is_err());
    attempt(best.ops).err().unwrap_or_else(|| failure.clone())
}

/// The text of a caught panic.
pub(crate) fn panic_message(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| panic.downcast_ref::<&str>().map(|s| (*s).to_owned()))
        .unwrap_or_else(|| "non-string panic".to_owned())
}

/// When a scenario's database takes checkpoints by itself (P1-A26): small
/// values in most seeds, so that they run between and during the
/// scenario's own; the defaults or none in the others.
pub(crate) fn checkpoints(rng: &impl Rng) -> Checkpoints {
    use std::time::Duration;
    match rng.below(4) {
        0 => Checkpoints::DEFAULT,
        1 => Checkpoints::OFF,
        _ => Checkpoints {
            wal_bytes: (16 << 10) << rng.below(5),
            interval: Duration::from_micros(2_000 + rng.below(20_000)),
            idle: Duration::from_micros(200 + rng.below(5_000)),
            enabled: true,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regression_list_parses_and_replays() {
        let text = include_str!("../regressions.txt");
        for r in parse_regressions(text).unwrap() {
            assert_eq!(
                r.rng, RNG_VERSION,
                "seed recorded with another generator version: {r:?}"
            );
            if let Err(f) = run_rounds(&r.scenario, r.seed, r.rounds) {
                panic!("regression still failing: {f}");
            }
        }
    }

    /// Shrinking needs a failure that runs again; one that passes, and a
    /// scenario without rounds, come back as they were.
    #[test]
    fn failures_shrink_to_their_rounds() {
        let passing = Failure {
            scenario: "pages",
            seed: 3,
            rounds: 0,
            message: "x".into(),
        };
        assert_eq!(shrink_failure(&passing), passing);
        let other = Failure {
            scenario: "determinism",
            ..passing.clone()
        };
        assert_eq!(shrink_failure(&other), other);
        assert!(rounds_of("pages", 3).is_some_and(|r| r > 1));
        assert!(run_rounds("pages", 3, 1).is_ok());
        assert_eq!(run_rounds("nope", 3, 2).unwrap_err().rounds, 2);
    }

    #[test]
    fn regression_format_roundtrips() {
        let f = Failure {
            scenario: "crash-durability",
            seed: 9,
            rounds: 3,
            message: "x".into(),
        };
        let text = format!(
            "# c\n\n{} commit=abc123\nwal seed=5 ops=12 rng=1\n",
            f.regression_line()
        );
        assert_eq!(
            parse_regressions(&text).unwrap(),
            vec![
                Regression {
                    scenario: "crash-durability".into(),
                    seed: 9,
                    rounds: 3,
                    rng: RNG_VERSION,
                    commit: Some("abc123".into()),
                },
                // Recorded before review 1B: all rounds, no commit.
                Regression {
                    scenario: "wal".into(),
                    seed: 5,
                    rounds: 0,
                    rng: 1,
                    commit: None,
                },
            ]
        );
        assert!(f.to_string().ends_with("--from 9 --seeds 1 --rounds 3"));
        let all = Failure { rounds: 0, ..f };
        assert!(all.to_string().ends_with("--from 9 --seeds 1"));
        for bad in [
            "x",
            "x seed=1",
            "x seed=a rounds=1 rng=1",
            "x seed=1 rounds=99999999999 rng=1",
            "x seed=1 ops=x rng=1",
            "x seed=1 runs=1 rng=1",
            "x seed=1 rounds=1 rng=99999999999",
            "x seed=1 rounds=1 rng=1 head=abc",
            "x seed=1 rounds=1 rng=1 commit=abc more",
        ] {
            assert!(parse_regressions(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn run_seeds_collects_failures_and_panics() {
        let fails = run_seeds("t", 10, 20, 4, |seed| match seed % 7 {
            0 => Err(Failure {
                scenario: "t",
                seed,
                rounds: 1,
                message: "bad".into(),
            }),
            3 => panic!("boom {seed}"),
            5 => std::panic::panic_any(5u8),
            _ => Ok(()),
        });
        let seeds: Vec<u64> = fails.iter().map(|f| f.seed).collect();
        assert_eq!(seeds, vec![10, 12, 14, 17, 19, 21, 24, 26, 28]);
        assert!(fails.iter().any(|f| f.message == "panicked: boom 17"));
        assert!(
            fails
                .iter()
                .any(|f| f.message == "panicked: non-string panic")
        );
        assert!(run_seeds("t", 0, 3, 0, |_| Ok(())).is_empty());
    }

    #[test]
    fn static_str_panics_are_reported() {
        let fails = run_seeds("t", 0, 1, 1, |_| panic!("static"));
        assert_eq!(fails[0].message, "panicked: static");
    }

    #[test]
    fn run_named_dispatch() {
        assert!(run_named("crash-durability", 1).is_ok());
        assert!(run_named("determinism", 1).is_ok());
        assert_eq!(run_named("nope", 1).unwrap_err().scenario, "unknown");
    }

    /// A panicking seed is replayed whole; a shrunk one with its rounds,
    /// also from the record (review 1B).
    #[test]
    fn panics_replay_whole_and_shrunk_failures_their_rounds() {
        for name in ["crash-durability", "wal"] {
            let f = &run_seeds(name, 7, 1, 1, |_| panic!("boom"))[0];
            assert_eq!(f.rounds, 0, "{name}");
            assert!(f.regression_line().contains(" rounds=0 "));
        }
        let shrunk = Failure {
            scenario: "pages",
            seed: 3,
            rounds: 2,
            message: String::new(),
        };
        let line = shrunk.regression_line();
        assert_eq!(parse_regressions(&line).unwrap()[0].rounds, 2);
    }
}
