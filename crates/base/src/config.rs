// SPDX-License-Identifier: AGPL-3.0-only

//! Server configuration.
//!
//! The configuration file is a small, strict subset of TOML parsed without
//! dependencies (decision D7):
//!
//! ```toml
//! # comment
//! [server]
//! listen = "127.0.0.1:5432"
//! data_dir = "/var/lib/columnite"
//!
//! [memory]
//! limit = "256MiB"        # or "auto": 70% of the cgroup memory limit
//!
//! [wal]
//! segment_size = "64MiB"
//!
//! [log]
//! level = "info"
//! ```
//!
//! Supported values: basic strings (`"..."` with `\\ \" \n \t` escapes),
//! integers (with optional `_` separators) and booleans. Unknown sections or
//! keys and duplicate keys are errors, so typos never pass silently.
//!
//! # Complexity
//! Parsing is a single pass, O(n) in the input length; values borrow the
//! input except for strings containing escapes.

use std::borrow::Cow;
use std::fmt;

use crate::error::{SqlError, SqlState};

/// How much memory the server may use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryLimit {
    /// Derive from the environment: 70% of the cgroup or physical memory.
    /// Resolved by `columnite-sys`, which may inspect the system.
    Auto,
    /// Exactly this many bytes.
    Bytes(u64),
}

/// Log verbosity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogLevel {
    /// Errors only.
    Error,
    /// Errors and warnings.
    Warn,
    /// Normal operation messages.
    Info,
    /// Diagnostic detail.
    Debug,
}

impl LogLevel {
    /// The spelling used in configuration files.
    ///
    /// # Examples
    /// ```
    /// assert_eq!(columnite_base::config::LogLevel::Warn.as_str(), "warn");
    /// ```
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
        }
    }
}

/// Typed server configuration with defaults for every field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// Address the PostgreSQL protocol listener binds to.
    pub listen: String,
    /// Data directory.
    pub data_dir: String,
    /// Global memory budget (`memory_limit`).
    pub memory_limit: MemoryLimit,
    /// Size of each preallocated WAL segment, in bytes.
    pub wal_segment_size: u64,
    /// Log verbosity.
    pub log_level: LogLevel,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen: "127.0.0.1:5432".to_owned(),
            data_dir: "data".to_owned(),
            memory_limit: MemoryLimit::Auto,
            wal_segment_size: 64 << 20,
            log_level: LogLevel::Info,
        }
    }
}

/// Smallest accepted memory limit (the design's minimum working budget).
pub const MIN_MEMORY_LIMIT: u64 = 256 << 20;

impl Config {
    /// Parses a configuration file; missing keys keep their defaults.
    ///
    /// # Errors
    /// [`ConfigError`] with the 1-based line number on any syntax error,
    /// unknown or duplicate key, or invalid value.
    ///
    /// # Examples
    /// ```
    /// use columnite_base::config::{Config, MemoryLimit};
    /// let c = Config::from_toml("[memory]\nlimit = \"1GiB\"\n").unwrap();
    /// assert_eq!(c.memory_limit, MemoryLimit::Bytes(1 << 30));
    /// ```
    pub fn from_toml(text: &str) -> Result<Self, ConfigError> {
        let mut cfg = Self::default();
        let mut seen: Vec<(Cow<'_, str>, Cow<'_, str>)> = Vec::new();
        for entry in parse(text)? {
            if seen
                .iter()
                .any(|(s, k)| *s == entry.section && *k == entry.key)
            {
                return Err(ConfigError::new(
                    entry.line,
                    ErrorKind::DuplicateKey(format!("{}.{}", entry.section, entry.key)),
                ));
            }
            cfg.apply(&entry.section, &entry.key, &entry.value, entry.line)?;
            seen.push((entry.section, entry.key));
        }
        cfg.validate()?;
        Ok(cfg)
    }

