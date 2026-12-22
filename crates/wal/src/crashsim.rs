// SPDX-License-Identifier: AGPL-3.0-only

//! Crashes in sequence, from the S4 review (lens A): a writer and a disk
//! model written from `docs/format/wal.md` alone, not from this crate or from
//! `testlog`. Runs of batches end in a power loss, a process kill or a failed
//! fsync that loses any 512-byte sectors; every opening must find a prefix of
//! what was written that contains everything acknowledged. In between, one
//! block that was acknowledged as written gets its old contents back, as if the
//! device had lost the write: the reader must report it, except in the last
//! batch after the checkpoint record.

#![allow(clippy::cast_possible_truncation, clippy::many_single_char_names)]

use columnite_base::id::Lsn;

use crate::scan::{Anchor, LogScanner};
use crate::testlog::LOG;

const DATA: u64 = (128 << 10) - 4096;

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ z >> 30).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ z >> 27).wrapping_mul(0x94D0_49BB_1331_11EB);
        (z ^ z >> 31) % n
    }
}

/// Writer written from wal.md alone, over a page cache and a disk that
/// differ by dirty 512-byte sectors.
struct Sim {
    rng: Rng,
    cache: Vec<Vec<u8>>,
    disk: Vec<Vec<u8>>,
    dirty: std::collections::BTreeSet<(usize, usize)>,
    at: u64,
    durable: u64,
    prev: u32,
    /// Records (no fillers) from R on, and how many are acknowledged.
    written: Vec<Vec<u8>>,
    acked: usize,
    redo: u64,
    /// End and checksum of the checkpoint record.
    minimum: u64,
    crc: u32,
    ends_at_32: u32,
    /// Blocks that the last successful fsync changed: file, block, old bytes.
    changed: Vec<(usize, usize, Vec<u8>)>,
    /// The same of the last completed batch.
    before: Vec<(usize, usize, Vec<u8>)>,
    probes: u32,
    /// Records being written: start and length.
    now: Vec<(u64, u64)>,
    /// Every acknowledged batch from R on.
    history: Vec<Batch>,
    /// Multi-block losses tried, that had to be reported, that were accepted.
    multi: [u32; 3],
}
const SEG: u64 = 128 << 10;

/// The records of a batch (start, length) and the blocks it changed (file,
/// block, old bytes).
type Batch = (Vec<(u64, u64)>, Vec<(usize, usize, Vec<u8>)>);

