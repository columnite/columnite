// SPDX-License-Identifier: AGPL-3.0-only

//! `cargo xtask <command>`: see the library docs for the command list.

#![allow(clippy::disallowed_methods, clippy::print_stdout, clippy::print_stderr)]

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use xtask::{
    Violation, check_layers, check_spdx, check_unsafe, coverage_args, packages_from_metadata,
    portable_coverage_args, rust_files,
};

const USAGE: &str =
    "usage: cargo xtask <check-layers|check-spdx|check-unsafe|coverage|ci|docker-test>";

fn main() -> ExitCode {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
    let cmd = std::env::args().nth(1).unwrap_or_default();
    let ok = match cmd.as_str() {
        "check-layers" => layers(&root),
        "check-spdx" => spdx(&root),
        "check-unsafe" => unsafe_exceptions(&root),
        "coverage" => cargo(&root, &coverage_args()),
        "ci" => ci(&root),
        "docker-test" => docker_test(&root),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn report(name: &str, violations: &[Violation]) -> bool {
    if violations.is_empty() {
        println!("{name}: ok");
        return true;
    }
    for v in violations {
        eprintln!("{name}: {v}");
    }
    false
}

fn layers(root: &Path) -> bool {
    let out = Command::new(env!("CARGO"))
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .current_dir(root)
        .output();
    let json = match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        Ok(o) => {
            eprintln!(
                "cargo metadata failed: {}",
                String::from_utf8_lossy(&o.stderr)
            );
            return false;
        }
        Err(e) => {
            eprintln!("cannot run cargo metadata: {e}");
            return false;
        }
    };
    match packages_from_metadata(&json) {
        Ok(pkgs) => report("check-layers", &check_layers(&pkgs)),
        Err(e) => {
            eprintln!("check-layers: {e}");
            false
        }
    }
}

fn spdx(root: &Path) -> bool {
    let files = match rust_files(root, &["crates", "testing", "tools", "xtask"]) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("check-spdx: {e}");
            return false;
        }
    };
    let violations: Vec<Violation> = files
        .iter()
        .filter_map(|f| match std::fs::read_to_string(root.join(f)) {
            Ok(text) => check_spdx(f, &text),
            Err(e) => Some(Violation(format!("{}: {e}", f.display()))),
        })
        .collect();
    report("check-spdx", &violations)
}

fn unsafe_exceptions(root: &Path) -> bool {
    let files = match rust_files(root, &["crates", "testing", "tools", "xtask"]) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("check-unsafe: {e}");
            return false;
        }
    };
    let violations: Vec<Violation> = files
        .iter()
        .flat_map(|f| match std::fs::read_to_string(root.join(f)) {
            Ok(text) => check_unsafe(f, &text),
            Err(e) => vec![Violation(format!("{}: {e}", f.display()))],
        })
        .collect();
    report("check-unsafe", &violations)
}

fn cargo(root: &Path, args: &[String]) -> bool {
    println!("$ cargo {}", args.join(" "));
    Command::new(env!("CARGO"))
        .args(args)
        .current_dir(root)
        .status()
        .is_ok_and(|s| s.success())
}

fn ci(root: &Path) -> bool {
    let steps: [&[&str]; 7] = [
        // Fails if Cargo.lock is stale, so CI never re-resolves silently.
        &["fetch", "--locked"],
        &["fmt", "--all", "--check"],
        &[
            "clippy",
            "--workspace",
            "--all-targets",
            "--",
            "-D",
            "warnings",
        ],
        &["test", "--workspace", "--doc"],
        // The fuzz workspace is outside the main one; keep it building.
        &[
            "check",
            "--locked",
            "--manifest-path",
            "testing/fuzz/Cargo.toml",
        ],
        // Simulation gates (Phase 0 exit gate items 1 and 2): 10k seeds per
        // scenario on every PR; one million nightly.
        &[
            "run",
            "-q",
            "-p",
            "columnite-sim",
            "--profile",
            "sim",
            "--",
            "crash-durability",
            "--seeds",
            "10000",
        ],
        &[
            "run",
            "-q",
            "-p",
            "columnite-sim",
            "--profile",
            "sim",
            "--",
            "determinism",
            "--seeds",
            "10000",
            "--cross-process",
            "100",
        ],
    ];
    for s in steps {
        let args: Vec<String> = s.iter().map(|a| (*a).to_owned()).collect();
        if !cargo(root, &args) {
            return false;
        }
    }
    layers(root)
        && spdx(root)
        && unsafe_exceptions(root)
        && cargo(root, &coverage_args())
        && cargo(root, &portable_coverage_args())
}

fn docker_test(root: &Path) -> bool {
    let status = Command::new("sh")
        .arg(root.join("docker/test.sh"))
        .current_dir(root)
        .status();
    status.is_ok_and(|s| s.success())
}
