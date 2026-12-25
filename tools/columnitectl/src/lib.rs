// SPDX-License-Identifier: AGPL-3.0-only

//! `columnitectl`, the Columnite administration tool.
//!
//! Commands: `check-config` validates a configuration file with the server's
//! own parser ([`columnite_base::config::Config`]); `dump-page` decodes one
//! slot of a page file with the engine's own decoder
//! ([`columnite_buffer::page`]); `dump-wal` lists the records of a WAL segment
//! ([`columnite_wal`]); `dump-manifest` decodes a copy of the manifest
//! ([`columnite_storage::manifest`]); `check` opens a stopped database without
//! changing it and checks every page. Backups and gem management arrive with the phases that create those formats (see
//! `docs/design/05-phase-1-decisions.md`, P1-D12). The dump commands read a
//! stopped database's files and never modify them.
//!
//! The tool is not part of the engine, so it reads files with `std::fs`
//! directly (rule M2 covers engine crates; see `clippy.toml`).

#![forbid(unsafe_code)]

mod check;
mod manifest;
mod wal;

use std::process::ExitCode;

pub use check::{CheckError, check};
pub use manifest::dump_manifest;
pub use wal::dump_wal;

use columnite_base::config::Config;
use columnite_base::id::Slot;
use columnite_buffer::access::Page;
use columnite_buffer::page::{
    FILE_FORMAT, FileHeader, PAGE_SIZE, PageCodec, PageError, PageHeader, check_reserved,
    slot_offset,
};
use columnite_storage::manifest::MANIFEST_SIZE;

/// The most bytes `dump-wal` reads: one more than the largest segment, so
/// that a longer file is reported as having the wrong length.
const MAX_SEGMENT_FILE: usize = (1 << 30) + 1;

/// Text printed by `help`.
pub const USAGE: &str = "\
columnitectl — Columnite administration tool (pre-alpha)

USAGE:
    columnitectl <COMMAND>

