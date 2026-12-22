// SPDX-License-Identifier: AGPL-3.0-only

//! A model of the writer for tests: it builds segment files in memory by the
//! rules of `docs/format/wal.md`, kept apart from the real writer.

use columnite_base::id::Lsn;

use crate::record::{MAX_RECORD, RECORD_HEADER, RecordHeader, Seed, append_filler, stamp};
use crate::scan::{Anchor, LogEnd, LogError, LogScanner};
use crate::segment::{FIRST_SEGMENT, Geometry, LogId, SEGMENT_HEADER, SegmentHeader};

pub const SMALL: Geometry = match Geometry::new(128 << 10) {
    Some(g) => g,
    None => unreachable!(),
};

pub const LOG: LogId = LogId {
    cluster_id: [0xC0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 0xCF],
    timeline: 1,
    geometry: SMALL,
};

/// An unstamped record of resource manager 9.
pub fn rec(body: &[u8], group_end: bool) -> Vec<u8> {
    let mut r = Vec::new();
    RecordHeader {
        rm: 9,
        kind: 1,
        group_end,
        page_images: false,
        space: 0,
        txn: None,
    }
    .append_to(body, &mut r)
    .unwrap();
    r
}

#[derive(Clone)]
pub struct TestLog {
    files: Vec<Vec<u8>>,
    at: Lsn,
    durable: Lsn,
    prev_crc: u32,
    /// Where each record ended, and its checksum.
    ends: Vec<(Lsn, u32)>,
}

impl TestLog {
    pub fn new() -> Self {
        let at = SMALL.segment_start(FIRST_SEGMENT).unwrap();
        let mut log = Self {
            files: Vec::new(),
            at,
            durable: at,
            prev_crc: 0,
            ends: vec![(at, 0)],
        };
        log.add_segment();
        log
    }

    fn add_segment(&mut self) {
        let number = FIRST_SEGMENT + self.files.len() as u64;
        let mut f = SegmentHeader::new(LOG, number).unwrap().encode();
        f.resize(SMALL.segment_size(), 0);
        self.files.push(f);
    }

    pub fn start() -> Lsn {
        SMALL.segment_start(FIRST_SEGMENT).unwrap()
    }

    pub fn position(&self) -> Lsn {
        SMALL.normalize(self.at)
    }

    pub fn prev_crc(&self) -> u32 {
        self.prev_crc
    }

    pub fn segments(&self) -> usize {
        self.files.len()
    }

    pub fn file(&self, index: usize) -> &[u8] {
        &self.files[index]
    }

    pub fn pop_segment(&mut self) {
        self.files.pop();
    }

    /// Changes bytes inside one segment.
    pub fn write(&mut self, at: u64, bytes: &[u8]) {
        let (segment, offset) = SMALL.locate(Lsn::new(at));
        let index = usize::try_from(segment - FIRST_SEGMENT).unwrap();
        while self.files.len() <= index {
            self.add_segment();
        }
        self.files[index][offset..offset + bytes.len()].copy_from_slice(bytes);
    }

    /// Loses bytes inside one segment.
    ///
    /// # Returns
    /// `false` if they were zero anyway (the inside of a filler).
    pub fn zero(&mut self, at: u64, len: usize) -> bool {
        let (segment, offset) = SMALL.locate(Lsn::new(at));
        let file = &mut self.files[usize::try_from(segment - FIRST_SEGMENT).unwrap()];
        let lost = &mut file[offset..offset + len];
        let changed = lost.iter().any(|&b| b != 0);
        lost.fill(0);
        changed
    }

    pub fn flip(&mut self, at: u64, mask: u8) {
        let (segment, offset) = SMALL.locate(Lsn::new(at));
        self.files[usize::try_from(segment - FIRST_SEGMENT).unwrap()][offset] ^= mask;
    }

    /// Bytes left in the current segment.
    fn left(&self) -> usize {
        SMALL.segment_size() - SMALL.locate(self.at).1
    }

