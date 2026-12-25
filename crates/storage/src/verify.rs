// SPDX-License-Identifier: AGPL-3.0-only

//! Checks the page file of a closed database, for `columnitectl check` and
//! for tests (P1-A23).
//!
//! The file must be up to date: the last thing before closing was a
//! checkpoint. Nothing here uses the pool, so what it would hide is seen:
//! every page is read from its slot, and found through the mapping alone.

use std::cell::{Cell, RefCell};
use std::fmt;

use columnite_base::error::{SqlError, SqlState};
use columnite_base::id::{Lsn, PageId, Slot};
use columnite_btree::check::Stopped;
use columnite_buffer::access::Page;
use columnite_buffer::mapping::{
    FANOUT, FreeList, ROOT_LEVEL, SPACE, counters, entry, first_list, node, root_slot, space_slot,
};
use columnite_buffer::page::{FileHeader, PAGE_SIZE, PageCodec, PageError, slot_offset};
use columnite_buffer::pool::MAX_NEW;
use columnite_sys::buf::AlignedBuf;
use columnite_sys::io::read_all;
use columnite_sys::{Disk, Env, FileId, SysError};

use crate::check::{Bits, Summary, check};
use crate::manifests::PAGE_FILE;

/// What was found in a page file without faults.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// Tables and their pages.
    pub tables: Summary,
    /// Pages of the mapping, with the space page.
    pub mapping: u64,
    /// Free pages.
    pub free: u64,
}

/// Why the check ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VerifyError {
    /// The file is damaged.
    Fault {
        /// The page, if it is about one.
        page: Option<PageId>,
        /// What is wrong.
        problem: String,
    },
    /// A page has a format that is newer than this version knows.
    Unsupported {
        /// The page.
        page: PageId,
        /// What is newer.
        problem: String,
    },
    /// It could not be read.
    Io(SysError),
}

impl fmt::Display for VerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fault {
                page: Some(page),
                problem,
            } => write!(f, "{PAGE_FILE}: page {}: {problem}", page.get()),
            Self::Fault { problem, .. } => write!(f, "{PAGE_FILE}: {problem}"),
            Self::Unsupported { page, problem } => {
                write!(f, "{PAGE_FILE}: page {}: {problem}", page.get())
            }
            Self::Io(e) => write!(f, "read of {PAGE_FILE}: {e}"),
        }
    }
}

impl std::error::Error for VerifyError {}

impl SqlError for VerifyError {
    fn sqlstate(&self) -> SqlState {
        match self {
            Self::Fault { .. } => SqlState::DATA_CORRUPTED,
            // Not damage: a newer version reads it (broad review B1).
            Self::Unsupported { .. } => SqlState::FEATURE_NOT_SUPPORTED,
            Self::Io(_) => SqlState::IO_ERROR,
        }
    }
}

impl From<SysError> for VerifyError {
    fn from(e: SysError) -> Self {
        Self::Io(e)
    }
}

fn fault(page: PageId, problem: impl Into<String>) -> VerifyError {
    VerifyError::Fault {
        page: Some(page),
        problem: problem.into(),
    }
}

fn file_fault(problem: impl Into<String>) -> VerifyError {
    VerifyError::Fault {
        page: None,
        problem: problem.into(),
    }
}

/// Reads pages from their slots.
struct Reader<'a, D: Disk> {
    disk: &'a D,
    file: FileId,
    codec: PageCodec,
    log_end: Lsn,
    /// Slots that a page was read from or that the mapping names.
    slots: RefCell<Bits>,
    /// Slots in use, as far as known: where a misplaced page is looked for.
    in_use: Cell<u64>,
}

