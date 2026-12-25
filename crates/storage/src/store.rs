// SPDX-License-Identifier: AGPL-3.0-only

//! An open database below its tables: manifest, log and page pool, with
//! recovery when it is opened and checkpoints while it runs (P1-D6).

use std::fmt;
use std::rc::Rc;

use columnite_base::error::{SqlError, SqlState};
use columnite_base::memory::MemoryBudget;
use columnite_buffer::change::{Apply, Check, Undo};
use columnite_buffer::page::PageCodec;
use columnite_buffer::pool::{self, Pool, PoolError};
use columnite_sys::{Disk, Env, FileId, JoinHandle, SysError};
use columnite_txn::manager::Manager;
use columnite_wal::error::WalError;
use columnite_wal::open::{self, Opening};
use columnite_wal::record::{RM_LOG, RM_TXN, Record};
use columnite_wal::segment::{Geometry, LogId};
use columnite_wal::writer::Wal;

use crate::manifests::{ManifestError, Manifests, PAGE_FILE};

mod analysis;
mod checkpointer;
pub(crate) mod undo;

pub(crate) use checkpointer::passing;

use analysis::Analysis;
pub use checkpointer::Checkpoints;
use checkpointer::Shared;
pub(crate) use checkpointer::yield_now;

/// How a database is opened.
#[derive(Clone)]
pub struct Config {
    /// Size of the log segments that this server uses.
    pub geometry: Geometry,
    /// Limit of the log buffer in bytes, 64 KiB to 1 GiB.
    pub log_buffer: u64,
    /// Where all memory is reserved.
    pub budget: MemoryBudget,
    /// Bytes for the old versions of rows, reserved when a
    /// [`Database`](crate::database::Database) opens, with 1 MiB more for old
    /// index entries. The store below needs none.
    pub versions: usize,
    /// The most pages in memory.
    pub max_frames: usize,
    /// Bytes that the page file grows by, a multiple of the page size.
    pub grow_by: u64,
    /// Applies the records of all resource managers but the log
    /// and the mapping.
    pub apply: Apply,
    /// Finds out what reverses a change of a transaction, for those that a
    /// crash has left unfinished.
    pub undo: Undo,
    /// Checks a page that comes into memory from the file or from an image.
    pub check: Check,
    /// When checkpoints are taken without being asked for.
    pub checkpoints: Checkpoints,
    /// Whether a [`Database`](crate::database::Database) gives the pages of
    /// dropped trees back. Only for those who look at the pages of an open
    /// one, or want nothing to be changed, it is `false`.
    pub free_trees: bool,
}

/// Why a database cannot be opened or go on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoreError {
    /// The manifest.
    Manifest(ManifestError),
    /// The log.
    Log(WalError),
    /// The pages.
    Pages(PoolError),
    /// An operation on the page file itself failed: `open` or `close`.
    PageFile {
        /// What was done.
        operation: &'static str,
        /// Why it failed.
        cause: SysError,
    },
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Manifest(e) => e.fmt(f),
            Self::Log(e) => e.fmt(f),
            Self::Pages(e) => e.fmt(f),
            Self::PageFile { operation, cause } => write!(f, "{operation} of {PAGE_FILE}: {cause}"),
        }
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(match self {
            Self::Manifest(e) => e,
            Self::Log(e) => e,
            Self::Pages(e) => e,
            Self::PageFile { cause, .. } => cause,
        })
    }
}

impl SqlError for StoreError {
    fn sqlstate(&self) -> SqlState {
        match self {
            Self::Manifest(e) => e.sqlstate(),
            Self::Log(e) => e.sqlstate(),
            Self::Pages(e) => e.sqlstate(),
            Self::PageFile { .. } => SqlState::IO_ERROR,
        }
    }

    fn hint(&self) -> Option<&str> {
        match self {
            Self::Manifest(e) => e.hint(),
            Self::Log(e) => e.hint(),
            Self::Pages(e) => e.hint(),
            Self::PageFile { cause, .. } => cause
                .hint()
                .or(Some("check the device and the system log, then try again")),
        }
    }
}

impl From<ManifestError> for StoreError {
    fn from(e: ManifestError) -> Self {
        Self::Manifest(e)
    }
}

impl From<WalError> for StoreError {
    fn from(e: WalError) -> Self {
        Self::Log(e)
    }
}

impl From<PoolError> for StoreError {
    fn from(e: PoolError) -> Self {
        Self::Pages(e)
    }
}

/// An open database below its tables.
///
/// It must be closed with [`Store::close`] before it is opened again in the
/// same process, also after an error. Dropped without it, its tasks go on,
/// as those of the log do.
pub struct Store<E: Env> {
    env: E,
    shared: Rc<Shared<E>>,
    task: JoinHandle<()>,
    file: FileId,
    log: LogId,
    repaired: Option<String>,
    undone_runs: u64,
}

