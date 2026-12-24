// SPDX-License-Identifier: AGPL-3.0-only

//! Creating and opening a log (P1-A17, Opening; `docs/format/wal.md`).
//!
//! [`Opening::start`] finds the end of the log, makes everything before it
//! durable again and continues it with an open record. Redo then reads the
//! log a second time with [`Opening::replay`].

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::ops::Range;

use columnite_base::id::Lsn;
use columnite_base::memory::{MemoryBudget, MemoryReservation};
use columnite_sys::buf::AlignedBuf;
use columnite_sys::io::write_all;
use columnite_sys::{Disk, Env, FileId, SysError};

use crate::buffer::{BLOCK, Batch, Group, LogBuffer, PIECE};
use crate::credit::{batch_capacity, check_limit, most_outstanding};
use crate::error::WalError;
use crate::files::{
    clean, create_segment, creation_memory, failed, open_segment, path, read_segment,
    remove_segments,
};
use crate::record::Record;
use crate::scan::{Anchor, LogEnd, LogError, LogScanner, Piece};
use crate::segment::{FIRST_SEGMENT, Geometry, LogId, SEGMENT_HEADER};
use crate::u32_at;
use crate::writer::Wal;

/// What a log needs to know from its database.
#[derive(Clone, Debug)]
pub struct Config {
    /// Identity of the log.
    pub log: LogId,
    /// Limit of the log buffer in bytes, 64 KiB to 1 GiB.
    pub buffer_limit: u64,
    /// Where the log reserves its memory.
    pub budget: MemoryBudget,
}

/// Memory that a log reserves for its I/O as long as it is open: one piece
/// of a batch, and the creation of a segment.
pub(crate) fn io_memory(geometry: Geometry) -> usize {
    PIECE + creation_memory(geometry)
}

/// The segments that exist, with the files that are open.
pub(crate) type Segments = BTreeMap<u64, Option<FileId>>;

/// Creates the log of a new database: segment 1. The directory `wal/` must
/// exist and be durable.
///
/// Only to be called while the database has no manifest. What an interrupted
/// creation left is removed first.
///
/// # Errors
/// [`WalError::DiskFull`]; [`WalError::OutOfMemory`]; [`WalError::Stopped`]
/// after an I/O error, or if there are segments that no creation can have
/// left: they are somebody's log.
pub async fn create<E: Env>(env: &E, log: &LogId, budget: &MemoryBudget) -> Result<(), WalError> {
    let disk = env.disk();
    let _memory = reserve(budget, creation_memory(log.geometry))?;
    let found = clean(disk).await?;
    if let Some(&number) = found.iter().find(|&&n| n != FIRST_SEGMENT) {
        return Err(failed("create", &path(number))(SysError::AlreadyExists));
    }
    remove_segments(disk, &found).await?;
    let file = create_segment(disk, log, FIRST_SEGMENT).await?;
    let closed = disk.close(file).await;
    closed.map_err(failed("close", &path(FIRST_SEGMENT)))
}

/// Writes a batch piece by piece and fsyncs every segment it touches.
///
/// # Arguments
/// * `file` - the open file of a segment. Asked before every operation, so
///   that its error keeps the next one from starting.
/// * `io` - buffer for the transfers, of [`PIECE`] bytes.
pub(crate) async fn write_batch<D: Disk>(
    disk: &D,
    batch: &mut Batch,
    file: &dyn Fn(u64) -> Result<FileId, WalError>,
    io: &mut AlignedBuf,
) -> Result<(), WalError> {
    let mut touched: Vec<u64> = Vec::new();
    while let Some(piece) = batch.next_piece() {
        let (segment, offset) = (piece.segment, piece.offset);
        let mut buf = std::mem::replace(io, AlignedBuf::zeroed(0));
        buf.set_len(piece.bytes.len());
        buf.copy_from_slice(piece.bytes);
        let name = path(segment);
        let target = || file(segment);
        let (result, back) = write_all(disk, &target, &failed("write", &name), offset, buf).await;
        *io = back;
        result?;
        if touched.last() != Some(&segment) {
            touched.push(segment);
        }
    }
    for segment in touched {
        let synced = disk.fsync(file(segment)?).await;
        synced.map_err(failed("fsync", &path(segment)))?;
    }
    Ok(())
}

/// Closes every open file. Only for a log that is given up: errors have no
/// consequence any more.
pub(crate) async fn close_all<D: Disk>(disk: &D, segments: &mut Segments) {
    for file in segments.values_mut().filter_map(Option::take) {
        let _ = disk.close(file).await;
    }
}

/// Start of the block that holds `lsn`.
fn block_start(geometry: Geometry, lsn: Lsn) -> Lsn {
    Lsn::new(lsn.get() - lsn.get() % geometry.data_len() % BLOCK as u64)
}

/// `lsn` if a block starts there, otherwise the end of its block.
fn block_end(geometry: Geometry, lsn: Lsn) -> Lsn {
    let start = block_start(geometry, lsn);
    if start == lsn {
        lsn
    } else {
        Lsn::new(start.get() + BLOCK as u64)
    }
}

/// Length of a range of log that is in memory.
#[allow(clippy::cast_possible_truncation)]
const fn span(from: Lsn, to: Lsn) -> usize {
    to.get().saturating_sub(from.get()) as usize
}

/// Bytes that opening will write again: whole blocks, from the highest
/// durable claim (or the end of the checkpoint) to the end of the log, as
/// far as it is known.
///
/// They are the bytes that were verified, with one exception: if the first
/// position read lies in the first block, what is before it there was read but not
/// checked. Only the older manifest copy needs those bytes, and the checksums
/// of their records would show a wrong read when it is used.
struct Kept {
    geometry: Geometry,
    /// Position of `bytes[0]`.
    from: Lsn,
    bytes: Vec<u8>,
}

impl Kept {
    /// Drops what lies before `from`'s block or after `until`'s.
    ///
    /// # Returns
    /// The range that is needed and not here yet.
    fn narrow(&mut self, from: Lsn, until: Lsn) -> Range<Lsn> {
        let from = block_start(self.geometry, from);
        let until = block_end(self.geometry, until).max(from);
        self.bytes.truncate(span(self.from, until));
        if from > self.from {
            let gone = span(self.from, from).min(self.bytes.len());
            self.bytes.drain(..gone);
            self.from = from;
        }
        // The caller reserves memory for what is kept, not for what was.
        if self.bytes.capacity() > self.bytes.len() {
            self.bytes.shrink_to_fit();
        }
        self.end()..until
    }

    fn end(&self) -> Lsn {
        Lsn::new(self.from.get() + self.bytes.len() as u64)
    }

    /// The bytes from `from`, which is not before the first, to `to`.
    fn slice(&self, from: Lsn, to: Lsn) -> &[u8] {
        &self.bytes[span(self.from, from)..span(self.from, to)]
    }
}

/// A log that was opened and cannot be appended to yet.
///
/// Its files stay open until [`Opening::close`], or [`Wal::close`] after
/// [`Opening::into_wal`].
#[must_use = "its files are closed only by `close`"]
pub struct Opening<E: Env> {
    env: E,
    config: Config,
    redo: Lsn,
    segments: Segments,
    end: Lsn,
    buffer: LogBuffer,
    /// For the writer's I/O ([`io_memory`]), so that [`Opening::into_wal`]
    /// cannot fail.
    memory: MemoryReservation,
}

impl<E: Env> Opening<E> {
    /// Opens a log: steps 1 to 7 of `docs/format/wal.md`.
    ///
    /// The log may have been opened before only if that log was closed, or
    /// its process is gone with all its I/O. Must be awaited to the end.
    ///
    /// # Arguments
    /// * `anchor` - the last checkpoint, from the newest manifest.
    /// * `keep` - `undo_from` of the older manifest copy. Segments wholly
    ///   below it are removed.
    /// * `analysis` - called for every record of every complete group. It
    ///   may only collect: if this function fails, nothing it saw counts.
    ///
    /// # Errors
    /// [`WalError::Corrupt`]; [`WalError::DiskFull`] if the log needs
    /// another segment for its open record; [`WalError::OutOfMemory`];
    /// [`WalError::Stopped`] after an I/O error. The log can be opened again
    /// after each of them.
    ///
    /// # Panics
    /// If the buffer limit is not one that [`Config`] allows.
    pub async fn start(
        env: E,
        config: Config,
        anchor: Anchor,
        keep: Lsn,
        analysis: &mut dyn FnMut(&Record<'_>),
    ) -> Result<Self, WalError> {
        check_limit(config.buffer_limit);
        let mut segments = Segments::new();
        let opened = open(&env, &config, anchor, keep, analysis, &mut segments).await;
        match opened {
            Ok((end, buffer, memory)) => Ok(Self {
                env,
                config,
                redo: anchor.redo,
                segments,
                end,
                buffer,
                memory,
            }),
            Err(e) => {
                close_all(env.disk(), &mut segments).await;
                Err(e)
            }
        }
    }

    /// Where the log ended. No page has a higher `page_lsn`, unless the
    /// device has lost the end of the log (`docs/format/wal.md`, "What is
    /// detected").
    pub const fn end(&self) -> Lsn {
        self.end
    }

    /// Everything below this position is durable. It includes the open
    /// record, so every page that redo changes may be written.
    pub const fn durable(&self) -> Lsn {
        self.buffer.durable()
    }

    /// Reads the log again from the redo LSN on.
    ///
    /// # Errors
    /// [`WalError::OutOfMemory`].
    pub fn replay(&self) -> Result<Replay<'_, E>, WalError> {
        let log = self.config.log;
        // The records below `redo` were only to be looked at. The last
        // record, which opening wrote, verifies all before it.
        let Some(crc) = self.buffer.prev_crc() else {
            return Err(WalError::Closed); // not reached: no batch in flight
        };
        let anchor = Anchor {
            undo_from: self.redo,
            redo: self.redo,
            end: self.durable(),
            crc,
        };
        let fixed = log.geometry.segment_size() + PIECE;
        // The records of a group are held until its end, and no group is
        // larger than the credit grants: reserved now, so that the pool,
        // which grows during redo, cannot take it (broad review B2).
        let held =
            usize::try_from(most_outstanding(self.config.buffer_limit)).unwrap_or(usize::MAX);
        let memory = self.config.budget.try_reserve(fixed + held);
        Ok(Replay {
            scanner: Some(LogScanner::new(log, anchor).map_err(WalError::Corrupt)?),
            failed: None,
            memory: memory.map_err(WalError::OutOfMemory)?,
            fixed,
            io: AlignedBuf::zeroed(PIECE),
            segment: Vec::new(),
            opening: self,
        })
    }