    /// Writes the configuration in file syntax, every setting explicit.
    ///
    /// # Returns
    /// Text that [`Config::from_toml`] parses back to an equal value.
    ///
    /// # Complexity
    /// O(total length of the string settings).
    ///
    /// # Examples
    /// ```
    /// use columnite_base::config::Config;
    /// let c = Config::default();
    /// assert_eq!(Config::from_toml(&c.to_toml()), Ok(c));
    /// ```
    #[must_use]
    pub fn to_toml(&self) -> String {
        let memory = match self.memory_limit {
            MemoryLimit::Auto => Cow::Borrowed("auto"),
            MemoryLimit::Bytes(n) => Cow::Owned(n.to_string()),
        };
        format!(
            "[server]\nlisten = {}\ndata_dir = {}\n\n[memory]\nlimit = {}\n\n\
             [wal]\nsegment_size = {}\n\n[log]\nlevel = {}\n",
            quote(&self.listen),
            quote(&self.data_dir),
            quote(&memory),
            self.wal_segment_size,
            quote(self.log_level.as_str()),
        )
    }

    /// Applies a command-line override such as `memory.limit=512MiB`. The
    /// value is taken literally (no quotes needed).
    ///
    /// # Errors
    /// [`ConfigError`] (line 0) if the key is unknown or the value invalid.
    pub fn set(&mut self, assignment: &str) -> Result<(), ConfigError> {
        let (path, raw) = assignment.split_once('=').ok_or(ConfigError::new(
            0,
            ErrorKind::Syntax("expected `section.key=value`"),
        ))?;
        let (section, key) = path.trim().split_once('.').ok_or(ConfigError::new(
            0,
            ErrorKind::Syntax("expected `section.key=value`"),
        ))?;
        // The key decides the type: strings stay strings, sizes are parsed
        // by `parse_size`. Surrounding whitespace is trimmed, so a value
        // with leading or trailing spaces can only be set from a file.
        let value = Value::Str(Cow::Borrowed(raw.trim()));
        self.apply(section, key, &value, 0)?;
        self.validate()
    }

    fn apply(
        &mut self,
        section: &str,
        key: &str,
        value: &Value<'_>,
        line: u32,
    ) -> Result<(), ConfigError> {
        let invalid = |expected: &'static str| {
            ConfigError::new(
                line,
                ErrorKind::InvalidValue {
                    key: format!("{section}.{key}"),
                    expected,
                },
            )
        };
        match (section, key) {
            ("server", "listen") => {
                value
                    .as_str()
                    .ok_or(invalid("a string"))?
                    .clone_into(&mut self.listen);
            }
            ("server", "data_dir") => {
                value
                    .as_str()
                    .ok_or(invalid("a string"))?
                    .clone_into(&mut self.data_dir);
            }
            ("memory", "limit") => {
                self.memory_limit = match value {
                    Value::Str(s) if s == "auto" => MemoryLimit::Auto,
                    _ => MemoryLimit::Bytes(value.as_size().ok_or(invalid("\"auto\" or a size"))?),
                };
            }
            ("wal", "segment_size") => {
                self.wal_segment_size = value.as_size().ok_or(invalid("a size"))?;
            }
            ("log", "level") => {
                let text = value.as_str();
                self.log_level = [
                    LogLevel::Error,
                    LogLevel::Warn,
                    LogLevel::Info,
                    LogLevel::Debug,
                ]
                .into_iter()
                .find(|l| Some(l.as_str()) == text)
                .ok_or(invalid("one of error, warn, info, debug"))?;
            }
            _ => {
                return Err(ConfigError::new(
                    line,
                    ErrorKind::UnknownKey(format!("{section}.{key}")),
                ));
            }
        }
        Ok(())
    }

    fn validate(&self) -> Result<(), ConfigError> {
        if let MemoryLimit::Bytes(b) = self.memory_limit
            && b < MIN_MEMORY_LIMIT
        {
            return Err(ConfigError::new(
                0,
                ErrorKind::InvalidValue {
                    key: "memory.limit".into(),
                    expected: "at least 256MiB",
                },
            ));
        }
        let seg = self.wal_segment_size;
        if !seg.is_power_of_two() || !(1 << 20..=1 << 30).contains(&seg) {
            return Err(ConfigError::new(
                0,
                ErrorKind::InvalidValue {
                    key: "wal.segment_size".into(),
                    expected: "a power of two between 1MiB and 1GiB",
                },
            ));
        }
        Ok(())
    }
}

