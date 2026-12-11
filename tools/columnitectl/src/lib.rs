// SPDX-License-Identifier: AGPL-3.0-only

//! `columnitectl`, the Columnite administration tool.
//!
//! Phase 0 ships one real command, `check-config`, which validates a
//! configuration file with the server's own parser
//! ([`columnite_base::config::Config`]) and prints the effective settings. Data
//! directory checks, dumps, backups and gem management arrive with the
//! phases that create those formats (see `docs/design/03-phase-plan.md`).
//!
//! The tool is not part of the engine, so it reads files with `std::fs`
//! directly (rule M2 covers engine crates; see `clippy.toml`).

#![forbid(unsafe_code)]

use std::process::ExitCode;

use columnite_base::config::Config;

/// Text printed by `help`.
pub const USAGE: &str = "\
columnitectl — Columnite administration tool (pre-alpha)

USAGE:
    columnitectl <COMMAND>

COMMANDS:
    check-config <FILE> [--set KEY=VALUE]...
                     Validate a configuration file and print the effective
                     settings; --set applies overrides as the server would
    help             Print this help (also -h, --help)
    version          Print the version (also -V, --version)
";

/// A parsed command line.
#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    /// Print usage.
    Help,
    /// Print the version.
    Version,
    /// Validate a configuration file.
    CheckConfig {
        /// Path of the file.
        path: String,
        /// `KEY=VALUE` overrides, applied in order.
        overrides: Vec<String>,
    },
}

/// Parses the arguments.
///
/// # Arguments
/// * `args` — the command line without the program name.
///
/// # Errors
/// A message describing the first unusable argument.
///
/// # Complexity
/// O(number of arguments).
pub fn parse_args<I, S>(args: I) -> Result<Command, String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut args = args.into_iter().map(Into::into);
    let Some(cmd) = args.next() else {
        return Ok(Command::Help);
    };
    match cmd.as_str() {
        "help" | "-h" | "--help" => Ok(Command::Help),
        "version" | "-V" | "--version" => Ok(Command::Version),
        "check-config" => {
            let mut path = None;
            let mut overrides = Vec::new();
            while let Some(a) = args.next() {
                if a == "--set" {
                    overrides.push(args.next().ok_or("--set needs KEY=VALUE")?);
                } else if a.starts_with('-') {
                    return Err(format!("unknown option `{a}`"));
                } else if path.replace(a).is_some() {
                    return Err("check-config takes one file".to_owned());
                }
            }
            Ok(Command::CheckConfig {
                path: path.ok_or("check-config needs a file")?,
                overrides,
            })
        }
        other => Err(format!("unknown command `{other}`")),
    }
}

/// Validates configuration text and renders the effective settings.
///
/// # Arguments
/// * `text` — contents of the configuration file.
/// * `overrides` — `KEY=VALUE` assignments applied after the file.
///
/// # Returns
/// The effective configuration as a complete file ([`Config::to_toml`]),
/// which the server reads back unchanged.
///
/// # Errors
/// The parser's message, with the line number for errors in the file.
///
/// # Examples
/// ```
/// let out = columnitectl::check_config("[memory]\nlimit = \"1GiB\"\n", &[]).unwrap();
/// assert!(out.contains("[memory]\nlimit = \"1073741824\""));
/// ```
pub fn check_config(text: &str, overrides: &[String]) -> Result<String, String> {
    let mut cfg = Config::from_toml(text).map_err(|e| e.to_string())?;
    for o in overrides {
        cfg.set(o).map_err(|e| format!("--set {o}: {e}"))?;
    }
    Ok(cfg.to_toml())
}

