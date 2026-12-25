// SPDX-License-Identifier: AGPL-3.0-only

//! Command-line front end.
//!
//! ```text
//! columnite-sim crash-durability [--from S] [--seeds N] [--threads T]
//! columnite-sim wal              [--from S] [--seeds N] [--threads T]
//! columnite-sim manifest         [--from S] [--seeds N] [--threads T]
//! columnite-sim pages            [--from S] [--seeds N] [--threads T]
//! columnite-sim tree             [--from S] [--seeds N] [--threads T]
//! columnite-sim table            [--from S] [--seeds N] [--threads T]
//! columnite-sim storage          [--from S] [--seeds N] [--threads T]
//! columnite-sim lists            [--from S] [--seeds N] [--threads T]
//! columnite-sim catalog          [--from S] [--seeds N] [--threads T]
//! columnite-sim isolation        [--from S] [--seeds N] [--threads T]
//! columnite-sim determinism      [--from S] [--seeds N] [--threads T] [--cross-process K]
//! columnite-sim trace --from S          # prints "<hash> <events>" for one seed
//! ```
//!
//! `--rounds R` runs only the first R rounds of a scenario that has rounds,
//! as a shrunk failure's reproduction command does.
//!
//! Failing seeds are printed with a reproduction command and appended to
//! the file named by `--record` (CI passes `testing/sim/regressions.txt`),
//! with the commit they failed on.

// Tooling front end: printing, process spawning and file access are its job.
#![allow(clippy::print_stdout, clippy::print_stderr, clippy::disallowed_methods)]

use std::io::Write;
use std::process::{Command, ExitCode};

use std::panic::catch_unwind;

use crate::{Failure, determinism, panic_message, run_rounds, run_seeds, shrink_failure};

/// Parsed options.
#[derive(Debug, PartialEq, Eq)]
pub struct Options {
    /// Scenario or `trace`.
    pub command: String,
    /// First seed.
    pub from: u64,
    /// Number of seeds.
    pub seeds: u64,
    /// Worker threads.
    pub threads: usize,
    /// How many seeds to also check in a child process.
    pub cross_process: u64,
    /// File to append failing seeds to.
    pub record: Option<String>,
    /// Rounds to run; 0 for all.
    pub rounds: u32,
}

/// Usage text.
pub const USAGE: &str = "usage: columnite-sim <crash-durability|wal|manifest|pages|tree|table|storage|catalog|lists|isolation|determinism|trace> [--from S] [--seeds N] \
[--threads T] [--cross-process K] [--record FILE] [--rounds R]";

/// Parses arguments (without the program name).
///
/// # Errors
/// A message describing the bad argument.
pub fn parse(args: &[String]) -> Result<Options, String> {
    let mut it = args.iter();
    let command = it.next().ok_or("missing command")?.clone();
    let mut o = Options {
        command,
        from: 0,
        seeds: 1000,
        threads: 1,
        cross_process: 0,
        record: None,
        rounds: 0,
    };
    o.threads = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    while let Some(flag) = it.next() {
        let value = it.next().ok_or_else(|| format!("{flag} needs a value"))?;
        let num = || {
            value
                .parse::<u64>()
                .map_err(|_| format!("{flag}: `{value}` is not a number"))
        };
        match flag.as_str() {
            "--from" => o.from = num()?,
            "--seeds" => o.seeds = num()?,
            "--threads" => o.threads = usize::try_from(num()?).map_err(|e| e.to_string())?,
            "--cross-process" => o.cross_process = num()?,
            "--record" => o.record = Some(value.clone()),
            "--rounds" => o.rounds = u32::try_from(num()?).map_err(|e| e.to_string())?,
            _ => return Err(format!("unknown option {flag}")),
        }
    }
    Ok(o)
}

/// How many failures of a run are shrunk.
const SHRUNK: usize = 5;

