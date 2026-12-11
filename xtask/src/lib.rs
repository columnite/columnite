// SPDX-License-Identifier: AGPL-3.0-only

//! Repository automation for Columnite.
//!
//! The checks are plain functions over parsed input so they can be unit
//! tested; `main.rs` only gathers input (running `cargo metadata`, walking the
//! tree) and reports.
//!
//! | Command | Rule |
//! | --- | --- |
//! | `check-layers` | M1: dependencies only point to the same or a lower layer; `columnite-gem-api` depends on no Columnite crate (license model rule 1) |
//! | `check-spdx` | License model rule 3: every source file starts with an SPDX header |
//! | `check-unsafe` | C1: `unsafe_code` is allowed only where [`UNSAFE_EXCEPTIONS`] says, with at most the listed number of `unsafe` blocks |
//! | `coverage` | Line coverage at least [`COVERAGE_MIN_LINES`] percent |
//! | `ci` | Everything a pull request must pass |

// Tooling crate: it is allowed to touch the file system and spawn processes.
#![allow(clippy::disallowed_methods, clippy::print_stdout, clippy::print_stderr)]

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// Minimum line coverage enforced by `cargo xtask coverage`.
pub const COVERAGE_MIN_LINES: u32 = 95;

/// Workspace packages that are tooling, not part of the layered engine.
pub const TOOLING: &[&str] = &["xtask", "columnitectl", "columnite-sim"];

/// A rule violation found by a check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation(pub String);

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A workspace package as far as the layer check cares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Package {
    /// Package name.
    pub name: String,
    /// Layer from `[package.metadata.columnite] layer = "Ln"`, if declared.
    pub layer: Option<u8>,
    /// Names of normal (non-dev, non-build) dependencies.
    pub deps: Vec<String>,
}

