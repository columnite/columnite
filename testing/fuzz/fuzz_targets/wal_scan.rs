// SPDX-License-Identifier: AGPL-3.0-only

//! Fuzzes the WAL reader with records whose checksums are valid, so that the
//! rules behind the checksum are reached. The input is a list of commands of
//! 8 bytes: a record of any kind, length, flags and durable claim, stamped
//! correctly or broken on purpose. Any log must give an end or an error, never
//! a panic, and a log that is accepted must be accepted again up to its end.

#![forbid(unsafe_code)]
#![no_main]

use columnite_base::id::Lsn;
use columnite_wal::record::{MAX_RECORD, RECORD_HEADER, Seed, stamp};
use columnite_wal::scan::{Anchor, LogScanner};
use columnite_wal::segment::{Geometry, LogId, SEGMENT_HEADER, SegmentHeader};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let geometry = Geometry::new(128 << 10).expect("a valid size");
    let log = LogId {
        cluster_id: [7; 16],
        timeline: 1,
        geometry,
    };
    let seed = Seed::new(&log);
    let header = SegmentHeader::new(log, 1).expect("a valid number");
    let mut file = header.encode();
    let mut prev_crc = 0;
    for c in data.chunks_exact(8) {
        let len = usize::from(u16::from_le_bytes([c[0], c[1]])) * 8;
        let len = len.clamp(RECORD_HEADER, MAX_RECORD);
        if file.len() + len > geometry.segment_size() {
            break;
        }
        let start = Lsn::new(header.first_lsn.get() + (file.len() - SEGMENT_HEADER) as u64);
        let mut r = vec![0; len];
        r[..4].copy_from_slice(&u32::try_from(len).expect("small").to_le_bytes());
        r[16..20].copy_from_slice(&c[2..6]); // rm, kind, flags
        if c[7] & 4 != 0 && len >= RECORD_HEADER + 24 {
            // Transaction fields, and a timestamp, that can be right.
            let prev = start.get() - u64::from(c[6] & 15) * 8;
            r[24] = 1 + (c[7] >> 3 & 1);
            r[32..40].copy_from_slice(&(if c[6] & 16 == 0 { 0 } else { prev }).to_le_bytes());
            r[40] = 2 + (c[6] >> 5);
        }
        let claim = start.get().saturating_sub(u64::from(c[6]) * 512) / 8 * 8;
        let link = if c[7] & 3 == 3 { !prev_crc } else { prev_crc };
        prev_crc = stamp(seed, &mut r, start, link, Lsn::new(claim));
        if c[7] & 0xF0 == 0xF0 {
            r[16] ^= 1; // damaged after it was stamped
        }
        file.extend_from_slice(&r);
    }
    file.resize(geometry.segment_size(), 0);

    let start = header.first_lsn;
    let scan = |end, crc| {
        let anchor = Anchor {
            undo_from: start,
            redo: start,
            end,
            crc,
        };
        let mut s = LogScanner::new(log, anchor)?;
        s.segment(1, &file, &mut |r| assert!(r.check().is_ok()))?;
        s.finish()
    };
    if let Ok(end) = scan(start, 0) {
        assert!(end.durable <= end.end);
        assert_eq!(scan(end.end, end.prev_crc).map(|e| e.end), Ok(end.end));
        if end.end > start {
            assert!(scan(end.end, !end.prev_crc).is_err());
        }
    }
});