/// Compares `count` seeds' traces with a child `columnite-sim trace` process.
/// Seeds in `failed` already failed in this process and are skipped.
fn cross_process(from: u64, count: u64, failed: &[u64]) -> Vec<Failure> {
    let Ok(exe) = std::env::current_exe() else {
        return vec![Failure {
            scenario: "determinism",
            seed: from,
            rounds: 0,
            message: "no current_exe".into(),
        }];
    };
    (0..count)
        .map(|i| from.wrapping_add(i))
        .filter(|seed| !failed.contains(seed))
        .filter_map(|seed| {
            let local = match catch_unwind(|| determinism::trace(seed)) {
                Ok(local) => local,
                Err(panic) => {
                    return Some(Failure {
                        scenario: "determinism",
                        seed,
                        rounds: 0,
                        message: format!("panicked: {}", panic_message(&*panic)),
                    });
                }
            };
            let out = Command::new(&exe)
                .args(["trace", "--from", &seed.to_string()])
                .output();
            let remote = out
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned());
            let want = format!("{} {}", local.0, local.1);
            (remote.as_deref() != Some(want.as_str())).then(|| Failure {
                scenario: "determinism",
                seed,
                rounds: 0,
                message: format!("child process trace {remote:?} differs from {want}"),
            })
        })
        .collect()
}

/// Runs the command and writes human-readable output to `out`.
///
/// # Returns
/// Exit code 0 if every seed passed, 1 on failures, 2 on usage errors.
pub fn execute(o: &Options, out: &mut dyn Write) -> u8 {
    if o.command == "trace" {
        let (h, n) = determinism::trace(o.from);
        let _ = writeln!(out, "{h} {n}");
        return 0;
    }
    let name: &'static str = match o.command.as_str() {
        "crash-durability" => "crash-durability",
        "determinism" => "determinism",
        "wal" => "wal",
        "manifest" => "manifest",
        "pages" => "pages",
        "tree" => "tree",
        "storage" => "storage",
        "isolation" => "isolation",
        "table" => "table",
        "catalog" => "catalog",
        "lists" => "lists",
        other => {
            let _ = writeln!(out, "unknown command `{other}`\n{USAGE}");
            return 2;
        }
    };
    let mut failures = run_seeds(name, o.from, o.seeds, o.threads, |seed| {
        run_rounds(name, seed, o.rounds)
    });
    if name == "determinism" && o.cross_process > 0 {
        let failed: Vec<u64> = failures.iter().map(|f| f.seed).collect();
        failures.extend(cross_process(o.from, o.cross_process.min(o.seeds), &failed));
    }
    // The first few, so that many failures do not take hours.
    for f in failures.iter_mut().take(SHRUNK) {
        *f = shrink_failure(f);
    }
    for f in &failures {
        let _ = writeln!(out, "FAIL {f}");
    }
    if let Some(path) = &o.record
        && !failures.is_empty()
    {
        let commit = commit();
        let mut lines = String::new();
        for f in &failures {
            lines.push_str(&f.regression_line());
            lines.push_str(" commit=");
            lines.push_str(&commit);
            lines.push('\n');
        }
        // A file whose last line has no end gets one first.
        let ends = std::fs::read(path).map_or(true, |b| b.last().is_none_or(|&c| c == b'\n'));
        if !ends {
            lines.insert(0, '\n');
        }
        let appended = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .and_then(|mut file| file.write_all(lines.as_bytes()));
        if let Err(e) = appended {
            let _ = writeln!(out, "cannot record failures in {path}: {e}");
        }
    }
    let _ = writeln!(
        out,
        "{name}: {} seeds from {}, {} failed",
        o.seeds,
        o.from,
        failures.len()
    );
    u8::from(!failures.is_empty())
}

/// The commit being tested, as `git` names it, or `unknown`.
fn commit() -> String {
    let out = Command::new("git")
        .args(["rev-parse", "--short=12", "HEAD"])
        .output();
    let name = out.ok().filter(|o| o.status.success());
    let name = name.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned());
    name.filter(|n| !n.is_empty() && !n.contains(char::is_whitespace))
        .unwrap_or_else(|| "unknown".to_owned())
}

