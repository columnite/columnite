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

/// Reads `len` bytes at `offset` like [`read_all`], into a new buffer that
/// starts as zeros. Blocks of the file that are all zeros are not copied.
///
/// For a large file that is mostly zeros, such as a log segment that was
/// filled with zeros when it was created, most of the buffer then stays
/// memory the process has not touched: the allocator takes it from the
/// operating system as zeros, and it becomes resident only where something
/// is written. The bytes in `into` are the same as with [`read_all`]. The
/// saving depends on the allocator; whoever reserves memory for the read
/// must still count all of `len`.
///
/// # Arguments
/// * `io` - buffer for the transfers; only its capacity matters, which must
///   not be 0.
/// * `into` - replaced by a new buffer of `len` bytes. Its old buffer is
///   freed first, so that both are not held at once.
///
/// # Errors
/// As [`read_all`]. On an error `into` holds what was read so far, and
/// zeros after it.
///
/// # Complexity
/// O(`len`): every byte read is compared with zero once.
pub async fn read_sparse<D: Disk>(
    disk: &D,
    file: FileId,
    offset: u64,
    len: usize,
    io: &mut AlignedBuf,
    into: &mut Vec<u8>,
) -> Result<(), SysError> {
    *into = Vec::new();
    *into = vec![0; len];
    let (mut done, mut stalled) = (0, false);
    while done < len {
        let mut buf = std::mem::replace(io, AlignedBuf::zeroed(0));
        // Reads are whole blocks, also where the file ends within one.
        let blocks = (len - done).next_multiple_of(ALIGN);
        buf.set_len(buf.capacity().min(blocks));
        let (result, back) = disk.read_at(file, offset + done as u64, buf).await;
        *io = back;
        let n = result?;
        let n = if done + n >= len {
            len - done
        } else {
            whole_blocks(n, &mut stalled)?
        };
        for (i, block) in io[..n].chunks(ALIGN).enumerate() {
            if block.iter().any(|&b| b != 0) {
                let at = done + i * ALIGN;
                into[at..at + block.len()].copy_from_slice(block);
            }
        }
        done += n;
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

    /// Blocks of zeros, blocks with data, data at the edges of a block and a
    /// range that ends within one: the bytes are those of `read_all`, also
    /// when transfers are cut short.
    #[test]
    fn a_sparse_read_gives_the_same_bytes() {
        let mut data = vec![0; 9 * ALIGN + 300];
        data[ALIGN] = 1; // first byte of a block
        data[3 * ALIGN - 1] = 2; // last byte of a block
        data[5 * ALIGN..6 * ALIGN].fill(3);
        data[9 * ALIGN + 299] = 4; // last byte of the range
        for seed in 0..40 {
            let config = SimConfig {
                disk_faults: DiskFaults {
                    short_io_ppm: 500_000,
                    ..DiskFaults::default()
                },
                ..SimConfig::default()
            };
            let env = SimEnv::new(seed, config);
            let e = env.clone();
            let data = data.clone();
            env.block_on(async move {
                let d = e.disk();
                let f = d.create("f").await.unwrap();
                let mut padded = data.clone();
                padded.resize(10 * ALIGN, 0);
                let buf = AlignedBuf::from_slice(&padded);
                let (r, _) = write_all(d, &|| Ok(f), &|e| e, 0, buf).await;
                assert_eq!(r, Ok(()));
                d.set_len(f, data.len() as u64).await.unwrap();
                let (mut io, mut got) = (AlignedBuf::zeroed(3 * ALIGN), vec![7; 5]);
                let r = read_sparse(d, f, 0, data.len(), &mut io, &mut got).await;
                assert_eq!(r, Ok(()));
                assert_eq!(got, data, "seed {seed}");
                // From an offset, which shifts the blocks against `into`.
                let r = read_sparse(d, f, ALIGN as u64, 2 * ALIGN, &mut io, &mut got).await;
                assert_eq!(r, Ok(()));
                assert_eq!(got, data[ALIGN..3 * ALIGN]);
                let r = read_sparse(d, f, 0, data.len() + 1, &mut io, &mut got).await;
                assert_eq!(r, Err(SysError::Io));
                let r = read_sparse(d, f, 0, 0, &mut io, &mut got).await;
                assert_eq!((r, got.len()), (Ok(()), 0));
            })
            .unwrap();
        }
    }
}