/// Quotes a string with the escapes [`parse_string`] understands.
fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Parses a size such as `4096`, `16KiB`, `256MiB`, `1GiB`, `2TiB`, `10MB`.
/// Binary (`KiB`, `MiB`, `GiB`, `TiB`) and decimal (`KB`, `MB`, `GB`, `TB`)
/// units are accepted; `B` or no unit means bytes.
///
/// # Returns
/// `None` on malformed input or overflow.
///
/// # Examples
/// ```
/// use columnite_base::config::parse_size;
/// assert_eq!(parse_size("64MiB"), Some(64 << 20));
/// assert_eq!(parse_size("1 GB"), Some(1_000_000_000));
/// assert_eq!(parse_size("1XB"), None);
/// ```
pub fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim();
    let split = s
        .find(|c: char| !c.is_ascii_digit() && c != '_')
        .unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let n = parse_digits(num)?;
    let mult: u64 = match unit.trim() {
        "" | "B" => 1,
        "KiB" => 1 << 10,
        "MiB" => 1 << 20,
        "GiB" => 1 << 30,
        "TiB" => 1 << 40,
        "KB" => 1_000,
        "MB" => 1_000_000,
        "GB" => 1_000_000_000,
        "TB" => 1_000_000_000_000,
        _ => return None,
    };
    n.checked_mul(mult)
}

/// Parses decimal digits with single `_` separators into a `u64`.
fn parse_digits(digits: &str) -> Option<u64> {
    if digits.is_empty()
        || digits.starts_with('_')
        || digits.ends_with('_')
        || digits.contains("__")
    {
        return None;
    }
    let mut v: u64 = 0;
    for c in digits.chars() {
        if c == '_' {
            continue;
        }
        v = v.checked_mul(10)?.checked_add(u64::from(c.to_digit(10)?))?;
    }
    Some(v)
}

fn parse_int(s: &str) -> Option<i64> {
    let (neg, digits) = s.strip_prefix('-').map_or((false, s), |d| (true, d));
    let v = i64::try_from(parse_digits(digits)?).ok()?;
    Some(if neg { -v } else { v })
}

#[derive(Debug, PartialEq)]
enum Value<'a> {
    Str(Cow<'a, str>),
    Int(i64),
    Bool(bool),
}

impl Value<'_> {
    fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s),
            _ => None,
        }
    }

    fn as_size(&self) -> Option<u64> {
        match self {
            Self::Str(s) => parse_size(s),
            Self::Int(i) => u64::try_from(*i).ok(),
            Self::Bool(_) => None,
        }
    }
}

#[derive(Debug)]
struct Entry<'a> {
    section: Cow<'a, str>,
    key: Cow<'a, str>,
    value: Value<'a>,
    line: u32,
}

fn is_bare_key(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn parse(text: &str) -> Result<Vec<Entry<'_>>, ConfigError> {
    let mut out = Vec::new();
    let mut section: &str = "";
    for (idx, raw_line) in text.lines().enumerate() {
        let line = u32::try_from(idx + 1).unwrap_or(u32::MAX);
        let l = raw_line.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        if let Some(rest) = l.strip_prefix('[') {
            let (name, tail) = rest.split_once(']').ok_or(ConfigError::new(
                line,
                ErrorKind::Syntax("unterminated section header"),
            ))?;
            let name = name.trim();
            if !is_bare_key(name) {
                return Err(ConfigError::new(
                    line,
                    ErrorKind::Syntax("invalid section name"),
                ));
            }
            expect_comment_or_end(tail, line)?;
            section = name;
            continue;
        }
        let (key, rest) = l.split_once('=').ok_or(ConfigError::new(
            line,
            ErrorKind::Syntax("expected `key = value`"),
        ))?;
        let key = key.trim();
        if !is_bare_key(key) {
            return Err(ConfigError::new(line, ErrorKind::Syntax("invalid key")));
        }
        if section.is_empty() {
            return Err(ConfigError::new(
                line,
                ErrorKind::Syntax("key outside of a [section]"),
            ));
        }
        let (value, tail) = parse_value(rest.trim_start(), line)?;
        expect_comment_or_end(tail, line)?;
        out.push(Entry {
            section: Cow::Borrowed(section),
            key: Cow::Borrowed(key),
            value,
            line,
        });
    }
    Ok(out)
}

fn expect_comment_or_end(tail: &str, line: u32) -> Result<(), ConfigError> {
    let t = tail.trim_start();
    if t.is_empty() || t.starts_with('#') {
        Ok(())
    } else {
        Err(ConfigError::new(
            line,
            ErrorKind::Syntax("unexpected text after value"),
        ))
    }
}