impl<D: Disk> Reader<'_, D> {
    /// Reads a page and checks that it is the one that belongs there.
    async fn read(&self, id: PageId, slot: Slot) -> Result<Vec<u8>, VerifyError> {
        let (mut io, mut page) = (AlignedBuf::zeroed(PAGE_SIZE), Vec::new());
        let at = slot_offset(slot);
        read_all(self.disk, self.file, at, PAGE_SIZE, &mut io, &mut page).await?;
        let header = match self.codec.verify(slot, &page, id) {
            Ok(header) => header,
            Err(e @ PageError::Checksum { .. }) => {
                // Not past the slots in use: the file may claim far more
                // (broad review B1).
                let slots = self.disk.len(self.file).await? / PAGE_SIZE as u64;
                let slots = slots.min(self.in_use.get());
                let others = (1..slots)
                    .filter(|&s| s != slot.get())
                    .filter_map(Slot::new);
                let problem = match self.codec.sealed_for(&page, others) {
                    Some(meant) => format!(
                        "slot {}: it was written for slot {}, a write that landed in the wrong place",
                        slot.get(),
                        meant.get()
                    ),
                    None => format!("slot {}: {e}", slot.get()),
                };
                return Err(fault(id, problem));
            }
            Err(e) if e.is_unsupported() => {
                let problem = format!("slot {}: {e}", slot.get());
                return Err(VerifyError::Unsupported { page: id, problem });
            }
            Err(e) => return Err(fault(id, format!("slot {}: {e}", slot.get()))),
        };
        if header.page_lsn > self.log_end {
            let slot = slot.get();
            return Err(fault(id, format!("slot {slot}: it is newer than the log")));
        }
        Ok(page)
    }

    /// Notes that a slot is in use.
    fn take(&self, id: PageId, slot: Slot) -> Result<(), VerifyError> {
        if self.slots.borrow_mut().insert(slot.get()) {
            Ok(())
        } else {
            let slot = slot.get();
            Err(fault(
                id,
                format!("slot {slot} belongs to another page too"),
            ))
        }
    }
}

/// Checks the page file: header, mapping, and everything that
/// [`crate::check::check`] finds. Every page ID and every slot that was given
/// out must be used or free, and only once. No data is lost with a free page,
/// so it is not read; one that is damaged is only not used again (P2-A14).
///
/// # Arguments
/// * `env` - with the data directory. The database must be closed.
/// * `cluster_id` - of the manifest.
/// * `log_end` - end of the log when it was closed.
///
/// # Errors
/// The first fault, or the error of reading.
///
/// # Complexity
/// Reads every page once. Memory: 4 bytes and a bit per page, and that of
/// [`crate::check::check`].
pub async fn verify<E: Env>(
    env: &E,
    cluster_id: [u8; 16],
    log_end: Lsn,
) -> Result<Report, VerifyError> {
    let disk = env.disk();
    let reader = Reader {
        disk,
        file: disk.open(PAGE_FILE).await?,
        codec: PageCodec::new(cluster_id),
        log_end,
        slots: RefCell::default(),
        in_use: Cell::new(3),
    };
    let result = walk(&reader).await;
    let closed = disk.close(reader.file).await;
    let report = result?;
    closed?;
    Ok(report)
}

async fn walk<D: Disk>(reader: &Reader<'_, D>) -> Result<Report, VerifyError> {
    let file_slots = reader.disk.len(reader.file).await? / PAGE_SIZE as u64;
    // The header and the two pages of the mapping that always exist.
    if file_slots < 3 {
        return Err(file_fault("the file is too short"));
    }
    let (mut io, mut header) = (AlignedBuf::zeroed(PAGE_SIZE), Vec::new());
    read_all(reader.disk, reader.file, 0, PAGE_SIZE, &mut io, &mut header).await?;
    let header = FileHeader::decode(&header)
        .map_err(|e| file_fault(format!("the file header (slot 0): {e}")))?;
    if header.cluster_id != reader.codec.cluster_id() {
        return Err(file_fault("it belongs to another database"));
    }
    reader.take(SPACE, space_slot())?;
    let space = reader.read(SPACE, space_slot()).await?;
    let found = Page::from_bytes(&space).and_then(counters);
    let (next_id, next_slot) = found.ok_or_else(|| fault(SPACE, "the counters are damaged"))?;
    if next_slot > file_slots {
        return Err(file_fault(format!(
            "{next_slot} slots are in use, but the file has only {file_slots}"
        )));
    }
    if next_id > next_slot {
        return Err(fault(SPACE, "there are more pages than slots"));
    }
    reader.in_use.set(next_slot);
    let slots = mapped(reader, next_id, next_slot).await?;
    let mapping = reader.slots.borrow().len - slots.len() as u64;

    let pages = RefCell::new((Bits::default(), None));
    let slot_of = |id: PageId| {
        let at = id.get().checked_sub(1).map(usize::try_from);
        let slot = at.and_then(Result::ok).and_then(|at| slots.get(at));
        slot.and_then(|&slot| Slot::new(slot.into()))
    };
    let read = async |id: PageId| {
        let slot = slot_of(id);
        reader
            .read(id, slot.ok_or_else(|| fault(id, "it does not exist"))?)
            .await
    };
    let first = Page::from_bytes(&space).and_then(first_list);
    let free = free_pages(&read, first, next_id).await?;
    let both = Cell::new(None);
    let tables = check(read, |id| {
        if free.contains(id.get()) {
            both.set(Some(id));
        }
        let (seen, twice) = &mut *pages.borrow_mut();
        if !seen.insert(id.get()) {
            *twice = Some(id);
        }
    });
    let tables = tables.await.map_err(|e| match e {
        Stopped::Fault(e) => match slot_of(e.page) {
            Some(slot) => fault(e.page, format!("slot {}: {}", slot.get(), e.problem)),
            None => fault(e.page, e.problem),
        },
        Stopped::Read(e) => e,
    })?;
    let (seen, twice) = pages.into_inner();
    if let Some(id) = both.get() {
        return Err(fault(id, "it is free, but used"));
    }
    if let Some(id) = twice {
        return Err(fault(id, "it is used twice"));
    }
    if let Some(id) = (1..next_id).find(|&id| !seen.contains(id) && !free.contains(id)) {
        return Err(fault(PageId::new(id), "nothing refers to it"));
    }
    let used = reader.slots.borrow();
    if let Some(slot) = (1..next_slot).find(|&slot| !used.contains(slot)) {
        return Err(file_fault(format!("slot {slot} belongs to no page")));
    }
    Ok(Report {
        tables,
        mapping,
        free: free.len,
    })
}

