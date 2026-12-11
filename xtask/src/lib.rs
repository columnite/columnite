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
//! | `check-unsafe` | C1: every target of every crate outside [`UNSAFE_CRATES`] starts with `#![forbid(unsafe_code)]` |
//! | `coverage` | Line coverage at least [`COVERAGE_MIN_LINES`] percent |
//! | `ci` | Everything a pull request must pass |

#![forbid(unsafe_code)]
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

/// Packages that contain `unsafe` code (rule C1, ADR 0019). A package joins
/// the list by a reviewed change when it first needs `unsafe`; every other
/// one is held to `#![forbid(unsafe_code)]` by [`check_unsafe`].
pub const UNSAFE_CRATES: &[&str] = &["columnite-sys", "columnite-crc32c"];

/// One build target (library, binary, test, benchmark, example or build
/// script) of a local package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// Name of the package.
    pub package: String,
    /// Target kinds as Cargo names them (`lib`, `bin`, `proc-macro`, ...).
    pub kinds: Vec<String>,
    /// Root source file.
    pub root: PathBuf,
}

/// Extracts the targets of every local package from `cargo metadata`.
///
/// Local means without a registry or git source: workspace members, and path
/// dependencies outside the workspace if the metadata was made without
/// `--no-deps`.
///
/// # Errors
/// A description of the problem if the JSON does not have the expected shape.
pub fn targets_from_metadata(json: &str) -> Result<Vec<Target>, String> {
    let v: Value = serde_json::from_str(json).map_err(|e| format!("invalid metadata JSON: {e}"))?;
    let array = |v: &Value, key: &str| {
        v.get(key)
            .and_then(Value::as_array)
            .cloned()
            .ok_or(format!("metadata has no `{key}` array"))
    };
    let string = |v: &Value, key: &str| {
        v.get(key)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or(format!("metadata has no `{key}` string"))
    };
    let mut out = Vec::new();
    for p in array(&v, "packages")? {
        if p.get("source").is_some_and(|s| !s.is_null()) {
            continue;
        }
        for t in array(&p, "targets")? {
            out.push(Target {
                package: string(&p, "name")?,
                kinds: array(&t, "kind")?
                    .iter()
                    .filter_map(|k| k.as_str().map(str::to_owned))
                    .collect(),
                root: string(&t, "src_path")?.into(),
            });
        }
    }
    Ok(out)
}

/// Checks that one target cannot contain `unsafe` code, given the contents
/// of its root file.
///
/// The compiler does the real work: `forbid` cannot be lifted further in
/// (unlike `deny`), and it covers the whole crate, whatever the file names,
/// `include!`s or formatting. What it cannot do is notice its own absence, so
/// this requires `#![forbid(unsafe_code)]` as the first line of the root file
/// that is neither blank nor a line comment. That position needs no parsing:
/// nothing before it can comment it out.
///
/// The lint does not report `unsafe` that comes from a macro of another
/// crate. Local crates are therefore closed as a source of such macros:
/// procedural macro targets are refused here, and [`check_unsafe_crate`]
/// refuses exported macros in [`UNSAFE_CRATES`]. Macros of external
/// dependencies remain (few, reviewed: rule C7), as do doctests.
///
/// # Returns
/// The violation, or `None`.
pub fn check_unsafe(target: &Target, contents: &str) -> Option<Violation> {
    let at = target.root.display();
    if target.kinds.iter().any(|k| k == "proc-macro") {
        return Some(Violation(format!(
            "{at}: a procedural macro can put `unsafe` into crates that forbid it (ADR 0019)"
        )));
    }
    if UNSAFE_CRATES.contains(&target.package.as_str()) {
        return None;
    }
    let first = contents
        .lines()
        .find(|l| !l.trim().is_empty() && !l.starts_with("//"));
    (first != Some("#![forbid(unsafe_code)]")).then(|| {
        Violation(format!(
            "{at}: the first line after the comments must be `#![forbid(unsafe_code)]`; \
             only {} may contain unsafe code (rule C1)",
            UNSAFE_CRATES.join(" and ")
        ))
    })
}

