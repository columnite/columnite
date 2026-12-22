// SPDX-License-Identifier: AGPL-3.0-only

//! The two files of the manifest: choosing a copy, making both good, and
//! updating them (P1-A18).
//!
//! The rule behind everything here: a copy may be overwritten, and log
//! segments may be removed, only when the other copy is durable and has all
//! its log.

use std::fmt;

use columnite_base::error::{SqlError, SqlState};
use columnite_base::id::Lsn;
use columnite_buffer::page::{FileHeader, PAGE_SIZE, PageError};
use columnite_sys::buf::AlignedBuf;
use columnite_sys::io::{read_all, write_all};
use columnite_sys::{Disk, Env, FileId, SysError};
use columnite_wal::scan::Anchor;
use columnite_wal::segment::{self, Geometry, LogId};

use crate::manifest::{CopyError, MANIFEST_SIZE, Manifest};

/// The files of the two copies. The names say nothing about what is in them.
pub const FILES: [&str; 2] = ["MANIFEST.a", "MANIFEST.b"];
/// The mark of a creation that has not finished.
pub const MARK: &str = "MANIFEST.new";
/// Directory of the page file.
pub(crate) const PAGES: &str = "pages";
/// The page file.
pub const PAGE_FILE: &str = "pages/main.db";

/// What was wrong with a copy that is not the one in use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Problem {
    /// The file does not exist.
    Missing,
    /// The device could not read it, twice.
    Unreadable,
    /// It is not a valid copy.
    Invalid(CopyError),
    /// It is an older copy with this sequence number, and the log segment
    /// that it needs does not exist any more.
    LogGone(u64),
    /// It is a good copy with this sequence number, but at least one between
    /// it and the copy in use was lost or misplaced by the device.
    Gap(u64),
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => f.write_str("the file does not exist"),
            Self::Unreadable => f.write_str("the device cannot read it"),
            Self::Invalid(e) => e.fmt(f),
            Self::LogGone(n) => write!(f, "copy {n}, whose log has been removed"),
            Self::Gap(n) => write!(f, "copy {n}, the one after it was lost"),
        }
    }
}

