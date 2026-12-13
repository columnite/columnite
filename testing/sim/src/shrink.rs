// SPDX-License-Identifier: AGPL-3.0-only

//! Shrinking of failing seeds (Phase 0 amendment A4).
//!
//! A failing case is a seed, a workload size and a set of fault switches.
//! The seed stays fixed (it determines everything else); shrinking looks for
//! a smaller workload and fewer enabled faults that still fail, so that the
//! case recorded in `regressions.txt` is the easiest one to debug. The
//! scenarios of Phase 1 shrink only their rounds, as `ops`, and no switches
//! (P1-A27).

/// A simulation case: the seed, the number of operations and which fault
/// switches are turned off (bit `i` set: switch `i` off).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Case {
    /// Seed of every random decision.
    pub seed: u64,
    /// Workload size.
    pub ops: u32,
    /// Bit `i` set: fault switch `i` is off.
    pub disabled: u32,
}

/// Shrinks a failing case.
///
/// # Arguments
/// * `case` - a case for which `fails` returns `true`.
/// * `switches` - number of fault switches the scenario has (at most 32).
/// * `fails` - runs the scenario and reports whether it still fails.
///
/// # Returns
/// A case that still fails, with the fewest operations found by binary
/// search and every fault switch off that is not needed for the failure.
/// If the input does not fail it is returned unchanged.
///
/// # Complexity
/// O(log ops + switches) scenario runs, twice.
pub fn shrink(case: Case, switches: u32, fails: impl Fn(&Case) -> bool) -> Case {
    if !fails(&case) {
        return case;
    }
    let mut best = case;
    for _ in 0..2 {
        best = shrink_ops(best, &fails);
        for i in 0..switches.min(32) {
            let trial = Case {
                disabled: best.disabled | (1 << i),
                ..best
            };
            if trial.disabled != best.disabled && fails(&trial) {
                best = trial;
            }
        }
    }
    best
}

/// Smallest `ops` in `1..=case.ops` that fails, by binary search. Failure is
/// not always monotonic in `ops`; the result is always a failing case.
fn shrink_ops(case: Case, fails: &impl Fn(&Case) -> bool) -> Case {
    let (mut lo, mut hi) = (1u32, case.ops);
    let mut best = case;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let trial = Case { ops: mid, ..case };
        if fails(&trial) {
            best = trial;
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn finds_the_threshold_and_the_needed_switch() {
        // Fails from 37 operations on, and only while switch 2 is on.
        let runs = Cell::new(0);
        let fails = |c: &Case| {
            runs.set(runs.get() + 1);
            c.ops >= 37 && c.disabled & 0b100 == 0
        };
        let start = Case {
            seed: 9,
            ops: 1000,
            disabled: 0,
        };
        let s = shrink(start, 5, fails);
        assert_eq!(
            s,
            Case {
                seed: 9,
                ops: 37,
                disabled: 0b11011
            }
        );
        assert!(runs.get() < 50, "{} runs", runs.get());
    }

    #[test]
    fn non_monotonic_failure_still_returns_a_failing_case() {
        // Fails only for even sizes.
        let fails = |c: &Case| c.ops.is_multiple_of(2);
        let s = shrink(
            Case {
                seed: 1,
                ops: 100,
                disabled: 0,
            },
            0,
            fails,
        );
        assert!(fails(&s));
        assert!(s.ops <= 100);
    }

    #[test]
    fn passing_input_is_unchanged_and_switches_are_capped() {
        let c = Case {
            seed: 1,
            ops: 10,
            disabled: 0,
        };
        assert_eq!(shrink(c, 3, |_| false), c);
        // 40 switches are capped at 32; all can be turned off.
        let s = shrink(c, 40, |_| true);
        assert_eq!((s.ops, s.disabled), (1, u32::MAX));
    }
}
