// SPDX-License-Identifier: AGPL-3.0-only

//! The `columnite` server: configuration, startup, recovery order and signals.
//!
//! Layer L4. Only argument handling exists so far; the engine arrives in
//! later phases (see `docs/design/03-phase-plan.md`).

#![forbid(unsafe_code)]

use std::process::ExitCode;

/// Text printed by `--help`.
pub const USAGE: &str = "\
columnite — single-node HTAP database (pre-alpha)

USAGE:
    columnite [OPTIONS]

OPTIONS:
    -h, --help       Print this help
    -V, --version    Print the version
";

/// What the command line asks for.
#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    /// Print usage.
    Help,
    /// Print the version.
    Version,
}

/// Parses command-line arguments (without the program name).
///
/// # Errors
/// Returns the offending argument if it is not recognised.
pub fn parse_args<I, S>(args: I) -> Result<Command, String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut cmd = Command::Help;
    for a in args {
        let a: String = a.into();
        cmd = match a.as_str() {
            "-h" | "--help" => Command::Help,
            "-V" | "--version" => Command::Version,
            _ => return Err(a),
        };
    }
    Ok(cmd)
}

/// Runs the server binary and writes its output to `out`.
///
/// # Returns
/// The process exit code: success, or 2 for a usage error.
pub fn run_with<I, S>(args: I, out: &mut dyn std::io::Write) -> ExitCode
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let (text, code) = match parse_args(args) {
        Ok(Command::Help) => (USAGE.to_owned(), ExitCode::SUCCESS),
        Ok(Command::Version) => (
            format!("columnite {}\n", env!("CARGO_PKG_VERSION")),
            ExitCode::SUCCESS,
        ),
        Err(a) => (
            format!("error: unknown argument `{a}`\n\n{USAGE}"),
            ExitCode::from(2),
        ),
    };
    // Nothing useful can be done if stdout is closed.
    let _ = out.write_all(text.as_bytes());
    code
}

/// Entry point used by `main`.
pub fn run<I, S>(args: I) -> ExitCode
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    run_with(args, &mut std::io::stdout().lock())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn out(args: &[&str]) -> (String, ExitCode) {
        let mut buf = Vec::new();
        let code = run_with(args.iter().copied(), &mut buf);
        (String::from_utf8(buf).unwrap(), code)
    }

    #[test]
    fn help_version_and_errors() {
        assert_eq!(out(&[]), (USAGE.to_owned(), ExitCode::SUCCESS));
        assert_eq!(out(&["-h"]).0, USAGE);
        assert!(out(&["--version"]).0.starts_with("columnite 0."));
        assert_eq!(parse_args(["-V"]), Ok(Command::Version));
        let (text, code) = out(&["--bogus"]);
        assert!(text.starts_with("error: unknown argument `--bogus`"));
        assert_eq!(code, ExitCode::from(2));
        assert_eq!(run(["--help"]), ExitCode::SUCCESS);
    }
}