/// Why the manifest cannot be opened or updated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ManifestError {
    /// The directory holds no database.
    NoDatabase,
    /// The creation of the database did not finish.
    Unfinished,
    /// There is a manifest and the mark of an unfinished creation.
    MarkBesideManifest,
    /// This file or directory of the database does not exist.
    Lost(&'static str),
    /// A copy is intact, but this version cannot use it.
    Refused {
        /// Its file.
        file: &'static str,
        /// Why.
        error: CopyError,
    },
    /// Neither file holds a valid copy: what is wrong with each.
    NoCopy([Problem; 2]),
    /// Both copies are valid, but they cannot be of one database and in
    /// this order.
    Contradiction(Box<[Manifest; 2]>),
    /// The log segment that the copy in use needs does not exist.
    SegmentMissing {
        /// The file of the copy.
        file: &'static str,
        /// Its sequence number.
        sequence: u64,
        /// The missing segment.
        segment: u64,
        /// What is wrong with the other copy, if it is not a good one.
        other: Option<Problem>,
    },
    /// The database has log segments of this size, not of the one asked for.
    SegmentSize(usize),
    /// The header of the page file is damaged or of another version.
    PageFile(PageError),
    /// The page file belongs to another database.
    OtherPageFile,
    /// An I/O error.
    Io {
        /// What failed.
        operation: &'static str,
        /// The file it failed on.
        file: &'static str,
        /// The error.
        cause: SysError,
    },
    /// The device reported success, but the file does not hold what was
    /// written to it.
    NotWritten(&'static str),
    /// A checkpoint that lies before the last one or is impossible.
    Backwards(Anchor),
    /// The sequence number has no successor.
    Exhausted,
    /// An earlier update failed or was not awaited to the end.
    Stopped,
}

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [a, b] = FILES;
        match self {
            Self::NoDatabase => f.write_str("the data directory holds no database"),
            Self::Unfinished => f.write_str("the creation of the database did not finish"),
            Self::MarkBesideManifest => {
                write!(f, "the data directory holds a manifest and also {MARK}")
            }
            Self::Lost(name) => write!(f, "{name} is missing from the data directory"),
            Self::Refused { file, error } => write!(f, "{file}: {error}"),
            Self::NoCopy([in_a, in_b]) => {
                write!(f, "no valid manifest: {a}: {in_a}; {b}: {in_b}")
            }
            Self::Contradiction(copies) => {
                f.write_str("the copies of the manifest contradict each other")?;
                for (name, m) in FILES.iter().zip(&**copies) {
                    write!(
                        f,
                        "; {name}: sequence {}, undo from LSN {}, redo LSN {}, checkpoint end {}, \
                         cluster ",
                        m.sequence, m.anchor.undo_from, m.anchor.redo, m.anchor.end
                    )?;
                    for byte in m.log.cluster_id {
                        write!(f, "{byte:02x}")?;
                    }
                }
                Ok(())
            }
            Self::SegmentMissing {
                file,
                sequence,
                segment,
                other,
            } => {
                let name = segment::file_name(*segment);
                write!(
                    f,
                    "WAL segment {name} is missing, which copy {sequence} of the manifest in \
                     {file} needs"
                )?;
                match other {
                    Some(problem) => write!(f, "; the other copy: {problem}"),
                    None => Ok(()),
                }
            }
            Self::SegmentSize(n) => write!(f, "WAL segment size {n} is not supported"),
            // Slot 0: the error of a page alone would not say which one.
            Self::PageFile(e) => write!(f, "{PAGE_FILE}: the file header (slot 0): {e}"),
            Self::OtherPageFile => write!(f, "{PAGE_FILE} belongs to another database"),
            Self::Io {
                operation,
                file,
                cause,
            } => {
                let file = if file.is_empty() {
                    "the data directory"
                } else {
                    file
                };
                write!(f, "{operation} of {file}: {cause}")
            }
            Self::NotWritten(file) => write!(
                f,
                "{file} does not hold what was written to it, although the device reported success"
            ),
            Self::Backwards(to) => write!(
                f,
                "a checkpoint cannot move the manifest to undo from LSN {}, redo LSN {}, end {}",
                to.undo_from, to.redo, to.end
            ),
            Self::Exhausted => f.write_str("the manifest has the largest sequence number"),
            Self::Stopped => f.write_str("an earlier update of the manifest failed"),
        }
    }
}

impl std::error::Error for ManifestError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Refused { error, .. } => Some(error),
            Self::PageFile(error) => Some(error),
            Self::Io { cause, .. } => Some(cause),
            _ => None,
        }
    }
}

impl SqlError for ManifestError {
    fn sqlstate(&self) -> SqlState {
        match self {
            Self::NoDatabase | Self::Unfinished => SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            Self::Refused { error, .. } => error.sqlstate(),
            Self::PageFile(error) => error.sqlstate(),
            Self::SegmentSize(_) => SqlState::FEATURE_NOT_SUPPORTED,
            Self::Io {
                cause: SysError::NoSpace,
                ..
            } => SqlState::DISK_FULL,
            Self::NoCopy(problems) if problems.contains(&Problem::Unreadable) => SqlState::IO_ERROR,
            Self::Io { .. } | Self::NotWritten(_) | Self::Stopped => SqlState::IO_ERROR,
            Self::Backwards(_) => SqlState::INTERNAL_ERROR,
            Self::MarkBesideManifest
            | Self::Lost(_)
            | Self::NoCopy(_)
            | Self::Contradiction(_)
            | Self::SegmentMissing { .. }
            | Self::OtherPageFile
            | Self::Exhausted => SqlState::DATA_CORRUPTED,
        }
    }

