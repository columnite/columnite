// SPDX-License-Identifier: AGPL-3.0-only

//! Reading single records of an open log, for undo (P2-A3).

use columnite_base::id::Lsn;
use columnite_base::memory::{MemoryBudget, MemoryReservation};
use columnite_sys::Env;
use columnite_sys::buf::{ALIGN, AlignedBuf};
use columnite_sys::io::read_all;

use crate::error::WalError;
use crate::files::{failed, path};
use crate::record::{MAX_RECORD, RECORD_ALIGN, Record, Seed};
use crate::scan::LogError;
use crate::segment::SEGMENT_HEADER;
use crate::writer::Wal;

/// Holds every record, wherever in a block it starts.
const WINDOW: usize = MAX_RECORD + ALIGN;

/// Reads durable records by their positions. It keeps what it read last, and
/// reads ahead towards the start of the log, where undo goes.
pub struct RecordReader<E: Env> {
    wal: Wal<E>,
    seed: Seed,
    io: AlignedBuf,
    /// Bytes of a segment, and where they start in its file.
    bytes: Vec<u8>,
    window: (u64, usize),
    _memory: MemoryReservation,
}

/// Bytes that a [`RecordReader`] reserves.
pub const READER: usize = 2 * WINDOW;

impl<E: Env> RecordReader<E> {
    /// # Arguments
    /// * `budget` - where its two buffers of 36 KiB are reserved.
    ///
    /// # Errors
    /// [`WalError::OutOfMemory`].
    pub fn new(wal: Wal<E>, budget: &MemoryBudget) -> Result<Self, WalError> {
        let memory = budget.try_reserve(READER);
        Ok(Self {
            seed: Seed::new(&wal.log()),
            wal,
            _memory: memory.map_err(WalError::OutOfMemory)?,
            io: AlignedBuf::zeroed(WINDOW),
            bytes: Vec::with_capacity(WINDOW),
            window: (0, 0),
        })
    }