fn parse_value(s: &str, line: u32) -> Result<(Value<'_>, &str), ConfigError> {
    if let Some(body) = s.strip_prefix('"') {
        return parse_string(body, line);
    }
    let end = s
        .find(|c: char| c.is_whitespace() || c == '#')
        .unwrap_or(s.len());
    let (tok, tail) = s.split_at(end);
    let v = match tok {
        "true" => Value::Bool(true),
        "false" => Value::Bool(false),
        _ => Value::Int(
            parse_int(tok).ok_or(ConfigError::new(line, ErrorKind::Syntax("invalid value")))?,
        ),
    };
    Ok((v, tail))
}

fn parse_string(body: &str, line: u32) -> Result<(Value<'_>, &str), ConfigError> {
    // Fast path: no escapes, borrow the input.
    let close = body.find(['"', '\\']);
    if let Some(i) = close
        && body.as_bytes()[i] == b'"'
    {
        return Ok((Value::Str(Cow::Borrowed(&body[..i])), &body[i + 1..]));
    }
    let mut out = String::new();
    let mut chars = body.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '"' => return Ok((Value::Str(Cow::Owned(out)), &body[i + 1..])),
            '\\' => match chars.next() {
                Some((_, '\\')) => out.push('\\'),
                Some((_, '"')) => out.push('"'),
                Some((_, 'n')) => out.push('\n'),
                Some((_, 't')) => out.push('\t'),
                _ => return Err(ConfigError::new(line, ErrorKind::Syntax("invalid escape"))),
            },
            _ => out.push(c),
        }
    }
    Err(ConfigError::new(
        line,
        ErrorKind::Syntax("unterminated string"),
    ))
}

/// What went wrong in a configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// Malformed syntax.
    Syntax(&'static str),
    /// A `section.key` Columnite does not know.
    UnknownKey(String),
    /// The same `section.key` appears twice.
    DuplicateKey(String),
    /// A value of the wrong type or out of range.
    InvalidValue {
        /// The `section.key`.
        key: String,
        /// Description of what is accepted.
        expected: &'static str,
    },
}

/// Configuration error with its location.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigError {
    /// 1-based line number; 0 for overrides and whole-config validation.
    pub line: u32,
    /// The problem.
    pub kind: ErrorKind,
}

impl ConfigError {
    const fn new(line: u32, kind: ErrorKind) -> Self {
        Self { line, kind }
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.line > 0 {
            write!(f, "configuration line {}: ", self.line)?;
        } else {
            f.write_str("configuration: ")?;
        }
        match &self.kind {
            ErrorKind::Syntax(m) => f.write_str(m),
            ErrorKind::UnknownKey(k) => write!(f, "unknown setting `{k}`"),
            ErrorKind::DuplicateKey(k) => write!(f, "setting `{k}` appears more than once"),
            ErrorKind::InvalidValue { key, expected } => write!(f, "`{key}` must be {expected}"),
        }
    }
}

impl std::error::Error for ConfigError {}

impl SqlError for ConfigError {
    fn sqlstate(&self) -> SqlState {
        SqlState::CONFIG_FILE_ERROR
    }

