// SPDX-License-Identifier: AGPL-3.0-only

//! Transfers of whole ranges on top of [`Disk`], whose reads and writes may be
//! short.

use crate::buf::{ALIGN, AlignedBuf};
use crate::{Disk, FileId, SysError};

/// How far a transfer of `n` bytes brings us: direct I/O continues at a
/// block boundary.
///
/// # Errors
/// [`SysError::Io`] for 0 bytes, or if it ends within the first block for the
/// second time in a row: the device makes no progress.
fn whole_blocks(n: usize, stalled: &mut bool) -> Result<usize, SysError> {
    let done = n - n % ALIGN;
    if n == 0 || (done == 0 && *stalled) {
        return Err(SysError::Io);
    }
    *stalled = done == 0;
    Ok(done)
}

/// Writes all of `buf`, whole blocks, at `offset`.
///
/// # Arguments
/// * `file` - asked before every operation, also before the rest of a short
///   write, so that its error keeps the next one from starting.
/// * `failed` - makes the error of a failed operation.
///
/// # Returns
/// The buffer, with unspecified contents and length, to be used again.
///
/// # Errors
/// That of `file`, or of the first operation that fails or makes no progress.
/// A part of the range may have been written.
pub async fn write_all<D: Disk, E>(
    disk: &D,
    file: &dyn Fn() -> Result<FileId, E>,
    failed: &dyn Fn(SysError) -> E,
    mut offset: u64,
    mut buf: AlignedBuf,
) -> (Result<(), E>, AlignedBuf) {
    let mut stalled = false;
    while !buf.is_empty() {
        let file = match file() {
            Ok(file) => file,
            Err(e) => return (Err(e), buf),
        };
        let (result, back) = disk.write_at(file, offset, buf).await;
        buf = back;
        let done = match result.and_then(|n| whole_blocks(n, &mut stalled)) {
            Ok(done) => done,
            Err(e) => return (Err(failed(e)), buf),
        };
        let left = buf.len() - done;
        buf.copy_within(done.., 0);
        buf.set_len(left);
        offset += done as u64;
    }
    (Ok(()), buf)
}

/// Reads `len` bytes at `offset` into `into`, replacing its contents. `len`
/// need not be a multiple of the block size.
///
/// # Arguments
/// * `io` - buffer for the transfers; only its capacity matters, which must
///   not be 0.
///
/// # Errors
/// That of the first operation that fails or makes no progress, also
/// [`SysError::Io`] if the file ends before `len` bytes.
pub async fn read_all<D: Disk>(
    disk: &D,
    file: FileId,
    offset: u64,
    len: usize,
    io: &mut AlignedBuf,
    into: &mut Vec<u8>,
) -> Result<(), SysError> {
    into.clear();
    let mut stalled = false;
    while into.len() < len {
        let mut buf = std::mem::replace(io, AlignedBuf::zeroed(0));
        // Reads are whole blocks, also where the file ends within one.
        let blocks = (len - into.len()).next_multiple_of(ALIGN);
        buf.set_len(buf.capacity().min(blocks));
        let at = offset + into.len() as u64;
        let (result, back) = disk.read_at(file, at, buf).await;
        *io = back;
        let n = result?;
        let n = if into.len() + n >= len {
            len - into.len()
        } else {
            whole_blocks(n, &mut stalled)?
        };
        into.extend_from_slice(&io[..n]);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Env as _;
    use crate::sim::{DiskFaults, SimConfig, SimEnv};

    #[test]
    fn a_transfer_without_progress_is_an_error() {
        let mut stalled = false;
        assert_eq!(whole_blocks(0, &mut stalled), Err(SysError::Io));
        assert_eq!(whole_blocks(512, &mut stalled), Ok(0));
        assert_eq!(whole_blocks(5000, &mut stalled), Ok(4096));
        assert_eq!(whole_blocks(4095, &mut stalled), Ok(0));
        assert_eq!(whole_blocks(4095, &mut stalled), Err(SysError::Io));
    }

    #[test]
    fn short_transfers_are_continued() {
        let mut short = 0;
        for seed in 0..40 {
            let faults = DiskFaults {
                short_io_ppm: 500_000,
                ..DiskFaults::default()
            };
            let config = SimConfig {
                disk_faults: faults,
                ..SimConfig::default()
            };
            let env = SimEnv::new(seed, config);
            let e = env.clone();
            env.block_on(async move {
                let d = e.disk();
                let f = d.create("f").await.unwrap();
                let data: Vec<u8> = (0..=255).cycle().step_by(7).take(6 * ALIGN).collect();
                let buf = AlignedBuf::from_slice(&data);
                let at = ALIGN as u64;
                let (r, _) = write_all(d, &|| Ok(f), &|e| e, at, buf).await;
                assert_eq!(r, Ok(()));
                d.set_len(f, 6 * at + 100).await.unwrap();
                // Smaller than the range, and the range ends within a block.
                let (mut io, mut got) = (AlignedBuf::zeroed(4 * ALIGN), vec![9; 3]);
                let len = 5 * ALIGN + 100;
                let before = e.sim_disk().io_count();
                assert_eq!(read_all(d, f, at, len, &mut io, &mut got).await, Ok(()));
                assert_eq!(got, data[..len]);
                let reads = e.sim_disk().io_count() - before;
                // One byte more than the file has.
                let r = read_all(d, f, at, len + 1, &mut io, &mut got).await;
                assert_eq!(r, Err(SysError::Io));
                // The error of `file` keeps the write from starting.
                let before = e.sim_disk().io_count();
                let buf = AlignedBuf::zeroed(ALIGN);
                let none = || Err(SysError::BadHandle);
                let (r, _) = write_all(d, &none, &|e| e, 0, buf).await;
                assert_eq!(r, Err(SysError::BadHandle));
                assert_eq!(e.sim_disk().io_count(), before);
                reads
            })
            .map(|reads| short += u32::from(reads > 2))
            .unwrap();
        }
        assert!(short > 5, "{short}");
    }
}