/// Entry point used by `main`.
pub fn main(args: &[String]) -> ExitCode {
    match parse(args) {
        Ok(o) => ExitCode::from(execute(&o, &mut std::io::stdout().lock())),
        Err(e) => {
            eprintln!("{e}\n{USAGE}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_owned).collect()
    }

    fn run(s: &str) -> (u8, String) {
        let mut out = Vec::new();
        let code = execute(&parse(&args(s)).unwrap(), &mut out);
        (code, String::from_utf8(out).unwrap())
    }

    #[test]
    fn parsing() {
        let o = parse(&args(
            "crash-durability --from 5 --seeds 7 --threads 2 --cross-process 1 --record r.txt",
        ))
        .unwrap();
        assert_eq!((o.from, o.seeds, o.threads, o.cross_process), (5, 7, 2, 1));
        assert_eq!(o.record.as_deref(), Some("r.txt"));
        assert!(parse(&[]).is_err());
        assert!(
            parse(&args("x --seeds"))
                .unwrap_err()
                .contains("needs a value")
        );
        assert!(
            parse(&args("x --seeds y"))
                .unwrap_err()
                .contains("not a number")
        );
        assert!(
            parse(&args("x --bogus 1"))
                .unwrap_err()
                .contains("unknown option")
        );
    }

    #[test]
    fn commands() {
        let (code, out) = run("crash-durability --seeds 20 --threads 2");
        assert_eq!(code, 0, "{out}");
        assert!(out.contains("20 seeds from 0, 0 failed"));
        let (code, out) = run("determinism --seeds 5");
        assert_eq!(code, 0, "{out}");
        let (code, out) = run("trace --from 3");
        assert_eq!(code, 0);
        let (h, n) = determinism::trace(3);
        assert_eq!(out.trim(), format!("{h} {n}"));
        assert_eq!(run("nope").0, 2);
        assert_eq!(main(&args("--bad")), ExitCode::from(2));
    }

    #[test]
    fn cross_process_reports_mismatch_from_a_foreign_binary() {
        // In unit tests `current_exe` is the test harness, which does not
        // understand `trace`, so every seed must be reported.
        let f = cross_process(0, 2, &[]);
        assert!(cross_process(0, 2, &[0, 1]).is_empty());
        assert_eq!(f.len(), 2);
        let mut out = Vec::new();
        let o = parse(&args("determinism --seeds 1 --cross-process 1")).unwrap();
        assert_eq!(execute(&o, &mut out), 1);
    }

    #[test]
    fn failures_are_recorded() {
        let dir = std::env::temp_dir().join(format!("columnite-sim-rec-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("reg.txt");
        std::fs::write(&path, "").unwrap();
        let o = Options {
            command: "determinism".into(),
            from: 0,
            seeds: 1,
            threads: 1,
            cross_process: 1,
            record: Some(path.to_string_lossy().into_owned()),
            rounds: 0,
        };
        assert_eq!(execute(&o, &mut Vec::new()), 1);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("determinism seed=0"), "{text}");
        let bad = Options {
            record: Some(dir.join("missing/x").to_string_lossy().into_owned()),
            ..o
        };
        let mut out = Vec::new();
        execute(&bad, &mut out);
        assert!(
            String::from_utf8(out)
                .unwrap()
                .contains("cannot record failures")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn seeds_wrap_and_records_append_whole_lines() {
        let start = u64::MAX - 1;
        let cmd = format!("determinism --from {start} --seeds 4 --threads 2");
        let (code, out) = run(&cmd);
        assert_eq!(code, 0, "{out}");
        assert!(out.contains(&format!("4 seeds from {start}, 0 failed")));

        let dir = std::env::temp_dir().join(format!("columnite-sim-wrap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("reg.txt");
        // A record whose last line has no end.
        std::fs::write(&path, "wal seed=1 rounds=0 rng=1").unwrap();
        for (from, count) in [(start, 3u64), (10, 2u64)] {
            let o = Options {
                command: "determinism".into(),
                from,
                seeds: count,
                threads: 2,
                cross_process: count,
                record: Some(path.to_string_lossy().into_owned()),
                rounds: 0,
            };
            assert_eq!(execute(&o, &mut Vec::new()), 1);
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let parsed = crate::parse_regressions(&text).unwrap();
        let seeds: Vec<u64> = parsed.iter().map(|r| r.seed).collect();
        assert_eq!(seeds, vec![1, u64::MAX - 1, u64::MAX, 0, 10, 11]);
        assert!(parsed[1..].iter().all(|r| r.commit.is_some()));
        assert_eq!(parse(&args("wal --rounds 3")).unwrap().rounds, 3);
        assert!(parse(&args("wal --rounds 99999999999")).is_err());
        let (code, out) = run("pages --from 3 --seeds 1 --rounds 1");
        assert_eq!(code, 0, "{out}");
        assert_eq!(run("unknown-cmd").0, 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