/// Checks a source file of one of the [`UNSAFE_CRATES`]: it exports no macro,
/// because the `unsafe` in a macro's expansion escapes the `forbid` of the
/// crate that uses it.
///
/// # Returns
/// The violation, or `None`.
pub fn check_unsafe_crate(path: &Path, contents: &str) -> Option<Violation> {
    contents.contains("macro_export").then(|| {
        Violation(format!(
            "{}: a crate with unsafe code must not export macros (ADR 0019)",
            path.display()
        ))
    })
}

/// Recursively lists `.rs` files below `root/dir`, skipping Cargo's build
/// directories (a `target` next to a `Cargo.toml`). Paths are returned relative to `root`, sorted.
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
                if name != "target" || !dir.join("Cargo.toml").exists() {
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

    fn target(package: &str, kind: &str) -> Target {
        Target {
            package: package.to_owned(),
            kinds: vec![kind.to_owned()],
            root: "x.rs".into(),
        }
    }

    #[test]
    fn unsafe_is_forbidden_at_every_root() {
        let t = target("columnite-base", "lib");
        for ok in [
            "#![forbid(unsafe_code)]\n",
            "// SPDX\n\n//! Docs.\n\n#![forbid(unsafe_code)]\n#![allow(x)]\n",
        ] {
            assert_eq!(check_unsafe(&t, ok), None, "{ok}");
        }
        for bad in [
            "",
            "//! #![forbid(unsafe_code)]\n",
            "#![deny(unsafe_code)]\n",
            "/*\n#![forbid(unsafe_code)]\n*/\n",
            "#![doc = \"\n#![forbid(unsafe_code)]\n\"]\n",
            "#![cfg_attr(x, forbid(unsafe_code))]\n",
            "mod a;\n#![forbid(unsafe_code)]\n",
            "#![forbid(unsafe_code)] /* open\n*/\n",
        ] {
            assert!(check_unsafe(&t, bad).is_some(), "{bad}");
        }
        // Tests and benchmarks are crates of their own.
        assert!(check_unsafe(&target("columnite-base", "test"), "fn f() {}").is_some());
        for p in UNSAFE_CRATES {
            assert_eq!(check_unsafe(&target(p, "lib"), ""), None);
            assert!(check_unsafe(&target(p, "proc-macro"), "").is_some());
        }
        let v = check_unsafe(&target("m", "proc-macro"), "#![forbid(unsafe_code)]\n");
        assert!(v.unwrap().0.contains("procedural macro"));
    }

    #[test]
    fn crates_with_unsafe_export_no_macros() {
        let p = Path::new("crates/sys/src/x.rs");
        assert_eq!(check_unsafe_crate(p, "macro_rules! m { () => {} }"), None);
        assert!(check_unsafe_crate(p, "#[macro_export]\nmacro_rules! m {}").is_some());
    }

    #[test]
    fn targets_are_those_of_local_packages() {
        let json = r#"{"packages":[
            {"name":"a","source":null,"targets":[
                {"kind":["lib"],"src_path":"/a/lib.rs"},{"kind":["bench"],"src_path":"/a/b.rs"}]},
            {"name":"libc","source":"registry+x","targets":[{"kind":["lib"],"src_path":"/l"}]}
        ]}"#;
        let t = targets_from_metadata(json).unwrap();
        assert_eq!(t.len(), 2);
        assert_eq!(t[1].package, "a");
        assert_eq!(t[1].kinds, ["bench"]);
        assert_eq!(t[1].root, Path::new("/a/b.rs"));
        for (bad, msg) in [
            ("x", "invalid metadata JSON"),
            ("{}", "`packages`"),
            (r#"{"packages":[{"name":"a"}]}"#, "`targets`"),
            (
                r#"{"packages":[{"name":"a","targets":[{"kind":["lib"]}]}]}"#,
                "`src_path`",
            ),
        ] {
            assert!(
                targets_from_metadata(bad).unwrap_err().contains(msg),
                "{bad}"
            );
        }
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
