// SPDX-License-Identifier: AGPL-3.0-only

//! `cargo xtask <command>`: see the library docs for the command list.

#![forbid(unsafe_code)]
#![allow(clippy::disallowed_methods, clippy::print_stdout, clippy::print_stderr)]

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use xtask::{
    UNSAFE_CRATES, Violation, check_layers, check_spdx, check_unsafe, check_unsafe_crate,
    coverage_args, packages_from_metadata, portable_coverage_args, rust_files,
    targets_from_metadata,
};

const USAGE: &str =
    "usage: cargo xtask <check-layers|check-spdx|check-unsafe|coverage|ci|docker-test>";

fn main() -> ExitCode {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
    let cmd = std::env::args().nth(1).unwrap_or_default();
    let ok = match cmd.as_str() {
        "check-layers" => layers(&root),
        "check-spdx" => spdx(&root),
        "check-unsafe" => unsafe_code(&root),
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

fn metadata(root: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new(env!("CARGO"))
        .args(["metadata", "--format-version", "1"])
        .args(args)
        .current_dir(root)
        .output()
        .map_err(|e| format!("cannot run cargo metadata: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!(
            "cargo metadata failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ))
    }
}

fn layers(root: &Path) -> bool {
    match metadata(root, &["--no-deps"]).and_then(|json| packages_from_metadata(&json)) {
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

/// Gathers the input of [`check_unsafe`] and [`check_unsafe_crate`].
fn unsafe_violations(root: &Path) -> Result<Vec<Violation>, String> {
    // With dependencies, so that a path dependency outside the workspace is
    // seen. The fuzz workspace is separate and has only its own package.
    let mut targets = targets_from_metadata(&metadata(root, &["--locked"])?)?;
    let fuzz = ["--no-deps", "--manifest-path", "testing/fuzz/Cargo.toml"];
    targets.extend(targets_from_metadata(&metadata(root, &fuzz)?)?);
    let read = |p: &Path| std::fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()));
    let mut v = Vec::new();
    for t in &targets {
        v.extend(check_unsafe(t, &read(&t.root)?));
        if UNSAFE_CRATES.contains(&t.package.as_str())
            && let Some(dir) = t.root.parent()
        {
            for f in rust_files(dir, &["."]).map_err(|e| e.to_string())? {
                v.extend(check_unsafe_crate(&dir.join(&f), &read(&dir.join(&f))?));
            }
        }
    }
    Ok(v)
}

fn unsafe_code(root: &Path) -> bool {
    match unsafe_violations(root) {
        Ok(v) => report("check-unsafe", &v),
        Err(e) => {
            eprintln!("check-unsafe: {e}");
            false
        }
    }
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
        && unsafe_code(root)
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