    /// Writes one record at the current position, claiming `durable` or
    /// what the last flush made durable. It must fit in the segment.
    pub fn raw(&mut self, mut record: Vec<u8>, durable: Option<Lsn>) {
        self.at = SMALL.normalize(self.at);
        assert!(record.len() <= self.left());
        let durable = durable.unwrap_or(self.durable);
        self.prev_crc = stamp(
            Seed::new(&LOG),
            &mut record,
            self.at,
            self.prev_crc,
            durable,
        );
        self.write(self.at.get(), &record);
        self.at = Lsn::new(self.at.get() + record.len() as u64);
        self.ends.push((SMALL.normalize(self.at), self.prev_crc));
    }

    /// Writes a record, closing the segment first if it does not fit.
    fn append(&mut self, record: Vec<u8>) {
        self.at = SMALL.normalize(self.at);
        let left = self.left();
        if record.len() > left {
            let mut filler = Vec::new();
            append_filler(left, &mut filler);
            self.raw(filler, None);
        }
        self.raw(record, None);
    }

    pub fn open(&mut self, nonce: u64) {
        let mut r = Vec::new();
        RecordHeader::OPEN
            .append_to(&nonce.to_le_bytes(), &mut r)
            .unwrap();
        self.append(r);
    }

    pub fn group(&mut self, bodies: &[&[u8]]) {
        for (k, b) in bodies.iter().enumerate() {
            self.append(rec(b, k + 1 == bodies.len()));
        }
    }

    /// Fills the current segment with groups until `left` bytes are left.
    pub fn fill_segment_leaving(&mut self, left: u64) {
        let left = usize::try_from(left).unwrap();
        while self.left() > left {
            let mut n = (self.left() - left).min(MAX_RECORD);
            let rest = self.left() - left - n;
            if rest != 0 && rest < RECORD_HEADER {
                n -= RECORD_HEADER;
            }
            self.raw(rec(&vec![7; n - RECORD_HEADER], true), None);
        }
    }

    /// Ends the batch: pads to a block and makes it durable.
    pub fn flush(&mut self) -> Lsn {
        self.at = SMALL.normalize(self.at);
        let offset = SMALL.locate(self.at).1;
        if !offset.is_multiple_of(4096) {
            let mut pad = offset.next_multiple_of(4096) - offset;
            if pad < RECORD_HEADER {
                pad += 4096;
            }
            let mut filler = Vec::new();
            append_filler(pad, &mut filler);
            self.raw(filler, None);
        }
        self.at = SMALL.normalize(self.at);
        self.durable = self.at;
        self.at
    }

    /// Continues the log where a scan ended.
    pub fn resume(&mut self, end: &LogEnd) {
        self.at = end.end;
        self.durable = end.end;
        self.prev_crc = end.prev_crc;
        self.ends.retain(|(at, _)| *at <= end.end);
    }

    /// The anchor that a checkpoint with this redo position and this end of
    /// its record leaves in the manifest.
    pub fn anchor(&self, redo: Lsn, end: Lsn) -> Anchor {
        let at = SMALL.normalize(end);
        let crc = self.ends.iter().find(|(e, _)| *e == at);
        Anchor {
            undo_from: redo,
            redo,
            end,
            crc: crc.expect("a record ends there").1,
        }
    }
}

/// Scans a log and returns its end and the bodies of the records read.
pub fn scan(log: &TestLog, redo: Lsn, minimum: Lsn) -> Result<(LogEnd, Vec<Vec<u8>>), LogError> {
    let mut s = LogScanner::new(LOG, log.anchor(redo, minimum))?;
    let mut bodies = Vec::new();
    while let Some(index) = s
        .next_segment()
        .checked_sub(FIRST_SEGMENT)
        .and_then(|i| usize::try_from(i).ok())
        .filter(|i| *i < log.segments())
    {
        let number = s.next_segment();
        s.segment(number, log.file(index), &mut |r| {
            bodies.push(r.body().to_vec());
        })?;
        let next = SMALL.segment_start(number + 1).unwrap();
        assert!(s.keep_until() == next || s.keep_until() == s.progress().end);
    }
    let progress = s.progress();
    let end = s.finish()?;
    assert_eq!(
        end,
        LogEnd {
            durable: progress.durable.max(SMALL.normalize(minimum)),
            ..progress
        }
    );
    Ok((end, bodies))
}

const _: () = assert!(SEGMENT_HEADER == 4096);