/// Walks the list of free pages (P2-A10).
///
/// # Arguments
/// * `first` - the first list page.
async fn free_pages(
    read: impl AsyncFn(PageId) -> Result<Vec<u8>, VerifyError>,
    first: Option<u64>,
    next_id: u64,
) -> Result<Bits, VerifyError> {
    let (mut free, mut next, mut total) = (Bits::default(), first, None);
    let mut insert = |list: PageId, id: u64| {
        if !(2..next_id).contains(&id) {
            return Err(fault(list, format!("page {id} is free, but not given out")));
        }
        if !free.insert(id) {
            return Err(fault(PageId::new(id), "it is free twice"));
        }
        Ok(free.len)
    };
    while let Some(first_id) = next {
        let id = PageId::new(first_id);
        let mut len = insert(id, first_id)?;
        let bytes = read(id).await?;
        let list = Page::from_bytes(&bytes).and_then(FreeList::open);
        let list = list
            .filter(FreeList::is_whole)
            .ok_or_else(|| fault(id, "not a page of the list of free pages"))?;
        for free in list.ids(0) {
            len = insert(id, free)?;
        }
        if *total.get_or_insert(len + list.behind()) != len + list.behind() {
            return Err(fault(id, "the number of free pages is wrong"));
        }
        // An allocation takes from two list pages at most.
        if Some(first_id) != first && list.count() < MAX_NEW {
            return Err(fault(id, "too few free pages are on it"));
        }
        next = list.next();
    }
    Ok(free)
}

/// Reads the mapping.
///
/// # Returns
/// The slots of the pages from 1 to `next_id`.
async fn mapped<D: Disk>(
    reader: &Reader<'_, D>,
    next_id: u64,
    next_slot: u64,
) -> Result<Vec<u32>, VerifyError> {
    // The pages of one level in the order of their numbers; they have no gaps.
    let mut level = ROOT_LEVEL;
    reader.take(node(level, 0), root_slot())?;
    let mut slots = vec![u32::try_from(root_slot().get()).unwrap_or(0)];
    while level > 0 {
        // How many pages the next level must have; page 0 does not exist.
        let span = FANOUT.pow(u32::from(level - 1));
        let wanted = if next_id == 1 {
            0
        } else {
            next_id.div_ceil(span)
        };
        let mut below = Vec::new();
        let mut number = 0;
        for (parent, slot) in (0..).zip(slots) {
            let id = node(level, parent);
            let slot = Slot::new(slot.into()).ok_or_else(|| fault(id, "it has no slot"))?;
            let bytes = reader.read(id, slot).await?;
            let page = Page::from_bytes(&bytes).ok_or_else(|| fault(id, "not a page"))?;
            for index in 0..FANOUT {
                let found = entry(page, index);
                let found = found.map_err(|()| fault(id, format!("entry {index} is damaged")))?;
                let expected = number < wanted && !(level == 1 && number == 0);
                let child = match level {
                    1 => PageId::new(number),
                    _ => node(level - 1, number),
                };
                number += 1;
                match found {
                    Some(slot) if expected => {
                        if slot.get() >= next_slot {
                            return Err(fault(child, "its slot has not been given out yet"));
                        }
                        reader.take(child, slot)?;
                        below.push(u32::try_from(slot.get()).unwrap_or(u32::MAX));
                    }
                    Some(_) => return Err(fault(child, "it has not been given out yet")),
                    None if expected => return Err(fault(child, "the mapping lacks it")),
                    None => {}
                }
            }
        }
        (slots, level) = (below, level - 1);
    }
    Ok(slots)
}

#[cfg(test)]
mod tests;
