// SPDX-License-Identifier: AGPL-3.0-only

//! Creating a database (P1-A18, Creation).
//!
//! Creation starts with an empty file, the mark, and ends by renaming it to
//! the first manifest. So at any moment the directory tells whether it holds
//! a database, an unfinished creation, or something else that nobody may
//! overwrite.

use std::fmt;

use columnite_base::error::{SqlError, SqlState};
use columnite_base::id::Lsn;
use columnite_base::memory::MemoryBudget;
use columnite_buffer::mapping;
use columnite_buffer::page::{FileHeader, PAGE_SIZE, PageCodec, PageError};
use columnite_sys::buf::AlignedBuf;
use columnite_sys::io::{read_all, write_all};
use columnite_sys::{Disk, Env, SysError};
use columnite_wal::error::WalError;
use columnite_wal::scan::Anchor;
use columnite_wal::segment::{self, FIRST_SEGMENT, Geometry, LogId, SEGMENT_HEADER, SegmentHeader};

use crate::manifest::{MANIFEST_SIZE, Manifest, TIMELINE};
use crate::manifests::{
    FILES, MARK, ManifestError, Manifests, PAGE_FILE, PAGES, failed, sync_and_close, verify,
    write_file,
};

/// Why a database was not created.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CreateError {
    /// The directory holds a database.
    Exists,
    /// This file or directory is not part of an unfinished creation.
    NotEmpty(String),
    /// The mark of an unfinished creation is there, but this file of the log
    /// shows that the database was in use.
    Used(String),
    /// The state of the directory or an I/O error. The creation can be
    /// started again after an I/O error.
    Files(ManifestError),
    /// Creating the log failed. The creation can be started again.
    Log(WalError),
    /// The database exists, but its second copy of the manifest could not be
    /// made. The next opening does it.
    Incomplete(ManifestError),
}

impl fmt::Display for CreateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exists => f.write_str("the data directory already holds a database"),
            Self::NotEmpty(name) => {
                write!(f, "the data directory is not empty: it holds {name}")
            }
            Self::Used(name) => write!(
                f,
                "the data directory holds a database that was in use, but no manifest: {MARK} \
                 exists, and also {name}"
            ),
            Self::Files(e) => e.fmt(f),
            Self::Log(e) => e.fmt(f),
            Self::Incomplete(e) => {
                write!(
                    f,
                    "the database was created, but not its second manifest: {e}"
                )
            }
        }
    }
}

impl std::error::Error for CreateError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Files(e) | Self::Incomplete(e) => Some(e),
            Self::Log(e) => Some(e),
            _ => None,
        }
    }
}

impl SqlError for CreateError {
    fn sqlstate(&self) -> SqlState {
        match self {
            Self::Exists | Self::NotEmpty(_) => SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            Self::Used(_) => SqlState::DATA_CORRUPTED,
            Self::Files(e) | Self::Incomplete(e) => e.sqlstate(),
            Self::Log(e) => e.sqlstate(),
        }
    }

    fn hint(&self) -> Option<&str> {
        match self {
            Self::Exists => Some("open it, or choose another directory"),
            Self::NotEmpty(_) => Some("choose an empty directory"),
            Self::Used(_) => Some(
                "the device may have lost the manifest; do not delete anything, and restore the \
                 database from a backup",
            ),
            Self::Files(e)
            | Self::Incomplete(
                e @ ManifestError::Io {
                    cause: SysError::Foreign,
                    ..
                },
            ) => e.hint(),
            Self::Log(e) => e.hint(),
            Self::Incomplete(_) => Some("check the device, then open the database"),
        }
    }
}

impl From<ManifestError> for CreateError {
    fn from(e: ManifestError) -> Self {
        Self::Files(e)
    }
}