/// Extracts workspace packages from `cargo metadata --format-version 1 --no-deps`.
///
/// # Errors
/// A description of the problem if the JSON does not have the expected shape
/// or a layer label is malformed.
pub fn packages_from_metadata(json: &str) -> Result<Vec<Package>, String> {
    let v: Value = serde_json::from_str(json).map_err(|e| format!("invalid metadata JSON: {e}"))?;
    let pkgs = v
        .get("packages")
        .and_then(Value::as_array)
        .ok_or("metadata has no `packages` array")?;
    let mut out = Vec::with_capacity(pkgs.len());
    for p in pkgs {
        let name = p
            .get("name")
            .and_then(Value::as_str)
            .ok_or("package without a name")?;
        let layer = match p.pointer("/metadata/columnite/layer") {
            None | Some(Value::Null) => None,
            Some(l) => Some(
                parse_layer(l.as_str().unwrap_or(""))
                    .ok_or_else(|| format!("{name}: layer must be \"L0\"..\"L4\", found {l}"))?,
            ),
        };
        let deps = p
            .get("dependencies")
            .and_then(Value::as_array)
            .map(|ds| {
                ds.iter()
                    .filter(|d| d.get("kind").is_none_or(Value::is_null))
                    .filter_map(|d| d.get("name").and_then(Value::as_str).map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        out.push(Package {
            name: name.to_owned(),
            layer,
            deps,
        });
    }
    Ok(out)
}

fn parse_layer(s: &str) -> Option<u8> {
    let n: u8 = s.strip_prefix('L')?.parse().ok()?;
    (n <= 4).then_some(n)
}

/// Checks rule M1 and the `columnite-gem-api` isolation rule.
///
/// # Complexity
/// O(P + D) with P packages and D dependency edges.
pub fn check_layers(pkgs: &[Package]) -> Vec<Violation> {
    let layers: BTreeMap<&str, Option<u8>> =
        pkgs.iter().map(|p| (p.name.as_str(), p.layer)).collect();
    let mut v = Vec::new();
    for p in pkgs {
        if TOOLING.contains(&p.name.as_str()) {
            continue;
        }
        let Some(own) = p.layer else {
            v.push(Violation(format!(
                "{}: missing [package.metadata.columnite] layer",
                p.name
            )));
            continue;
        };
        for d in &p.deps {
            let Some(dep_layer) = layers.get(d.as_str()) else {
                continue;
            };
            if p.name == "columnite-gem-api" {
                v.push(Violation(format!(
                    "columnite-gem-api must not depend on Columnite crates (found {d}); it is Apache-2.0 and self-contained"
                )));
                continue;
            }
            if TOOLING.contains(&d.as_str()) {
                v.push(Violation(format!(
                    "{}: engine crates must not depend on tooling crate {d}",
                    p.name
                )));
            } else if let Some(dl) = dep_layer
                && *dl > own
            {
                v.push(Violation(format!(
                        "{} (L{own}) depends on {d} (L{dl}): dependencies must point to the same or a lower layer",
                        p.name
                    )));
            }
        }
    }
    v
}

/// SPDX identifier required for a source file at `path` (relative to the
/// repository root).
pub fn expected_license(path: &Path) -> &'static str {
    if path.starts_with("crates/gem-api") {
        "Apache-2.0"
    } else {
        "AGPL-3.0-only"
    }
}

/// Checks the SPDX header of one file.
///
/// # Returns
/// `None` when the first line is `// SPDX-License-Identifier: <expected>`.
pub fn check_spdx(path: &Path, contents: &str) -> Option<Violation> {
    let want = expected_license(path);
    let first = contents.lines().next().unwrap_or("");
    match first.strip_prefix("// SPDX-License-Identifier: ") {
        Some(id) if id.trim() == want => None,
        Some(id) => Some(Violation(format!(
            "{}: SPDX identifier is `{}`, expected `{want}`",
            path.display(),
            id.trim()
        ))),
        None => Some(Violation(format!(
            "{}: first line must be `// SPDX-License-Identifier: {want}`",
            path.display()
        ))),
    }
}

/// Files allowed to lift the `unsafe_code` lint (C1, ADRs 0012 and 0019),
/// with the number of `unsafe` blocks each may contain. `columnite-sys` is
/// not linted for `unsafe_code` and is not listed, nor is `xtask` (this
/// check names the patterns it looks for). Every other file may contain no
/// attribute that allows or expects `unsafe_code` and no `unsafe` block,
/// function, impl or extern block: integration tests and benchmarks are
/// separate crates that the library's lint does not reach.
pub const UNSAFE_EXCEPTIONS: &[(&str, usize)] = &[("crates/base/src/crc32c.rs", 2)];

/// Checks one file against [`UNSAFE_EXCEPTIONS`].
///
/// An attribute line (starting with `#`) that names `unsafe_code` and does
/// not forbid or deny it counts as an exception; a line containing
/// `unsafe {` that is not a comment counts as an `unsafe` block. Crate
/// `deny(unsafe_code)` can be overridden by `allow`, so this check is what
/// keeps the exception to the listed file.
///
/// # Returns
/// The violations, empty when the file conforms.
///
/// # Complexity
/// O(file length).
pub fn check_unsafe(path: &Path, contents: &str) -> Vec<Violation> {
    let rel = path.to_string_lossy().replace('\\', "/");
    if rel.starts_with("crates/sys/") || rel.starts_with("xtask/") {
        return Vec::new();
    }
    let allowed = UNSAFE_EXCEPTIONS
        .iter()
        .find(|(p, _)| *p == rel)
        .map(|e| e.1);
    let (mut exceptions, mut blocks, mut other) = (0, 0, 0);
    for line in contents.lines().map(str::trim) {
        if line.starts_with("//") {
            continue;
        }
        if line.starts_with('#')
            && line.contains("unsafe_code")
            && !line.contains("forbid(")
            && !line.contains("deny(")
        {
            exceptions += 1;
        }
        blocks += line.matches("unsafe {").count();
        other += ["unsafe fn", "unsafe impl", "unsafe extern"]
            .iter()
            .map(|p| line.matches(p).count())
            .sum::<usize>();
    }
    let mut v = Vec::new();
    match allowed {
        None if exceptions > 0 => v.push(Violation(format!(
            "{rel}: lifts the unsafe_code lint, which only the files in UNSAFE_EXCEPTIONS may do"
        ))),
        None if blocks + other > 0 => v.push(Violation(format!(
            "{rel}: contains unsafe code, which only the files in UNSAFE_EXCEPTIONS may"
        ))),
        Some(_) if exceptions != 1 => v.push(Violation(format!(
            "{rel}: must lift the unsafe_code lint exactly once, found {exceptions}"
        ))),
        Some(max) if blocks > max => v.push(Violation(format!(
            "{rel}: {blocks} unsafe blocks, at most {max} allowed (ADR 0019)"
        ))),
        _ => {}
    }
    v
}

/// Recursively lists `.rs` files below `root/dir`, skipping `target` and
/// hidden directories. Paths are returned relative to `root`, sorted.
///
/// # Errors
/// Any I/O error while reading directories.
pub fn rust_files(root: &Path, dirs: &[&str]) -> std::io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack: Vec<PathBuf> = dirs
        .iter()
        .map(|d| root.join(d))
        .filter(|p| p.exists())
        .collect();
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let path = entry?.path();
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if path.is_dir() {
                if name != "target" && !name.starts_with('.') {
                    stack.push(path);
                }
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path.strip_prefix(root).unwrap_or(&path).to_path_buf());
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Arguments for `cargo llvm-cov` enforcing the coverage gate. Binary entry
/// points (`main.rs`) are thin wrappers and are excluded (decision D8).
pub fn coverage_args() -> Vec<String> {
    [
        "llvm-cov",
        "nextest",
        "--workspace",
        "--ignore-filename-regex",
        r"(^|/)main\.rs$",
        "--fail-under-lines",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .chain([COVERAGE_MIN_LINES.to_string()])
    .collect()
}

/// Arguments for a second report over the same coverage data, without the
/// Linux-only `uring` backend: on Linux its well-tested code must not hide
/// a shortfall in portable code (decision D8: the gate holds per platform).
pub fn portable_coverage_args() -> Vec<String> {
    [
        "llvm-cov",
        "report",
        "--ignore-filename-regex",
        r"(^|/)main\.rs$|/uring/",
        "--fail-under-lines",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .chain([COVERAGE_MIN_LINES.to_string()])
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkg(name: &str, layer: Option<u8>, deps: &[&str]) -> Package {
        Package {
            name: name.into(),
            layer,
            deps: deps.iter().map(|s| (*s).into()).collect(),
        }
    }

    #[test]
    fn parses_metadata() {
        let json = r#"{"packages":[
            {"name":"columnite-base","metadata":{"columnite":{"layer":"L0"}},"dependencies":[]},
            {"name":"columnite-sys","metadata":{"columnite":{"layer":"L0"}},"dependencies":[
                {"name":"columnite-base","kind":null},{"name":"proptest","kind":"dev"}]},
            {"name":"xtask","metadata":null,"dependencies":[{"name":"serde_json"}]}
        ]}"#;
        let p = packages_from_metadata(json).unwrap();
        assert_eq!(p[0], pkg("columnite-base", Some(0), &[]));
        assert_eq!(p[1], pkg("columnite-sys", Some(0), &["columnite-base"]));
        assert_eq!(p[2], pkg("xtask", None, &["serde_json"]));
    }

    #[test]
    fn metadata_errors() {
        assert!(
            packages_from_metadata("nope")
                .unwrap_err()
                .contains("invalid metadata JSON")
        );
        assert!(
            packages_from_metadata("{}")
                .unwrap_err()
                .contains("packages")
        );
        assert!(
            packages_from_metadata(r#"{"packages":[{}]}"#)
                .unwrap_err()
                .contains("name")
        );
        let bad = r#"{"packages":[{"name":"a","metadata":{"columnite":{"layer":"K9"}}}]}"#;
        assert!(
            packages_from_metadata(bad)
                .unwrap_err()
                .contains("layer must be")
        );
        let bad = r#"{"packages":[{"name":"a","metadata":{"columnite":{"layer":3}}}]}"#;
        assert!(packages_from_metadata(bad).is_err());
    }

    #[test]
    fn layer_rules() {
        let ok = [
            pkg("columnite-base", Some(0), &[]),
            pkg("columnite-buffer", Some(1), &["columnite-base", "libc"]),
            pkg("columnite-gem-api", Some(3), &[]),
            pkg("xtask", None, &["serde_json"]),
            pkg("columnite-sim", None, &["columnite-base"]),
        ];
        assert!(check_layers(&ok).is_empty());

        let bad = [
            pkg("columnite-base", Some(0), &["columnite-buffer"]),
            pkg("columnite-buffer", Some(1), &["columnite-sim"]),
            pkg("columnite-gem-api", Some(3), &["columnite-base"]),
            pkg("columnite-new", None, &[]),
            pkg("columnite-sim", None, &[]),
        ];
        let v: Vec<String> = check_layers(&bad)
            .into_iter()
            .map(|v| v.to_string())
            .collect();
        assert_eq!(v.len(), 4, "{v:#?}");
        assert!(v[0].contains("columnite-base (L0) depends on columnite-buffer (L1)"));
        assert!(v[1].contains("must not depend on tooling crate columnite-sim"));
        assert!(v[2].contains("columnite-gem-api must not depend"));
        assert!(v[3].contains("columnite-new: missing"));
    }

    #[test]
    fn spdx_rules() {
        let agpl = "// SPDX-License-Identifier: AGPL-3.0-only\n";
        let apache = "// SPDX-License-Identifier: Apache-2.0\n";
        assert_eq!(check_spdx(Path::new("crates/base/src/lib.rs"), agpl), None);
        assert_eq!(
            check_spdx(Path::new("crates/gem-api/src/lib.rs"), apache),
            None
        );
        let v = check_spdx(Path::new("crates/gem-api/src/lib.rs"), agpl).unwrap();
        assert!(v.0.contains("expected `Apache-2.0`"));
        let v = check_spdx(Path::new("x.rs"), "fn main() {}").unwrap();
        assert!(v.0.contains("first line must be"));
        assert!(check_spdx(Path::new("x.rs"), "").is_some());
    }

    #[test]
    fn unsafe_rules() {
        let base = Path::new("crates/base/src/crc32c.rs");
        let one = "#[allow(unsafe_code)] // why\nmod hw { unsafe { a() }; unsafe { b() } }\n";
        assert!(check_unsafe(base, one).is_empty());
        // A third block, a second exception, or none at all.
        let three = format!("{one}fn f() {{ unsafe {{ c() }} }}\n");
        assert!(check_unsafe(base, &three)[0].0.contains("3 unsafe blocks"));
        let two = format!("{one}#[expect(unsafe_code)]\n");
        assert!(check_unsafe(base, &two)[0].0.contains("found 2"));
        assert!(check_unsafe(base, "fn f() {}\n")[0].0.contains("found 0"));
        // Any other file, crate attributes included; comments and forbid or
        // deny do not count; columnite-sys is exempt.
        let other = Path::new("crates/base/src/hash.rs");
        for text in [
            "#[allow(unsafe_code)]\n",
            "#![allow(clippy::x, unsafe_code)]\n",
            "    #[expect(unsafe_code, reason = \"x\")]\n",
        ] {
            assert!(!check_unsafe(other, text).is_empty(), "{text}");
        }
        for text in [
            "#![forbid(unsafe_code)]\n",
            "#![deny(unsafe_code)]\n",
            "// #[allow(unsafe_code)]\n",
        ] {
            assert!(check_unsafe(other, text).is_empty(), "{text}");
        }
        assert!(
            check_unsafe(Path::new("crates/sys/src/buf.rs"), "#[allow(unsafe_code)]").is_empty()
        );
        assert!(check_unsafe(Path::new("xtask/src/lib.rs"), "\"unsafe {\"").is_empty());
        // Unsafe code without any attribute, in a crate the library's lint
        // does not reach (a benchmark, an integration test).
        let bench = Path::new("crates/base/benches/base.rs");
        for text in [
            "fn f() { unsafe { g() } }",
            "unsafe fn g() {}",
            "unsafe impl Send for X {}",
            "unsafe extern \"C\" {}",
        ] {
            assert!(
                check_unsafe(bench, text)[0]
                    .0
                    .contains("contains unsafe code"),
                "{text}"
            );
        }
        assert!(check_unsafe(bench, "// unsafe { in a comment }").is_empty());
    }

    #[test]
    fn lists_rust_files() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let files = rust_files(root, &["xtask", "does-not-exist"]).unwrap();
        assert!(files.contains(&PathBuf::from("xtask/src/lib.rs")));
        assert!(files.iter().all(|f| f.extension().unwrap() == "rs"));
    }

    #[test]
    fn coverage_gate_args() {
        let a = coverage_args();
        assert_eq!(a.last().unwrap(), "95");
        assert!(a.contains(&"--fail-under-lines".to_owned()));
        let p = portable_coverage_args();
        assert_eq!(p[..2], ["llvm-cov", "report"]);
        assert!(p[3].contains("/uring/"));
        assert_eq!(p.last().unwrap(), "95");
    }
}
