// SPDX-License-Identifier: AGPL-3.0-only

//! Write-ahead log: record format, group commit, segments and checkpoint records.
//!
//! Layer L1. Phase 1 builds it in two parts (`docs/design/05-phase-1-decisions.md`, P1-D4):
//! the format and its reader, which are pure functions over bytes and shared
//! with `columnitectl`, and then the writer.
//!
//! | Module | Contents |
//! | --- | --- |
//! | [`segment`] | Positions in the log and the segment header |
//! | [`record`] | Records: encoding, stamping, decoding |
//! | [`error`] | Why the log refuses an operation |
//! | `buffer` | Groups, the log buffer, cutting and stamping batches |
//! | `credit` | Space in the buffer and in the segments, the queue for it |
//! | `files` | Segment files: create, read, list, remove |
//! | [`scan`] | Reading a log: atomic groups, the end of the log, corruption |
//!
//! The format is specified in `docs/format/wal.md`.

#![forbid(unsafe_code)]

#[cfg_attr(not(test), expect(dead_code, reason = "used by the writer, step 3b-3"))]
mod buffer;
#[cfg_attr(not(test), expect(dead_code, reason = "used by the writer, step 3b-3"))]
mod credit;
pub mod error;
#[cfg_attr(not(test), expect(dead_code, reason = "used by the writer, step 3b-3"))]
mod files;
pub mod record;
pub mod scan;
pub mod segment;

#[cfg(test)]
mod crashsim;
#[cfg(test)]
mod testlog;

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from(u32_at(b, at)) | u64::from(u32_at(b, at + 4)) << 32
}