impl Sim {
    fn new(seed: u64) -> Self {
        let mut s = Self {
            rng: Rng(seed),
            cache: vec![],
            disk: vec![],
            dirty: std::collections::BTreeSet::new(),
            at: DATA,
            durable: DATA,
            prev: 0,
            written: vec![],
            acked: 0,
            redo: DATA,
            minimum: DATA,
            crc: 0,
            ends_at_32: 0,
            changed: vec![],
            before: vec![],
            probes: 0,
            now: vec![],
            history: vec![],
            multi: [0; 3],
        };
        s.segment(1);
        s
    }
    fn segment(&mut self, n: usize) {
        while self.disk.len() < n {
            let k = self.disk.len() as u64 + 1;
            let mut f = b"CLMNWLOG".to_vec();
            f.extend(1u32.to_le_bytes());
            f.extend((SEG as u32).to_le_bytes());
            f.extend(LOG.cluster_id);
            for v in [k, k * DATA, 1] {
                f.extend(v.to_le_bytes());
            }
            let c = columnite_base::crc32c::crc32c(&f);
            f.extend(c.to_le_bytes());
            f.resize(SEG as usize, 0);
            self.disk.push(f.clone());
            self.cache.push(f);
        }
    }
    fn left(&self) -> u64 {
        DATA - self.at % DATA
    }
    fn normal(&mut self) {
        if self.left() < 32 {
            self.at += self.left();
        }
    }
    fn put(&mut self, at: u64, b: &[u8]) {
        let (n, o) = ((at / DATA) as usize, (at % DATA) as usize + 4096);
        self.segment(n);
        self.cache[n - 1][o..o + b.len()].copy_from_slice(b);
        for s in o / 512..(o + b.len()).div_ceil(512) {
            self.dirty.insert((n - 1, s));
        }
    }
    fn raw(&mut self, rm: u8, kind: u8, fl: u16, body: &[u8]) {
        let len = (24 + body.len()).next_multiple_of(8);
        let mut r = (len as u32).to_le_bytes().to_vec();
        r.extend([0; 4]);
        r.extend(self.prev.to_le_bytes());
        r.extend((((self.at - self.durable) / 8) as u32).to_le_bytes());
        r.extend([rm, kind]);
        r.extend(fl.to_le_bytes());
        r.extend([0; 4]);
        r.extend(body);
        r.resize(len, 0);
        let mut c = LOG.cluster_id.to_vec();
        c.extend(1u64.to_le_bytes());
        c.extend(self.at.to_le_bytes());
        c.extend(&r[..4]);
        c.extend(&r[8..]);
        self.prev = columnite_base::crc32c::crc32c(&c);
        r[4..8].copy_from_slice(&self.prev.to_le_bytes());
        self.put(self.at, &r);
        self.now.push((self.at, len as u64));
        self.at += len as u64;
        if (rm, kind) != (0, 0) {
            self.written.push(r);
        }
    }
    fn record(&mut self, rm: u8, kind: u8, fl: u16, body: &[u8]) {
        self.normal();
        let left = self.left();
        if (24 + body.len() as u64).next_multiple_of(8) > left {
            self.raw(0, 0, 0, &vec![0; left as usize - 24]);
            self.normal();
        }
        self.raw(rm, kind, fl, body);
    }
    fn pad(&mut self) {
        self.normal();
        let o = self.at % DATA;
        if !o.is_multiple_of(4096) {
            let mut n = 4096 - o % 4096;
            if n < 24 {
                n += 4096;
            }
            self.raw(0, 0, 0, &vec![0; n as usize - 24]);
        }
        self.normal();
    }
    /// `false`: the process is gone (power loss, kill or failed fsync).
    fn fsync(&mut self) -> bool {
        let fate = self.rng.below(12);
        if fate == 1 {
            return false; // killed: the cache survives
        }
        let some = fate == 0 || fate == 2; // power loss, failed fsync
        let odds = 1 + self.rng.below(8);
        let dirty: Vec<_> = std::mem::take(&mut self.dirty).into_iter().collect();
        self.changed.clear();
        let mut blocks: Vec<_> = dirty.iter().map(|(f, s)| (*f, s / 8)).collect();
        blocks.dedup();
        for (f, b) in blocks {
            let r = b * 4096..b * 4096 + 4096;
            if self.disk[f][r.clone()] != self.cache[f][r.clone()] {
                self.changed.push((f, b, self.disk[f][r].to_vec()));
            }
        }
        // Lose random sectors, all after a cut, or one segment's.
        let how = self.rng.below(3);
        let cut = self.rng.below(dirty.len() as u64 + 1);
        let victim = dirty.get(cut as usize).map(|d| d.0);
        for (k, (f, s)) in dirty.into_iter().enumerate() {
            let keep = match how {
                0 => self.rng.below(9) < odds,
                1 => (k as u64) < cut,
                _ => Some(f) != victim,
            };
            if !some || keep {
                let r = s * 512..s * 512 + 512;
                let b = self.cache[f][r.clone()].to_vec();
                self.disk[f][r].copy_from_slice(&b);
            }
        }
        if fate == 0 {
            self.cache.clone_from(&self.disk);
        }
        !some
    }
    fn batch(&mut self) -> bool {
        let mark = (self.at, self.written.len());
        let mut first = (0, 0);
        for g in 0..=self.rng.below(4) {
            self.normal();
            // With 32 bytes left, the least there can be, begin a group with
            // an empty record, so that the log can end there.
            let at_32 = self.left() == 32;
            let n = 1 + u64::from(at_32) + self.rng.below(4);
            for k in 0..n {
                self.normal();
                let left = self.left();
                let want = [0, 8, 16, 24, 32, 32, 32][self.rng.below(7) as usize];
                let size = match self.rng.below(4) {
                    _ if at_32 && k == 0 => 0,
                    0 => 0,
                    1 if left >= 24 + want && left - want <= 32768 => left - want - 24,
                    1 | 2 => self.rng.below(32_700),
                    _ => self.rng.below(600),
                };
                let fill = self.rng.below(256) as u8;
                self.record(9, 1, u16::from(k + 1 == n), &vec![fill; size as usize]);
            }
            if g == 0 {
                self.normal();
                first = (self.at, self.prev);
            }
        }
        self.pad();
        if !self.fsync() {
            return false;
        }
        self.durable = self.at;
        self.acked = self.written.len();
        if self.rng.below(5) == 0 {
            // a checkpoint whose record was group 0
            self.redo = mark.0;
            (self.minimum, self.crc) = first;
            self.written.drain(..mark.1);
            self.acked -= mark.1;
        }
        let done = std::mem::take(&mut self.now);
        self.history.push((done, self.changed.clone()));
        let redo = self.redo;
        self.history
            .retain(|(records, _)| records.iter().any(|r| r.0 >= redo));
        self.lose_several();
        self.probes();
        true
    }
    /// A lost write of one block, found after everything was acknowledged.
    fn probe(&mut self, f: usize, b: usize, old: &[u8], what: &str) {
        self.probes += 1;
        let at = (f as u64 + 1) * DATA + b as u64 * 4096 - 4096;
        let new = self.cache[f][b * 4096..b * 4096 + 4096].to_vec();
        self.cache[f][b * 4096..b * 4096 + 4096].copy_from_slice(old);
        let anchor = Anchor {
            undo_from: Lsn::new(self.redo),
            redo: Lsn::new(self.redo),
            end: Lsn::new(self.minimum),
            crc: self.crc,
        };
        let mut s = LogScanner::new(LOG, anchor).unwrap();
        let mut got = Ok(());
        for n in s.next_segment()..=self.cache.len() as u64 {
            got = s.segment(n, &self.cache[n as usize - 1], &mut |_| {});
            if got.is_err() {
                break;
            }
        }
        if got.is_ok() {
            let end = s.finish();
            assert!(
                end.is_err(),
                "{what}: lost block at {at} not detected: {end:?}, log to {}, anchor {anchor:?}",
                self.at
            );
        }
        self.cache[f][b * 4096..b * 4096 + 4096].copy_from_slice(&new);
    }
    fn probes(&mut self) {
        let now = std::mem::take(&mut self.changed);
        let before = std::mem::replace(&mut self.before, now);
        let lsn = |f: usize, b: usize| (f as u64 + 1) * DATA + b as u64 * 4096 - 4096;
        for (list, what) in [
            (before, "previous batch"),
            (self.before.clone(), "checkpoint"),
        ] {
            let list: Vec<_> = list
                .into_iter()
                .filter(|(f, b, old)| {
                    let at = lsn(*f, *b);
                    // Only bytes below M count in the checkpoint's own batch.
                    let n = if what == "checkpoint" {
                        self.minimum.saturating_sub(at).min(4096)
                    } else {
                        4096
                    };
                    at >= self.redo
                        && old[..n as usize] != self.cache[*f][b * 4096..b * 4096 + n as usize]
                })
                .collect();
            if !list.is_empty() {
                let (f, b, old) = list[self.rng.below(list.len() as u64) as usize].clone();
                self.probe(f, b, &old, what);
            }
        }
    }
    /// Several lost writes at once, in any acknowledged batches since R, also
    /// of earlier runs and in the last batch. They must be reported if a later
    /// batch has an intact record, or if bytes from R to M changed. If they are
    /// not, nothing but a prefix of what was written may be reported.
    fn lose_several(&mut self) {
        let lsn = |f: usize, b: usize| (f as u64 + 1) * DATA + b as u64 * 4096 - 4096;
        let count = self.history.len() as u64;
        let window = 1 + self.rng.below(count);
        let from = count - 1 - self.rng.below(window);
        let odds = [1, 2, 8][self.rng.below(3) as usize];
        // For each block the last write that was not lost stays.
        let mut settled = std::collections::BTreeSet::new();
        let mut lost = std::collections::BTreeMap::new();
        for (k, (_, blocks)) in self.history.iter().enumerate().rev() {
            for (f, b, old) in blocks {
                if settled.contains(&(*f, *b)) {
                    continue;
                }
                if k as u64 >= from && self.rng.below(odds) == 0 {
                    lost.insert((*f, *b), (k, old.clone()));
                } else {
                    settled.insert((*f, *b));
                }
            }
        }
        let mut changed = std::collections::BTreeSet::new(); // 8-byte words
        for ((f, b), (_, old)) in &lost {
            let new = &self.cache[*f][b * 4096..b * 4096 + 4096];
            for w in 0..512 {
                let at = lsn(*f, *b) + w as u64 * 8;
                if at >= self.redo && old[w * 8..w * 8 + 8] != new[w * 8..w * 8 + 8] {
                    changed.insert(at);
                }
            }
        }
        let Some(first) = changed.first().copied() else {
            return;
        };
        let hurt = |r: &(u64, u64)| changed.range(r.0..r.0 + r.1).next().is_some();
        let batch = self
            .history
            .iter()
            .position(|(records, _)| records.iter().any(hurt));
        let proof = batch.is_some_and(|b| {
            self.history[b + 1..]
                .iter()
                .any(|(records, _)| !records.iter().all(hurt))
        });
        let must = proof || first < self.minimum;
        let mut files = self.cache.clone();
        for ((f, b), (_, old)) in &lost {
            files[*f][b * 4096..b * 4096 + 4096].copy_from_slice(old);
        }
        let anchor = Anchor {
            undo_from: Lsn::new(self.redo),
            redo: Lsn::new(self.redo),
            end: Lsn::new(self.minimum),
            crc: self.crc,
        };
        let mut s = LogScanner::new(LOG, anchor).unwrap();
        let mut got = vec![];
        let mut ok = true;
        for n in s.next_segment()..=files.len() as u64 {
            ok = s
                .segment(n, &files[n as usize - 1], &mut |r| {
                    got.push(r.bytes().to_vec());
                })
                .is_ok();
            if !ok {
                break;
            }
        }
        let ok = ok && s.finish().is_ok();
        self.multi[0] += 1;
        self.multi[1] += u32::from(must);
        self.multi[2] += u32::from(ok);
        assert!(
            !(ok && must),
            "several lost blocks not detected: first change {first}, lost {:?}, log to {}, {anchor:?}",
            lost.keys().map(|(f, b)| lsn(*f, *b)).collect::<Vec<_>>(),
            self.at
        );
        assert!(
            !ok || self.written.starts_with(&got),
            "stale records reported"
        );
    }
    fn open(&mut self) -> bool {
        self.before.clear();
        self.now.clear();
        let mut s = LogScanner::new(
            LOG,
            Anchor {
                undo_from: Lsn::new(self.redo),
                redo: Lsn::new(self.redo),
                end: Lsn::new(self.minimum),
                crc: self.crc,
            },
        )
        .unwrap();
        let mut got = vec![];
        for n in s.next_segment()..=self.cache.len() as u64 {
            s.segment(n, &self.cache[n as usize - 1], &mut |r| {
                got.push(r.bytes().to_vec());
            })
            .expect("healthy log");
        }
        let end = s.finish().expect("healthy log");
        assert!(got.len() >= self.acked, "acknowledged records lost");
        assert!(self.written.starts_with(&got), "not a prefix");
        assert!(got.last().is_none_or(|r| r[18] & 1 == 1), "half a group");
        assert!(end.durable <= end.end);
        self.written = got;
        self.ends_at_32 += u32::from(DATA - end.end.get() % DATA == 32);
        // Step 6.
        let mut p = end.durable.get() / 512 * 512;
        while p < end.end.get() {
            let (f, o) = ((p / DATA) as usize - 1, (p % DATA) as usize + 4096);
            self.dirty.insert((f, o / 512));
            p += 512;
        }
        (self.at, self.durable, self.prev) = (end.end.get(), end.end.get(), end.prev_crc);
        if !self.fsync() {
            return false;
        }
        self.acked = self.written.len();
        // Step 7.
        let nonce = self.rng.below(u64::MAX);
        self.record(0, 1, 1, &nonce.to_le_bytes());
        self.pad();
        if !self.fsync() {
            return false;
        }
        self.durable = self.at;
        self.acked = self.written.len();
        let done = std::mem::take(&mut self.now);
        self.history.push((done, self.changed.clone()));
        self.before = std::mem::take(&mut self.changed);
        true
    }
}

fn many_crashes(seeds: u64) {
    let (mut at32, mut probes) = (0, 0);
    let mut multi = [0; 3];
    for seed in 0..seeds {
        let mut s = Sim::new(seed);
        for _ in 0..12 {
            if s.open() {
                while s.batch() {}
            }
        }
        at32 += s.ends_at_32;
        probes += s.probes;
        for (sum, n) in multi.iter_mut().zip(s.multi) {
            *sum += n;
        }
    }
    println!("{at32} ends with 32 bytes left, {probes} lost writes, several at once: {multi:?}");
    assert!(at32 > 0, "no log ended 32 bytes before a segment's end");
    assert!(probes > 0 && multi.iter().all(|&n| n > 0));
}

#[test]
fn many_crashes_in_sequence() {
    many_crashes(200);
}

#[test]
#[ignore = "takes minutes; run it with --release after a change to the format"]
fn a_great_many_crashes_in_sequence() {
    many_crashes(100_000);
}