/// Runs a command with the file system and output given explicitly.
///
/// # Arguments
/// * `args` — the command line without the program name.
/// * `read` — reads a file to a string.
/// * `out`, `err` — standard output and error.
///
/// # Returns
/// Success; 1 when the file cannot be read (the `read` error is reported
/// on `err`) or the configuration is invalid; 2 for a usage error.
pub fn run_with<I, S>(
    args: I,
    read: &dyn Fn(&str) -> std::io::Result<String>,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> ExitCode
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    // Nothing useful can be done if stdout or stderr is closed.
    match parse_args(args) {
        Ok(Command::Help) => {
            let _ = out.write_all(USAGE.as_bytes());
            ExitCode::SUCCESS
        }
        Ok(Command::Version) => {
            let _ = writeln!(out, "columnitectl {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Ok(Command::CheckConfig { path, overrides }) => {
            match read(&path)
                .map_err(|e| format!("cannot read {path}: {e}"))
                .and_then(|text| check_config(&text, &overrides))
            {
                Ok(text) => {
                    let _ = out.write_all(text.as_bytes());
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    let _ = writeln!(err, "error: {e}");
                    ExitCode::from(1)
                }
            }
        }
        Err(e) => {
            let _ = write!(err, "error: {e}\n\n{USAGE}");
            ExitCode::from(2)
        }
    }
}

/// Entry point used by `main`: real files, real standard streams.
///
/// # Returns
/// The exit code, as [`run_with`].
#[expect(
    clippy::disallowed_methods,
    reason = "a tool, not the engine (rule M2 scope)"
)]
pub fn run<I, S>(args: I) -> ExitCode
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    run_with(
        args,
        &|p| std::fs::read_to_string(p),
        &mut std::io::stdout().lock(),
        &mut std::io::stderr().lock(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exec(args: &[&str], file: Option<&str>) -> (String, String, ExitCode) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let read = |_: &str| {
            file.map(str::to_owned)
                .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))
        };
        let code = run_with(args.iter().copied(), &read, &mut out, &mut err);
        (
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
            code,
        )
    }

    #[test]
    fn help_and_version() {
        for args in [&[][..], &["help"], &["-h"], &["--help"]] {
            assert_eq!(
                exec(args, None),
                (USAGE.to_owned(), String::new(), ExitCode::SUCCESS)
            );
        }
        for args in [["version"], ["-V"], ["--version"]] {
            assert!(exec(&args, None).0.starts_with("columnitectl 0."));
        }
        assert_eq!(run(["--version"]), ExitCode::SUCCESS);
    }

    #[test]
    fn usage_errors() {
        for (args, msg) in [
            (&["bogus"][..], "unknown command `bogus`"),
            (&["check-config"], "check-config needs a file"),
            (&["check-config", "a", "b"], "check-config takes one file"),
            (&["check-config", "a", "--set"], "--set needs KEY=VALUE"),
            (&["check-config", "--x"], "unknown option `--x`"),
        ] {
            let (out, err, code) = exec(args, None);
            assert!(out.is_empty());
            assert!(err.starts_with(&format!("error: {msg}\n")), "{err}");
            assert_eq!(code, ExitCode::from(2));
        }
    }

    #[test]
    fn check_config_prints_effective_settings() {
        let (out, _, code) = exec(
            &["check-config", "columnite.toml", "--set", "log.level=debug"],
            Some("[memory]\nlimit = \"1GiB\"\n"),
        );
        assert_eq!(code, ExitCode::SUCCESS);
        let expected = Config {
            memory_limit: columnite_base::config::MemoryLimit::Bytes(1 << 30),
            log_level: columnite_base::config::LogLevel::Debug,
            ..Config::default()
        };
        assert_eq!(Config::from_toml(&out), Ok(expected));
        assert!(check_config("", &[]).unwrap().contains("limit = \"auto\""));
        assert_eq!(
            parse_args(["check-config", "f", "--set", "a=b"]),
            Ok(Command::CheckConfig {
                path: "f".to_owned(),
                overrides: vec!["a=b".to_owned()]
            })
        );
    }

    #[test]
    fn check_config_reports_errors() {
        let (_, err, code) = exec(&["check-config", "missing.toml"], None);
        assert!(err.starts_with("error: cannot read missing.toml:"), "{err}");
        assert_eq!(code, ExitCode::from(1));

        let (_, err, code) = exec(&["check-config", "k.toml"], Some("bogus = 1\n"));
        assert!(err.starts_with("error: "), "{err}");
        assert!(err.contains("line 1"), "{err}");
        assert_eq!(code, ExitCode::from(1));

        let (_, err, _) = exec(&["check-config", "k.toml", "--set", "nope=1"], Some(""));
        assert!(err.starts_with("error: --set nope=1:"), "{err}");
    }
}