impl<E: Env + Clone + 'static> Store<E> {
    /// Opens a database and brings its pages to the state of the log's end.
    ///
    /// The database may have been open before only if its process is gone
    /// with all its I/O, or if it was closed. Must be awaited to the end.
    ///
    /// # Errors
    /// [`StoreError`]. Everything is closed then, and after an I/O error it
    /// can be tried again.
    ///
    /// # Panics
    /// If the configuration allows no frame or no growth, as
    /// [`Pool::start`].
    pub async fn open(env: E, config: Config) -> Result<Self, StoreError> {
        let manifests = Manifests::open(env.clone(), config.geometry).await?;
        let log = open::Config {
            log: manifests.log(),
            buffer_limit: config.log_buffer,
            budget: config.budget.clone(),
        };
        let (anchor, keep) = (manifests.anchor(), manifests.keep());
        let mut analysis = Analysis::new(&config.budget);
        let mut visit = |record: &Record<'_>| analysis.visit(record);
        let opening = Opening::start(env.clone(), log, anchor, keep, &mut visit).await?;
        let found = match analysis.finish() {
            Ok(found) => found,
            Err(e) => {
                opening.close().await;
                return Err(e);
            }
        };
        let file = match env.disk().open(PAGE_FILE).await {
            Ok(file) => file,
            Err(e) => {
                opening.close().await;
                return Err(StoreError::PageFile {
                    operation: "open",
                    cause: e,
                });
            }
        };
        let pages = pool::Config {
            file,
            codec: PageCodec::new(manifests.log().cluster_id),
            budget: config.budget.clone(),
            max_frames: config.max_frames,
            grow_by: config.grow_by,
            apply: config.apply,
            check: config.check,
        };
        let pool = Pool::start(
            &env,
            pages,
            anchor.redo,
            opening.end(),
            manifests.log().geometry,
        );
        if let Err(e) = redo(&pool, &opening).await {
            // The first error counts.
            let _ = pool.close().await;
            let _ = env.disk().close(file).await;
            opening.close().await;
            return Err(e);
        }
        let transactions = Manager::new(found.next, opening.end());
        let wal = opening.into_wal();
        let opened = wal.last_group_end();
        pool.attach(wal.clone());
        // Before the checkpointer runs, which would take log space that undo
        // may need.
        let rules = undo::Rules {
            apply: config.apply,
            undo: config.undo,
        };
        let unfinished = &found.unfinished;
        let undone = undo::undo_all(
            &pool,
            &wal,
            &transactions,
            unfinished,
            rules,
            &config.budget,
        );
        let undone_runs = match undone.await {
            Ok(runs) => runs,
            Err(e) => {
                // The first error counts. The log must outlive the pool.
                let _ = pool.close().await;
                let _ = wal.close().await;
                let _ = env.disk().close(file).await;
                return Err(e);
            }
        };
        let repaired = manifests
            .repaired()
            .map(|(file, problem)| format!("{file}: {problem}"));
        let log = manifests.log();
        let shared = Rc::new(Shared::new(
            env.clone(),
            wal,
            pool,
            manifests,
            config.checkpoints,
            (anchor.redo, opened),
            transactions,
        ));
        let task = env.spawn(checkpointer::run(shared.clone()));
        Ok(Self {
            env,
            shared,
            task,
            file,
            log,
            repaired,
            undone_runs,
        })
    }

    /// How many steps the opening took to undo what a crash had left, each
    /// for changes of one page that follow each other.
    pub fn undone_runs(&self) -> u64 {
        self.undone_runs
    }

    /// The pages.
    pub fn pool(&self) -> &Pool<E> {
        &self.shared.pool
    }

    /// Identity of the log, and with it of the database.
    pub const fn log(&self) -> LogId {
        self.log
    }

    /// What was wrong with a copy of the manifest before this opening, which
    /// has repaired it. The device may be failing.
    pub fn repaired(&self) -> Option<&str> {
        self.repaired.as_deref()
    }

    /// The log.
    pub fn wal(&self) -> &Wal<E> {
        &self.shared.wal
    }

    /// The transactions. A checkpoint keeps the log that undo of them needs.
    pub fn transactions(&self) -> &Manager {
        &self.shared.transactions
    }

    /// How many checkpoints were taken without being asked for.
    pub fn automatic_checkpoints(&self) -> u64 {
        self.shared.automatic()
    }

    /// Asks for a checkpoint and waits until one that began after this call
    /// has ended: recovery starts from there the next time, and log that
    /// nobody needs is removed. Others can go on. Dropping the call drops
    /// only the wait (P1-A26).
    ///
    /// # Errors
    /// [`StoreError`]. After a full disk or a lack of memory
    /// ([`WalError::DiskFull`], [`WalError::OutOfMemory`],
    /// [`PoolError::OutOfMemory`]) it can be tried again; after any other the
    /// database has to be closed (review 6B).
    pub async fn checkpoint(&self) -> Result<(), StoreError> {
        self.shared.request().await
    }

    /// Ends all tasks and closes all files. A checkpoint under way is
    /// finished, and if the log has grown since the last one, another is
    /// taken first (P1-A15). Changes whose records are durable are found by
    /// the next opening. Must be awaited to the end.
    ///
    /// # Errors
    /// Why the database had stopped, that of the last checkpoint, or that of
    /// closing the page file. Everything is closed in any case.
    pub async fn close(self) -> Result<(), StoreError> {
        self.shared.stop();
        self.task.await;
        let last = self.shared.last().await;
        // The pool may wait for the log, which must outlive it.
        let pages = self.shared.pool.close().await;
        let log = self.shared.wal.close().await;
        let file = self.env.disk().close(self.file).await;
        last?;
        pages?;
        log?;
        file.map_err(|cause| StoreError::PageFile {
            operation: "close",
            cause,
        })
    }
}

/// Applies the log to the pages, from the redo LSN to its end.
async fn redo<E: Env + Clone + 'static>(
    pool: &Pool<E>,
    opening: &Opening<E>,
) -> Result<(), StoreError> {
    let permit = pool.permit(1).await?;
    let mut replay = opening.replay()?;
    while let Some(groups) = replay.next().await? {
        for record in groups.records() {
            // The log's own records and commits change no page.
            if !matches!(record.header().rm, RM_LOG | RM_TXN) {
                pool.redo(&permit, &record).await?;
            }
        }
    }
    pool.check_slots(&permit).await?;
    Ok(())
}

#[cfg(test)]
mod tests;