    fn hint(&self) -> Option<&str> {
        match self {
            Self::NoDatabase => {
                Some("check the path and that its file system is mounted, or create a database")
            }
            Self::Unfinished => Some("create the database again in the same directory"),
            Self::Refused { error, .. } => error.hint(),
            Self::SegmentSize(_) => {
                Some("open the database with the Columnite version that wrote it, or a newer one")
            }
            Self::Contradiction(_) => Some(
                "if one of the files was put there by hand, move it out of the data directory; \
                 otherwise restore the database from a backup",
            ),
            Self::Io {
                cause: SysError::NoSpace,
                ..
            } => Some("free space on the device that holds the data directory, then try again"),
            Self::Io {
                cause: cause @ SysError::Foreign,
                ..
            } => cause.hint(),
            // Only for a failing device: `EACCES`, say, tells nothing about
            // the copy. This one may be the only good one.
            Self::Io {
                file,
                cause: SysError::Io,
                ..
            }
            | Self::NotWritten(file)
                if FILES.contains(file) =>
            {
                Some(
                    "check the device and the system log; if this file keeps failing, the \
                     other copy is valid in `columnitectl dump-manifest` and the WAL segment it \
                     names exists, move this one out of the data directory and start again",
                )
            }
            Self::Io { .. } | Self::NotWritten(_) | Self::Stopped => {
                Some("check the device and the system log, then restart the database")
            }
            Self::Backwards(_) => None,
            Self::PageFile(error) if error.is_unsupported() => {
                Some("open the database with the Columnite version that wrote it, or a newer one")
            }
            _ => Some("restore the database from a backup; do not delete manifest or WAL files"),
        }
    }
}

/// Names the operation and the file of an I/O error.
pub(crate) fn failed(
    operation: &'static str,
    file: &'static str,
) -> impl Fn(SysError) -> ManifestError {
    move |cause| ManifestError::Io {
        operation,
        file,
        cause,
    }
}

/// The manifest of an open database.
///
/// [`crate::create`] makes the first one.
///
/// While it exists, both files hold durable copies: the one in use, and one
/// that is as good or older. No file stays open.
pub struct Manifests<E: Env> {
    env: E,
    /// The copy in use.
    current: Manifest,
    /// Index of its file in [`FILES`].
    at: usize,
    keep: Lsn,
    repaired: Option<(&'static str, Problem)>,
    /// An update has begun and not succeeded.
    stopped: bool,
}

impl<E: Env> Manifests<E> {
    /// Finds the copy to use and makes both files good.
    ///
    /// The database may have been open before only if its process is gone
    /// with all its I/O. Must be awaited to the end. Nothing is written
    /// before every check has passed.
    ///
    /// # Arguments
    /// * `geometry` - the segment size that this server uses.
    ///
    /// # Errors
    /// Every [`ManifestError`] except `Backwards`, `Exhausted` and `Stopped`.
    /// It can be tried again after each of them.
    pub async fn open(env: E, geometry: Geometry) -> Result<Self, ManifestError> {
        let disk = env.disk();
        check_names(disk).await?;
        // A process that was killed between the last step of a creation and
        // its sync leaves names that a power failure would still take away.
        for dir in ["", PAGES] {
            disk.sync_dir(dir).await.map_err(failed("sync", dir))?;
        }
        let copies = [read_copy(disk, 0).await?, read_copy(disk, 1).await?];
        let choice = choose(copies, geometry, &segments(disk).await?)?;
        check_page_file(disk, choice.current.log).await?;
        let keep = make_good(disk, &choice).await?;
        Ok(Self {
            env,
            current: choice.current,
            at: choice.at,
            keep,
            repaired: choice.problem.map(|p| (FILES[1 - choice.at], p)),
            stopped: false,
        })
    }

    /// Identity of the log, and with it of the database.
    pub const fn log(&self) -> LogId {
        self.current.log
    }

    /// The last checkpoint.
    pub const fn anchor(&self) -> Anchor {
        self.current.anchor
    }

    /// Log segments wholly below this position are not needed by either copy.
    pub const fn keep(&self) -> Lsn {
        self.keep
    }

    /// What was wrong with the other copy when the database was opened, and
    /// its file. The caller reports it: the device may be failing.
    pub fn repaired(&self) -> Option<(&'static str, &Problem)> {
        self.repaired.as_ref().map(|(file, p)| (*file, p))
    }

