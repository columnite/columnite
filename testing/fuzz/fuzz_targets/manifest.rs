// SPDX-License-Identifier: AGPL-3.0-only

//! Fuzzes the decoder of the manifest. Depending on the first byte, the rest
//! of the input is the file itself, or is laid over a valid copy (XOR) whose
//! checksums are made right again, so that the rules behind them are reached;
//! or only that of the header is, and the length changes too.
//! Any bytes must give a copy or an error, never a panic. A copy that is
//! accepted encodes to the same bytes, and the log accepts its anchor.

#![forbid(unsafe_code)]
#![no_main]

use columnite_base::crc32c::crc32c;
use columnite_base::error::SqlError as _;
use columnite_base::id::Lsn;
use columnite_storage::manifest::{MANIFEST_SIZE, Manifest};
use columnite_wal::scan::{Anchor, LogScanner};
use columnite_wal::segment::{Geometry, LogId};
use libfuzzer_sys::fuzz_target;

fn valid() -> Vec<u8> {
    let geometry = Geometry::new(128 << 10).expect("a valid size");
    let start = geometry.segment_start(1).expect("a valid number").get();
    Manifest {
        log: LogId {
            cluster_id: [7; 16],
            timeline: 1,
            geometry,
        },
        sequence: 2,
        anchor: Anchor {
            undo_from: Lsn::new(start + 64),
            redo: Lsn::new(start + 64),
            end: Lsn::new(start + 4096),
            crc: 5,
        },
    }
    .encode()
}

fuzz_target!(|data: &[u8]| {
    let Some((&mode, data)) = data.split_first() else {
        return;
    };
    let mut file = data.to_vec();
    if mode & 1 == 0 {
        file = valid();
        for (b, d) in file.iter_mut().zip(data) {
            *b ^= d;
        }
        let ends = [32, MANIFEST_SIZE - 4];
        let resealed = if mode & 2 == 0 {
            &ends[..]
        } else {
            file.resize(36 + usize::from(mode >> 2) * 128, mode);
            &ends[..1]
        };
        for &at in resealed {
            let crc = crc32c(&file[..at]);
            file[at..at + 4].copy_from_slice(&crc.to_le_bytes());
        }
    }
    match Manifest::decode(&file) {
        Ok(m) => {
            assert_eq!(m.encode(), file);
            assert!(LogScanner::new(m.log, m.anchor).is_ok());
        }
        Err(e) => {
            assert!(!e.to_string().is_empty() && e.hint().is_some());
            let code = e.sqlstate().as_str().to_owned();
            assert_eq!(code == "0A000", e.is_unsupported());
            assert!(e.is_refused() || code == "XX001");
        }
    }
});
