// SPDX-License-Identifier: AGPL-3.0-only

//! `dump-wal`: lists the records of one WAL segment file.

use std::io::Write;

use columnite_base::id::Lsn;
use columnite_wal::record::{RECORD_ALIGN, Record, Seed};
use columnite_wal::segment::{SEGMENT_HEADER, SegmentHeader};

use crate::hex;

/// Lists every intact record of a segment file, one line each.
///
/// Unlike recovery, this does not stop at the first damaged record: it
/// searches on, so that records after damage, and leftovers of an earlier
/// run, are shown as well. Whether the log as a whole is sound is for
/// recovery to say, because it depends on the other segments.
///
/// # Arguments
/// * `file` - the whole segment file.
/// * `out` - receives the listing.
///
/// # Errors
/// Only errors from `out`; problems of the file are part of the listing.
///
/// # Complexity
/// O(file size) while records follow one another. Where none is intact, every
/// 8-byte position is tried, at up to a checksum of 32 KiB each: O(file size ·
/// record size) if the contents look like record lengths everywhere.
pub fn dump_wal(file: &[u8], out: &mut dyn Write) -> std::io::Result<()> {
    let header = match SegmentHeader::decode(file) {
        Ok(h) => h,
        Err(e) => return writeln!(out, "status: {e}"),
    };
    let size = header.log.geometry.segment_size();
    writeln!(
        out,
        "segment: {}\ncluster_id: {}\ntimeline: {}\nfirst_lsn: {}\nsegment_size: {size}",
        header.number,
        hex(&header.log.cluster_id),
        header.log.timeline,
        header.first_lsn,
    )?;
    if file.len() != size {
        writeln!(out, "note: the file has {} bytes", file.len())?;
    }
    let file = &file[..file.len().min(size)];
    let seed = Seed::new(&header.log);
    let (mut at, mut skipped_from, mut records) = (SEGMENT_HEADER, None, 0u64);
    let mut prev_crc = None;
    while at < file.len() {
        let lsn = Lsn::new(header.first_lsn.get() + (at - SEGMENT_HEADER) as u64);
        let Some(r) = Record::decode(seed, &file[at..], lsn) else {
            skipped_from.get_or_insert(at);
            at += RECORD_ALIGN;
            continue;
        };
        if let Some(from) = skipped_from.take() {
            writeln!(out, "offset {from}..{at}: no intact record")?;
        }
        write_record(&r, at, prev_crc, out)?;
        prev_crc = Some(r.crc());
        records += 1;
        at += r.bytes().len();
    }
    if let Some(from) = skipped_from {
        let what = if file[from..].iter().all(|&b| b == 0) {
            "zero"
        } else {
            "no intact record"
        };
        writeln!(out, "offset {from}..{}: {what}", file.len())?;
    }
    writeln!(out, "records: {records}")
}