    /// Makes `anchor` the last checkpoint. Its record must be durable.
    ///
    /// Needs no space on the disk, except where the file system writes every
    /// change to new blocks (Btrfs). Must be awaited to the end. Afterwards
    /// [`Manifests::keep`] has moved on.
    ///
    /// # Errors
    /// [`ManifestError::Backwards`] and [`ManifestError::Exhausted`] before
    /// any I/O. After [`ManifestError::Io`] or [`ManifestError::NotWritten`]
    /// nobody knows which copy the next opening finds, so every later update
    /// is [`ManifestError::Stopped`], and the log has to stop as well.
    pub async fn update(&mut self, anchor: Anchor) -> Result<(), ManifestError> {
        if self.stopped {
            return Err(ManifestError::Stopped);
        }
        let last = self.current.anchor;
        if !anchor.is_possible(self.current.log.geometry)
            || anchor.undo_from < last.undo_from
            || anchor.redo < last.redo
            || anchor.end < last.end
        {
            return Err(ManifestError::Backwards(anchor));
        }
        let Some(sequence) = self.current.sequence.checked_add(1) else {
            return Err(ManifestError::Exhausted);
        };
        let next = Manifest {
            sequence,
            anchor,
            ..self.current
        };
        self.stopped = true;
        let disk = self.env.disk();
        // The other file is the only good one if the device lost or misplaced
        // the last write to this one.
        let own = self.current.encode();
        if read_file(disk, FILES[self.at]).await.as_ref() != Ok(&own) {
            write_file(disk, FILES[self.at], &own, false).await?;
            verify(disk, FILES[self.at], &own).await?;
        }
        write_file(disk, FILES[1 - self.at], &next.encode(), false).await?;
        self.keep = last.undo_from;
        self.current = next;
        self.at = 1 - self.at;
        self.stopped = false;
        Ok(())
    }
}

/// Decides from the names in the directory whether it holds a database.
async fn check_names<D: Disk>(disk: &D) -> Result<(), ManifestError> {
    let names = disk.list("").await.map_err(failed("list", ""))?;
    let there = |name: &str| names.iter().any(|n| n == name);
    let manifest = FILES.iter().any(|f| there(f));
    if there(MARK) {
        return Err(if manifest {
            ManifestError::MarkBesideManifest
        } else {
            ManifestError::Unfinished
        });
    }
    let parts = [segment::DIRECTORY, PAGES];
    if !manifest {
        // Somebody may have prepared a link or a mount, which says so.
        for part in parts.into_iter().filter(|p| there(p)) {
            disk.list(part).await.map_err(failed("list", part))?;
        }
        return Err(if parts.iter().any(|p| there(p)) {
            ManifestError::Lost("the manifest")
        } else {
            ManifestError::NoDatabase
        });
    }
    match parts.into_iter().find(|p| !there(p)) {
        Some(part) => Err(ManifestError::Lost(part)),
        None => Ok(()),
    }
}

/// The numbers of the log segments that exist.
async fn segments<D: Disk>(disk: &D) -> Result<Vec<u64>, ManifestError> {
    let names = disk.list(segment::DIRECTORY).await;
    let names = names.map_err(failed("list", segment::DIRECTORY))?;
    Ok(names
        .iter()
        .filter_map(|name| segment::parse_file_name(name))
        .collect())
}

/// Reads one file of the manifest, up to one byte more than a copy has.
async fn read_file<D: Disk>(disk: &D, name: &str) -> Result<Vec<u8>, SysError> {
    let mut result = try_read(disk, name).await;
    if result == Err(SysError::Io) {
        // One transient error must not cost the newer copy.
        result = try_read(disk, name).await;
    }
    result
}

async fn try_read<D: Disk>(disk: &D, name: &str) -> Result<Vec<u8>, SysError> {
    let file = disk.open(name).await?;
    let read = async {
        let len = usize::try_from(disk.len(file).await?).unwrap_or(usize::MAX);
        let mut bytes = Vec::new();
        let mut io = AlignedBuf::zeroed(2 * MANIFEST_SIZE);
        let len = len.min(MANIFEST_SIZE + 1);
        read_all(disk, file, 0, len, &mut io, &mut bytes).await?;
        Ok(bytes)
    };
    let result = read.await;
    let closed = disk.close(file).await;
    result.and_then(|bytes| closed.map(|()| bytes))
}

/// Reads and checks one copy.
///
/// # Errors
/// [`ManifestError::Io`] for an error that says nothing about the copy.
async fn read_copy<D: Disk>(
    disk: &D,
    at: usize,
) -> Result<Result<Manifest, Problem>, ManifestError> {
    Ok(match read_file(disk, FILES[at]).await {
        Ok(bytes) => Manifest::decode(&bytes).map_err(Problem::Invalid),
        Err(SysError::NotFound) => Err(Problem::Missing),
        Err(SysError::Io) => Err(Problem::Unreadable),
        Err(cause) => return Err(failed("read", FILES[at])(cause)),
    })
}

/// The copy to use.
#[derive(Debug, PartialEq, Eq)]
struct Choice {
    current: Manifest,
    /// Index of its file.
    at: usize,
    /// The other copy, if it is older and has all its log.
    fallback: Option<Manifest>,
    /// What is wrong with the other copy.
    problem: Option<Problem>,
}

/// Chooses the copy to use.
///
/// # Arguments
/// * `segments` - the numbers of the log segments that exist.
fn choose(
    copies: [Result<Manifest, Problem>; 2],
    geometry: Geometry,
    segments: &[u64],
) -> Result<Choice, ManifestError> {
    for (file, copy) in FILES.iter().zip(&copies) {
        if let Err(Problem::Invalid(error)) = copy
            && error.is_refused()
        {
            return Err(ManifestError::Refused {
                file,
                error: *error,
            });
        }
    }
    let (at, current, other) = match copies {
        [Err(a), Err(b)] => return Err(ManifestError::NoCopy([a, b])),
        [Ok(a), Err(b)] => (0, a, Err(b)),
        [Err(a), Ok(b)] => (1, b, Err(a)),
        [Ok(a), Ok(b)] => {
            let (at, new, old) = if b.sequence > a.sequence {
                (1, b, a)
            } else {
                (0, a, b)
            };
            let same = new.sequence == old.sequence;
            // An update never lets a position go down.
            let back = new.anchor.undo_from < old.anchor.undo_from
                || new.anchor.redo < old.anchor.redo
                || new.anchor.end < old.anchor.end;
            if new.log != old.log || back || (same && new != old) {
                return Err(ManifestError::Contradiction(Box::new([a, b])));
            }
            (at, new, Ok(old))
        }
    };
    if current.log.geometry != geometry {
        let size = current.log.geometry.segment_size();
        return Err(ManifestError::SegmentSize(size));
    }
    let first = |m: &Manifest| geometry.locate(m.anchor.undo_from).0;
    let has_log = |m: &Manifest| segments.contains(&first(m));
    let (fallback, problem) = match other {
        Err(problem) => (None, Some(problem)),
        // A second copy of the same.
        Ok(old) if old == current => (None, None),
        Ok(old) if !has_log(&old) => (None, Some(Problem::LogGone(old.sequence))),
        Ok(old) => {
            let gap = old.sequence + 1 != current.sequence;
            (Some(old), gap.then_some(Problem::Gap(old.sequence)))
        }
    };
    // No fallback to the older copy: its log would end early without a sign.
    if !has_log(&current) {
        return Err(ManifestError::SegmentMissing {
            file: FILES[at],
            sequence: current.sequence,
            segment: first(&current),
            other: problem,
        });
    }
    Ok(Choice {
        current,
        at,
        fallback,
        problem,
    })
}

/// Checks the header of the page file. With a manifest it must be there.
async fn check_page_file<D: Disk>(disk: &D, log: LogId) -> Result<(), ManifestError> {
    let file = match disk.open(PAGE_FILE).await {
        Ok(file) => file,
        Err(SysError::NotFound) => return Err(ManifestError::Lost(PAGE_FILE)),
        Err(e) => return Err(failed("open", PAGE_FILE)(e)),
    };
    let read = async {
        let len = usize::try_from(disk.len(file).await?).unwrap_or(usize::MAX);
        let (mut io, mut slot) = (AlignedBuf::zeroed(PAGE_SIZE), Vec::new());
        read_all(disk, file, 0, len.min(PAGE_SIZE), &mut io, &mut slot).await?;
        Ok(slot)
    };
    let result = read.await;
    let closed = disk.close(file).await;
    let slot = result.and_then(|slot| closed.map(|()| slot));
    let slot = slot.map_err(failed("read", PAGE_FILE))?;
    let header = FileHeader::decode(&slot).map_err(ManifestError::PageFile)?;
    if header.cluster_id == log.cluster_id {
        Ok(())
    } else {
        Err(ManifestError::OtherPageFile)
    }
}

/// Makes both copies durable.
///
/// # Returns
/// The position below which neither copy needs the log.
async fn make_good<D: Disk>(disk: &D, choice: &Choice) -> Result<Lsn, ManifestError> {
    let (own, other) = (choice.at, 1 - choice.at);
    let bytes = choice.current.encode();
    // Before any write: if the process that wrote this copy was killed before
    // its fsync, one of the writes below that lands on the wrong file would
    // put both copies in doubt.
    let file = open_file(disk, FILES[own]).await?;
    sync_and_close(disk, FILES[own], file).await?;
    let beside = if let Some(old) = choice.fallback {
        // A precaution as well: every path known makes the older copy
        // durable before it can be a fallback.
        let file = open_file(disk, FILES[other]).await?;
        sync_and_close(disk, FILES[other], file).await?;
        old.encode()
    } else {
        let create = choice.problem == Some(Problem::Missing);
        write_file(disk, FILES[other], &bytes, create).await?;
        bytes.clone()
    };
    // The fsync above proves nothing if an earlier one failed.
    write_file(disk, FILES[own], &bytes, false).await?;
    // A precaution: no single fault is known that only this one finds.
    verify(disk, FILES[own], &bytes).await?;
    verify(disk, FILES[other], &beside).await?;
    let oldest = choice.fallback.as_ref().unwrap_or(&choice.current);
    Ok(oldest.anchor.undo_from)
}

async fn open_file<D: Disk>(disk: &D, name: &'static str) -> Result<FileId, ManifestError> {
    disk.open(name).await.map_err(failed("open", name))
}

pub(crate) async fn sync_and_close<D: Disk>(
    disk: &D,
    name: &'static str,
    file: FileId,
) -> Result<(), ManifestError> {
    let synced = disk.fsync(file).await;
    let closed = disk.close(file).await;
    synced.map_err(failed("fsync", name))?;
    closed.map_err(failed("close", name))
}

/// Writes a whole copy and makes it durable.
///
/// # Arguments
/// * `create` - the file does not exist. Its name is made durable too.
pub(crate) async fn write_file<D: Disk>(
    disk: &D,
    name: &'static str,
    copy: &[u8],
    create: bool,
) -> Result<(), ManifestError> {
    let file = if create {
        disk.create(name).await.map_err(failed("create", name))?
    } else {
        open_file(disk, name).await?
    };
    let write = async {
        let len = disk.len(file).await.map_err(failed("stat", name))?;
        if len > MANIFEST_SIZE as u64 {
            let cut = disk.set_len(file, MANIFEST_SIZE as u64).await;
            cut.map_err(failed("truncate", name))?;
        }
        let buf = AlignedBuf::from_slice(copy);
        write_all(disk, &|| Ok(file), &failed("write", name), 0, buf)
            .await
            .0
    };
    if let Err(e) = write.await {
        // The first error counts.
        let _ = disk.close(file).await;
        return Err(e);
    }
    sync_and_close(disk, name, file).await?;
    if create {
        disk.sync_dir("").await.map_err(failed("sync", ""))?;
    }
    Ok(())
}

/// Reads a file back.
///
/// # Errors
/// [`ManifestError::NotWritten`] if it does not hold `copy`.
pub(crate) async fn verify<D: Disk>(
    disk: &D,
    name: &'static str,
    copy: &[u8],
) -> Result<(), ManifestError> {
    let bytes = read_file(disk, name).await.map_err(failed("read", name))?;
    if bytes == copy {
        Ok(())
    } else {
        Err(ManifestError::NotWritten(name))
    }
}

#[cfg(test)]
mod tests;