/// Creates a database in the empty data directory, or finishes a creation
/// that was interrupted. Must be awaited to the end.
///
/// When it returns, the database is durable and can be opened.
///
/// # Arguments
/// * `geometry` - the size of its log segments, for good.
/// * `budget` - where the memory for the first segment is reserved.
///
/// # Returns
/// The identity of the new database.
///
/// # Errors
/// [`CreateError`]. Nothing was changed after `Exists`, `NotEmpty` and
/// `Used`.
pub async fn create<E: Env + Clone>(
    env: E,
    geometry: Geometry,
    budget: &MemoryBudget,
) -> Result<LogId, CreateError> {
    let disk = env.disk();
    let started = check_empty(disk).await?;
    let sync = async |dir: &'static str| disk.sync_dir(dir).await.map_err(failed("sync", dir));
    if !started {
        let file = disk.create(MARK).await.map_err(failed("create", MARK))?;
        disk.close(file).await.map_err(failed("close", MARK))?;
    }
    // Also if the mark was found: it may not be durable yet, and nothing may
    // be there without it. A file system that makes names durable in their
    // order sees to that anyway.
    sync("").await?;
    if started {
        check_unused(disk).await?;
    }
    for dir in [segment::DIRECTORY, PAGES] {
        match disk.create_dir(dir).await {
            Ok(()) | Err(SysError::AlreadyExists) => {}
            Err(e) => return Err(failed("create", dir)(e).into()),
        }
    }
    sync("").await?;

    let mut cluster_id = [0; 16];
    cluster_id[..8].copy_from_slice(&env.next_u64().to_le_bytes());
    cluster_id[8..].copy_from_slice(&env.next_u64().to_le_bytes());
    let log = LogId {
        cluster_id,
        timeline: TIMELINE,
        geometry,
    };
    let created = columnite_wal::open::create(&env, &log, budget).await;
    created.map_err(CreateError::Log)?;
    create_page_file(disk, &FileHeader { cluster_id }).await?;
    sync(PAGES).await?;

    let start = geometry.segment_start(FIRST_SEGMENT);
    let first = Manifest {
        log,
        sequence: 1,
        anchor: Anchor::new_log(start.unwrap_or(Lsn::new(0))),
    };
    let bytes = first.encode();
    write_file(disk, MARK, &bytes, false).await?;
    // A lost write would become a manifest that neither an opening nor
    // another creation accepts.
    verify(disk, MARK, &bytes).await?;
    let renamed = disk.rename(MARK, FILES[0]).await;
    renamed.map_err(failed("rename", MARK))?;
    // From here on this is a database. Opening syncs the root and makes the
    // second copy.
    let opened = Manifests::open(env.clone(), geometry).await;
    opened.map_err(CreateError::Incomplete)?;
    Ok(log)
}

/// Decides from the names in the directory whether a database may be created.
///
/// # Returns
/// `true` if an earlier creation did not finish.
async fn check_empty<D: Disk>(disk: &D) -> Result<bool, CreateError> {
    let names = disk.list("").await.map_err(failed("list", ""))?;
    let there = |name: &str| names.iter().any(|n| n == name);
    let started = there(MARK);
    if FILES.iter().any(|f| there(f)) {
        return Err(if started {
            ManifestError::MarkBesideManifest.into()
        } else {
            CreateError::Exists
        });
    }
    let parts = [segment::DIRECTORY, PAGES];
    if !started && parts.iter().any(|p| there(p)) {
        // Somebody may have prepared a link or a mount, which is no loss.
        for part in parts.into_iter().filter(|p| there(p)) {
            disk.list(part).await.map_err(failed("list", part))?;
        }
        return Err(ManifestError::Lost("the manifest").into());
    }
    // The root of an ext4 file system has `lost+found`.
    let known = |n: &String| n == MARK || n == "lost+found" || parts.iter().any(|p| n == p);
    match names.iter().find(|n| !known(n)) {
        Some(name) => Err(CreateError::NotEmpty(name.clone())),
        None => Ok(started),
    }
}

/// Checks that everything beside the mark is from an unfinished creation,
/// before anything is written: what is there may be a database whose
/// manifest the device lost.
async fn check_unused<D: Disk>(disk: &D) -> Result<(), CreateError> {
    // The mark is empty or holds the first copy, which a creation writes.
    let mark = read_prefix(disk, MARK, MANIFEST_SIZE + 1).await;
    match mark {
        Ok(bytes) if bytes.len() <= MANIFEST_SIZE => {}
        // A directory, or not a mark.
        // A link or a mount keeps its own error and hint (review 4B).
        Ok(_) | Err(SysError::InvalidInput(_)) => {
            return Err(CreateError::NotEmpty(MARK.to_owned()));
        }
        Err(e) => return Err(failed("read", MARK)(e).into()),
    }
    let list = async |dir: &'static str| match disk.list(dir).await {
        Err(SysError::NotFound) => Ok(Vec::new()),
        names => names.map_err(failed("list", dir)),
    };
    let first = segment::file_name(FIRST_SEGMENT);
    let unfinished = first.replace(".wal", ".tmp");
    let mut used = None;
    for name in list(segment::DIRECTORY).await? {
        let path = format!("{}/{name}", segment::DIRECTORY);
        // The first segment, and the file it is made in, are replaced only
        // if nothing was ever written to them (review 4B).
        if name == first || name == unfinished {
            match is_unused(disk, &path).await {
                Ok(true) => {}
                Ok(false) => used = used.or(Some(path)),
                Err(SysError::InvalidInput(_)) => return Err(CreateError::NotEmpty(path)),
                Err(e) => return Err(failed("read", "WAL segment 1")(e).into()),
            }
        } else if segment::parse_file_name(&name).is_some() {
            return Err(CreateError::Used(path));
        } else {
            return Err(CreateError::NotEmpty(path));
        }
    }
    if let Some(path) = used {
        return Err(CreateError::Used(path));
    }
    for name in list(PAGES).await? {
        let path = format!("{PAGES}/{name}");
        if path != PAGE_FILE {
            return Err(CreateError::NotEmpty(path));
        }
        match page_file_unused(disk).await {
            Ok(true) => {}
            Ok(false) => return Err(CreateError::Used(path)),
            Err(SysError::InvalidInput(_)) => return Err(CreateError::NotEmpty(path)),
            Err(e) => return Err(failed("read", PAGE_FILE)(e).into()),
        }
    }
    Ok(())
}