/// Writes one line about a record. `prev_crc` is the checksum of the record
/// listed before it, if any.
fn write_record(
    r: &Record<'_>,
    offset: usize,
    prev_crc: Option<u32>,
    out: &mut dyn Write,
) -> std::io::Result<()> {
    let h = r.header();
    write!(
        out,
        "lsn {} offset {offset} len {} rm {} kind {}",
        r.start(),
        r.bytes().len(),
        h.rm,
        h.kind
    )?;
    let name = if r.is_filler() {
        " filler"
    } else if r.is_open() {
        " open"
    } else if r.is_checkpoint() {
        " checkpoint"
    } else if r.commit().is_some() {
        " commit"
    } else {
        ""
    };
    write!(out, "{name} durable {}", r.durable_claim())?;
    if let Some(t) = h.txn {
        write!(out, " txn {} prev {}", t.txn, t.prev)?;
        if t.compensation {
            write!(out, " compensation")?;
        }
    }
    if h.space != 0 {
        write!(out, " space {}", h.space)?;
    }
    if h.page_images {
        write!(out, " page-images")?;
    }
    if h.group_end {
        write!(out, " group-end")?;
    }
    if prev_crc.is_some_and(|crc| crc != r.prev_crc()) {
        write!(out, " [does not follow the record above]")?;
    }
    if let Err(rule) = r.check() {
        write!(out, " [{rule}]")?;
    }
    writeln!(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use columnite_wal::record::{RecordHeader, TxnFields, append_filler, stamp};
    use columnite_wal::segment::{Geometry, LogId};

    const LOG: LogId = LogId {
        cluster_id: [0xAB; 16],
        timeline: 1,
        geometry: match Geometry::new(128 << 10) {
            Some(g) => g,
            None => unreachable!(),
        },
    };

    /// An open record, a Phase 2 style record and a filler to 4 KiB.
    fn segment() -> Vec<u8> {
        let header = SegmentHeader::new(LOG, 1).unwrap();
        let mut file = header.encode();
        let first = header.first_lsn.get();
        let mut prev = 0;
        let mut add = |file: &mut Vec<u8>, mut r: Vec<u8>| {
            let at = Lsn::new(first + (file.len() - SEGMENT_HEADER) as u64);
            prev = stamp(Seed::new(&LOG), &mut r, at, prev, Lsn::new(first));
            file.extend_from_slice(&r);
        };
        let mut r = Vec::new();
        RecordHeader::OPEN.append_to(&[1; 8], &mut r).unwrap();
        add(&mut file, r);
        let mut r = Vec::new();
        RecordHeader {
            rm: 3,
            kind: 2,
            group_end: true,
            page_images: true,
            space: 5,
            txn: Some(TxnFields {
                txn: 77,
                prev: Lsn::new(9),
                compensation: false,
            }),
        }
        .append_to(b"body", &mut r)
        .unwrap();
        add(&mut file, r);
        let mut r = Vec::new();
        append_filler(8192 - file.len(), &mut r);
        add(&mut file, r);
        file.resize(LOG.geometry.segment_size(), 0);
        file
    }

    fn dump(file: &[u8]) -> String {
        let mut out = Vec::new();
        dump_wal(file, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn lists_records() {
        assert_eq!(
            dump(&segment()),
            "segment: 1\n\
             cluster_id: abababababababababababababababab\n\
             timeline: 1\n\
             first_lsn: 126976\n\
             segment_size: 131072\n\
             lsn 126976 offset 4096 len 32 rm 0 kind 1 open durable 126976 group-end\n\
             lsn 127008 offset 4128 len 48 rm 3 kind 2 durable 126976 txn 77 prev 9 space 5 page-images group-end [missing or impossible transaction fields]\n\
             lsn 127056 offset 4176 len 4016 rm 0 kind 0 filler durable 126976\n\
             offset 8192..131072: zero\n\
             records: 3\n"
        );
    }

    #[test]
    fn shows_what_follows_damage() {
        let mut f = segment();
        f[4130] ^= 1;
        let out = dump(&f);
        assert!(
            out.contains("offset 4128..4176: no intact record\n"),
            "{out}"
        );
        assert!(out.contains("filler durable 126976 [does not follow the record above]\n"));
        assert!(out.ends_with("records: 2\n"));
        let mut f = segment();
        *f.last_mut().unwrap() = 1;
        assert!(dump(&f).contains("offset 8192..131072: no intact record\n"));
        // Cut short, and a broken rule.
        let out = dump(&segment()[..4200]);
        assert!(out.contains("note: the file has 4200 bytes\n"), "{out}");
        assert!(out.ends_with("records: 2\n"));
        let mut r = Vec::new();
        RecordHeader::OPEN.append_to(&[], &mut r).unwrap();
        let first = LOG.geometry.segment_start(1).unwrap();
        stamp(Seed::new(&LOG), &mut r, first, 0, first);
        let mut f = segment();
        f[4096..4096 + r.len()].copy_from_slice(&r);
        assert!(dump(&f).contains("[malformed open record]"));
    }

    #[test]
    fn unusable_headers() {
        assert_eq!(
            dump(&[]),
            "status: the file has 0 bytes, not a segment's length\n"
        );
        let mut f = segment();
        f[20] ^= 1;
        assert!(dump(&f).starts_with("status: header checksum mismatch"));
    }

    /// Review Lens B adversarial test (Q11): hostile segment inputs — a 24-byte
    /// minimum-length record with `flags::TXN` set and a valid CRC (shorter than
    /// `RECORD_HEADER + TXN_FIELDS = 40`), a segment header claiming 1 GiB at
    /// `k_max` over a truncated 4,160-byte slice, and an oversized record length
    /// cut off by EOF — must never panic, overflow, or loop in `Record::decode`,
    /// `LogScanner`, or `dump_wal`.
    #[test]
    fn hostile_segment_files() {
        use columnite_wal::record::{MAX_RECORD, RECORD_HEADER, RuleError, flags};
        use columnite_wal::scan::{Anchor, LogError, LogScanner};

        let gib = Geometry::new(1 << 30).unwrap();
        let data_len = (1u64 << 30) - SEGMENT_HEADER as u64;
        let k_max = (u64::MAX / data_len) - 1;
        let big_log = LogId {
            cluster_id: [0x42; 16],
            timeline: 1,
            geometry: gib,
        };
        let hdr = SegmentHeader::new(big_log, k_max).unwrap();
        let mut hostile = hdr.encode();

        // At offset 4096: valid 24-byte record (no room for 16-byte TXN fields!)
        // with `flags::TXN | flags::GROUP_END` set and a valid CRC.
        let at0 = hdr.first_lsn;
        let mut short_txn = vec![0u8; RECORD_HEADER];
        short_txn[..4].copy_from_slice(&u32::try_from(RECORD_HEADER).unwrap().to_le_bytes());
        short_txn[16] = 7; // rm
        short_txn[17] = 3; // kind
        short_txn[18..20].copy_from_slice(&(flags::TXN | flags::GROUP_END).to_le_bytes());
        let crc0 = stamp(Seed::new(&big_log), &mut short_txn, at0, 0, at0);
        hostile.extend_from_slice(&short_txn);

        // At offset 4120: claims `MAX_RECORD` (32,768) bytes, but file ends 40 bytes later.
        let mut truncated = vec![0xFFu8; 40];
        truncated[..4].copy_from_slice(&u32::try_from(MAX_RECORD).unwrap().to_le_bytes());
        hostile.extend_from_slice(&truncated);
        assert_eq!(hostile.len(), 4160);

        let text = dump(&hostile);
        assert!(text.contains("note: the file has 4160 bytes\n"), "{text}");
        assert!(
            text.contains("[missing or impossible transaction fields]\n"),
            "{text}"
        );
        assert!(text.ends_with("records: 1\n"), "{text}");

        // Also feed a full-sized 128 KiB segment holding the 24-byte `flags::TXN`
        // record into `LogScanner`: must return `Err(LogError::Rule { rule: BadTxn })`.
        let small_hdr = SegmentHeader::new(LOG, 1).unwrap();
        let mut full_seg = small_hdr.encode();
        let s_at0 = small_hdr.first_lsn;
        let _ = crc0;
        stamp(Seed::new(&LOG), &mut short_txn, s_at0, 0, s_at0);
        full_seg.extend_from_slice(&short_txn);
        full_seg.resize(LOG.geometry.segment_size(), 0);

        let mut scanner = LogScanner::new(LOG, Anchor::new_log(s_at0)).unwrap();
        let err = scanner.segment(1, &full_seg, &mut |_| {}).unwrap_err();
        assert_eq!(
            err,
            LogError::Rule {
                at: s_at0,
                rule: RuleError::BadTxn,
            }
        );
    }
}