    /// Ends the opening: from now on groups can be appended. Redo must be
    /// over, because the second read is not possible any more.
    #[must_use = "its files are closed only by `close`"]
    pub fn into_wal(self) -> Wal<E>
    where
        E: Clone + 'static,
    {
        Wal::spawn(
            &self.env,
            &self.config,
            self.segments,
            self.buffer,
            self.memory,
        )
    }

    /// Gives the log up, for example after a failed [`Opening::replay`].
    /// It can be opened again afterwards.
    pub async fn close(mut self) {
        close_all(self.env.disk(), &mut self.segments).await;
    }
}

/// Steps 1 to 7. The files it opens are in `segments`, also if it fails.
///
/// # Returns
/// The end of the log, the buffer that continues after the open record, and
/// a reservation of [`io_memory`].
async fn open<E: Env>(
    env: &E,
    config: &Config,
    anchor: Anchor,
    keep: Lsn,
    analysis: &mut dyn FnMut(&Record<'_>),
    segments: &mut Segments,
) -> Result<(Lsn, LogBuffer, MemoryReservation), WalError> {
    let (disk, log) = (env.disk(), &config.log);
    let geometry = log.geometry;
    let mut scanner = LogScanner::new(*log, anchor).map_err(WalError::Corrupt)?;
    let first = scanner.next_segment();
    for number in clean(disk).await? {
        segments.insert(number, None);
    }
    let fixed = geometry.segment_size() + io_memory(geometry);
    let mut memory = reserve(&config.budget, fixed)?;
    let mut io = AlignedBuf::zeroed(PIECE);

    // Steps 1 to 5: find the end.
    let mut bytes = Vec::new();
    let mut kept = Kept {
        geometry,
        from: Lsn::ZERO,
        bytes: Vec::new(),
    };
    while segments.range(scanner.next_segment()..).next().is_some() {
        let number = scanner.next_segment();
        let Some(slot) = segments.get_mut(&number) else {
            return Err(WalError::Corrupt(LogError::MissingSegment(number)));
        };
        let file = open_segment(disk, number).await?;
        *slot = Some(file);
        read_segment(disk, file, log, number, &mut io, &mut bytes).await?;
        let verdict = scanner.read(number, &bytes, analysis);
        verdict.map_err(WalError::Corrupt)?;
        let from = scanner.progress().durable.max(anchor.end);
        let missing = kept.narrow(from, scanner.keep_until());
        let Some(start) = geometry.segment_start(number) else {
            break; // not reached: the header was verified
        };
        let until = missing.end.min(Lsn::new(start.get() + geometry.data_len()));
        let more = span(missing.start, until);
        debug_assert!(more == 0 || missing.start >= start, "a gap in what is kept");
        let copies = scanner.held() + scanner.pending();
        let needed = fixed + kept.bytes.len() + more + copies;
        memory.try_resize(needed).map_err(WalError::OutOfMemory)?;
        if more > 0 {
            let at = SEGMENT_HEADER + span(start, missing.start);
            kept.bytes.reserve_exact(more);
            kept.bytes.extend_from_slice(&bytes[at..at + more]);
        }
        scanner.carry(&bytes);
    }
    drop(bytes);
    let end = scanner.finish().map_err(WalError::Corrupt)?;
    kept.narrow(end.durable, end.end);

    // Step 6: make it durable, whatever an earlier fsync said.
    rewrite(disk, &kept, segments, &mut io).await?;

    // Segments below `keep` go only now, because the log is known to be
    // intact, but before the next step, which may need their space.
    let oldest = geometry.locate(keep).0.min(first);
    let old: Vec<u64> = segments.range(..oldest).map(|(&n, _)| n).collect();
    remove_segments(disk, &old).await?;
    segments.retain(|&n, _| n >= oldest);

    // Step 7: continue with an open record.
    let current = geometry.locate(end.end).0;
    if let Entry::Vacant(missing) = segments.entry(current) {
        missing.insert(Some(create_segment(disk, log, current).await?));
    }
    // The log keeps the I/O buffer and its two record buffers (review 3B),
    // and the most its credit can grant (broad review B2).
    let capacity = batch_capacity(geometry, config.buffer_limit);
    let granted = usize::try_from(most_outstanding(config.buffer_limit)).unwrap_or(usize::MAX);
    let needed = io_memory(geometry) + 2 * capacity + granted;
    let more = memory.size().max(needed);
    memory.try_resize(more).map_err(WalError::OutOfMemory)?;
    let buffer = write_open_record(env, log, end, &kept, segments, &mut io, capacity).await?;
    memory.try_resize(needed).map_err(WalError::OutOfMemory)?;
    Ok((end.end, buffer, memory))
}

/// Writes the kept blocks to where they were read, and fsyncs every segment
/// that was read.
async fn rewrite<D: Disk>(
    disk: &D,
    kept: &Kept,
    segments: &Segments,
    io: &mut AlignedBuf,
) -> Result<(), WalError> {
    let mut at = kept.from;
    while at < kept.end() {
        let (segment, offset) = kept.geometry.locate(at);
        let len = PIECE
            .min(kept.geometry.segment_size() - offset)
            .min(span(at, kept.end()));
        let next = Lsn::new(at.get() + len as u64);
        let mut buf = std::mem::replace(io, AlignedBuf::zeroed(0));
        buf.set_len(len);
        buf.copy_from_slice(kept.slice(at, next));
        let file = open_file(segments, segment)?;
        let name = path(segment);
        let failed = failed("write", &name);
        let (result, back) = write_all(disk, &|| Ok(file), &failed, offset as u64, buf).await;
        *io = back;
        result?;
        at = next;
    }
    for (&number, file) in segments {
        if let Some(file) = *file {
            let synced = disk.fsync(file).await;
            synced.map_err(failed("fsync", &path(number)))?;
        }
    }
    Ok(())
}

async fn write_open_record<E: Env>(
    env: &E,
    log: &LogId,
    end: LogEnd,
    kept: &Kept,
    segments: &Segments,
    io: &mut AlignedBuf,
    capacity: usize,
) -> Result<LogBuffer, WalError> {
    let block = block_start(log.geometry, end.end);
    let prefix = if block == end.end {
        &[]
    } else {
        kept.slice(block, end.end)
    };
    let mut buffer = LogBuffer::new(log, end.end, end.prev_crc, prefix);
    buffer.fix_capacity(capacity);
    buffer.place(Group::open(env.next_u64()));
    if let Some(mut batch) = buffer.cut() {
        let file = |number| open_file(segments, number);
        write_batch(env.disk(), &mut batch, &file, io).await?;
        buffer.complete(batch);
    }
    Ok(buffer)
}

fn open_file(segments: &Segments, number: u64) -> Result<FileId, WalError> {
    let file = segments.get(&number).copied().flatten();
    file.ok_or(WalError::Corrupt(LogError::MissingSegment(number)))
}

fn reserve(budget: &MemoryBudget, bytes: usize) -> Result<MemoryReservation, WalError> {
    budget.try_reserve(bytes).map_err(WalError::OutOfMemory)
}

/// The second read of a log, segment by segment.
pub struct Replay<'a, E: Env> {
    opening: &'a Opening<E>,
    /// `None` after the end.
    scanner: Option<LogScanner>,
    /// The error that ended the read. What the scanner knows is then
    /// incomplete, so going on would lose groups.
    failed: Option<WalError>,
    memory: MemoryReservation,
    /// Bytes reserved besides the copies of records.
    fixed: usize,
    io: AlignedBuf,
    segment: Vec<u8>,
}

impl<E: Env> Replay<'_, E> {
    /// Reads the next segment.
    ///
    /// # Returns
    /// The groups that end in it, possibly none; `None` after the last
    /// segment. They are the groups that [`Opening::start`] reported, without
    /// the open record that it wrote and whatever may follow that. The caller must read to the end: only then is it certain
    /// that this read saw the same log as the first.
    ///
    /// # Errors
    /// [`WalError::Corrupt`] if the file now has other contents;
    /// [`WalError::OutOfMemory`]; [`WalError::Stopped`] after an I/O error.
    /// Every error is final: later calls return it again. The log can be
    /// read again from the start with [`Opening::replay`].
    pub async fn next(&mut self) -> Result<Option<Groups<'_>>, WalError> {
        if let Some(error) = &self.failed {
            return Err(error.clone());
        }
        let start = self.read().await.inspect_err(|error| {
            self.failed = Some(error.clone());
        })?;
        let (Some(start), Some(scanner)) = (start, &self.scanner) else {
            return Ok(None);
        };
        Ok(Some(Groups {
            geometry: self.opening.config.log.geometry,
            crossed: scanner.crossed(),
            segment: &self.segment,
            from: start.max(self.opening.redo),
            end: scanner.progress().end.min(self.opening.end),
        }))
    }

    /// Reads the next segment into `self`.
    ///
    /// # Returns
    /// Its first position; `None` after the last one.
    async fn read(&mut self) -> Result<Option<Lsn>, WalError> {
        let Some(number) = self.scanner.as_ref().map(LogScanner::next_segment) else {
            return Ok(None);
        };
        let opening = self.opening;
        let log = &opening.config.log;
        let start = log.geometry.segment_start(number);
        let Some(start) = start.filter(|&start| start < opening.durable()) else {
            let end = self.scanner.take().map(LogScanner::finish);
            return end.transpose().map_err(WalError::Corrupt).map(|_| None);
        };
        let Some(scanner) = &mut self.scanner else {
            return Ok(None); // not reached: it was there above
        };
        let file = open_file(&opening.segments, number)?;
        let (io, segment) = (&mut self.io, &mut self.segment);
        read_segment(opening.env.disk(), file, log, number, io, segment).await?;
        let verdict = scanner.read(number, segment, &mut |_| {});
        verdict.map_err(WalError::Corrupt)?;
        let copies = scanner.held() + scanner.pending();
        let resized = self
            .memory
            .try_resize((self.fixed + copies).max(self.memory.size()));
        resized.map_err(WalError::OutOfMemory)?;
        scanner.carry(segment);
        Ok(Some(start))
    }
}