COMMANDS:
    check <DIR>      Check a stopped database: recover it in memory as the
                     server would, then read and check every page; never
                     modifies a file. Exit code 3 if it is damaged. Index
                     keys are not compared with the rows' values, nor unique
                     indexes for doubles: that needs the catalog (Phase 2)
    check-config <FILE> [--set KEY=VALUE]...
                     Validate a configuration file and print the effective
                     settings; --set applies overrides as the server would
    dump-manifest <FILE>
                     Decode one copy of the manifest (MANIFEST.a or .b) and
                     say whether it is valid; never modifies the file
    dump-page <FILE> <SLOT> [--cluster-id HEX]
                     Decode one slot of a page file (pages/main.db): the file
                     header for slot 0, otherwise the page header and whether
                     its checksum holds, checked with the cluster ID from the
                     file header unless --cluster-id (32 hex digits) is given;
                     for slot 0 the given ID is compared with the header's;
                     the checksum is not checked if the file has a format this
                     version does not read; never modifies the file, and
                     exits 0 also for a damaged slot
    dump-wal <FILE>  List the intact records of one WAL segment (wal/*.wal), also
                     those after damage; never modifies the file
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
    /// Check a data directory.
    Check {
        /// Path of the directory.
        path: String,
    },
    /// Validate a configuration file.
    CheckConfig {
        /// Path of the file.
        path: String,
        /// `KEY=VALUE` overrides, applied in order.
        overrides: Vec<String>,
    },
    /// Decode a copy of the manifest.
    DumpManifest {
        /// Path of the file.
        path: String,
    },
    /// Decode one slot of a page file.
    DumpPage {
        /// Path of the page file.
        path: String,
        /// Page slot, or `None` for slot 0, the file header.
        slot: Option<Slot>,
        /// Cluster ID to check with instead of the file header's.
        cluster_id: Option<[u8; 16]>,
    },
    /// List the records of a WAL segment.
    DumpWal {
        /// Path of the segment file.
        path: String,
    },
}

/// Parses 32 hexadecimal digits.
fn parse_cluster_id(hex: &str) -> Option<[u8; 16]> {
    // Checked first: `from_str_radix` would also take a sign.
    if hex.len() != 32 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut id = [0u8; 16];
    for (i, b) in id.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(id)
}

/// Lower-case hexadecimal.
fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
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
        "dump-page" => {
            let mut rest = Vec::new();
            let mut cluster_id = None;
            while let Some(a) = args.next() {
                if a == "--cluster-id" {
                    let v = args.next().ok_or("--cluster-id needs a value")?;
                    cluster_id =
                        Some(parse_cluster_id(&v).ok_or_else(|| {
                            format!("dump-page: `{v}` is not 32 hexadecimal digits")
                        })?);
                } else if a.starts_with('-') {
                    return Err(format!("unknown option `{a}`"));
                } else {
                    rest.push(a);
                }
            }
            let [path, slot] = rest.as_slice() else {
                return Err("dump-page needs FILE and SLOT".to_owned());
            };
            let raw: u64 = slot
                .parse()
                .map_err(|_| format!("dump-page: `{slot}` is not a slot number"))?;
            let slot = match (raw, Slot::new(raw)) {
                (0, _) => None,
                (_, Some(s)) => Some(s),
                _ => {
                    return Err(format!(
                        "dump-page: slot {raw} is beyond the last slot, {}",
                        Slot::MAX
                    ));
                }
            };
            Ok(Command::DumpPage {
                path: path.clone(),
                slot,
                cluster_id,
            })
        }
        "check" => match (args.next(), args.next()) {
            (Some(a), _) if a.starts_with('-') => Err(format!("unknown option `{a}`")),
            (Some(path), None) => Ok(Command::Check { path }),
            _ => Err("check needs one DIR".to_owned()),
        },
        "dump-manifest" | "dump-wal" => match (args.next(), args.next()) {
            (Some(a), _) if a.starts_with('-') => Err(format!("unknown option `{a}`")),
            (Some(path), None) if cmd == "dump-wal" => Ok(Command::DumpWal { path }),
            (Some(path), None) => Ok(Command::DumpManifest { path }),
            _ => Err(format!("{cmd} needs one FILE")),
        },
        other => Err(format!("unknown command `{other}`")),
    }
}

/// Renders one slot of a page file.
///
/// # Arguments
/// * `slot` - the page slot, or `None` for slot 0, the file header.
/// * `bytes` - the slot's bytes; shorter than a page if the file ends inside
///   it.
/// * `codec` - the codec of the page's database (for slot 0, only its cluster
///   ID is compared with the header's), or why
///   there is none; without it the checksum cannot be checked.
///
/// # Returns
/// One `key: value` line per field. A slot that fails verification is still
/// described as far as its bytes allow, with the failure on the `status`
/// line; this is a diagnosis tool.
///
/// # Examples
/// ```
/// let slot = columnite_base::id::Slot::new(3);
/// let out = columnitectl::dump_page(slot, &[], &Err("unused".into()));
/// assert_eq!(out, "slot: 3\nnote: unused\nstatus: past the end of the file\n");
/// ```
pub fn dump_page(slot: Option<Slot>, bytes: &[u8], codec: &Result<PageCodec, String>) -> String {
    use std::fmt::Write as _;
    let mut out = format!("slot: {}\n", slot.map_or(0, Slot::get));
    if bytes.len() != PAGE_SIZE {
        short_slot(&mut out, slot, bytes, codec);
        return out;
    }
    let Some(slot) = slot else {
        match FileHeader::decode(bytes) {
            Ok(h) => {
                let id = hex(&h.cluster_id);
                let status = match codec {
                    Ok(c) if c.cluster_id() != h.cluster_id => "file header of another database",
                    _ => "ok",
                };
                let _ = writeln!(out, "kind: file header\ncluster_id: {id}\nstatus: {status}");
            }
            Err(e) => {
                let _ = writeln!(out, "kind: file header\nstatus: {e}");
            }
        }
        return out;
    };
    if bytes.iter().all(|&b| b == 0) {
        // Needs no codec, but a file of another format may have no slot here.
        if let Err(why) = codec {
            let _ = writeln!(out, "note: {why}");
        }
        let _ = writeln!(out, "status: {}", PageError::NeverWritten);
        return out;
    }
    let checksum = match codec {
        Ok(c) => {
            let _ = writeln!(out, "cluster_id: {}", hex(&c.cluster_id()));
            c.verify_checksum(slot, bytes).map_err(|e| match e {
                PageError::Checksum { .. } => {
                    format!("{e} (damaged, or written by another database or to another slot)")
                }
                e => e.to_string(),
            })
        }
        Err(why) => Err(format!("checksum not checked: {why}")),
    };
    let header = PageHeader::read_from(bytes);
    match &header {
        Ok(h) => {
            let _ = write!(
                out,
                "type: {} ({})\nflags: {:#04x}\nformat: {}\npage_lsn: {}\npage_id: {}\n\
                 owner: {:?}\ncount: {}\nfree: {}\n",
                h.page_type.name(),
                h.page_type as u8,
                h.flags,
                h.format,
                h.page_lsn,
                h.page_id,
                h.owner.kind(),
                h.count,
                h.free
            );
        }
        Err(e) if checksum.is_ok() || codec.is_err() => {
            let _ = writeln!(out, "header: {e}");
            if let (PageError::UnknownFormat { page_type, format }, Some(page)) =
                (e, Page::from_bytes(bytes))
            {
                // The header is the same in all formats of a type.
                let owner = match columnite_buffer::page::Owner::from_raw(page.owner()) {
                    Some(owner) => format!("{:?}", owner.kind()),
                    None => format!("{:#x}", page.owner()),
                };
                let _ = write!(
                    out,
                    "type: {} ({})\nflags: {:#04x}\nformat: {format}\npage_lsn: {}\npage_id: {}\n\
                     owner: {owner}\ncount: {}\nfree: {}\n",
                    page_type.name(),
                    *page_type as u8,
                    page.flags(),
                    page.page_lsn(),
                    page.page_id(),
                    page.count(),
                    page.free()
                );
            }
        }
        Err(_) => {}
    }
    // With a codec, the status line says it if the checksum holds.
    let reserved = check_reserved(bytes);
    if let (Err(_), Err(e)) = (codec, &reserved) {
        let _ = writeln!(out, "note: {e}; format {FILE_FORMAT} requires zeros");
    }
    // `ok` only for what the engine would accept, apart from the page ID,
    // which only the mapping knows.
    let status = match (checksum, reserved.and(header.map(|_| ()))) {
        (Ok(()), Ok(())) => "ok".to_owned(),
        (Err(e), _) => e,
        // Format 0 was never issued: damage, not a newer release (review 11B).
        (Ok(()), Err(e)) if matches!(e, PageError::UnknownFormat { .. }) && !e.is_unsupported() => {
            format!("damaged: {e}")
        }
        (Ok(()), Err(e)) => e.to_string(),
    };
    let _ = writeln!(out, "status: {status}");
    out
}

/// The verdict on a slot that is not 16384 bytes long: past the end of the
/// file, a newer format's slot 0, or truncated; with slot 0's verdict first
/// for any other slot, since a file of another format may have smaller
/// pages.
fn short_slot(
    out: &mut String,
    slot: Option<Slot>,
    bytes: &[u8],
    codec: &Result<PageCodec, String>,
) {
    use std::fmt::Write as _;
    let status = if bytes.is_empty() {
        "past the end of the file".to_owned()
    } else if let (None, Err(e @ PageError::UnknownFileFormat(_))) =
        (slot, FileHeader::decode(bytes))
    {
        // A newer format may have smaller pages.
        e.to_string()
    } else {
        format!("truncated: {} of {PAGE_SIZE} bytes", bytes.len())
    };
    if slot.is_some()
        && let Err(why) = codec
    {
        let _ = writeln!(out, "note: {why}");
    }
    let _ = writeln!(out, "status: {status}");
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

/// Reads a whole file (`None`) or at most `len` bytes from `offset`.
pub type ReadFn<'a> = dyn Fn(&str, Option<(u64, usize)>) -> std::io::Result<Vec<u8>> + 'a;

/// Runs a command with the file system and output given explicitly.
///
/// # Arguments
/// * `args` — the command line without the program name.
/// * `read` — reads a file: all of it for `None`, or at most `len` bytes from
///   `offset` for `Some((offset, len))` (fewer at the end of the file).
/// * `out`, `err` — standard output and error.
///
/// # Returns
/// Success; 1 when the file cannot be read (the `read` error is reported
/// on `err`), the configuration is invalid or a database cannot be checked; 2
/// for a usage error; 3 if `check` finds a database damaged (the `dump-*`
/// commands report damage and exit 0). `check` reads the directory
/// itself, without `read`.
pub fn run_with<I, S>(
    args: I,
    read: &ReadFn<'_>,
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
        Ok(Command::Check { path }) => run_check(&path, out, err),
        Ok(Command::CheckConfig { path, overrides }) => {
            // A configuration is small: one byte more tells a larger file
            // without reading it all (broad review B2).
            match read(&path, Some((0, CONFIG_LIMIT + 1)))
                .map_err(|e| format!("cannot read {path}: {e}"))
                .and_then(|b| match b.len() {
                    0..=CONFIG_LIMIT => Ok(b),
                    _ => Err(format!("{path} is larger than 64 KiB")),
                })
                .and_then(|b| String::from_utf8(b).map_err(|_| format!("{path} is not UTF-8")))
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
        Ok(Command::DumpPage {
            path,
            slot,
            cluster_id,
        }) => {
            let bytes = read(&path, Some((slot.map_or(0, slot_offset), PAGE_SIZE)))
                .map_err(|e| format!("cannot read {path}: {e}"));
            let codec = || {
                if slot.is_none() {
                    // Only compared with the header's own ID.
                    return cluster_id
                        .map(PageCodec::new)
                        .ok_or_else(|| "slot 0".to_owned());
                }
                let header = match read(&path, Some((0, PAGE_SIZE))) {
                    Ok(b) => {
                        FileHeader::decode(&b).map_err(|e| (e.is_unsupported(), e.to_string()))
                    }
                    Err(e) => Err((false, e.to_string())),
                };
                match (header, cluster_id) {
                    // Intact but newer: this release's rules say nothing
                    // about its pages, whatever the cluster ID.
                    (Err((true, e)), _) => Err(format!(
                        "{e}; fields shown as in page file format {FILE_FORMAT}"
                    )),
                    (_, Some(id)) => Ok(PageCodec::new(id)),
                    (Ok(h), None) => Ok(PageCodec::new(h.cluster_id)),
                    (Err((_, e)), None) => {
                        Err(format!("file header unusable ({e}); pass --cluster-id"))
                    }
                }
            };
            match bytes {
                Ok(b) => {
                    let _ = out.write_all(dump_page(slot, &b, &codec()).as_bytes());
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    let _ = writeln!(err, "error: {e}");
                    ExitCode::from(1)
                }
            }
        }
        // One byte more than a copy, so that a longer file is noticed.
        Ok(Command::DumpManifest { path }) => match read(&path, Some((0, MANIFEST_SIZE + 1))) {
            Ok(b) => {
                let _ = out.write_all(dump_manifest(&b).as_bytes());
                ExitCode::SUCCESS
            }
            Err(e) => {
                let _ = writeln!(err, "error: cannot read {path}: {e}");
                ExitCode::from(1)
            }
        },
        Ok(Command::DumpWal { path }) => match read(&path, Some((0, MAX_SEGMENT_FILE))) {
            Ok(b) => {
                let _ = dump_wal(&b, out);
                ExitCode::SUCCESS
            }
            Err(e) => {
                let _ = writeln!(err, "error: cannot read {path}: {e}");
                ExitCode::from(1)
            }
        },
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
pub fn run<I, S>(args: I) -> ExitCode
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    run_with(
        args,
        &read_file,
        &mut std::io::stdout().lock(),
        &mut std::io::stderr().lock(),
    )
}

/// Runs `check` and tells its result.
fn run_check(path: &str, out: &mut dyn std::io::Write, err: &mut dyn std::io::Write) -> ExitCode {
    match check(path) {
        Ok(text) => {
            let _ = out.write_all(text.as_bytes());
            ExitCode::SUCCESS
        }
        Err(CheckError::Unable(e)) => {
            let _ = writeln!(err, "error: {e}");
            ExitCode::from(1)
        }
        Err(CheckError::Damaged(e)) => {
            let _ = writeln!(out, "{e}\nstatus: damaged");
            ExitCode::from(3)
        }
    }
}

/// Reads a whole file or a range of it (see [`run_with`]).
/// The largest configuration file that `check-config` reads.
const CONFIG_LIMIT: usize = 64 << 10;

#[expect(
    clippy::disallowed_methods,
    reason = "a tool, not the engine (rule M2 scope)"
)]
fn read_file(path: &str, range: Option<(u64, usize)>) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let Some((offset, len)) = range else {
        return std::fs::read(path);
    };
    let mut f = std::fs::File::open(path)?;
    // Sized from the file, one byte over so that a longer file shows: the
    // buffer never doubles past the cap (review 3B).
    let size = f.metadata()?.len().saturating_sub(offset).saturating_add(1);
    f.seek(SeekFrom::Start(offset))?;
    let mut buf = Vec::with_capacity(usize::try_from(size).map_or(len, |s| s.min(len)));
    f.take(len as u64).read_to_end(&mut buf)?;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exec(args: &[&str], file: Option<&str>) -> (String, String, ExitCode) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let read = |_: &str, _: Option<(u64, usize)>| {
            file.map(|f| f.as_bytes().to_vec())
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
            (&["dump-wal"], "dump-wal needs one FILE"),
            (&["dump-wal", "a", "b"], "dump-wal needs one FILE"),
            (&["dump-wal", "--x"], "unknown option `--x`"),
            (&["dump-manifest"], "dump-manifest needs one FILE"),
            (&["dump-manifest", "--x"], "unknown option `--x`"),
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

        let (_, err, code) = exec(&["dump-wal", "gone"], None);
        assert!(err.starts_with("error: cannot read gone:"), "{err}");
        assert_eq!(code, ExitCode::from(1));
        let (out, _, code) = exec(&["dump-wal", "f"], Some("short"));
        assert!(out.starts_with("status: "), "{out}");
        assert_eq!(code, ExitCode::SUCCESS);

        let (_, err, code) = exec(&["check-config", "k.toml"], Some("bogus = 1\n"));
        assert!(err.starts_with("error: "), "{err}");
        assert!(err.contains("line 1"), "{err}");
        assert_eq!(code, ExitCode::from(1));

        let (_, err, _) = exec(&["check-config", "k.toml", "--set", "nope=1"], Some(""));
        assert!(err.starts_with("error: --set nope=1:"), "{err}");

        // Larger than a configuration can be (broad review B2).
        let large = "#".repeat(CONFIG_LIMIT + 1);
        let (_, err, code) = exec(&["check-config", "k.toml"], Some(&large));
        assert_eq!(err, "error: k.toml is larger than 64 KiB\n");
        assert_eq!(code, ExitCode::from(1));
    }

    /// Reading a file asks for no more than it was given (broad review B2).
    #[test]
    #[expect(clippy::disallowed_methods, reason = "tests of a tool use real files")]
    fn a_range_reads_at_most_its_length() {
        let dir = std::env::temp_dir().join(format!("columnitectl-range-{}", std::process::id()));
        std::fs::write(&dir, vec![7_u8; 100]).unwrap();
        let path = dir.to_str().unwrap();
        assert_eq!(read_file(path, Some((10, 20))).unwrap(), vec![7_u8; 20]);
        assert_eq!(read_file(path, Some((90, 20))).unwrap(), vec![7_u8; 10]);
        std::fs::remove_file(&dir).unwrap();
    }
}

#[cfg(test)]
mod dump_tests {
    use super::*;
    use columnite_base::id::{Lsn, PageId, TableId};
    use columnite_buffer::page::{Owner, PageType};

    const ID: [u8; 16] = [0xAB; 16];

    fn seal(page: &mut [u8]) {
        PageCodec::new(ID).seal(Slot::MIN, page);
    }

    fn exec_bytes(args: &[&str], file: &[u8]) -> (String, String, ExitCode) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let read = |_: &str, range: Option<(u64, usize)>| {
            let (off, len) = range.unwrap_or((0, file.len()));
            let start = usize::try_from(off).unwrap().min(file.len());
            Ok(file[start..(start + len).min(file.len())].to_vec())
        };
        let code = run_with(args.iter().copied(), &read, &mut out, &mut err);
        (
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
            code,
        )
    }

    fn file() -> Vec<u8> {
        let mut f = FileHeader { cluster_id: ID }.encode();
        let mut page = vec![0u8; PAGE_SIZE];
        let mut h = PageHeader::new(
            PageType::BtreeLeaf,
            PageId::new(9),
            Owner::table(TableId::new(3)).unwrap(),
        );
        h.page_lsn = Lsn::new(4096);
        h.count = 2;
        h.write_to(&mut page);
        seal(&mut page);
        f.extend_from_slice(&page);
        f
    }

    #[test]
    fn dumps_the_file_header_and_a_page() {
        let f = file();
        let (out, _, code) = exec_bytes(&["dump-page", "main.db", "0"], &f);
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(out.contains("kind: file header"), "{out}");
        assert!(
            out.contains(&format!("cluster_id: {}", "ab".repeat(16))),
            "{out}"
        );
        assert!(out.ends_with("status: ok\n"), "{out}");
        let (out, _, _) = exec_bytes(&["dump-page", "main.db", "1"], &f);
        for line in [
            "slot: 1",
            "type: btree-leaf (4)",
            "page_lsn: 4096",
            "page_id: 9",
            "owner: Table(TableId(3))",
            "count: 2",
            "status: ok",
        ] {
            assert!(out.contains(line), "{line} missing in {out}");
        }
        // The same page checked as another database's, or with the right
        // ID given explicitly.
        let other = "cd".repeat(16);
        let (out, _, _) = exec_bytes(&["dump-page", "main.db", "1", "--cluster-id", &other], &f);
        assert!(out.contains("type: btree-leaf"), "{out}");
        assert!(out.contains("another database or to another slot"), "{out}");
        let mine = "AB".repeat(16);
        let (out, _, _) = exec_bytes(&["dump-page", "--cluster-id", &mine, "main.db", "1"], &f);
        assert!(out.ends_with("status: ok\n"), "{out}");
    }

    #[test]
    fn a_damaged_file_header_leaves_the_checksum_unchecked() {
        let mut f = file();
        f[0] = 0;
        let (out, _, code) = exec_bytes(&["dump-page", "main.db", "1"], &f);
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(out.contains("type: btree-leaf"), "{out}");
        assert!(
            out.contains("status: checksum not checked: file header unusable"),
            "{out}"
        );
        // A header error is still shown when the checksum is unchecked.
        f[PAGE_SIZE + 4] = 6;
        let (out, _, _) = exec_bytes(&["dump-page", "main.db", "1"], &f);
        assert!(out.contains("header: invalid page type 6"), "{out}");
        // A file that cannot be read at slot 0 at all.
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let read = |_: &str, range: Option<(u64, usize)>| match range {
            Some((0, _)) => Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
            _ => Ok(file()[PAGE_SIZE..].to_vec()),
        };
        run_with(["dump-page", "f", "1"], &read, &mut out, &mut err);
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.contains("file header unusable (permission denied"),
            "{out}"
        );
    }

    #[test]
    fn reports_damage_without_failing() {
        let mut f = file();
        f[PAGE_SIZE + 100] ^= 1;
        let (out, _, code) = exec_bytes(&["dump-page", "main.db", "1"], &f);
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(out.contains("type: btree-leaf"), "{out}");
        assert!(out.contains("status: checksum mismatch"), "{out}");
        // A damaged type byte with a bad checksum: only the status line.
        f[PAGE_SIZE + 4] = 0;
        let (out, _, _) = exec_bytes(&["dump-page", "main.db", "1"], &f);
        assert!(
            !out.contains("type:") && out.contains("status: checksum"),
            "{out}"
        );
        // A sealed page with a reserved type: the header error is shown.
        let mut f = file();
        f[PAGE_SIZE + 4] = 6;
        seal(&mut f[PAGE_SIZE..]);
        let (out, _, _) = exec_bytes(&["dump-page", "main.db", "1"], &f);
        assert!(
            out.contains("header: invalid page type 6\nstatus: invalid page type 6"),
            "{out}"
        );
        // Damaged file header.
        let mut f = file();
        f[0] = 0;
        let (out, _, _) = exec_bytes(&["dump-page", "main.db", "0"], &f);
        assert!(out.contains("status: not a Columnite page file"), "{out}");
    }

    #[test]
    fn short_files_and_bad_arguments() {
        let f = file();
        let (out, _, _) = exec_bytes(&["dump-page", "main.db", "5"], &f);
        assert!(out.ends_with("status: past the end of the file\n"), "{out}");
        let (out, _, _) = exec_bytes(&["dump-page", "main.db", "1"], &f[..PAGE_SIZE + 10]);
        assert!(out.contains("truncated: 10 of 16384 bytes"), "{out}");
        // A newer format with smaller pages, in a file shorter than a slot.
        let mut newer = f[..12_288].to_vec();
        newer[8..12].copy_from_slice(&3u32.to_le_bytes());
        let crc = columnite_base::crc32c::crc32c(&newer[..32]);
        newer[32..36].copy_from_slice(&crc.to_le_bytes());
        let (out, _, _) = exec_bytes(&["dump-page", "main.db", "0"], &newer);
        assert!(out.contains("status: unknown page file format 3"), "{out}");
        // The last slot is valid; the next one is not a slot.
        let (out, _, _) = exec_bytes(&["dump-page", "main.db", "4294967295"], &f);
        assert!(out.ends_with("status: past the end of the file\n"), "{out}");
        for (args, msg) in [
            (
                &["dump-page", "main.db"][..],
                "dump-page needs FILE and SLOT",
            ),
            (&["dump-page", "main.db", "x"], "`x` is not a slot number"),
            (
                &["dump-page", "main.db", "4294967296"],
                "slot 4294967296 is beyond the last slot, 4294967295",
            ),
            (
                &["dump-page", "main.db", "1", "--cluster-id"],
                "--cluster-id needs a value",
            ),
            (
                &["dump-page", "main.db", "1", "--cluster-id", "abc"],
                "not 32 hexadecimal",
            ),
            (
                &[
                    "dump-page",
                    "main.db",
                    "1",
                    "--cluster-id",
                    &"zz".repeat(16),
                ],
                "not 32 hexadecimal",
            ),
            (
                &["dump-page", "main.db", "1", "--cluster-id", &"é".repeat(16)],
                "not 32 hexadecimal",
            ),
            (
                &["dump-page", "main.db", "1", "--bogus"],
                "unknown option `--bogus`",
            ),
        ] {
            let (_, err, code) = exec_bytes(args, &f);
            assert!(err.contains(msg), "{err}");
            assert_eq!(code, ExitCode::from(2));
        }
        let (_, err, code) = exec_bytes(&["check-config", "c.toml"], &[0xFF]);
        assert!(err.contains("not UTF-8"), "{err}");
        assert_eq!(code, ExitCode::from(1));
    }

    #[test]
    #[expect(clippy::disallowed_methods, reason = "tests of a tool use real files")]
    fn real_files() {
        let dir = std::env::temp_dir().join(format!("columnitectl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("main.db");
        std::fs::write(&path, file()).unwrap();
        let p = path.to_str().unwrap();
        assert_eq!(read_file(p, Some((PAGE_SIZE as u64, 4))).unwrap().len(), 4);
        assert_eq!(read_file(p, None).unwrap().len(), 2 * PAGE_SIZE);
        assert_eq!(run(["dump-page", p, "1"]), ExitCode::SUCCESS);
        assert!(read_file(&dir.join("missing").to_string_lossy(), Some((0, 1))).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn dump_manifest_reads_one_byte_more_than_a_copy() {
        use columnite_storage::manifest::Manifest;
        use columnite_wal::scan::Anchor;
        use columnite_wal::segment::{Geometry, LogId};
        let geometry = Geometry::DEFAULT;
        let copy = Manifest {
            log: LogId {
                cluster_id: ID,
                timeline: 1,
                geometry,
            },
            sequence: 1,
            anchor: Anchor::new_log(geometry.segment_start(1).unwrap()),
        };
        let args = ["dump-manifest", "data/MANIFEST.a"];
        let mut file = copy.encode();
        let (out, _, code) = exec_bytes(&args, &file);
        assert!(out.ends_with("status: ok\n"), "{out}");
        assert_eq!(code, ExitCode::SUCCESS);
        file.resize(1 << 20, 0);
        let (out, _, _) = exec_bytes(&args, &file);
        assert_eq!(
            out,
            "status: unusable: wrong length: more than 4096 bytes\n"
        );
        let missing = |_: &str, _| Err(std::io::ErrorKind::NotFound.into());
        let mut err = Vec::new();
        let code = run_with(args, &missing, &mut Vec::new(), &mut err);
        assert!(err.starts_with(b"error: cannot read data/MANIFEST.a"));
        assert_eq!(code, ExitCode::from(1));
    }

    /// Verifies that `dump-manifest` reads at most `MANIFEST_SIZE + 1` bytes
    /// even on huge files, still refuses a newer format of arbitrary length
    /// whose bytes `12..32` and `36..` were redefined, and never modifies a
    /// read-only file on disk.
    #[test]
    #[expect(clippy::disallowed_methods, reason = "tests of a tool use real files")]
    fn dump_manifest_bounded_read_future_format_and_readonly() {
        use columnite_base::crc32c::crc32c;
        use columnite_storage::manifest::Manifest;
        use columnite_wal::scan::Anchor;
        use columnite_wal::segment::{Geometry, LogId};
        use std::cell::RefCell;

        let geometry = Geometry::new(128 << 10).unwrap();
        let start = geometry.segment_start(1).unwrap();
        let make = |sequence: u64| Manifest {
            log: LogId {
                cluster_id: ID,
                timeline: 1,
                geometry,
            },
            sequence,
            anchor: Anchor::new_log(start),
        };

        // 1. Spy on the exact byte range requested for a huge file of this format
        //    and one of a newer format (whose bytes 12..32 and 36.. differ).
        let mut huge_ours = make(1).encode();
        huge_ours.resize(2 << 20, 0xEE);

        let mut huge_newer = vec![0xCC; 2 << 20];
        huge_newer[..8].copy_from_slice(b"CLMNMNFT");
        huge_newer[8..12].copy_from_slice(&3u32.to_le_bytes());
        huge_newer[12..32].fill(0x99); // redefined in the newer format
        let hcrc = crc32c(&huge_newer[..32]);
        huge_newer[32..36].copy_from_slice(&hcrc.to_le_bytes());

        for (blob, expected) in [
            (
                &huge_ours[..],
                "status: unusable: wrong length: more than 4096 bytes\n",
            ),
            (
                &huge_newer[..],
                "status: refused: manifest format 3 is not supported\n",
            ),
            (
                &huge_newer[..36],
                "status: refused: manifest format 3 is not supported\n",
            ),
        ] {
            let calls = RefCell::new(Vec::new());
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let read = |_: &str, range: Option<(u64, usize)>| {
                calls.borrow_mut().push(range);
                let (off, len) = range.unwrap();
                let s = usize::try_from(off).unwrap().min(blob.len());
                Ok(blob[s..(s + len).min(blob.len())].to_vec())
            };
            let code = run_with(
                ["dump-manifest", "dir/MANIFEST.a"],
                &read,
                &mut out,
                &mut err,
            );
            assert_eq!(code, ExitCode::SUCCESS);
            assert!(err.is_empty());
            assert_eq!(calls.into_inner(), vec![Some((0, MANIFEST_SIZE + 1))]);
            assert_eq!(String::from_utf8(out).unwrap(), expected);
        }

        // 2. Read-only (0o444) real file on disk is inspected without modification.
        let dir = std::env::temp_dir().join(format!("columnitectl-mnft-ro-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("MANIFEST.a");
        let _ = std::fs::remove_file(&path);
        let bytes = make(1).encode();
        std::fs::write(&path, &bytes).unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&path, perms.clone()).unwrap();
        let code = run(["dump-manifest", path.to_str().unwrap()]);
        let after = std::fs::read(&path).unwrap();
        #[allow(clippy::permissions_set_readonly_false)]
        {
            perms.set_readonly(false);
        }
        let _ = std::fs::set_permissions(&path, perms);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(after, bytes);
    }

    // From the S4 lens B review (Gemini).
    #[test]
    #[expect(clippy::disallowed_methods, reason = "tests of a tool use real files")]
    fn dump_page_io_isolation_readonly_and_damage_status() {
        use std::cell::RefCell;

        // Build a 4-slot file (slot 0 header + slots 1..=3).
        let mut f = FileHeader { cluster_id: ID }.encode();
        for slot in 1u64..=3 {
            let mut p = vec![0u8; PAGE_SIZE];
            PageHeader::new(PageType::HotRow, PageId::new(slot * 10), Owner::SYSTEM)
                .write_to(&mut p);
            PageCodec::new(ID).seal(Slot::new(slot).unwrap(), &mut p);
            f.extend_from_slice(&p);
        }

        // Spy on every read range requested by `dump-page`.
        let run_spy = |args: &[&str]| -> (String, Vec<Option<(u64, usize)>>) {
            let calls = RefCell::new(Vec::new());
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let read = |_: &str, range: Option<(u64, usize)>| {
                calls.borrow_mut().push(range);
                let (off, len) = range.unwrap_or((0, f.len()));
                let start = usize::try_from(off).unwrap().min(f.len());
                Ok(f[start..(start + len).min(f.len())].to_vec())
            };
            let code = run_with(args.iter().copied(), &read, &mut out, &mut err);
            assert_eq!(code, ExitCode::SUCCESS);
            assert!(err.is_empty());
            (String::from_utf8(out).unwrap(), calls.into_inner())
        };

        // Slot 0: reads ONLY slot 0 once; never reads whole file (`None`) or other slots.
        let (out0, calls0) = run_spy(&["dump-page", "main.db", "0"]);
        assert!(out0.ends_with("status: ok\n"), "{out0}");
        assert_eq!(calls0, vec![Some((0, PAGE_SIZE))]);

        // Slot 2 without --cluster-id: reads ONLY slot 2 and slot 0.
        let (out2, calls2) = run_spy(&["dump-page", "main.db", "2"]);
        assert!(out2.ends_with("status: ok\n"), "{out2}");
        assert_eq!(
            calls2,
            vec![
                Some((2 * PAGE_SIZE as u64, PAGE_SIZE)),
                Some((0, PAGE_SIZE))
            ]
        );

        // Slot 3 with --cluster-id: slot 0 is still read, for the file format.
        let hex_id = "ab".repeat(16);
        let (out3, calls3) = run_spy(&["dump-page", "main.db", "3", "--cluster-id", &hex_id]);
        assert!(out3.ends_with("status: ok\n"), "{out3}");
        assert_eq!(
            calls3,
            vec![
                Some((3 * PAGE_SIZE as u64, PAGE_SIZE)),
                Some((0, PAGE_SIZE))
            ]
        );

        // Never writes: succeeds against a read-only (0o444) file on disk, bytes unchanged.
        let dir = std::env::temp_dir().join(format!("columnitectl-ro-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("readonly.db");
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, &f).unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&path, perms.clone()).unwrap();
        let code = run(["dump-page", path.to_str().unwrap(), "2"]);
        let after = std::fs::read(&path).unwrap();
        #[allow(clippy::permissions_set_readonly_false)]
        {
            perms.set_readonly(false);
        }
        let _ = std::fs::set_permissions(&path, perms);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(after, f);

        // Never reports `status: ok` on future versions, reserved types or bad owners.
        let codec = Ok(PageCodec::new(ID));
        for bad_mutate in [
            |p: &mut [u8]| p[4] = 6, // reserved overflow type
            |p: &mut [u8]| p[6..8].copy_from_slice(&9u16.to_le_bytes()), // future format
            |p: &mut [u8]| p[24..28].copy_from_slice(&0x8000_0000u32.to_le_bytes()), // bad owner
        ] {
            let mut p = f[PAGE_SIZE..2 * PAGE_SIZE].to_vec();
            bad_mutate(&mut p);
            PageCodec::new(ID).seal(Slot::MIN, &mut p);
            let rendered = dump_page(Some(Slot::MIN), &p, &codec);
            assert!(
                !rendered.ends_with("status: ok\n"),
                "damaged page reported as ok:\n{rendered}"
            );
        }
    }

    // ---- From the S4 lens B follow-up reviews ----

    /// An intact file of a newer format, read with `--cluster-id`: a page must
    /// not be called `ok` or corrupt by this release's rules without a word
    /// about the file format.
    #[test]
    fn newer_file_with_cluster_id_is_not_interpreted_silently() {
        let mut f = file();
        f[8] = 3;
        let crc = columnite_base::crc32c::crc32c(&f[..32]);
        f[32..36].copy_from_slice(&crc.to_le_bytes());
        f[PAGE_SIZE + 4] = 6; // an overflow page, say, introduced by format 3
        seal(&mut f[PAGE_SIZE..]);
        let id = "ab".repeat(16);
        let (out, _, _) = exec_bytes(&["dump-page", "main.db", "1", "--cluster-id", &id], &f);
        assert!(out.contains("file format 3"), "{out}");
    }

    /// `+a` is not two hexadecimal digits.
    #[test]
    fn cluster_id_takes_only_hex_digits() {
        assert_eq!(parse_cluster_id(&"0a".repeat(16)), Some([10; 16]));
        assert_eq!(parse_cluster_id(&"+a".repeat(16)), None);
    }

    /// "Never written" needs no cluster ID, so an unusable file header must
    /// not turn an empty slot into one with a damaged type.
    #[test]
    fn empty_slot_is_never_written_without_a_codec() {
        let out = dump_page(Some(Slot::MIN), &[0; PAGE_SIZE], &Err("x".into()));
        assert!(out.contains("never written"), "{out}");
    }

    /// A set reserved byte: never `ok`, and the header is shown whether the
    /// checksum holds, fails or cannot be checked (a newer file, which may use
    /// the bytes).
    #[test]
    fn reserved_bytes_are_reported_with_the_header() {
        let mut good = file();
        good[2 * PAGE_SIZE - 64] = 1;
        let mut msg = ID.to_vec();
        msg.extend_from_slice(&1u64.to_le_bytes());
        msg.extend_from_slice(&good[PAGE_SIZE + 4..]);
        let crc = columnite_base::crc32c::crc32c(&msg);
        good[PAGE_SIZE..PAGE_SIZE + 4].copy_from_slice(&crc.to_le_bytes());
        let mut damaged = good.clone();
        damaged[PAGE_SIZE + 100] ^= 1;
        let mut newer = good.clone();
        newer[8] = 3;
        let crc = columnite_base::crc32c::crc32c(&newer[..32]);
        newer[32..36].copy_from_slice(&crc.to_le_bytes());
        for (f, status) in [
            (
                good,
                "status: reserved bytes at the end of the page are not zero\n",
            ),
            (damaged, "status: checksum mismatch"),
            (newer, "status: checksum not checked: "),
        ] {
            let (out, _, _) = exec_bytes(&["dump-page", "f", "1"], &f);
            assert!(out.contains(status), "{out}");
            assert!(out.contains("type: btree-leaf (4)\n"), "{out}");
            assert!(out.contains("page_id: 9\n"), "{out}");
        }
    }

    /// Slot 0 of another database is not `ok` for the ID the user gave.
    #[test]
    fn slot_zero_is_compared_with_the_given_cluster_id() {
        let other = "cd".repeat(16);
        let (out, _, _) = exec_bytes(&["dump-page", "f", "0", "--cluster-id", &other], &file());
        assert!(!out.ends_with("status: ok\n"), "{out}");
    }

    /// Any file whose slot 0 is intact but not readable by this release: no
    /// page verdict, with or without an ID, for pages valid and invalid by the
    /// rules of this format. A damaged slot 0 still honours the given ID.
    #[test]
    fn unsupported_header_never_yields_a_page_verdict() {
        let id = "ab".repeat(16);
        let with = ["dump-page", "f", "1", "--cluster-id", &id];
        for (at, v) in [(8, 3u32), (8, u32::MAX)] {
            for t in [4u8, 6] {
                let mut f = file();
                f[at..at + 4].copy_from_slice(&v.to_le_bytes());
                let crc = columnite_base::crc32c::crc32c(&f[..32]);
                f[32..36].copy_from_slice(&crc.to_le_bytes());
                f[PAGE_SIZE + 4] = t;
                seal(&mut f[PAGE_SIZE..]);
                for args in [&with[..], &with[..3]] {
                    let (out, _, _) = exec_bytes(args, &f);
                    assert!(out.contains("status: checksum not checked: "), "{out}");
                }
                f[20] ^= 1; // now damaged, so the ID given counts again
                let (out, _, _) = exec_bytes(&with, &f);
                assert_eq!(out.ends_with("status: ok\n"), t == 4, "{out}");
            }
        }
        // Another page size in the same format is damage too (review 2B).
        let mut f = file();
        f[12..16].copy_from_slice(&8192u32.to_le_bytes());
        let crc = columnite_base::crc32c::crc32c(&f[..32]);
        f[32..36].copy_from_slice(&crc.to_le_bytes());
        f[PAGE_SIZE + 4] = 4;
        seal(&mut f[PAGE_SIZE..]);
        let (out, _, _) = exec_bytes(&with, &f);
        assert!(out.ends_with("status: ok\n"), "{out}");
    }

    /// An empty range of a newer file may not be a slot at all.
    #[test]
    fn empty_slot_of_a_newer_file_names_the_format() {
        let mut f = file();
        f[8] = 3;
        let crc = columnite_base::crc32c::crc32c(&f[..32]);
        f[32..36].copy_from_slice(&crc.to_le_bytes());
        f[PAGE_SIZE..].fill(0);
        let (out, _, _) = exec_bytes(&["dump-page", "f", "1"], &f);
        assert!(out.contains("file format 3"), "{out}");
        assert!(out.contains("never written"), "{out}");
    }

    // ---- From the S4 lens A follow-up review (reserved bytes) ----

    /// A page with a checksum that holds, also where `seal` would panic.
    fn force_seal(page: &mut [u8]) {
        let mut msg = ID.to_vec();
        msg.extend_from_slice(&1u64.to_le_bytes());
        msg.extend_from_slice(&page[4..]);
        let crc = columnite_base::crc32c::crc32c(&msg);
        page[..4].copy_from_slice(&crc.to_le_bytes());
    }

    /// `dump-page` says `ok` exactly when the engine accepts the page, and
    /// names the same failure, for every combination of single faults.
    #[test]
    fn dump_page_agrees_with_the_engine_on_every_fault_combination() {
        let codec = PageCodec::new(ID);
        let faults: [fn(&mut [u8]); 6] = [
            |p| p[4] = 6,
            |p| p[6] = 2,
            |p| p[24..28].copy_from_slice(&0x8000_0000u32.to_le_bytes()),
            |p| p[16_320] = 1,
            |p| p[16_383] = 0x80,
            |p| p[16_319] = 1, // the last body byte: not a fault
        ];
        for mask in 0u32..1 << faults.len() {
            for damage in [false, true] {
                let mut p = file()[PAGE_SIZE..].to_vec();
                for (i, f) in faults.iter().enumerate() {
                    if mask >> i & 1 == 1 {
                        f(&mut p);
                    }
                }
                force_seal(&mut p);
                if damage {
                    p[200] ^= 4;
                }
                let want = match codec.verify(Slot::MIN, &p, PageId::new(9)) {
                    Ok(_) => "ok".to_owned(),
                    Err(e) => e.to_string(),
                };
                let out = dump_page(Some(Slot::MIN), &p, &Ok(codec));
                let status = out.lines().last().unwrap();
                assert!(
                    status.starts_with(&format!("status: {want}")),
                    "mask {mask:#b}, damage {damage}: engine {want}, tool {out}"
                );
                assert_eq!(status == "status: ok", want == "ok", "{out}");
            }
        }
    }

    /// Slot 0 damaged, no ID: the checksum cannot be checked, but a set
    /// reserved byte is reported, as a bad type is.
    #[test]
    fn reserved_bytes_are_mentioned_when_the_checksum_is_unchecked() {
        let mut f = file();
        f[2 * PAGE_SIZE - 1] = 1;
        force_seal(&mut f[PAGE_SIZE..]);
        f[0] = 0;
        let (out, _, _) = exec_bytes(&["dump-page", "f", "1"], &f);
        assert!(out.contains("checksum not checked"), "{out}");
        assert!(out.contains("reserved bytes"), "{out}");
    }

    // ---- From the S4 lens B follow-up review (Gemini, reserved bytes) ----

    /// Adversarial Lens B check of `ce45d03..fc11a90` in `dump-page`: exact
    /// 16319/16320/16383 boundary, reserved bytes together with a bad header,
    /// recovery with `--cluster-id` on a damaged slot 0, and forward
    /// compatibility when `--cluster-id` is passed on a Format 2 file that uses
    /// bytes 16320..16384 for encryption metadata.
    #[test]
    fn dump_page_reserved_precedence_and_future_encrypted_file() {
        let raw_seal_slot1 = |f: &mut [u8]| {
            let mut msg = ID.to_vec();
            msg.extend_from_slice(&1u64.to_le_bytes());
            msg.extend_from_slice(&f[PAGE_SIZE + 4..2 * PAGE_SIZE]);
            let crc = columnite_base::crc32c::crc32c(&msg);
            f[PAGE_SIZE..PAGE_SIZE + 4].copy_from_slice(&crc.to_le_bytes());
        };
        let hex_id = "ab".repeat(16);

        // 1. Last body byte (16319) set to 0xFF is `status: ok`.
        let mut body_edge = file();
        body_edge[PAGE_SIZE + 16_319] = 0xFF;
        seal(&mut body_edge[PAGE_SIZE..]);
        let (out, _, _) = exec_bytes(&["dump-page", "f", "1"], &body_edge);
        assert!(out.ends_with("status: ok\n"), "{out}");

        // 2. First (16320) and last (16383) reserved bytes: header fields still
        //    printed, status reports reserved-bytes corruption, including when
        //    slot 0 is damaged and `--cluster-id` supplies the cluster ID.
        for (idx, mask) in [(16_320usize, 0x01u8), (PAGE_SIZE - 1, 0x80u8)] {
            let mut f = file();
            f[PAGE_SIZE + idx] = mask;
            raw_seal_slot1(&mut f);
            let (out, _, _) = exec_bytes(&["dump-page", "f", "1"], &f);
            assert!(out.contains("type: btree-leaf (4)\n"), "{out}");
            assert!(out.contains("free: 0\n"), "{out}");
            assert!(
                out.ends_with("status: reserved bytes at the end of the page are not zero\n"),
                "{out}"
            );

            // Corrupt slot 0, supply `--cluster-id`: still detects reserved byte.
            f[0] ^= 0xFF;
            let (out_cid, _, _) = exec_bytes(&["dump-page", "f", "1", "--cluster-id", &hex_id], &f);
            assert!(out_cid.contains("type: btree-leaf (4)\n"), "{out_cid}");
            assert!(
                out_cid.ends_with("status: reserved bytes at the end of the page are not zero\n"),
                "{out_cid}"
            );
        }

        // 3. File of a future format (using 16320..16384 for AEAD nonce/tag/key_id)
        //    inspected WITH `--cluster-id`: never `ok` and never misreported as
        //    reserved-bytes corruption.
        let mut v2 = file();
        v2[8..12].copy_from_slice(&3u32.to_le_bytes());
        let fh_crc = columnite_base::crc32c::crc32c(&v2[..32]);
        v2[32..36].copy_from_slice(&fh_crc.to_le_bytes());
        v2[PAGE_SIZE + 16_320..2 * PAGE_SIZE].fill(0xEE);
        raw_seal_slot1(&mut v2);
        let (out_v2, _, _) = exec_bytes(&["dump-page", "f", "1", "--cluster-id", &hex_id], &v2);
        assert!(
            out_v2.contains(
                "status: checksum not checked: unknown page file format 3; \
                 fields shown as in page file format 2\n"
            ),
            "{out_v2}"
        );
        assert!(!out_v2.contains("status: reserved bytes"), "{out_v2}");
        assert!(!out_v2.ends_with("status: ok\n"), "{out_v2}");

        // 4. Both a set reserved byte and a bad header are reported.
        for (at, v, expected) in [
            (4, 6, "invalid page type 6"),
            (6, 2, "unknown btree-leaf page format 2"),
            (27, 0x80, "invalid owner 0x80000000"),
        ] {
            let mut f = file();
            f[PAGE_SIZE + 24] = 0;
            f[PAGE_SIZE + at] = v;
            f[PAGE_SIZE + 16_320] = 0xFF;
            raw_seal_slot1(&mut f);
            let (out, _, _) = exec_bytes(&["dump-page", "f", "1"], &f);
            assert!(out.contains(&format!("header: {expected}\n")), "{out}");
            // A newer format of a page type has the same header.
            let shown = out.contains("page_id: 9\n") && out.contains("count: ");
            assert_eq!(shown, at == 6, "{out}");
            assert!(
                out.ends_with("status: reserved bytes at the end of the page are not zero\n"),
                "{out}"
            );
        }
    }

    /// Page format 0 is damage; a newer one is not. Both show the header,
    /// with the owner by kind (review 11B).
    #[test]
    fn page_format_zero_is_damage_and_a_newer_one_shows_the_header() {
        for (format, status) in [
            (0, "status: damaged: unknown btree-leaf page format 0\n"),
            (2, "status: unknown btree-leaf page format 2\n"),
        ] {
            let mut f = file();
            f[PAGE_SIZE + 6] = format;
            force_seal(&mut f[PAGE_SIZE..]);
            let (out, _, _) = exec_bytes(&["dump-page", "f", "1"], &f);
            assert!(out.ends_with(status), "{out}");
            let shown = format!("type: btree-leaf (4)\nflags: 0x00\nformat: {format}\n");
            assert!(out.contains(&shown), "{out}");
            assert!(out.contains("owner: Table(TableId("), "{out}");
        }
    }

    // ---- From the second S4 lens A follow-up review (format 0) ----

    /// File format 0 is damage, not a newer release: like any damaged slot 0
    /// it leaves the given cluster ID in force, and without one the page is
    /// not judged but its reserved bytes are still mentioned, once.
    #[test]
    fn file_format_zero_is_treated_as_a_damaged_header() {
        let id = "ab".repeat(16);
        let with = ["dump-page", "f", "1", "--cluster-id", &id];
        for reserved in [0u8, 1] {
            let mut f = file();
            f[8..12].fill(0);
            let crc = columnite_base::crc32c::crc32c(&f[..32]);
            f[32..36].copy_from_slice(&crc.to_le_bytes());
            f[PAGE_SIZE + 16_350] = reserved;
            force_seal(&mut f[PAGE_SIZE..]);
            let (out, _, _) = exec_bytes(&with, &f);
            assert!(!out.contains("checksum not checked"), "{out}");
            assert_eq!(out.ends_with("status: ok\n"), reserved == 0, "{out}");
            assert_eq!(out.matches("reserved bytes").count(), usize::from(reserved));
            let (out, _, _) = exec_bytes(&with[..3], &f);
            assert!(
                out.contains("file header unusable (unknown page file format 0)"),
                "{out}"
            );
            assert_eq!(out.matches("reserved bytes").count(), usize::from(reserved));
        }
    }

    // ---- From the second S4 lens B follow-up review ----

    /// Without a codec the reserve is a note, never a
    /// verdict; with one it is the status, ahead of every header fault.
    #[test]
    fn reserve_is_a_note_without_a_codec_and_the_status_with_one() {
        for (at, v) in [(4usize, 6u8), (6, 2), (6, 0), (5, 0)] {
            let mut p = file()[PAGE_SIZE..].to_vec();
            p[at] = v;
            p[16_383] = 1;
            force_seal(&mut p);
            let with = dump_page(Some(Slot::MIN), &p, &Ok(PageCodec::new(ID)));
            assert!(
                with.ends_with("status: reserved bytes at the end of the page are not zero\n"),
                "{with}"
            );
            assert!(!with.contains("note:"), "{with}");
            let without = dump_page(Some(Slot::MIN), &p, &Err("why".into()));
            assert!(without.contains("note: reserved bytes"), "{without}");
            assert!(
                without.ends_with("status: checksum not checked: why\n"),
                "{without}"
            );
        }
    }

    // Tests from the review of step 2 (lens A, 2A).

    /// Adversarial check that `dump_page` never panics across arbitrary slice
    /// lengths and never prints `status: ok` for any slot that `PageCodec::verify`
    /// refuses (apart from `page_id`), including all 256 type bytes (covering
    /// `Space = 2`), set reserved bits with a valid checksum, format 0 vs 2,
    /// invalid owner `0x8000_0000`, and slot boundaries `0`, `2^32 - 1`, `2^32`.
    #[test]
    fn the_verdict_of_dump_page_matches_verify() {
        let codec = PageCodec::new(ID);
        let ok_codec = Ok(codec);

        // 1. Arbitrary lengths never panic and never report `status: ok`.
        for len in [
            0usize,
            1,
            31,
            32,
            35,
            36,
            16_320,
            PAGE_SIZE - 1,
            PAGE_SIZE + 1,
        ] {
            let buf = vec![0x5Au8; len];
            for slot in [None, Some(Slot::MIN), Some(Slot::MAX)] {
                let out = dump_page(slot, &buf, &ok_codec);
                assert!(!out.ends_with("status: ok\n"), "len {len}: {out}");
            }
        }

        // 2. All 256 type bytes (including type 2 = `space`) sealed in `Slot::MAX`:
        //    `status: ok` iff `codec.verify` succeeds.
        let base_page = file()[PAGE_SIZE..].to_vec();
        for t in 0u8..=255 {
            let mut p = base_page.clone();
            p[4] = t;
            let mut msg = ID.to_vec();
            msg.extend_from_slice(&Slot::MAX.get().to_le_bytes());
            msg.extend_from_slice(&p[4..]);
            let crc = columnite_base::crc32c::crc32c(&msg);
            p[..4].copy_from_slice(&crc.to_le_bytes());

            let out = dump_page(Some(Slot::MAX), &p, &ok_codec);
            let engine_ok = codec.verify(Slot::MAX, &p, PageId::new(9)).is_ok();
            assert_eq!(out.ends_with("status: ok\n"), engine_ok, "type {t}: {out}");
            if t == 2 {
                assert!(out.contains("type: space (2)\n"), "{out}");
            }
        }

        // 3. Every single reserved bit (16320..16384) resealed with a matching
        //    CRC must still be refused by `dump_page` (never `status: ok`).
        for bit in [
            16_320 * 8,
            16_320 * 8 + 7,
            16_351 * 8 + 3,
            PAGE_SIZE * 8 - 1,
        ] {
            let mut p = base_page.clone();
            p[bit / 8] |= 1 << (bit % 8);
            force_seal(&mut p);
            assert_eq!(
                codec.verify(Slot::MIN, &p, PageId::new(9)),
                Err(PageError::ReservedBytes)
            );
            let out = dump_page(Some(Slot::MIN), &p, &ok_codec);
            assert!(
                out.ends_with("status: reserved bytes at the end of the page are not zero\n"),
                "bit {bit}: {out}"
            );
        }

        // 4. Slot boundaries in `parse_args`: 0, 2^32 - 1, 2^32.
        assert_eq!(
            parse_args(["dump-page", "main.db", "0"]),
            Ok(Command::DumpPage {
                path: "main.db".to_owned(),
                slot: None,
                cluster_id: None,
            })
        );
        assert_eq!(
            parse_args(["dump-page", "main.db", "4294967295"]),
            Ok(Command::DumpPage {
                path: "main.db".to_owned(),
                slot: Some(Slot::MAX),
                cluster_id: None,
            })
        );
        assert!(parse_args(["dump-page", "main.db", "4294967296"]).is_err());
    }

    // ---- Tests from the review of step 2 (lens B, 2B) ----

    /// Verifies `dump-page` with a non-palindromic cluster ID, foreign/damaged/newer
    /// slot 0 with and without `--cluster-id`, slot boundaries `0`, `2^32 - 1` and
    /// `2^32`, common-header rendering on newer page-type formats, and exact refusal
    /// agreement with `PageCodec::verify` (including set reserved bytes).
    #[test]
    fn the_cluster_id_in_file_order_and_the_last_slot() {
        use std::cell::RefCell;

        let asym_id: [u8; 16] = std::array::from_fn(|i| u8::try_from(i + 1).unwrap());
        let asym_hex = "0102030405060708090a0b0c0d0e0f10";
        let rev_hex = "100f0e0d0c0b0a090807060504030201";

        let mut db = FileHeader {
            cluster_id: asym_id,
        }
        .encode();
        let mut p1 = vec![0u8; PAGE_SIZE];
        let mut h1 = PageHeader::new(PageType::Space, PageId::new(1 << 63), Owner::SYSTEM);
        (h1.flags, h1.page_lsn, h1.count, h1.free) = (0x7E, Lsn::new(8192), 11, 48);
        h1.write_to(&mut p1);
        let codec = PageCodec::new(asym_id);
        codec.seal(Slot::MIN, &mut p1);
        db.extend_from_slice(&p1);

        // 1. Asymmetric `--cluster-id` byte order matches file bytes `16..32` on slot 0 and slot 1.
        let (out0_ok, _, c0) = exec_bytes(
            &["dump-page", "main.db", "0", "--cluster-id", asym_hex],
            &db,
        );
        assert_eq!(c0, ExitCode::SUCCESS);
        assert!(out0_ok.contains(asym_hex) && out0_ok.ends_with("status: ok\n"));
        let (out0_rev, _, _) =
            exec_bytes(&["dump-page", "main.db", "0", "--cluster-id", rev_hex], &db);
        assert!(out0_rev.ends_with("status: file header of another database\n"));
        let (out1_ok, _, _) = exec_bytes(
            &["dump-page", "main.db", "1", "--cluster-id", asym_hex],
            &db,
        );
        assert!(out1_ok.contains("type: space (2)\n") && out1_ok.ends_with("status: ok\n"));
        let (out1_rev, _, _) =
            exec_bytes(&["dump-page", "main.db", "1", "--cluster-id", rev_hex], &db);
        assert!(out1_rev.contains("status: checksum mismatch"));

        // 2. Foreign slot 0 overwritten onto database `asym_id`: `--cluster-id` recovers slot 1.
        let mut foreign_s0 = db.clone();
        foreign_s0[..PAGE_SIZE].copy_from_slice(
            &FileHeader {
                cluster_id: [9; 16],
            }
            .encode(),
        );
        let (out_no_flag, _, _) = exec_bytes(&["dump-page", "main.db", "1"], &foreign_s0);
        assert!(out_no_flag.contains("status: checksum mismatch"));
        let (out_with_flag, _, _) = exec_bytes(
            &["dump-page", "main.db", "1", "--cluster-id", asym_hex],
            &foreign_s0,
        );
        assert!(out_with_flag.ends_with("status: ok\n"));

        // 3. Slot `2^32 - 1` reads only `(Slot::MAX * 16384, 16384)` and `(0, 16384)`; `2^32` exits 2.
        let mut p_max = vec![0u8; PAGE_SIZE];
        h1.write_to(&mut p_max);
        codec.seal(Slot::MAX, &mut p_max);
        let max_off = slot_offset(Slot::MAX);
        let calls = RefCell::new(Vec::new());
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let sparse_read = |_: &str, range: Option<(u64, usize)>| {
            calls.borrow_mut().push(range);
            match range {
                Some((0, PAGE_SIZE)) => Ok(db[..PAGE_SIZE].to_vec()),
                Some((off, PAGE_SIZE)) if off == max_off => Ok(p_max.clone()),
                _ => Ok(Vec::new()),
            }
        };
        let code = run_with(
            ["dump-page", "main.db", "4294967295"],
            &sparse_read,
            &mut out,
            &mut err,
        );
        assert_eq!((code, err.is_empty()), (ExitCode::SUCCESS, true));
        assert_eq!(
            calls.into_inner(),
            vec![Some((max_off, PAGE_SIZE)), Some((0, PAGE_SIZE))]
        );
        let out_max = String::from_utf8(out).unwrap();
        assert!(out_max.starts_with("slot: 4294967295\n") && out_max.ends_with("status: ok\n"));
        let (_, err_oob, code_oob) = exec_bytes(&["dump-page", "main.db", "4294967296"], &db);
        assert_eq!(code_oob, ExitCode::from(2));
        assert!(err_oob.contains("beyond the last slot"));

        // 4. Sealed page with reserved byte set or newer page-type format: never `status: ok`.
        let mut res_set = p1.clone();
        res_set[16_320] = 0x01;
        let mut crc_input = asym_id.to_vec();
        crc_input.extend_from_slice(&1u64.to_le_bytes());
        crc_input.extend_from_slice(&res_set[4..]);
        let crc = columnite_base::crc32c::crc32c(&crc_input);
        res_set[..4].copy_from_slice(&crc.to_le_bytes());
        let out_res = dump_page(Some(Slot::MIN), &res_set, &Ok(codec));
        assert!(
            out_res.ends_with("status: reserved bytes at the end of the page are not zero\n"),
            "{out_res}"
        );

        let mut v2_type = p1;
        v2_type[6..8].copy_from_slice(&3u16.to_le_bytes());
        codec.seal(Slot::MIN, &mut v2_type);
        let out_v2 = dump_page(Some(Slot::MIN), &v2_type, &Ok(codec));
        assert!(!out_v2.ends_with("status: ok\n") && out_v2.contains("page_lsn: 8192\n"));
    }

    /// Reproduces Finding 2 (`docs/format/page.md`, Inspecting a file, lines 193-195):
    /// when slot 0 is intact with `format > 1` (e.g. a 5-page 4 KiB Format 2 file of
    /// 20,480 bytes), `dump-page` on `slot >= 1` must always report the unsupported
    /// file format / `"checksum not checked"` rather than silently dropping slot 0's
    /// Format 2 diagnosis and claiming `status: truncated: 4096 of 16384 bytes`.
    #[test]
    fn a_short_slot_of_a_newer_file_names_the_format() {
        let mut v2_4k = vec![0xCCu8; 5 * 4_096]; // 5 intact 4 KiB pages = 20,480 bytes
        v2_4k[..8].copy_from_slice(b"CLMNPAGE");
        v2_4k[8..12].copy_from_slice(&3u32.to_le_bytes());
        v2_4k[12..16].copy_from_slice(&4_096u32.to_le_bytes());
        v2_4k[16..32].copy_from_slice(&ID);
        let crc = columnite_base::crc32c::crc32c(&v2_4k[..32]);
        v2_4k[32..36].copy_from_slice(&crc.to_le_bytes());

        let hex_id = "ab".repeat(16);
        for args in [
            &["dump-page", "main.db", "1"][..],
            &["dump-page", "main.db", "1", "--cluster-id", &hex_id][..],
        ] {
            let (out, err, code) = exec_bytes(args, &v2_4k);
            assert_eq!(code, ExitCode::SUCCESS);
            assert!(err.is_empty());
            assert!(
                out.contains("unknown page file format 3"),
                "slot 0 format diagnosis dropped for {args:?}:\n{out}"
            );
        }
    }
}
