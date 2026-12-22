// SPDX-License-Identifier: AGPL-3.0-only

//! `dump-manifest`: decodes one copy of the manifest.

use std::fmt::Write as _;

use columnite_storage::manifest::{CopyError, Manifest};

use crate::hex;

/// Renders one copy of the manifest.
///
/// Whether it is the copy that an opening would use depends on the other one.
///
/// # Arguments
/// * `file` - the contents of the file.
///
/// # Returns
/// One `key: value` line per field, and the status: `ok`, or the first check
/// that failed, `unusable` (a crash can leave this) or `refused` (the
/// database is not opened). Fields of a copy that is not valid are not shown,
/// because they may be wrong.
///
/// # Examples
/// ```
/// let out = columnitectl::dump_manifest(&[]);
/// assert_eq!(out, "status: unusable: wrong length: 0 bytes instead of 4096\n");
/// ```
#[must_use]
pub fn dump_manifest(file: &[u8]) -> String {
    let m = match Manifest::decode(file) {
        Ok(m) => m,
        Err(e) => return format!("status: {}: {e}\n", class(&e)),
    };
    let mut out = format!(
        "cluster_id: {}\nsequence: {}\nsegment_size: {}\ntimeline: {}\nundo_from: {}\nredo_lsn: {}\n\
         checkpoint_end: {}\ncheckpoint_crc: {:#010x}\n",
        hex(&m.log.cluster_id),
        m.sequence,
        m.log.geometry.segment_size(),
        m.log.timeline,
        m.anchor.undo_from,
        m.anchor.redo,
        m.anchor.end,
        m.anchor.crc,
    );
    if m.anchor.redo == m.anchor.end {
        out.push_str("note: no checkpoint since the creation\n");
    }
    let mut starts = |what: &str, at| {
        let (segment, offset) = m.log.geometry.locate(at);
        let segment = columnite_wal::segment::file_name(segment);
        let _ = writeln!(out, "note: {what} starts in wal/{segment}, offset {offset}");
    };
    if m.anchor.undo_from < m.anchor.redo {
        starts("reading", m.anchor.undo_from);
    }
    starts("redo", m.anchor.redo);
    out.push_str("status: ok\n");
    out
}

fn class(e: &CopyError) -> &'static str {
    if e.is_refused() {
        "refused"
    } else {
        "unusable"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use columnite_base::id::Lsn;
    use columnite_wal::scan::Anchor;
    use columnite_wal::segment::{Geometry, LogId};

    fn sample(sequence: u64) -> Manifest {
        let geometry = Geometry::new(128 << 10).unwrap();
        Manifest {
            log: LogId {
                cluster_id: [0xAB; 16],
                timeline: 1,
                geometry,
            },
            sequence,
            anchor: Anchor::new_log(geometry.segment_start(1).unwrap()),
        }
    }

    #[test]
    fn shows_a_copy() {
        assert_eq!(
            dump_manifest(&sample(1).encode()),
            "cluster_id: abababababababababababababababab\n\
             sequence: 1\n\
             segment_size: 131072\n\
             timeline: 1\n\
             undo_from: 126976\n\
             redo_lsn: 126976\n\
             checkpoint_end: 126976\n\
             checkpoint_crc: 0x00000000\n\
             note: no checkpoint since the creation\n\
             note: redo starts in wal/0000000000000001.wal, offset 4096\n\
             status: ok\n"
        );
        let mut m = sample(2);
        m.anchor.end = Lsn::new(127_000);
        assert!(!dump_manifest(&m.encode()).contains("no checkpoint"));
    }

    #[test]
    fn says_whether_a_crash_can_have_left_it() {
        let mut b = sample(1).encode();
        b[50] ^= 1;
        assert!(dump_manifest(&b).starts_with("status: unusable: checksum mismatch"));
        let mut b = sample(1).encode();
        b[40] = 0;
        let crc = columnite_base::crc32c::crc32c(&b[..4092]);
        b[4092..].copy_from_slice(&crc.to_le_bytes());
        assert_eq!(
            dump_manifest(&b),
            "status: refused: impossible sequence number 0\n"
        );
    }
}
