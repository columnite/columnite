// SPDX-License-Identifier: AGPL-3.0-only

//! `cargo xtask <command>`: see the library docs for the command list.

#![forbid(unsafe_code)]
#![allow(clippy::disallowed_methods, clippy::print_stdout, clippy::print_stderr)]

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use xtask::{
    Violation, check_layers, check_no_exported_macro, check_spdx, check_unsafe, coverage_args,
    files, packages_from_metadata, portable_coverage_args, rust_files, targets_from_metadata,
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

/// Gathers the input of [`check_unsafe`] and [`check_no_exported_macro`].
fn unsafe_violations(root: &Path) -> Result<Vec<Violation>, String> {
    let root = &root.canonicalize().map_err(|e| e.to_string())?;
    let read = |p: &Path| match std::fs::read(root.join(p)) {
        Ok(bytes) => Ok(String::from_utf8_lossy(&bytes).into_owned()),
        Err(e) => Err(format!("{}: {e}", p.display())),
    };
    let files = files(root, &["."]).map_err(|e| e.to_string())?;
    let files: Vec<&Path> = files
        .iter()
        .map(|f| f.strip_prefix(".").unwrap_or(f))
        .collect();
    let mut v = Vec::new();
    // Every manifest in the repository, so that a workspace of its own (like
    // the fuzz package) cannot be forgotten. The root comes first and covers
    // most of them. With dependencies and all features, so that path
    // dependencies outside the workspaces and optional ones are seen.
    let mut seen = std::collections::BTreeSet::new();
    let root_manifest = Path::new("Cargo.toml");
    let manifests = files.iter().filter(|f| f.ends_with("Cargo.toml"));
    for manifest in std::iter::once(&root_manifest).chain(manifests) {
        if seen.contains(*manifest) {
            continue;
        }
        seen.insert(manifest.to_path_buf());
        let path = manifest.display().to_string();
        let args = ["--locked", "--all-features", "--manifest-path", &path];
        for mut t in targets_from_metadata(&metadata(root, &args)?)? {
            for p in [&mut t.root, &mut t.manifest] {
                if let Ok(relative) = p.strip_prefix(root) {
                    *p = relative.to_path_buf();
                }
            }
            v.extend(check_unsafe(&t, &read(&t.root)?));
            seen.insert(t.manifest);
        }
    }
    for f in files {
        // Documents may name the attribute.
        if !(f.starts_with("docs") && f.extension().is_some_and(|e| e == "md")) {
            v.extend(check_no_exported_macro(f, &read(f)?));
        }
    }
    if !lint_is_enforced(root)? {
        v.push(Violation(
            "the compiler accepts unsafe code under forbid(unsafe_code): the lint is switched off"
                .to_owned(),
        ));
    }
    Ok(v)
}

/// Compiles `xtask::unsafe_canary`, which must fail because of the lint.
fn lint_is_enforced(root: &Path) -> Result<bool, String> {
    let out = Command::new(env!("CARGO"))
        .args(["rustc", "--quiet", "--package", "xtask", "--lib"])
        .args(["--", "--cfg", "unsafe_canary"])
        .current_dir(root)
        .output()
        .map_err(|e| format!("cannot run cargo rustc: {e}"))?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    if out.status.success() {
        Ok(false)
    } else if stderr.contains("usage of an `unsafe` block") {
        Ok(true)
    } else {
        Err(format!(
            "the unsafe canary failed for another reason: {stderr}"
        ))
    }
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
    let steps: &[&[&str]] = &[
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
            "wal",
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
            "manifest",
            "--seeds",
            "100000",
        ],
        &[
            "run",
            "-q",
            "-p",
            "columnite-sim",
            "--profile",
            "sim",
            "--",
            "pages",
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
