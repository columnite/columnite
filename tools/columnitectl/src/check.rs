// SPDX-License-Identifier: AGPL-3.0-only

//! `check`: would a stopped database open, and is everything in it right
//! (P1-A23)?
//!
//! The engine itself opens the database, so recovery is that of the server,
//! but on an [`overlay`] that keeps all writes in memory. Then every page is
//! read and checked.

mod overlay;

use std::fmt::Write as _;
use std::fs::File;
use std::io::Read as _;
use std::path::Path;

use columnite_base::error::{SqlError, SqlState};
use columnite_base::id::Lsn;
use columnite_base::memory::{Limit, MemoryBudget};
use columnite_storage::database::{Database, MIN_LOG_BUFFER, MIN_VERSIONS};
use columnite_storage::manifest::{MANIFEST_SIZE, Manifest};
use columnite_storage::manifests::FILES;
use columnite_storage::store::{Checkpoints, Config};
use columnite_storage::verify::{Report, verify};
use columnite_wal::segment::Geometry;

use overlay::OverlayEnv;

/// The most bytes of recovery's changes that are kept in memory.
const MAX_OVERLAY: u64 = 4 << 30;
/// Pages in the pool: 64 MiB.
const FRAMES: usize = 4096;

/// Why a check did not succeed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckError {
    /// Nothing can be said about the database.
    Unable(String),
    /// The database is damaged.
    Damaged(String),
}

/// What was found after the recovery.
struct Found {
    end: Lsn,
    report: Report,
}

/// Checks a data directory. Nothing in it is changed.
///
/// # Arguments
/// * `root` - the directory. No server may use it.
///
/// # Returns
/// What was found, as `key: value` lines.
///
/// # Errors
/// [`CheckError`]: the first fault, and before it what is wrong with the
/// copies of the manifest.
///
/// # Complexity
/// Reads every page once. Memory: 64 MiB, the pages that recovery changes,
/// and a few bytes per page and row.
pub fn check(root: &str) -> Result<String, CheckError> {
    check_with(Path::new(root), MAX_OVERLAY)
}

/// Opens a directory without following a link at its end.
#[expect(
    clippy::disallowed_methods,
    reason = "a tool, not the engine (rule M2 scope)"
)]
fn open_directory(root: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(root)
}

#[cfg(test)]
thread_local! {
    /// The segment size the check requires: the server's, or that of the
    /// small databases of tests.
    pub(crate) static GEOMETRY: std::cell::Cell<Geometry> =
        const { std::cell::Cell::new(Geometry::DEFAULT) };
}

/// The segment size that the server requires, and so the check.
fn geometry() -> Geometry {
    #[cfg(test)]
    return GEOMETRY.with(std::cell::Cell::get);
    #[cfg(not(test))]
    Geometry::DEFAULT
}

fn check_with(root: &Path, limit: u64) -> Result<String, CheckError> {
    let unable = |e: &dyn std::fmt::Display| CheckError::Unable(format!("{}: {e}", root.display()));
    // A directory, not a link or a FIFO that would block (broad review B1).
    let lock = open_directory(root).map_err(|e| unable(&e))?;
    // The same lock as the server's. It ends with the file.
    lock.try_lock()
        .map_err(|_| unable(&"a server or another check uses it"))?;
    let env = OverlayEnv::new(root, limit).map_err(CheckError::Unable)?;

    let (manifest, notes) = manifest(root).map_err(|e| unable(&e))?;

    let config = Config {
        // The server's: a database of another segment size is one that the
        // server refuses (broad review A2).
        geometry: geometry(),
        log_buffer: MIN_LOG_BUFFER,
        versions: MIN_VERSIONS,
        budget: MemoryBudget::root("check", Limit::Unlimited),
        max_frames: FRAMES,
        grow_by: 1 << 20,
        // The database sets it.
        apply: |_, _| false,
        check: |_| None,
        undo: |_| None,
        // It changes the overlay, not the files, and only by recovery.
        checkpoints: Checkpoints::OFF,
        free_trees: false,
    };
    let found = env.run(open_and_verify(env.clone(), config));
    let found = found.map_err(CheckError::Unable)?;
    let found = found.map_err(|(state, e)| {
        let message = [notes.clone(), vec![e]].concat().join("\n");
        if state == SqlState::DATA_CORRUPTED {
            return CheckError::Damaged(message);
        }
        let below = env.failure().map(|why| format!(" ({why})"));
        CheckError::Unable(message + &below.unwrap_or_default())
    })?;
    // The lock kept the copies as they were.
    let manifest = manifest.ok_or_else(|| unable(&"the manifest changed during the check"))?;
    Ok(render(&manifest, &notes, &found))
}