    fn hint(&self) -> Option<&str> {
        Some("see docs/design/02-architecture-and-rules.md for the settings and their formats")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err(text: &str) -> ConfigError {
        Config::from_toml(text).unwrap_err()
    }

    #[test]
    fn defaults_and_full_file() {
        assert_eq!(Config::from_toml("").unwrap(), Config::default());
        let c = Config::from_toml(
            "# top comment\n[server]\nlisten = \"0.0.0.0:6543\" # trailing\ndata_dir=\"/d\"\n\n\
             [ memory ] # c\nlimit = \"512MiB\"\n[wal]\nsegment_size = 16_777_216\n[log]\nlevel = \"debug\"\n",
        )
        .unwrap();
        assert_eq!(c.listen, "0.0.0.0:6543");
        assert_eq!(c.data_dir, "/d");
        assert_eq!(c.memory_limit, MemoryLimit::Bytes(512 << 20));
        assert_eq!(c.wal_segment_size, 16 << 20);
        assert_eq!(c.log_level, LogLevel::Debug);
    }

    #[test]
    fn log_levels_and_auto() {
        for (s, l) in [
            ("error", LogLevel::Error),
            ("warn", LogLevel::Warn),
            ("info", LogLevel::Info),
        ] {
            let c = Config::from_toml(&format!("[log]\nlevel = \"{s}\"\n[memory]\nlimit=\"auto\""))
                .unwrap();
            assert_eq!(c.log_level, l);
            assert_eq!(c.memory_limit, MemoryLimit::Auto);
        }
        assert!(LogLevel::Error < LogLevel::Debug);
    }

    #[test]
    fn escapes() {
        let c = Config::from_toml("[server]\ndata_dir = \"a\\\\b\\\"c\\nd\\te\"").unwrap();
        assert_eq!(c.data_dir, "a\\b\"c\nd\te");
        assert_eq!(
            err("[server]\ndata_dir = \"a\\x\"").kind,
            ErrorKind::Syntax("invalid escape")
        );
        assert_eq!(
            err("[server]\ndata_dir = \"a\\").kind,
            ErrorKind::Syntax("invalid escape")
        );
        assert_eq!(
            err("[server]\ndata_dir = \"abc").kind,
            ErrorKind::Syntax("unterminated string")
        );
        assert_eq!(
            err("[server]\ndata_dir = \"a\\nb").kind,
            ErrorKind::Syntax("unterminated string")
        );
    }

    #[test]
    fn syntax_errors_have_lines() {
        let cases = [
            ("[server\n", 1, "unterminated section header"),
            ("[ser ver]\n", 1, "invalid section name"),
            ("[server] x\n", 1, "unexpected text after value"),
            ("\n[server]\nlisten\n", 3, "expected `key = value`"),
            ("[server]\nli sten = 1\n", 2, "invalid key"),
            ("listen = \"x\"\n", 1, "key outside of a [section]"),
            ("[wal]\nsegment_size = 12x\n", 2, "invalid value"),
            (
                "[server]\nlisten = \"a\" b\n",
                2,
                "unexpected text after value",
            ),
        ];
        for (text, line, msg) in cases {
            let e = err(text);
            assert_eq!(e.line, line, "{text:?}");
            assert_eq!(e.kind, ErrorKind::Syntax(msg), "{text:?}");
        }
    }

    #[test]
    fn semantic_errors() {
        assert_eq!(
            err("[server]\nport = 1").kind,
            ErrorKind::UnknownKey("server.port".into())
        );
        assert_eq!(
            err("[log]\nlevel=\"info\"\n[log]\nlevel=\"warn\"").kind,
            ErrorKind::DuplicateKey("log.level".into())
        );
        let invalid = |t: &str| match err(t).kind {
            ErrorKind::InvalidValue { key, .. } => key,
            k => panic!("{k:?}"),
        };
        assert_eq!(invalid("[server]\nlisten = 5"), "server.listen");
        assert_eq!(invalid("[server]\ndata_dir = true"), "server.data_dir");
        assert_eq!(invalid("[memory]\nlimit = true"), "memory.limit");
        assert_eq!(invalid("[memory]\nlimit = -5"), "memory.limit");
        assert_eq!(invalid("[memory]\nlimit = \"1MiB\""), "memory.limit");
        assert_eq!(
            invalid("[wal]\nsegment_size = \"3MiB\""),
            "wal.segment_size"
        );
        assert_eq!(
            invalid("[wal]\nsegment_size = \"2GiB\""),
            "wal.segment_size"
        );
        assert_eq!(
            invalid("[wal]\nsegment_size = \"lots\""),
            "wal.segment_size"
        );
        assert_eq!(invalid("[log]\nlevel = \"loud\""), "log.level");
    }

    #[test]
    fn overrides() {
        let mut c = Config::default();
        c.set("memory.limit=1GiB").unwrap();
        assert_eq!(c.memory_limit, MemoryLimit::Bytes(1 << 30));
        c.set(" wal.segment_size = 1048576 ").unwrap();
        assert_eq!(c.wal_segment_size, 1 << 20);
        c.set("server.listen=[::1]:5432").unwrap();
        assert_eq!(c.listen, "[::1]:5432");
        assert!(c.set("log.level=true").is_err());
        assert!(c.set("log.level=false").is_err());
        assert_eq!(
            c.set("nonsense").unwrap_err().kind,
            ErrorKind::Syntax("expected `section.key=value`")
        );
        assert_eq!(
            c.set("listen=1").unwrap_err().kind,
            ErrorKind::Syntax("expected `section.key=value`")
        );
        assert_eq!(
            c.set("a.b=1").unwrap_err().kind,
            ErrorKind::UnknownKey("a.b".into())
        );
    }

    #[test]
    fn sizes() {
        let cases = [
            ("0", Some(0)),
            ("4096", Some(4096)),
            ("1_024B", Some(1024)),
            ("16KiB", Some(16 << 10)),
            ("2MiB", Some(2 << 20)),
            ("3 GiB", Some(3 << 30)),
            ("1TiB", Some(1 << 40)),
            ("5KB", Some(5_000)),
            ("5MB", Some(5_000_000)),
            ("5GB", Some(5_000_000_000)),
            ("5TB", Some(5_000_000_000_000)),
            ("", None),
            ("MiB", None),
            ("-1MiB", None),
            ("1PiB", None),
            ("_1", None),
            ("1_", None),
            ("1__0", None),
            ("99999999999TiB", None),
            ("99999999999999999999", None),
        ];
        for (s, want) in cases {
            assert_eq!(parse_size(s), want, "{s:?}");
        }
        assert_eq!(parse_int("-42"), Some(-42));
        assert_eq!(parse_int("-"), None);
    }

    #[test]
    fn error_display_and_contract() {
        assert_eq!(
            err("[x]\na = 1").to_string(),
            "configuration line 2: unknown setting `x.a`"
        );
        assert_eq!(
            err("[log]\nlevel=\"info\"\nlevel=\"info\"").to_string(),
            "configuration line 3: setting `log.level` appears more than once"
        );
        assert_eq!(
            err("[server\n").to_string(),
            "configuration line 1: unterminated section header"
        );
        let e = err("[memory]\nlimit = 5");
        assert_eq!(
            e.to_string(),
            "configuration: `memory.limit` must be at least 256MiB"
        );
        assert_eq!(e.sqlstate(), SqlState::CONFIG_FILE_ERROR);
        assert!(e.hint().is_some());
    }

    #[test]
    fn values() {
        assert_eq!(Value::Bool(true).as_size(), None);
        assert_eq!(Value::Int(1).as_str(), None);
    }

    #[test]
    fn to_toml_round_trips() {
        let mut c = Config::default();
        assert_eq!(Config::from_toml(&c.to_toml()), Ok(c.clone()));
        c.listen = " a \"b\" \\ c\n\td \r é ".to_owned();
        c.data_dir = "true".to_owned();
        c.memory_limit = MemoryLimit::Bytes(u64::MAX);
        c.log_level = LogLevel::Debug;
        assert_eq!(Config::from_toml(&c.to_toml()), Ok(c));
    }

    #[test]
    fn sizes_use_the_full_u64_range() {
        assert_eq!(parse_size("18446744073709551615"), Some(u64::MAX));
        assert_eq!(parse_size("18446744073709551616"), None);
        assert_eq!(parse_size("16000000TiB"), Some(16_000_000 << 40));
        assert_eq!(parse_int("9223372036854775808"), None);
        assert_eq!(parse_int("-12"), Some(-12));
    }

    #[test]
    fn set_takes_strings_literally() {
        let mut c = Config::default();
        c.set("server.listen=true").unwrap();
        assert_eq!(c.listen, "true");
        c.set("server.data_dir= -5 ").unwrap();
        assert_eq!(c.data_dir, "-5");
        c.set("memory.limit=18446744073709551615").unwrap();
        assert_eq!(c.memory_limit, MemoryLimit::Bytes(u64::MAX));
        assert_eq!(LogLevel::Error.as_str(), "error");
    }

    proptest::proptest! {
        #[test]
        fn to_toml_round_trips_any_strings(
            listen in "\\PC*",
            data_dir in "[ -~\t\n]*",
            limit in proptest::option::of(MIN_MEMORY_LIMIT..),
            level in 0usize..4,
        ) {
            let c = Config {
                listen,
                data_dir,
                memory_limit: limit.map_or(MemoryLimit::Auto, MemoryLimit::Bytes),
                wal_segment_size: 1 << 20,
                log_level: [LogLevel::Error, LogLevel::Warn, LogLevel::Info, LogLevel::Debug][level],
            };
            proptest::prop_assert_eq!(Config::from_toml(&c.to_toml()), Ok(c));
        }
    }
}