/// Complete groups, in the order of the log.
pub struct Groups<'a> {
    geometry: Geometry,
    /// What the first group has in the segments before.
    crossed: &'a [Piece],
    segment: &'a [u8],
    /// The records from here to `end` lie in the segment.
    from: Lsn,
    end: Lsn,
}

impl Groups<'_> {
    /// The records. The last one of each group has `group_end` set.
    pub fn records(&self) -> impl Iterator<Item = Record<'_>> {
        let crossed = self.crossed.iter().flat_map(Piece::records);
        let mut at = self.from;
        let here = std::iter::from_fn(move || {
            if at >= self.end {
                return None;
            }
            let offset = self.geometry.locate(at).1;
            let len = u32_at(self.segment, offset) as usize;
            let record = Record::from_decoded(&self.segment[offset..offset + len], at);
            at = self.geometry.normalize(record.end());
            Some(record)
        });
        crossed.chain(here.filter(|r| !r.is_filler()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{MAX_RECORD, RECORD_HEADER, RecordHeader};
    use crate::segment::DIRECTORY as DIR;
    use crate::segment::file_name;
    use crate::testlog::{LOG, SMALL};
    use columnite_base::memory::Limit;
    use columnite_sys::rng::Rng;
    use columnite_sys::sim::{DiskFaults, SimConfig, SimEnv};
    use std::cell::RefCell;
    use std::future::Future;
    use std::rc::Rc;

    const HEADER: RecordHeader = RecordHeader {
        rm: 9,
        kind: 1,
        ..RecordHeader::OPEN
    };

    fn config(limit: usize) -> Config {
        Config {
            log: LOG,
            buffer_limit: 64 << 10,
            budget: MemoryBudget::root("wal", Limit::Bytes(limit)),
        }
    }

    fn new_env(seed: u64) -> SimEnv {
        let env = SimEnv::new(seed, SimConfig::default());
        run(&env, |e| async move {
            e.disk().create_dir(DIR).await.unwrap();
            e.disk().sync_dir("").await.unwrap();
            create(&e, &LOG, &MemoryBudget::root("wal", Limit::Unlimited))
                .await
                .unwrap();
        });
        env
    }

    fn run<F: Future<Output = T> + 'static, T: 'static>(
        env: &SimEnv,
        f: impl FnOnce(SimEnv) -> F,
    ) -> T {
        env.block_on(f(env.clone())).unwrap()
    }

    fn new_log() -> Anchor {
        Anchor::new_log(SMALL.segment_start(1).unwrap())
    }

    /// The bodies of the records of resource manager 9, by group.
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    struct Seen(Vec<Vec<Vec<u8>>>, Vec<Vec<u8>>);

    impl Seen {
        fn record(&mut self, r: &Record<'_>) {
            if r.header().rm == 9 {
                self.1.push(r.body().to_vec());
                if r.header().group_end {
                    self.0.push(std::mem::take(&mut self.1));
                }
            }
        }
    }

    async fn start(e: &SimEnv, anchor: Anchor, keep: Lsn) -> (Opening<SimEnv>, Seen) {
        let mut seen = Seen::default();
        let mut visit = |r: &Record<'_>| seen.record(r);
        let config = config(1 << 30);
        let opened = Opening::start(e.clone(), config, anchor, keep, &mut visit).await;
        (opened.unwrap(), seen)
    }

    async fn second_read(opening: &Opening<SimEnv>) -> Seen {
        let mut seen = Seen::default();
        let mut replay = opening.replay().unwrap();
        while let Some(groups) = replay.next().await.unwrap() {
            groups.records().for_each(|r| seen.record(&r));
        }
        assert!(replay.next().await.unwrap().is_none());
        seen
    }

    fn group(bodies: &[Vec<u8>]) -> Group {
        let mut group = Group::new(usize::MAX);
        for body in bodies {
            group.append(&HEADER, body).unwrap();
        }
        group
    }

    /// A writer without tasks: one batch, with the segments it needs.
    async fn write(
        e: &SimEnv,
        opening: &mut Opening<SimEnv>,
        groups: &[Vec<Vec<u8>>],
    ) -> Result<(), WalError> {
        for g in groups {
            opening.buffer.place(group(g));
        }
        let last = SMALL.locate(opening.buffer.cut_end()).0;
        for number in opening.segments.keys().max().unwrap() + 1..=last {
            let file = create_segment(e.disk(), &LOG, number).await?;
            opening.segments.insert(number, Some(file));
        }
        let mut batch = opening.buffer.cut().unwrap();
        let mut io = AlignedBuf::zeroed(PIECE);
        let segments = &opening.segments;
        let file = |n| open_file(segments, n);
        write_batch(e.disk(), &mut batch, &file, &mut io).await?;
        opening.buffer.complete(batch);
        Ok(())
    }

    #[test]
    fn a_new_log_can_be_opened_again_and_again() {
        let env = new_env(1);
        let start_1 = SMALL.segment_start(1).unwrap();
        for n in 0..5u64 {
            run(&env, move |e| async move {
                let (opening, seen) = start(&e, new_log(), start_1).await;
                assert_eq!(opening.end().get(), start_1.get() + n * 4096);
                assert_eq!(opening.durable().get(), opening.end().get() + 4096);
                assert_eq!(seen, Seen::default());
                assert_eq!(second_read(&opening).await, seen);
                opening.close().await;
            });
            env.crash();
        }
    }

    /// Rounds of writes that end in a crash or a kill at any I/O, also
    /// during the opening. What was acknowledged or found once is found
    /// again, in order and whole, by both reads.
    #[test]
    fn nothing_acknowledged_or_found_is_lost() {
        let mut lengths = [0usize; 2];
        for seed in 0..400 {
            let env = new_env(seed);
            // Everything placed, and how many groups must be found.
            let state = Rc::new(RefCell::new((Vec::<Vec<Vec<u8>>>::new(), 0)));
            for _ in 0..5 {
                env.sim_disk().set_faults(DiskFaults {
                    crash_after_io: Some(env.sim_disk().io_count() + 1 + env.below(60)),
                    short_io_ppm: 100_000,
                    torn_ppm: 300_000,
                    fsync_error_ppm: 20_000,
                    ..DiskFaults::default()
                });
                let shared = Rc::clone(&state);
                run(&env, |e| async move {
                    let mut seen = Seen::default();
                    let keep = new_log().redo;
                    let mut visit = |r: &Record<'_>| seen.record(r);
                    let config = config(1 << 30);
                    let opening =
                        Opening::start(e.clone(), config, new_log(), keep, &mut visit).await;
                    let mut opening = match opening {
                        Ok(opening) => opening,
                        Err(WalError::Stopped { .. }) => return,
                        Err(e) => panic!("seed {seed}: {e}"),
                    };
                    let found = seen.0.len();
                    {
                        let (all, least) = &mut *shared.borrow_mut();
                        assert!(found >= *least, "seed {seed}: {found} of {least}");
                        assert!(seen.0 == all[..found], "seed {seed}");
                        all.truncate(found);
                        *least = found;
                    }
                    match opening.replay().unwrap().next().await {
                        Err(WalError::Stopped { .. }) => return,
                        Err(e) => panic!("seed {seed}: {e}"),
                        Ok(_) => {}
                    }
                    for _ in 0..e.below(6) {
                        let groups: Vec<Vec<Vec<u8>>> = (0..=e.below(3))
                            .map(|_| {
                                (0..=e.below(5))
                                    .map(|_| {
                                        let most = (MAX_RECORD - RECORD_HEADER) as u64;
                                        let most =
                                            [100, 5000, most][usize::try_from(e.below(3)).unwrap()];
                                        let mut body =
                                            vec![
                                                0;
                                                usize::try_from(e.below(most)).unwrap() / 8 * 8
                                            ];
                                        e.fill(&mut body);
                                        body
                                    })
                                    .collect()
                            })
                            .collect();
                        shared.borrow_mut().0.extend_from_slice(&groups);
                        if write(&e, &mut opening, &groups).await.is_err() {
                            return;
                        }
                        let mut s = shared.borrow_mut();
                        s.1 = s.0.len();
                    }
                });
                if env.below(2) == 0 {
                    env.crash();
                } else {
                    env.kill();
                }
            }
            env.sim_disk().set_faults(DiskFaults::default());
            let shared = Rc::clone(&state);
            let found = run(&env, |e| async move {
                let (opening, seen) = start(&e, new_log(), new_log().redo).await;
                let (all, least) = shared.take();
                let found = seen.0.len();
                assert!(found >= least && seen.0 == all[..found], "seed {seed}");
                assert!(second_read(&opening).await == seen, "seed {seed}");
                (found, opening.segments.len())
            });
            lengths[0] = lengths[0].max(found.0);
            lengths[1] = lengths[1].max(found.1);
        }
        assert!(lengths[0] > 15 && lengths[1] > 4, "{lengths:?}");
    }

    /// Three segments with one group each; the second group crosses.
    async fn three_segments(e: &SimEnv) -> (Opening<SimEnv>, Vec<Vec<Vec<u8>>>) {
        let (mut opening, _) = start(e, new_log(), new_log().redo).await;
        let groups: Vec<Vec<Vec<u8>>> = vec![
            vec![vec![1; 30_000]; 2],
            vec![vec![2; 30_000]; 3],
            vec![vec![3; 30_000]; 4],
        ];
        for g in &groups {
            write(e, &mut opening, std::slice::from_ref(g))
                .await
                .unwrap();
        }
        assert_eq!(opening.segments.keys().max(), Some(&3));
        (opening, groups)
    }

    #[test]
    fn segments_below_the_older_checkpoint_are_removed() {
        run(&new_env(1), |e| async move {
            let (mut opening, _) = three_segments(&e).await;
            let redo = opening.buffer.position();
            let groups = [vec![vec![4; 40_000 / 8 * 8 - 10_000]]];
            write(&e, &mut opening, &groups).await.unwrap();
            opening.buffer.place(Group::checkpoint(&[7; 9]).unwrap());
            let mut batch = opening.buffer.cut().unwrap();
            let segments = &opening.segments;
            let mut io = AlignedBuf::zeroed(PIECE);
            let file = |n| open_file(segments, n);
            write_batch(e.disk(), &mut batch, &file, &mut io)
                .await
                .unwrap();
            let checkpoint = opening.buffer.complete(batch)[0];
            opening.close().await;
            let anchor = Anchor {
                undo_from: redo,
                redo,
                end: checkpoint.end,
                crc: checkpoint.crc,
            };
            let first = SMALL.locate(redo).0;
            assert!(first >= 3);
            let keep = SMALL.segment_start(2).unwrap();
            let (opening, seen) = start(&e, anchor, keep).await;
            assert_eq!(seen.0, groups);
            assert_eq!(second_read(&opening).await, seen);
            let names = e.disk().list(DIR).await.unwrap();
            assert_eq!(names[0], file_name(2));
            assert_eq!(opening.segments.keys().min(), Some(&2));
            opening.close().await;
        });
    }

    /// The first read starts at `undo_from`, the second one at the redo LSN,
    /// and the segments between them stay.
    #[test]
    fn a_log_is_read_from_undo_from_and_applied_from_redo() {
        run(&new_env(1), |e| async move {
            let (mut opening, old) = three_segments(&e).await;
            let redo = opening.buffer.position();
            let new = [vec![vec![4; 3000]]];
            write(&e, &mut opening, &new).await.unwrap();
            opening.buffer.place(Group::checkpoint(&[7; 8]).unwrap());
            let mut batch = opening.buffer.cut().unwrap();
            let segments = &opening.segments;
            let mut io = AlignedBuf::zeroed(PIECE);
            let file = |n| open_file(segments, n);
            write_batch(e.disk(), &mut batch, &file, &mut io)
                .await
                .unwrap();
            let checkpoint = opening.buffer.complete(batch)[0];
            opening.close().await;
            let undo_from = new_log().redo;
            let anchor = Anchor {
                undo_from,
                redo,
                end: checkpoint.end,
                crc: checkpoint.crc,
            };
            assert!(SMALL.locate(redo).0 >= 3);
            let (opening, seen) = start(&e, anchor, undo_from).await;
            assert_eq!(seen.0, [&old[..], &new[..]].concat());
            assert_eq!(second_read(&opening).await.0, new);
            assert_eq!(opening.segments.keys().min(), Some(&1));
            opening.close().await;
        });
    }

    #[test]
    fn failures_leave_the_log_as_it_was() {
        run(&new_env(2), |e| async move {
            let (opening, groups) = three_segments(&e).await;
            opening.close().await;
            let keep = new_log().redo;
            let attempt = async |limit: usize| {
                let config = config(limit);
                let budget = config.budget.clone();
                let result = Opening::start(e.clone(), config, new_log(), keep, &mut |_| {}).await;
                assert_eq!(budget.used(), 0);
                result.err()
            };
            // Not even the fixed part, then not the kept bytes.
            for limit in [1 << 20, SMALL.segment_size() + PIECE] {
                let error = attempt(limit).await;
                assert!(matches!(error, Some(WalError::OutOfMemory(_))), "{error:?}");
            }
            let hidden = format!("{DIR}/hidden");
            e.disk().rename(&path(2), &hidden).await.unwrap();
            let missing = WalError::Corrupt(LogError::MissingSegment(2));
            assert_eq!(attempt(1 << 30).await, Some(missing));
            e.disk()
                .rename(&path(1), &format!("{DIR}/first"))
                .await
                .unwrap();
            let missing = WalError::Corrupt(LogError::MissingSegment(1));
            assert_eq!(attempt(1 << 30).await, Some(missing));
            e.disk().rename(&hidden, &path(2)).await.unwrap();
            e.disk()
                .rename(&format!("{DIR}/first"), &path(1))
                .await
                .unwrap();
            let bad = Anchor {
                crc: 1,
                ..new_log()
            };
            let result = Opening::start(e.clone(), config(1 << 30), bad, keep, &mut |_| {}).await;
            let error = WalError::Corrupt(LogError::BadAnchor(bad));
            assert_eq!(result.err(), Some(error));
            let (opening, seen) = start(&e, new_log(), keep).await;
            assert_eq!(seen.0, groups);
            // Not enough memory for the second read.
            opening.config.budget.set_limit(Limit::Bytes(1000));
            assert!(matches!(opening.replay(), Err(WalError::OutOfMemory(_))));
        });
    }

    /// The log ends exactly where a segment ends, and there is no room for
    /// the next one. Once there is, the log opens.
    #[test]
    fn opening_needs_a_segment_on_a_full_disk() {
        let env = new_env(3);
        run(&env, |e| async move {
            let (mut opening, _) = start(&e, new_log(), new_log().redo).await;
            let room = SMALL.segment_size() - SMALL.locate(opening.buffer.position()).1;
            let last = room - 3 * MAX_RECORD - RECORD_HEADER;
            let bodies: Vec<Vec<u8>> = [MAX_RECORD - RECORD_HEADER; 3]
                .into_iter()
                .chain([last])
                .map(|n| vec![5; n])
                .collect();
            opening.buffer.place(group(&bodies));
            let mut batch = opening.buffer.cut().unwrap();
            let segments = &opening.segments;
            let file = |n| open_file(segments, n);
            let mut io = AlignedBuf::zeroed(PIECE);
            write_batch(e.disk(), &mut batch, &file, &mut io)
                .await
                .unwrap();
            opening.buffer.complete(batch);
            assert_eq!(opening.durable(), SMALL.segment_start(2).unwrap());
            opening.close().await;
            let full = DiskFaults {
                capacity: Some(SMALL.segment_size() as u64),
                ..DiskFaults::default()
            };
            e.sim_disk().set_faults(full);
            let keep = new_log().redo;
            let mut ignore = |_: &Record<'_>| {};
            let result =
                Opening::start(e.clone(), config(1 << 30), new_log(), keep, &mut ignore).await;
            assert_eq!(result.err(), Some(WalError::DiskFull));
            e.sim_disk().set_faults(DiskFaults::default());
            let (opening, seen) = start(&e, new_log(), keep).await;
            assert_eq!(seen.0, [bodies]);
            assert_eq!(opening.end(), SMALL.segment_start(2).unwrap());
            assert_eq!(second_read(&opening).await, seen);
        });
    }

    #[test]
    fn creation_does_not_touch_an_existing_log() {
        run(&new_env(4), |e| async move {
            // What an interrupted creation left is replaced.
            create(&e, &LOG, &MemoryBudget::root("wal", Limit::Unlimited))
                .await
                .unwrap();
            let (opening, _) = three_segments(&e).await;
            opening.close().await;
            let error = failed("create", &path(2))(SysError::AlreadyExists);
            assert_eq!(
                create(&e, &LOG, &MemoryBudget::root("wal", Limit::Unlimited)).await,
                Err(error)
            );
            assert_eq!(e.disk().list(DIR).await.unwrap().len(), 3);
        });
    }

    #[test]
    fn the_second_read_must_see_the_same_log() {
        run(&new_env(5), |e| async move {
            let (opening, _) = three_segments(&e).await;
            opening.close().await;
            let (opening, _) = start(&e, new_log(), new_log().redo).await;
            assert!(e.sim_disk().corrupt(&path(2), 50_000, 3));
            let mut replay = opening.replay().unwrap();
            // At the latest the end of the read reports it.
            let error = loop {
                match replay.next().await {
                    Ok(Some(_)) => {}
                    Ok(None) => panic!("the damage was not noticed"),
                    Err(e) => break e,
                }
            };
            assert!(matches!(error, WalError::Corrupt(_)), "{error:?}");
        });
    }

    /// The same open record twice could make what an interrupted opening
    /// left look like the continuation of the next one.
    #[test]
    fn every_open_record_is_different() {
        run(&new_env(6), |e| async move {
            let mut nonces = Vec::new();
            // The record of the last opening itself is not reported.
            for _ in 0..4 {
                let (opening, _) = start(&e, new_log(), new_log().redo).await;
                let mut replay = opening.replay().unwrap();
                nonces.clear();
                while let Some(groups) = replay.next().await.unwrap() {
                    let open = groups.records().filter(Record::is_open);
                    nonces.extend(open.map(|r| r.body().to_vec()));
                }
                drop(replay);
                opening.close().await;
            }
            assert_eq!(nonces.len(), 3);
            nonces.sort();
            nonces.dedup();
            assert_eq!(nonces.len(), 3);
        });
    }

    /// What a group has in the segments before is copied, and the budget
    /// knows it in both reads.
    #[test]
    fn copies_of_a_long_group_are_reserved() {
        run(&new_env(9), |e| async move {
            let (mut opening, _) = start(&e, new_log(), new_log().redo).await;
            // About 120 KB of it lie in segment 1. The first read has them
            // twice: as part of the group, and as bytes to write again.
            let group = vec![vec![5u8; 29_000]; 5];
            write(&e, &mut opening, &[group]).await.unwrap();
            opening.close().await;

            let config = config(1 << 30);
            let budget = config.budget.clone();
            let keep = new_log().redo;
            let opened = Opening::start(e, config, new_log(), keep, &mut |_| {}).await;
            let opening = opened.unwrap();
            let fixed = SMALL.segment_size() + io_memory(SMALL);
            assert!(budget.peak() >= fixed + 2 * 110_000, "{}", budget.peak());

            let before = budget.used();
            let mut replay = opening.replay().unwrap();
            let mut most = 0;
            while replay.next().await.unwrap().is_some() {
                most = most.max(budget.used() - before);
            }
            assert!(most >= SMALL.segment_size() + PIECE + 110_000, "{most}");
            drop(replay);
            opening.close().await;
            assert_eq!(budget.used(), 0);
        });
    }

    /// The last batch is kept in memory, and the budget knows it.
    #[test]
    fn kept_bytes_are_reserved() {
        run(&new_env(7), |e| async move {
            let (mut opening, _) = start(&e, new_log(), new_log().redo).await;
            let groups = [vec![vec![1; 30_000]; 2]];
            write(&e, &mut opening, &groups).await.unwrap();
            opening.close().await;
            let config = config(1 << 30);
            let budget = config.budget.clone();
            let keep = new_log().redo;
            let opened = Opening::start(e, config, new_log(), keep, &mut |_| {}).await;
            drop(opened.unwrap());
            let fixed = SMALL.segment_size() + PIECE;
            assert!(budget.peak() >= fixed + 60_000, "{}", budget.peak());
            assert_eq!(budget.used(), 0);
        });
    }

    /// A batch over three segments is in flight when the process
    /// dies. The next opening is cut off after its `first`-th I/O, the one
    /// after that at its `second`-th. What was acknowledged, and what a
    /// completed opening reported, must be there in the end.
    #[test]
    fn s4_openings_cut_off_at_every_io() {
        let body = |id: u8, len: usize| vec![vec![id; len]; 3];
        let (mut runs, mut extra) = (0, 0);
        // The last batch needs two segments (12 I/Os), writes and fsyncs.
        for seed in 11..20u64 {
            let mut first = 1;
            loop {
                let mut second = 1;
                let mut first_done = false;
                loop {
                    let env = new_env(seed);
                    let durable = run(&env, move |e| async move {
                        let (mut opening, _) = start(&e, new_log(), new_log().redo).await;
                        let mut least = 0;
                        for (n, len) in [(1u8, 20_000), (2, 8), (3, 30_000)] {
                            write(&e, &mut opening, &[body(n, len)]).await.unwrap();
                            least += 1;
                        }
                        e.sim_disk().set_faults(DiskFaults {
                            crash_after_io: Some(e.sim_disk().io_count() + seed),
                            ..DiskFaults::default()
                        });
                        let big = [body(4, 32_000), body(5, 8), body(6, 32_000)];
                        if write(&e, &mut opening, &big).await.is_ok() {
                            least += 3;
                        }
                        least
                    });
                    env.kill();
                    let least = Rc::new(RefCell::new(durable));
                    let mut completed = [false; 2];
                    for (k, cut) in [first, second].into_iter().enumerate() {
                        env.sim_disk().set_faults(DiskFaults {
                            crash_after_io: Some(env.sim_disk().io_count() + cut),
                            torn_ppm: 500_000,
                            ..DiskFaults::default()
                        });
                        let l = Rc::clone(&least);
                        completed[k] = run(&env, move |e| async move {
                            let mut seen = Seen::default();
                            let mut visit = |r: &Record<'_>| seen.record(r);
                            let keep = new_log().redo;
                            let config = config(1 << 30);
                            match Opening::start(e, config, new_log(), keep, &mut visit).await {
                                Ok(o) => {
                                    assert!(seen.0.len() >= *l.borrow());
                                    *l.borrow_mut() = seen.0.len();
                                    o.close().await;
                                    true
                                }
                                Err(WalError::Stopped { .. }) => false,
                                Err(e) => panic!("seed {seed} {first} {second}: {e}"),
                            }
                        });
                        if (first + second + k as u64).is_multiple_of(2) {
                            env.crash();
                        } else {
                            env.kill();
                        }
                    }
                    // Whatever is only in the cache goes now.
                    env.crash();
                    env.sim_disk().set_faults(DiskFaults::default());
                    let want = *least.borrow();
                    let found = run(&env, |e| async move {
                        let (o, seen) = start(&e, new_log(), new_log().redo).await;
                        assert_eq!(second_read(&o).await, seen);
                        seen.0
                    });
                    assert!(
                        found.len() >= want,
                        "seed {seed} {first} {second}: {} of {want}",
                        found.len()
                    );
                    for (i, g) in found.iter().enumerate() {
                        assert!(g.iter().all(|b| b[0] as usize == i + 1));
                    }
                    runs += 1;
                    extra += usize::from(want > durable);
                    first_done |= completed[0];
                    if completed[1] {
                        break;
                    }
                    second += 1;
                }
                if first_done {
                    break;
                }
                first += 1;
            }
        }
        assert!(runs > 1000 && extra > 0);
    }

    /// Adversarial test (Q6): `Opening::replay` must report the exact same
    /// complete groups as `Opening::start` (`analysis`), or fail if the
    /// segment on disk now contains extra chained groups after the opening.
    #[test]
    fn s4_second_read_matches_first_read_groups_and_rejects_extra_tail() {
        run(&new_env(8), |e| async move {
            let (mut opening, _) = start(&e, new_log(), new_log().redo).await;
            write(&e, &mut opening, &[vec![vec![0xAB; 16]]])
                .await
                .unwrap();
            opening.close().await;

            // Collect every complete group reported by the first read (`analysis`).
            let mut first: Vec<Vec<(u8, u8, Vec<u8>)>> = Vec::new();
            let mut cur: Vec<(u8, u8, Vec<u8>)> = Vec::new();
            let opening = Opening::start(
                e.clone(),
                config(1 << 30),
                new_log(),
                new_log().redo,
                &mut |r| {
                    cur.push((r.header().rm, r.header().kind, r.body().to_vec()));
                    if r.header().group_end {
                        first.push(std::mem::take(&mut cur));
                    }
                },
            )
            .await
            .unwrap();

            // 1. Even on an untouched disk, compare all groups of `replay` vs `analysis`.
            let mut second_untouched: Vec<Vec<(u8, u8, Vec<u8>)>> = Vec::new();
            let mut replay = opening.replay().unwrap();
            while let Some(groups) = replay.next().await.unwrap() {
                for r in groups.records() {
                    cur.push((r.header().rm, r.header().kind, r.body().to_vec()));
                    if r.header().group_end {
                        second_untouched.push(std::mem::take(&mut cur));
                    }
                }
            }
            drop(replay);

            // 2. Now place a valid chained user group (`rm = 9`) on disk right at
            // `opening.durable()` in segment 1 (e.g. post-open disk modification or
            // 1-in-2^32 CRC collision on leftover tail bytes) and run `replay` again.
            let tail_at = opening.durable();
            let (seg_no, offset) = SMALL.locate(tail_at);
            assert_eq!(seg_no, 1);
            let prev_crc = opening.buffer.prev_crc().unwrap();
            let mut extra = Vec::new();
            let h = RecordHeader {
                group_end: true,
                ..HEADER
            };
            h.append_to(&[0xCD; 8], &mut extra).unwrap();
            crate::record::stamp(
                crate::record::Seed::new(&LOG),
                &mut extra,
                tail_at,
                prev_crc,
                tail_at,
            );
            let mut block = vec![0u8; BLOCK];
            block[..extra.len()].copy_from_slice(&extra);
            let file = open_file(&opening.segments, 1).unwrap();
            let (res, _) = write_all(
                e.disk(),
                &|| Ok(file),
                &failed("write", "f"),
                offset as u64,
                AlignedBuf::from_slice(&block),
            )
            .await;
            res.unwrap();

            let mut second_user_only = Seen::default();
            let mut replay = opening.replay().unwrap();
            let mut tail_result = Ok(());
            while let Some(step) = replay.next().await.transpose() {
                match step {
                    Ok(groups) => groups.records().for_each(|r| second_user_only.record(&r)),
                    Err(err) => {
                        tail_result = Err(err);
                        break;
                    }
                }
            }
            drop(replay);
            opening.close().await;

            assert!(
                tail_result.is_err() || second_user_only.0.len() == 1,
                "replay silently yielded an extra user group past opening.durable(): {:?}",
                second_user_only.0
            );
            assert_eq!(
                second_untouched, first,
                "replay yielded groups that the first read (`analysis`) never reported"
            );
        });
    }

    /// Adversarial test (Q11): when a group spans three segments without ending
    /// in the middle segment, `Replay::next` holds zero bytes in `carried` and
    /// `S1 + S2` bytes in `scanner.held()`, so it must not double-count `S1`
    /// via `before + scanner.held()` and spuriously fail with `OutOfMemory`.
    #[test]
    fn s4_replay_does_not_double_count_three_segment_group_memory() {
        run(&new_env(9), |e| async move {
            let (mut opening, _) = start(&e, new_log(), new_log().redo).await;
            // 10 records of 25 KB = 250 KB in one group: 4 in seg 1, 5 in seg 2, 1 in seg 3.
            let one_big_group = vec![vec![5u8; 25_000 - RECORD_HEADER]; 10];
            write(&e, &mut opening, &[one_big_group]).await.unwrap();
            assert!(opening.segments.keys().max().copied().unwrap() >= 3);
            opening.close().await;

            let (opening, _) = start(&e, new_log(), new_log().redo).await;
            // `Opening` holds `io_memory`; `Replay` needs `fixed` (`segment_size + PIECE`)
            // plus at most one copy of the 250 KB group (`265 KB` headroom).
            // The two record buffers are reserved from the opening on.
            let buffers = 2 * batch_capacity(SMALL, opening.config.buffer_limit);
            // The opening and the replay each reserve what the credit can
            // grant (broad review B2).
            let granted = usize::try_from(most_outstanding(opening.config.buffer_limit)).unwrap();
            let allow =
                io_memory(SMALL) + buffers + 2 * granted + (SMALL.segment_size() + PIECE) + 265_000;
            opening.config.budget.set_limit(Limit::Bytes(allow));

            let mut replay = opening.replay().unwrap();
            while let Some(_groups) = replay
                .next()
                .await
                .expect("replay double-counted multi-segment group memory")
            {}
            drop(replay);
            opening.close().await;
        });
    }

    /// Both reads report the same records at the same positions, for
    /// random groups over several segments, with every kind of segment end,
    /// also when the redo position lies inside a segment.
    #[test]
    fn s4_both_reads_give_the_same_records() {
        type All = Vec<(Lsn, Lsn, u32, bool, Vec<u8>)>;
        fn note(all: &mut All, r: &Record<'_>) {
            let body = r.body().to_vec();
            all.push((r.start(), r.end(), r.crc(), r.header().group_end, body));
        }
        let mut crossings = 0;
        for seed in 0..150 {
            let env = new_env(1000 + seed);
            crossings += run(&env, |e| async move {
                let (mut opening, _) = start(&e, new_log(), new_log().redo).await;
                let mut anchor = new_log();
                let mut crossings = 0;
                for n in 0..6u64 {
                    let redo = opening.buffer.position();
                    let count = 1 + e.below(14);
                    let bodies: Vec<Vec<u8>> = (0..count)
                        .map(|i| {
                            let most = (MAX_RECORD - RECORD_HEADER) as u64;
                            let mut len = usize::try_from(e.below(most) / 8 * 8).unwrap();
                            if i == 0 {
                                // Leave 0 to 40 bytes of the segment, if it fits.
                                let at = SMALL.locate(redo).1;
                                let left = SMALL.segment_size() - at;
                                let spare = usize::try_from(e.below(6) * 8).unwrap();
                                if left > 100 && left <= MAX_RECORD {
                                    len = left - spare - RECORD_HEADER;
                                }
                            }
                            vec![u8::try_from(n).unwrap() + 1; len]
                        })
                        .collect();
                    write(&e, &mut opening, &[bodies]).await.unwrap();
                    let end = opening.durable();
                    crossings += u32::from(SMALL.locate(end).0 > SMALL.locate(redo).0 + 1);
                    if n == 2 {
                        opening.buffer.place(Group::checkpoint(&[7; 9]).unwrap());
                        let mut batch = opening.buffer.cut().unwrap();
                        let last = opening.segments.keys().max().unwrap() + 1;
                        let file = create_segment(e.disk(), &LOG, last).await.unwrap();
                        opening.segments.insert(last, Some(file));
                        let segments = &opening.segments;
                        let file = |n| open_file(segments, n);
                        let mut io = AlignedBuf::zeroed(PIECE);
                        write_batch(e.disk(), &mut batch, &file, &mut io)
                            .await
                            .unwrap();
                        let c = opening.buffer.complete(batch)[0];
                        anchor = Anchor {
                            undo_from: redo,
                            redo,
                            end: c.end,
                            crc: c.crc,
                        };
                    }
                }
                opening.close().await;
                let mut first = All::new();
                let keep = new_log().redo;
                let cfg = config(1 << 30);
                let budget = cfg.budget.clone();
                let mut visit = |r: &Record<'_>| note(&mut first, r);
                let opening = Opening::start(e, cfg, anchor, keep, &mut visit).await;
                let opening = opening.unwrap();
                let before = budget.used();
                let mut second = All::new();
                let mut replay = opening.replay().unwrap();
                while let Some(groups) = replay.next().await.unwrap() {
                    groups.records().for_each(|r| note(&mut second, &r));
                }
                drop(replay);
                assert!(first.len() > 4 && first == second, "seed {seed}");
                let in_order = first.windows(2).all(|w| w[0].1 <= w[1].0);
                assert!(in_order, "seed {seed}: overlapping positions");
                assert_eq!(budget.used(), before);
                opening.close().await;
                crossings
            });
        }
        assert!(crossings > 50, "{crossings}");
    }

    /// The second read fails for lack of memory, and its caller goes on once
    /// there is some. It fails again; a new one reports every group. It
    /// reserves the groups that its log can write when it starts (broad
    /// review B2): only a group larger, from a log that had a larger buffer,
    /// needs more.
    #[test]
    fn s4_replay_goes_on_after_out_of_memory() {
        run(&new_env(60), |e| async move {
            let (opening, groups) = three_segments(&e).await;
            opening.close().await;
            let cfg = config(1 << 30);
            let budget = cfg.budget.clone();
            let keep = new_log().redo;
            let opening = Opening::start(e, cfg, new_log(), keep, &mut |_| {}).await;
            let opening = opening.unwrap();
            let mut replay = opening.replay().unwrap();
            budget.set_limit(Limit::Bytes(budget.used()));
            let refused = loop {
                match replay.next().await {
                    Ok(Some(_)) => {}
                    Ok(None) => panic!("nothing refused"),
                    Err(e) => break Some(e),
                }
            };
            assert!(matches!(refused, Some(WalError::OutOfMemory(_))));
            budget.set_limit(Limit::Bytes(1 << 30));
            for _ in 0..3 {
                assert_eq!(replay.next().await.err(), refused);
            }
            drop(replay);
            assert_eq!(second_read(&opening).await.0, groups);
            opening.close().await;
        });
    }

    /// The replay reserves, when it starts, the groups that its log can
    /// write: a budget that the pool fills afterwards stops none of them
    /// (broad review B2).
    #[test]
    fn the_replay_reserves_its_groups_when_it_starts() {
        run(&new_env(61), |e| async move {
            let (mut opening, _) = start(&e, new_log(), new_log().redo).await;
            let groups: Vec<Vec<Vec<u8>>> = (0..40_u8).map(|i| vec![vec![i; 30_000]]).collect();
            for g in &groups {
                write(&e, &mut opening, std::slice::from_ref(g))
                    .await
                    .unwrap();
            }
            assert!(opening.segments.keys().max().copied().unwrap() >= 3);
            opening.close().await;
            let cfg = config(1 << 30);
            let budget = cfg.budget.clone();
            let keep = new_log().redo;
            let opening = Opening::start(e, cfg, new_log(), keep, &mut |_| {}).await;
            let opening = opening.unwrap();
            let before = budget.used();
            let mut replay = opening.replay().unwrap();
            let held = usize::try_from(most_outstanding(64 << 10)).unwrap();
            assert_eq!(budget.used(), before + SMALL.segment_size() + PIECE + held);
            budget.set_limit(Limit::Bytes(budget.used()));
            let mut records = 0;
            while let Some(found) = replay.next().await.unwrap() {
                // Not the opening's own record.
                records += found.records().filter(|r| r.body().len() == 30_000).count();
            }
            assert_eq!(records, groups.len());
            drop(replay);
            assert_eq!(budget.used(), before);
            opening.close().await;
        });
    }

    /// What the second read holds is reserved, with the real segment
    /// size and a device that sometimes reads less than it was asked to.
    #[test]
    fn s4_the_second_read_holds_what_it_reserved() {
        let geometry = Geometry::new(64 << 20).unwrap();
        let log = LogId { geometry, ..LOG };
        let mut worst = (0, 0);
        for (seed, short) in [
            (1, 0),
            (2, 20_000),
            (3, 20_000),
            (4, 1_000_000),
            (5, 1_000_000),
        ] {
            let env = SimEnv::new(seed, SimConfig::default());
            let got = run(&env, |e| async move {
                e.disk().create_dir(DIR).await.unwrap();
                let budget = MemoryBudget::root("wal", Limit::Unlimited);
                create(&e, &log, &budget).await.unwrap();
                let cfg = Config {
                    log,
                    buffer_limit: 16 << 20,
                    budget,
                };
                let anchor = Anchor::new_log(geometry.segment_start(1).unwrap());
                let opening =
                    Opening::start(e.clone(), cfg, anchor, anchor.redo, &mut |_| {}).await;
                let opening = opening.unwrap();
                e.sim_disk().set_faults(DiskFaults {
                    short_io_ppm: short,
                    ..DiskFaults::default()
                });
                let mut replay = opening.replay().unwrap();
                replay.next().await.unwrap().unwrap();
                let holds = replay.segment.capacity() + replay.io.capacity();
                (holds, replay.memory.size())
            });
            if got.0 > worst.0 {
                worst = got;
            }
        }
        assert!(
            worst.0 <= worst.1,
            "holds {}, reserved {}",
            worst.0,
            worst.1
        );
    }

    /// A read error at any segment ends the second read
    /// for good, also when the device works again. A new read is complete.
    #[test]
    fn s4_an_io_error_ends_the_second_read_for_good() {
        run(&new_env(70), |e| async move {
            let (opening, groups) = three_segments(&e).await;
            opening.close().await;
            let (opening, _) = start(&e, new_log(), new_log().redo).await;
            let mut whole = 0;
            let mut replay = opening.replay().unwrap();
            while replay.next().await.unwrap().is_some() {
                whole += 1;
            }
            assert!(whole >= 3);
            for good in 0..whole {
                let mut replay = opening.replay().unwrap();
                for _ in 0..good {
                    assert!(replay.next().await.unwrap().is_some());
                }
                e.sim_disk().set_faults(DiskFaults {
                    io_error_ppm: 1_000_000,
                    ..DiskFaults::default()
                });
                let error = replay.next().await.err();
                assert!(matches!(error, Some(WalError::Stopped { .. })));
                e.sim_disk().set_faults(DiskFaults::default());
                for _ in 0..3 {
                    assert_eq!(replay.next().await.err(), error, "after {good}");
                }
            }
            assert_eq!(second_read(&opening).await.0, groups);
            opening.close().await;
        });
    }

    /// Whatever ends a second read, be it an error of any kind in any
    /// segment or a dropped future, the same read never claims to be whole
    /// afterwards, unless it has reported everything. A new one does.
    #[test]
    fn s4_a_broken_second_read_never_looks_whole() {
        let (mut errors, mut dropped) = (0, 0);
        for at in 0..3 {
            for kind in 0..3 {
                let (e1, d1) = run(&new_env(70), move |e| async move {
                    let (opening, groups) = three_segments(&e).await;
                    opening.close().await;
                    let (opening, _) = start(&e, new_log(), new_log().redo).await;
                    let used = opening.config.budget.used();
                    let mut replay = opening.replay().unwrap();
                    let mut seen = Seen::default();
                    for _ in 0..at {
                        let found = replay.next().await.unwrap().unwrap();
                        found.records().for_each(|r| seen.record(&r));
                    }
                    let (mut errors, mut dropped) = (0, 0);
                    let victim = path(at + 1);
                    match kind {
                        0 => e.sim_disk().set_faults(DiskFaults {
                            io_error_ppm: 1_000_000,
                            ..DiskFaults::default()
                        }),
                        1 => assert!(e.sim_disk().corrupt(&victim, 10, 3)),
                        _ => {
                            let mut next = Box::pin(replay.next());
                            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
                            assert!(next.as_mut().poll(&mut cx).is_pending());
                            dropped += 1;
                        }
                    }
                    let mut last = None;
                    for _ in 0..6 {
                        match replay.next().await {
                            Ok(Some(found)) => found.records().for_each(|r| seen.record(&r)),
                            Ok(None) => {
                                assert_eq!(seen.0, groups, "kind {kind} at {at}");
                                break;
                            }
                            Err(error) => {
                                errors += 1;
                                assert!(last.is_none_or(|l| l == error));
                                last = Some(error);
                                // The cause is gone, the error stays.
                                e.sim_disk().set_faults(DiskFaults::default());
                                if kind == 1 && errors == 1 {
                                    assert!(e.sim_disk().corrupt(&victim, 10, 3));
                                }
                            }
                        }
                    }
                    drop(replay);
                    assert_eq!(opening.config.budget.used(), used);
                    assert_eq!(second_read(&opening).await.0, groups);
                    opening.close().await;
                    (errors, dropped)
                });
                errors += e1;
                dropped += d1;
            }
        }
        assert!(errors >= 36 && dropped == 3, "{errors} {dropped}");
    }

    /// Adversarial test (Q4, Q6): a healthy log ending in the last 4 KiB block
    /// of the last addressable segment `k_max` opens cleanly via `Opening::start`,
    /// which writes the open record and pads the batch to `(k_max + 1) * data_len`.
    /// `Opening::replay()` must then return the first read's groups rather than
    /// falsely rejecting its own open-record anchor with `WalError::Corrupt`.
    #[test]
    fn a_log_that_fills_the_last_segment_replays() {
        let env = SimEnv::new(8080, SimConfig::default());
        run(&env, |e| async move {
            e.disk().create_dir(DIR).await.unwrap();
            e.disk().sync_dir("").await.unwrap();

            let d = SMALL.data_len();
            let k_max = (u64::MAX / d) - 1;
            let last_normal = (k_max + 1) * d - 32;
            let ckpt_at = last_normal - 32; // 64 bytes before segment `k_max` ends

            let mut seg_bytes = crate::segment::SegmentHeader::new(LOG, k_max)
                .unwrap()
                .encode();
            seg_bytes.resize(SMALL.segment_size(), 0);
            let mut ckpt_rec = Vec::new();
            RecordHeader::CHECKPOINT
                .append_to(&[0xCC; 8], &mut ckpt_rec)
                .unwrap();
            let ckpt_crc = crate::record::stamp(
                crate::record::Seed::new(&LOG),
                &mut ckpt_rec,
                Lsn::new(ckpt_at),
                0,
                Lsn::new(ckpt_at),
            );
            let off = SMALL.locate(Lsn::new(ckpt_at)).1;
            seg_bytes[off..off + 32].copy_from_slice(&ckpt_rec);

            let seg_path = path(k_max);
            let file = e.disk().create(&seg_path).await.unwrap();
            let (w, _) = write_all(
                e.disk(),
                &|| Ok(file),
                &failed("write", &seg_path),
                0,
                AlignedBuf::from_slice(&seg_bytes),
            )
            .await;
            w.unwrap();
            e.disk().fsync(file).await.unwrap();
            e.disk().close(file).await.unwrap();
            e.disk().sync_dir(DIR).await.unwrap();

            let anchor = Anchor {
                undo_from: Lsn::new(ckpt_at),
                redo: Lsn::new(ckpt_at),
                end: Lsn::new(last_normal),
                crc: ckpt_crc,
            };
            assert!(anchor.is_possible(SMALL));

            let mut first_records = Vec::new();
            let opening =
                Opening::start(e.clone(), config(1 << 30), anchor, anchor.redo, &mut |r| {
                    first_records.push((r.start(), r.header().kind, r.body().to_vec()));
                })
                .await
                .expect("Opening::start must accept a valid log in segment k_max");
            assert_eq!(opening.end(), Lsn::new(last_normal));
            assert_eq!(opening.durable(), Lsn::new((k_max + 1) * d));

            let mut replay = opening
                .replay()
                .expect("Opening::replay falsely called a healthy opened log corrupt");
            let mut second_records = Vec::new();
            while let Some(groups) = replay.next().await.unwrap() {
                for r in groups.records() {
                    second_records.push((r.start(), r.header().kind, r.body().to_vec()));
                }
            }
            drop(replay);
            opening.close().await;
            assert_eq!(second_records, first_records);

            // The open record filled the segment: the log cannot continue.
            let again =
                Opening::start(e.clone(), config(1 << 30), anchor, anchor.redo, &mut |_| {}).await;
            assert_eq!(again.err(), Some(WalError::DiskFull));
        });
    }

    /// Adversarial test (Q6, Q10): when an incomplete group fills almost all of
    /// segment 1 (`~1 MiB`) and turns out to be a torn tail in segment 2 while
    /// spare segment 3 follows, `open` shrinks its `MemoryReservation` for `kept`
    /// back down to `kept.bytes.len()` (`4 KiB`). `Kept::narrow` must release the
    /// ~1 MiB excess heap capacity even when `from == self.from`.
    #[test]
    fn narrowing_releases_what_is_not_kept() {
        let geom = Geometry::new(1 << 20).unwrap();
        let start1 = geom.segment_start(1).unwrap();
        let start2 = geom.segment_start(2).unwrap();
        let mut kept = Kept {
            geometry: geom,
            from: Lsn::ZERO,
            bytes: Vec::new(),
        };
        // Segment 1: chain continues to `start2`, so `kept` reserves & stores ~1 MiB.
        let r1 = kept.narrow(start1, start2);
        let more1 = span(r1.start, r1.end);
        kept.bytes.reserve_exact(more1);
        kept.bytes.resize(more1, 0xAB);
        assert_eq!(kept.bytes.len() as u64, geom.data_len());

        // Segment 2: incomplete group ended, so `keep_until()` drops to `start1 + 4096`
        // while `from` stays `start1`. `open.rs:358` now reserves only `kept.bytes.len()` (4096).
        let _ = kept.narrow(start1, Lsn::new(start1.get() + 4096));
        assert_eq!(kept.bytes.len(), 4096);
        assert!(
            kept.bytes.capacity() <= 64 << 10,
            "Kept::narrow left {} bytes of unreserved heap capacity after shrinking to 4096 bytes",
            kept.bytes.capacity()
        );
    }

    /// Adversarial test (Q2, Q5, Q6): deterministic kill of a writer leaving an
    /// unsynced multi-segment batch only in the OS page cache, followed by
    /// `Opening::start` cut off at every single I/O (`1..=max_io`) and an
    /// immediate power loss (`env.crash()`). Every group reported by any
    /// completed opening must survive the immediate power loss, and `replay`
    /// must match `analysis`.
    #[test]
    fn a_power_failure_after_any_io_of_an_opening() {
        let mut completed_openings = 0usize;
        let mut unacked_promoted = 0usize;
        for cut in 1u64.. {
            let env = new_env(909);
            // Write 2 durable groups, then place a 2-segment batch into the OS page cache
            // WITHOUT fsyncing it, and kill the process (`env.kill()`).
            let acked = run(&env, |e| async move {
                let (mut opening, _) = start(&e, new_log(), new_log().redo).await;
                write(&e, &mut opening, &[vec![vec![0x11; 20_000]]])
                    .await
                    .unwrap();
                write(&e, &mut opening, &[vec![vec![0x22; 25_000]]])
                    .await
                    .unwrap();
                // Unsynced batch across segment boundary in page cache only:
                for g in [vec![vec![0x33; 30_000]; 2], vec![vec![0x44; 28_000]; 2]] {
                    opening.buffer.place(group(&g));
                }
                let last_seg = SMALL.locate(opening.buffer.cut_end()).0;
                for number in opening.segments.keys().max().copied().unwrap() + 1..=last_seg {
                    let file = create_segment(e.disk(), &LOG, number).await.unwrap();
                    opening.segments.insert(number, Some(file));
                }
                let mut batch = opening.buffer.cut().unwrap();
                while let Some(piece) = batch.next_piece() {
                    let f = open_file(&opening.segments, piece.segment).unwrap();
                    let (w, _) = write_all(
                        e.disk(),
                        &|| Ok(f),
                        &failed("write", "seg"),
                        piece.offset,
                        AlignedBuf::from_slice(piece.bytes),
                    )
                    .await;
                    w.unwrap();
                }
                // Deliberately no `fsync` before process death!
                2usize
            });
            env.kill();

            env.sim_disk().set_faults(DiskFaults {
                crash_after_io: Some(env.sim_disk().io_count() + cut),
                torn_ppm: 500_000,
                ..DiskFaults::default()
            });
            let (finished, must_survive) = run(&env, move |e| async move {
                let mut seen = Seen::default();
                let mut visit = |r: &Record<'_>| seen.record(r);
                match Opening::start(e, config(1 << 30), new_log(), new_log().redo, &mut visit)
                    .await
                {
                    Ok(o) => {
                        assert!(seen.0.len() >= acked);
                        let n = seen.0.len();
                        o.close().await;
                        (true, n)
                    }
                    Err(WalError::Stopped { .. }) => (false, acked),
                    Err(other) => panic!("cut {cut}: unexpected error {other}"),
                }
            });

            // Immediate power failure right after `Opening::start` returned (or was cut off):
            // anything still only in the OS page cache is wiped now.
            env.sim_disk().set_faults(DiskFaults::default());
            env.crash();

            run(&env, move |e| async move {
                let (o, after_power_loss) = start(&e, new_log(), new_log().redo).await;
                assert!(
                    after_power_loss.0.len() >= must_survive,
                    "cut {cut}: opening reported {must_survive} groups, but only {} survived power loss",
                    after_power_loss.0.len()
                );
                assert_eq!(second_read(&o).await, after_power_loss, "cut {cut}");
                o.close().await;
            });

            if finished {
                completed_openings += 1;
                unacked_promoted += usize::from(must_survive > acked);
                break;
            }
        }
        assert_eq!(completed_openings, 1);
        assert_eq!(unacked_promoted, 1);
    }

    /// Review Lens B adversarial & measurement test (Q10, P1-A25):
    /// On Linux over `UringRuntime` (`O_DIRECT`), opens a 64 MiB segment holding
    /// only one 64-byte group and checks `/proc/self/status` (`VmRSS`, `VmHWM`,
    /// `RssAnon`) so that losing P1-A25's sparse-read saving (e.g. falling back
    /// to `read_all` or writing the untouched zero pages) fails the test; also
    /// measures 1 MiB segments after freeing a 4 MiB buffer (which raises glibc's
    /// dynamic `mmap` threshold past 1 MiB).
    #[test]
    #[allow(clippy::disallowed_methods, clippy::too_many_lines)] // measures on Linux
    fn an_empty_segment_stays_out_of_resident_memory() {
        #[cfg(target_os = "linux")]
        {
            use columnite_sys::uring::UringRuntime;
            use std::path::PathBuf;
            use std::sync::atomic::{AtomicU32, Ordering};

            fn proc_kib(field: &str) -> usize {
                let status = std::fs::read_to_string("/proc/self/status").unwrap();
                status
                    .lines()
                    .find_map(|line| line.strip_prefix(field))
                    .and_then(|rest| rest.split_whitespace().next())
                    .and_then(|n| n.parse::<usize>().ok())
                    .unwrap_or(0)
            }

            static SEQ: AtomicU32 = AtomicU32::new(0);
            let base = std::env::var_os("COLUMNITE_TEST_DIR")
                .map_or_else(std::env::temp_dir, PathBuf::from);
            let dir_64 = base.join(format!(
                "columnite-p1a25-64m-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let dir_1 = base.join(format!(
                "columnite-p1a25-1m-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir_64).unwrap();
            std::fs::create_dir_all(&dir_1).unwrap();

            // 1. 64 MiB segment (`Geometry::DEFAULT`) with one short 64-byte group.
            let log_64 = LogId {
                geometry: Geometry::DEFAULT,
                ..LOG
            };
            let start_64 = Geometry::DEFAULT.segment_start(1).unwrap();
            let anchor_64 = Anchor::new_log(start_64);
            let rt = UringRuntime::new(&dir_64).unwrap();
            let env = rt.env();
            rt.block_on({
                let env = env.clone();
                async move {
                    env.disk().create_dir(DIR).await.unwrap();
                    env.disk().sync_dir("").await.unwrap();
                    create(&env, &log_64, &MemoryBudget::root("wal", Limit::Unlimited))
                        .await
                        .unwrap();
                    let cfg = Config {
                        log: log_64,
                        buffer_limit: 16 << 20,
                        budget: MemoryBudget::root("wal", Limit::Unlimited),
                    };
                    let mut opening =
                        Opening::start(env.clone(), cfg, anchor_64, start_64, &mut |_| {})
                            .await
                            .unwrap();
                    opening.buffer.place(group(&[vec![0x5A; 64]]));
                    let mut batch = opening.buffer.cut().unwrap();
                    let mut io = AlignedBuf::zeroed(PIECE);
                    let segs = &opening.segments;
                    write_batch(env.disk(), &mut batch, &|n| open_file(segs, n), &mut io)
                        .await
                        .unwrap();
                    opening.buffer.complete(batch);
                    opening.close().await;
                }
            })
            .unwrap();

            let rss_before_64 = proc_kib("VmRSS:");
            let hwm_before_64 = proc_kib("VmHWM:");
            let anon_before_64 = proc_kib("RssAnon:");

            let (rss_during_64, hwm_during_64, anon_during_64, rss_replay_64, hwm_replay_64) = rt
                .block_on(async move {
                    // The opening's peak: the log's buffers and credit, and
                    // the replay of a segment and a group (broad review B2).
                    let budget = MemoryBudget::root("wal", Limit::Bytes(192 << 20));
                    let cfg = Config {
                        log: log_64,
                        buffer_limit: 16 << 20,
                        budget: budget.clone(),
                    };
                    let mut seen = Seen::default();
                    let opening =
                        Opening::start(env, cfg, anchor_64, start_64, &mut |r| seen.record(r))
                            .await
                            .unwrap();
                    assert_eq!(seen.0.len(), 1);
                    let rss_open = proc_kib("VmRSS:");
                    let hwm_open = proc_kib("VmHWM:");
                    let anon_open = proc_kib("RssAnon:");

                    let mut replay = opening.replay().unwrap();
                    let mut replayed = Seen::default();
                    while let Some(groups) = replay.next().await.unwrap() {
                        groups.records().for_each(|r| replayed.record(&r));
                    }
                    assert_eq!(replayed, seen);
                    let rss_rep = proc_kib("VmRSS:");
                    let hwm_rep = proc_kib("VmHWM:");
                    drop(replay);
                    opening.close().await;
                    assert_eq!(budget.used(), 0);
                    (rss_open, hwm_open, anon_open, rss_rep, hwm_rep)
                })
                .unwrap();
            drop(rt);
            let _ = std::fs::remove_dir_all(&dir_64);

            let rss_delta_64 = rss_replay_64.saturating_sub(rss_before_64);
            let hwm_delta_64 = hwm_replay_64.saturating_sub(hwm_before_64);
            let anon_delta_64 = anon_during_64.saturating_sub(anon_before_64);
            eprintln!(
                "P1-A25 64MiB: before=(VmRSS={rss_before_64} KiB, VmHWM={hwm_before_64} KiB, RssAnon={anon_before_64} KiB) \
                 after_open=(VmRSS={rss_during_64} KiB, VmHWM={hwm_during_64} KiB, RssAnon={anon_during_64} KiB) \
                 during_replay=(VmRSS={rss_replay_64} KiB, VmHWM={hwm_replay_64} KiB) \
                 deltas=(VmRSS_replay=+{rss_delta_64} KiB, VmHWM=+{hwm_delta_64} KiB, RssAnon_open=+{anon_delta_64} KiB)"
            );

            // 2. 1 MiB segment after freeing a 4 MiB mmap chunk (raises glibc's
            // dynamic mmap threshold above 1 MiB so `vec![0; 1 << 20]` is served
            // from the heap and memset-zeroed).
            let warm = vec![0x11u8; 4 << 20];
            std::hint::black_box(&warm);
            drop(warm);
            // Drain the 4 MiB brk heap chunk with an untouched dummy or measure a fresh 1 MiB `vec![0; 1 << 20]`
            // inside `Opening::start` + `Replay` on a 1 MiB segment:
            let geom_1 = Geometry::new(1 << 20).unwrap();
            let log_1 = LogId {
                geometry: geom_1,
                ..LOG
            };
            let start_1 = geom_1.segment_start(1).unwrap();
            let anchor_1 = Anchor::new_log(start_1);
            let rt1 = UringRuntime::new(&dir_1).unwrap();
            let env1 = rt1.env();
            rt1.block_on({
                let env1 = env1.clone();
                async move {
                    env1.disk().create_dir(DIR).await.unwrap();
                    env1.disk().sync_dir("").await.unwrap();
                    create(&env1, &log_1, &MemoryBudget::root("wal", Limit::Unlimited))
                        .await
                        .unwrap();
                }
            })
            .unwrap();
            let anon_before_1 = proc_kib("RssAnon:");
            let hwm_before_1 = proc_kib("VmHWM:");
            let (anon_replay_1, hwm_replay_1) = rt1
                .block_on(async move {
                    let cfg = Config {
                        log: log_1,
                        buffer_limit: 64 << 10,
                        budget: MemoryBudget::root("wal", Limit::Unlimited),
                    };
                    let opening = Opening::start(env1, cfg, anchor_1, start_1, &mut |_| {})
                        .await
                        .unwrap();
                    let mut replay = opening.replay().unwrap();
                    while replay.next().await.unwrap().is_some() {}
                    let a = proc_kib("RssAnon:");
                    let h = proc_kib("VmHWM:");
                    drop(replay);
                    opening.close().await;
                    (a, h)
                })
                .unwrap();
            drop(rt1);
            let _ = std::fs::remove_dir_all(&dir_1);
            eprintln!(
                "P1-A25 1MiB: before=(RssAnon={anon_before_1} KiB, VmHWM={hwm_before_1} KiB) \
                 during_replay=(RssAnon={anon_replay_1} KiB, VmHWM={hwm_replay_1} KiB)"
            );

            // While `Replay` still holds the live 64 MiB `segment` Vec in memory,
            // losing P1-A25's sparse-read saving makes `VmRSS` jump by >= 64 MiB
            // (~66,576 KiB); with `read_sparse`, live `VmRSS` grows by ~3 MiB.
            assert!(
                rss_delta_64 < 16 * 1024,
                "64 MiB sparse opening faulted in untouched zero pages: live VmRSS grew by {rss_delta_64} KiB (VmHWM={hwm_replay_64} KiB)"
            );
        }

        #[cfg(not(target_os = "linux"))]
        {
            let env = new_env(9304);
            run(&env, |e| async move {
                let budget = MemoryBudget::root("wal", Limit::Bytes(4 << 20));
                let cfg = Config {
                    log: LOG,
                    buffer_limit: 64 << 10,
                    budget: budget.clone(),
                };
                let opening = Opening::start(e, cfg, new_log(), new_log().redo, &mut |_| {})
                    .await
                    .unwrap();
                let buffers = 2 * batch_capacity(SMALL, 64 << 10);
                let granted = usize::try_from(most_outstanding(64 << 10)).unwrap();
                assert_eq!(budget.used(), io_memory(SMALL) + buffers + granted);
                opening.close().await;
                assert_eq!(budget.used(), 0);
            });
        }
    }
}