/// Looks at both copies of the manifest before the opening, which repairs a
/// damaged one. One unusable copy is no fault: a crash can leave it. What
/// is wrong with both, the opening tells as the server would.
///
/// # Returns
/// The newest good copy, if there is one, and what is wrong with the others.
///
/// # Errors
/// A copy of a format this tool does not know.
#[expect(
    clippy::disallowed_methods,
    reason = "a tool, not the engine (rule M2 scope)"
)]
fn manifest(root: &Path) -> Result<(Option<Manifest>, Vec<String>), String> {
    let (mut damaged, mut newest) = (Vec::new(), None::<Manifest>);
    // The server judges the first refused copy, in this order (broad review
    // A2): a newer format there cannot be checked, damage there is damage.
    let mut refused = false;
    for file in FILES {
        // No more than a copy can be, and one byte to tell it is longer.
        let read = File::open(root.join(file)).and_then(|copy| {
            let mut bytes = Vec::new();
            copy.take(MANIFEST_SIZE as u64 + 1)
                .read_to_end(&mut bytes)?;
            Ok(bytes)
        });
        match read.map(|copy| Manifest::decode(&copy)) {
            Ok(Ok(copy)) => {
                if newest.as_ref().is_none_or(|n| n.sequence < copy.sequence) {
                    newest = Some(copy);
                }
            }
            Ok(Err(e)) if e.is_unsupported() && !refused => return Err(format!("{file}: {e}")),
            Ok(Err(e)) => {
                refused |= e.is_refused();
                damaged.push(format!("{file}: {e}"));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                damaged.push(format!("{file}: it is missing"));
            }
            Err(e) => damaged.push(format!("{file}: {e}")),
        }
    }
    Ok((newest, damaged))
}

/// Its class and its text.
fn told(e: &impl SqlError) -> (SqlState, String) {
    (e.sqlstate(), e.to_string())
}

async fn open_and_verify(env: OverlayEnv, config: Config) -> Result<Found, (SqlState, String)> {
    let db = Database::open(env.clone(), config)
        .await
        .map_err(|e| told(&e))?;
    let log = db.store().log();
    // As the server judges a page that it reads after the opening: by where
    // the log is then. The checkpoint's own record comes after it.
    let end = db.store().wal().insert_position();
    // Now the page file in the overlay has everything.
    let done = db.checkpoint().await;
    let closed = db.close().await;
    done.and(closed).map_err(|e| told(&e))?;
    let report = verify(&env, log.cluster_id, end)
        .await
        .map_err(|e| told(&e))?;
    Ok(Found { end, report })
}

fn render(manifest: &Manifest, notes: &[String], found: &Found) -> String {
    let mut out = String::new();
    let Report {
        tables,
        mapping,
        free,
    } = found.report;
    let _ = write!(
        out,
        "cluster_id: {}\nredo_lsn: {}\nlog_end: {}\ntables: {}\nindexes: {}\nrows: {}\n\
         stale_index_entries: {}\npages: {}\nfree_pages: {free}\n",
        crate::hex(&manifest.log.cluster_id),
        manifest.anchor.redo,
        found.end,
        tables.tables,
        tables.indexes,
        tables.rows,
        tables.stale,
        tables.pages + mapping + free,
    );
    for note in notes {
        let _ = writeln!(
            out,
            "note: {note}; a crash can leave this, and the next opening repairs it"
        );
    }
    out.push_str(
        "note: index keys were not compared with the rows' values, nor unique indexes \
         for doubles: that needs the catalog\n",
    );
    out.push_str("status: ok\n");
    out
}

#[cfg(test)]
mod tests;