/// Reads at most `max` bytes from the start of `path`.
async fn read_prefix<D: Disk>(disk: &D, path: &str, max: usize) -> Result<Vec<u8>, SysError> {
    let file = disk.open(path).await?;
    let read = async {
        let len = usize::try_from(disk.len(file).await?).map_or(max, |l| l.min(max));
        let (mut io, mut bytes) = (AlignedBuf::zeroed(len.next_multiple_of(4096)), Vec::new());
        read_all(disk, file, 0, len, &mut io, &mut bytes).await?;
        Ok(bytes)
    };
    let bytes = read.await;
    let closed = disk.close(file).await;
    bytes.and_then(|bytes| closed.map(|()| bytes))
}

/// `true` if no record can be in this first segment, so that replacing it
/// loses nothing: every byte after the header is zero, and the header is
/// zero too (a write the device dropped) or that of a first segment of this
/// format.
///
/// # Complexity
/// Reads the whole file, in pieces of 1 MiB; only a creation that is
/// finished after an interruption gets here.
async fn is_unused<D: Disk>(disk: &D, path: &str) -> Result<bool, SysError> {
    const PIECE: usize = 1 << 20;
    let header = read_prefix(disk, path, SEGMENT_HEADER).await?;
    if header.iter().any(|&b| b != 0) {
        let Ok(h) = SegmentHeader::decode(&header) else {
            return Ok(false);
        };
        if h.number != FIRST_SEGMENT || h.log.timeline != TIMELINE {
            return Ok(false);
        }
    }
    let read = async {
        let file = disk.open(path).await?;
        let read = async {
            // No segment is larger; a larger file is not one a creation
            // left (broad review B1).
            const LARGEST: u64 = 1 << 30;
            let size = disk.len(file).await?;
            if size > LARGEST {
                return Ok(false);
            }
            let size = usize::try_from(size).unwrap_or(usize::MAX);
            let (mut io, mut bytes) = (AlignedBuf::zeroed(PIECE), Vec::new());
            let mut at = SEGMENT_HEADER;
            while at < size {
                let len = PIECE.min(size - at);
                read_all(disk, file, at as u64, len, &mut io, &mut bytes).await?;
                if bytes.iter().any(|&b| b != 0) {
                    return Ok(false);
                }
                at += len;
            }
            Ok(true)
        };
        let unused = read.await;
        let closed = disk.close(file).await;
        unused.and_then(|unused| closed.map(|()| unused))
    };
    read.await
}

/// `true` if the page file may be what a creation wrote: no page was ever
/// allocated in it (that grows it past the three slots of a new file), and
/// its first slot holds a header of this format or was never written. A
/// creation cut off can leave nothing else there, so a file of another
/// format, or of another program, is kept (review 4B).
async fn page_file_unused<D: Disk>(disk: &D) -> Result<bool, SysError> {
    let initial = 3 * PAGE_SIZE;
    let bytes = read_prefix(disk, PAGE_FILE, initial + 1).await?;
    if bytes.len() > initial {
        return Ok(false);
    }
    // A shorter file is read as if the rest were zeros, as it was written.
    let mut slot = bytes;
    slot.resize(PAGE_SIZE, 0);
    Ok(matches!(
        FileHeader::decode(&slot),
        Ok(_) | Err(PageError::NeverWritten)
    ))
}

/// Writes the page file with its header and an empty mapping, replacing one that an
/// unfinished creation left.
async fn create_page_file<D: Disk>(disk: &D, header: &FileHeader) -> Result<(), ManifestError> {
    let file = match disk.create(PAGE_FILE).await {
        Err(SysError::AlreadyExists) => {
            let removed = disk.remove(PAGE_FILE).await;
            removed.map_err(failed("remove", PAGE_FILE))?;
            disk.create(PAGE_FILE).await
        }
        created => created,
    };
    let file = file.map_err(failed("create", PAGE_FILE))?;
    let mut bytes = header.encode();
    bytes.extend(mapping::initial(&PageCodec::new(header.cluster_id), 1));
    let buf = AlignedBuf::from_slice(&bytes);
    let written = write_all(disk, &|| Ok(file), &failed("write", PAGE_FILE), 0, buf).await;
    if let Err(e) = written.0 {
        // The first error counts.
        let _ = disk.close(file).await;
        return Err(e);
    }
    sync_and_close(disk, PAGE_FILE, file).await
}

#[cfg(test)]
mod tests;