    /// Reads the record that starts at a position.
    ///
    /// Its segment must stay while this runs: the caller has a
    /// [`crate::writer::UndoSpace`] that starts at or below the position, or
    /// removes nothing in between.
    ///
    /// # Errors
    /// [`WalError::Corrupt`] if no intact record starts there, also if the
    /// position is not durable; [`WalError::Stopped`] if the device fails.
    /// The log itself goes on after either.
    pub async fn read(&mut self, at: Lsn) -> Result<Record<'_>, WalError> {
        let none = WalError::Corrupt(LogError::NoRecord(at));
        let durable = self.wal.durable();
        if at >= durable || !at.get().is_multiple_of(RECORD_ALIGN as u64) {
            return Err(none);
        }
        let geometry = self.wal.log().geometry;
        let (segment, offset) = geometry.locate(at);
        // What follows the durable end may just be written. Every batch ends
        // with a block, so nothing before it is written again.
        let end = match geometry.locate(durable) {
            (last, end) if last == segment => end.next_multiple_of(ALIGN),
            _ => geometry.segment_size(),
        };
        let block = offset - offset % ALIGN;
        // Up to the record's first block; if it is longer, from there on.
        let before = (block + ALIGN).saturating_sub(WINDOW);
        for from in [None, Some(before), Some(block)] {
            if let Some(from) = from {
                let len = WINDOW.min(end - from);
                self.load(segment, from, len).await?;
            }
            if self.holds(segment, offset, at) {
                let bytes = &self.bytes[offset - self.window.1..];
                let record = Record::decode(self.seed, bytes, at).ok_or(none)?;
                let broken = |rule| WalError::Corrupt(LogError::Rule { at, rule });
                record.check().map_err(broken)?;
                return Ok(record);
            }
        }
        Err(none)
    }

    fn holds(&self, segment: u64, offset: usize, at: Lsn) -> bool {
        let bytes = offset
            .checked_sub(self.window.1)
            .and_then(|from| self.bytes.get(from..));
        self.window.0 == segment
            && offset >= SEGMENT_HEADER
            && bytes.is_some_and(|bytes| Record::decode(self.seed, bytes, at).is_some())
    }

    async fn load(&mut self, segment: u64, from: usize, len: usize) -> Result<(), WalError> {
        let file = self.wal.segment_file(segment)?;
        // Nothing, if the read fails or is dropped.
        self.window = (0, 0);
        let disk = self.wal.env().disk();
        let read = read_all(disk, file, from as u64, len, &mut self.io, &mut self.bytes);
        read.await.map_err(failed("read", &path(segment)))?;
        self.window = (segment, from);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use columnite_base::memory::Limit;
    use columnite_sys::Disk as _;
    use columnite_sys::sim::{SimConfig, SimEnv};

    use super::*;
    use crate::open::{Config, Opening, create};
    use crate::record::RecordHeader;
    use crate::scan::Anchor;
    use crate::segment::{DIRECTORY, Geometry, LogId};

    const LOG: LogId = LogId {
        cluster_id: [3; 16],
        timeline: 1,
        geometry: match Geometry::new(128 << 10) {
            Some(geometry) => geometry,
            None => panic!("a size that is allowed"),
        },
    };

    #[test]
    fn records_are_read_from_anywhere() {
        let env = SimEnv::new(1, SimConfig::default());
        let budget = MemoryBudget::root("wal", Limit::Bytes(1 << 30));
        let (e, b) = (env.clone(), budget.clone());
        env.block_on(async move {
            let start = LOG.geometry.segment_start(1).unwrap();
            let anchor = Anchor::new_log(start);
            e.disk().create_dir(DIRECTORY).await.unwrap();
            create(&e, &LOG, &b).await.unwrap();
            let config = Config {
                log: LOG,
                buffer_limit: 64 << 10,
                budget: b.clone(),
            };
            let mut none = |_: &Record<'_>| {};
            let opening = Opening::start(e.clone(), config, anchor, start, &mut none);
            let wal = opening.await.unwrap().into_wal();
            let mut records = Vec::new();
            for n in 0..60_usize {
                // Small ones, and the longest there are.
                let len = if n % 7 == 3 { 32_744 } else { 8 * (n + 1) };
                let header = RecordHeader {
                    rm: 9,
                    kind: 1,
                    ..RecordHeader::OPEN
                };
                let credit = wal.credit(header.record_len(len).unwrap()).await.unwrap();
                let mut group = wal.begin(credit).unwrap();
                let body = vec![u8::try_from(n).unwrap(); len];
                group.append(&header, &body).unwrap();
                records.push((group.finish().start(), body));
            }
            let last = records.last().unwrap().0;
            let tight = MemoryBudget::root("little", Limit::Bytes(WINDOW));
            let refused = RecordReader::new(wal.clone(), &tight).err().unwrap();
            assert!(matches!(refused, WalError::OutOfMemory(_)));
            let mut reader = RecordReader::new(wal.clone(), &b).unwrap();
            let none = |at| Some(WalError::Corrupt(LogError::NoRecord(at)));
            assert_eq!(reader.read(last).await.err(), none(last), "not durable");
            wal.wait_durable(wal.last_group_end()).await.unwrap();
            assert!(LOG.geometry.locate(last).0 > 2);
            // Backwards as undo does, and in jumps.
            let jumps = (0..60).map(|n| n * 23 % 60);
            for n in (0..60).rev().chain(jumps) {
                let (at, body) = &records[n];
                let record = reader.read(*at).await.unwrap();
                assert_eq!((record.start(), record.body()), (*at, &body[..]));
            }
            for wrong in [records[9].0.get() + 8, records[9].0.get() + 1, 0] {
                let wrong = Lsn::new(wrong);
                assert!(matches!(
                    reader.read(wrong).await,
                    Err(WalError::Corrupt(_))
                ));
            }
            drop(reader);
            wal.close().await.unwrap();
        })
        .unwrap();
        assert_eq!(budget.used(), 0);
    }
}
