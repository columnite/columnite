// SPDX-License-Identifier: AGPL-3.0-only

//! Segment files: create, read, list and remove (P1-A17, Segments).
//!
//! Every function here leaves either a complete segment under its final name
//! or none: a file gets the name `.wal` only after all of it is durable.

use columnite_sys::buf::AlignedBuf;
use columnite_sys::{Disk, FileId, SysError};

use crate::buffer::{BLOCK, PIECE};
use crate::error::WalError;
use crate::scan::LogError;
use crate::segment::{
    Geometry, LogId, SEGMENT_HEADER, SegmentError, SegmentHeader, file_name, parse_file_name,
};

/// Directory of the segments.
pub(crate) const DIR: &str = "wal";

/// Path of a segment.
pub(crate) fn path(number: u64) -> String {
    format!("{DIR}/{}", file_name(number))
}

/// Path of a segment that is being created.
fn tmp_path(number: u64) -> String {
    format!("{DIR}/{number:016x}.tmp")
}

/// Names the operation and the file of an I/O error, which stops the log.
pub(crate) fn failed(operation: &'static str, file: &str) -> impl Fn(SysError) -> WalError {
    move |cause| WalError::Stopped {
        operation,
        file: file.to_owned(),
        cause,
    }
}

/// How far a transfer of `n` bytes brings us: direct I/O continues at a
/// block boundary.
///
/// # Errors
/// [`SysError::Io`] for 0 bytes, or if it ends within the first block for the
/// second time in a row: the device makes no progress.
fn whole_blocks(n: usize, stalled: &mut bool) -> Result<usize, SysError> {
    let done = n - n % BLOCK;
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
pub(crate) async fn write_all<D: Disk>(
    disk: &D,
    file: &dyn Fn() -> Result<FileId, WalError>,
    failed: &dyn Fn(SysError) -> WalError,
    mut offset: u64,
    mut buf: AlignedBuf,
) -> (Result<(), WalError>, AlignedBuf) {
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

/// Creates a segment and makes it durable.
///
/// # Returns
/// The open file.
///
/// # Errors
/// [`WalError::DiskFull`] if there is no room, or no such segment number;
/// nothing is left behind. After any other error the log must stop, and a
/// `.tmp` file may remain.
pub(crate) async fn create_segment<D: Disk>(
    disk: &D,
    log: &LogId,
    number: u64,
) -> Result<FileId, WalError> {
    let Some(header) = SegmentHeader::new(*log, number) else {
        return Err(WalError::DiskFull);
    };
    let tmp = tmp_path(number);
    let file = match disk.create(&tmp).await {
        Ok(file) => file,
        Err(SysError::NoSpace) => return Err(WalError::DiskFull),
        Err(e) => return Err(failed("create", &tmp)(e)),
    };
    let filled = fill(disk, file, &header, &tmp).await;
    let created = match filled {
        Ok(()) => publish(disk, &tmp, &path(number)).await,
        Err(e) => Err(e),
    };
    let Err(error) = created else {
        return Ok(file);
    };
    let closed = disk.close(file).await;
    if error == WalError::DiskFull {
        closed.map_err(failed("close", &tmp))?;
        disk.remove(&tmp).await.map_err(failed("remove", &tmp))?;
    }
    Err(error)
}

/// Memory that [`create_segment`] needs. The caller reserves it.
pub(crate) fn creation_memory(geometry: Geometry) -> usize {
    PIECE.min(geometry.segment_size())
}

/// Writes a new segment's header and zeros, so that later writes change
/// neither its size nor its extents, and fsyncs it.
async fn fill<D: Disk>(
    disk: &D,
    file: FileId,
    header: &SegmentHeader,
    tmp: &str,
) -> Result<(), WalError> {
    let failed = |operation| {
        move |cause| match cause {
            SysError::NoSpace => WalError::DiskFull,
            cause => failed(operation, tmp)(cause),
        }
    };
    let size = header.log.geometry.segment_size();
    disk.allocate(file, 0, size as u64)
        .await
        .map_err(failed("allocate"))?;
    let mut buf = AlignedBuf::zeroed(creation_memory(header.log.geometry));
    buf[..SEGMENT_HEADER].copy_from_slice(&header.encode());
    let mut offset = 0;
    while offset < size {
        let len = buf.capacity().min(size - offset);
        buf.set_len(len);
        let (result, back) =
            write_all(disk, &|| Ok(file), &failed("write"), offset as u64, buf).await;
        result?;
        buf = back;
        if offset == 0 {
            // A short write moves the header; everything else is zero.
            buf.set_len(buf.capacity());
            buf.fill(0);
        }
        offset += len;
    }
    disk.fsync(file).await.map_err(failed("fsync"))
}

/// Gives a complete file its final name.
async fn publish<D: Disk>(disk: &D, tmp: &str, path: &str) -> Result<(), WalError> {
    disk.rename(tmp, path)
        .await
        .map_err(failed("rename", tmp))?;
    disk.sync_dir(DIR).await.map_err(failed("sync", DIR))
}

/// Removes the files of interrupted creations, and makes the names in the
/// directory durable. A process that died between a rename and its sync
/// leaves a name that could still disappear, so the sync is always needed.
///
/// # Returns
/// The numbers of the segments, ascending. Other files are ignored.
pub(crate) async fn clean<D: Disk>(disk: &D) -> Result<Vec<u64>, WalError> {
    let names = disk.list(DIR).await.map_err(failed("list", DIR))?;
    let mut numbers = Vec::new();
    for name in names {
        if let Some(number) = parse_file_name(&name) {
            numbers.push(number);
        } else if let Some(number) = name
            .strip_suffix(".tmp")
            .and_then(|stem| parse_file_name(&format!("{stem}.wal")))
        {
            let tmp = tmp_path(number);
            disk.remove(&tmp).await.map_err(failed("remove", &tmp))?;
        }
    }
    disk.sync_dir(DIR).await.map_err(failed("sync", DIR))?;
    numbers.sort_unstable();
    Ok(numbers)
}

/// Opens an existing segment.
pub(crate) async fn open_segment<D: Disk>(disk: &D, number: u64) -> Result<FileId, WalError> {
    let path = path(number);
    disk.open(&path).await.map_err(failed("open", &path))
}

/// Reads a whole segment into `into`, replacing its contents.
///
/// # Arguments
/// * `io` - buffer for the transfers; only its capacity matters.
///
/// # Errors
/// [`WalError::Corrupt`] if the file has another length; its header is
/// checked first, because a newer format may have other lengths. The header
/// of a file of the right length is left to the scanner.
pub(crate) async fn read_segment<D: Disk>(
    disk: &D,
    file: FileId,
    log: &LogId,
    number: u64,
    io: &mut AlignedBuf,
    into: &mut Vec<u8>,
) -> Result<(), WalError> {
    let path = path(number);
    let size = log.geometry.segment_size();
    let len = disk.len(file).await.map_err(failed("stat", &path))?;
    let len = usize::try_from(len).unwrap_or(usize::MAX);
    let wanted = if len == size {
        size
    } else {
        len.min(SEGMENT_HEADER)
    };
    into.clear();
    let mut stalled = false;
    while into.len() < wanted {
        let mut buf = std::mem::replace(io, AlignedBuf::zeroed(0));
        // Reads are whole blocks, also where the file ends within one.
        let blocks = (wanted - into.len()).next_multiple_of(BLOCK);
        buf.set_len(buf.capacity().min(blocks));
        let (result, back) = disk.read_at(file, into.len() as u64, buf).await;
        *io = back;
        let n = result.map_err(failed("read", &path))?;
        let n = if into.len() + n >= wanted {
            wanted - into.len()
        } else {
            whole_blocks(n, &mut stalled).map_err(failed("read", &path))?
        };
        into.extend_from_slice(&io[..n]);
    }
    if len == size {
        return Ok(());
    }
    let error = match SegmentHeader::verify(into, log, number) {
        Ok(()) | Err(SegmentError::WrongLength(_)) => SegmentError::WrongLength(len),
        Err(error) => error,
    };
    Err(WalError::Corrupt(LogError::Segment { number, error }))
}

/// Removes segments, lowest first, so that an interruption leaves no gap,
/// and makes that durable. They must be closed: an open file keeps its space.
pub(crate) async fn remove_segments<D: Disk>(disk: &D, numbers: &[u64]) -> Result<(), WalError> {
    debug_assert!(numbers.is_sorted());
    for &number in numbers {
        let path = path(number);
        disk.remove(&path).await.map_err(failed("remove", &path))?;
    }
    if numbers.is_empty() {
        return Ok(());
    }
    disk.sync_dir(DIR).await.map_err(failed("sync", DIR))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testlog::{LOG, SMALL};
    use columnite_sys::Env;
    use columnite_sys::sim::{DiskFaults, SimConfig, SimEnv};
    use std::future::Future;

    fn env(seed: u64, faults: DiskFaults) -> SimEnv {
        let env = SimEnv::new(
            seed,
            SimConfig {
                disk_faults: faults,
                ..SimConfig::default()
            },
        );
        run(&env, |e| async move {
            e.disk().create_dir(DIR).await.unwrap();
            e.disk().sync_dir("").await.unwrap();
        });
        env
    }

    fn run<F: Future<Output = T> + 'static, T: 'static>(
        env: &SimEnv,
        f: impl FnOnce(SimEnv) -> F,
    ) -> T {
        env.block_on(f(env.clone())).unwrap()
    }

    async fn read(e: &SimEnv, number: u64) -> Result<Vec<u8>, WalError> {
        let file = open_segment(e.disk(), number).await?;
        let (mut io, mut bytes) = (AlignedBuf::zeroed(3 * BLOCK), vec![1; 9]);
        let result = read_segment(e.disk(), file, &LOG, number, &mut io, &mut bytes).await;
        e.disk().close(file).await.unwrap();
        result.map(|()| bytes)
    }

    fn fresh(number: u64) -> Vec<u8> {
        let mut f = SegmentHeader::new(LOG, number).unwrap().encode();
        f.resize(SMALL.segment_size(), 0);
        f
    }

    #[test]
    fn a_created_segment_survives_a_crash() {
        for seed in 0..50 {
            let env = env(
                seed,
                DiskFaults {
                    short_io_ppm: 400_000,
                    strict_dir_sync: true,
                    ..DiskFaults::default()
                },
            );
            run(&env, |e| async move {
                create_segment(e.disk(), &LOG, 7).await.unwrap();
            });
            env.crash();
            run(&env, |e| async move {
                assert_eq!(clean(e.disk()).await, Ok(vec![7]));
                assert_eq!(read(&e, 7).await.unwrap(), fresh(7));
                let missing = failed("open", &path(8))(SysError::NotFound);
                assert_eq!(open_segment(e.disk(), 8).await, Err(missing));
            });
        }
    }

    /// The process dies between the rename and the sync of the directory. A
    /// segment that `clean` reports must not be lost by a later crash.
    #[test]
    fn cleaning_makes_the_names_durable() {
        for seed in 0..50 {
            let env = env(seed, DiskFaults::default());
            run(&env, |e| async move {
                let file = e.disk().create(&tmp_path(7)).await.unwrap();
                e.disk().fsync(file).await.unwrap();
                e.disk().rename(&tmp_path(7), &path(7)).await.unwrap();
            });
            env.kill();
            run(&env, |e| async move {
                assert_eq!(clean(e.disk()).await, Ok(vec![7]));
            });
            env.crash();
            run(&env, |e| async move {
                assert_eq!(clean(e.disk()).await, Ok(vec![7]));
            });
        }
    }

    /// Larger than one piece, so that the pieces after the first are used.
    #[test]
    fn a_large_segment() {
        let log = LogId {
            geometry: Geometry::new((2 << 20) + 8192).unwrap(),
            ..LOG
        };
        let faults = DiskFaults {
            short_io_ppm: 300_000,
            ..DiskFaults::default()
        };
        run(&env(1, faults), |e| async move {
            let file = create_segment(e.disk(), &log, 3).await.unwrap();
            let (mut io, mut bytes) = (AlignedBuf::zeroed(PIECE), Vec::new());
            read_segment(e.disk(), file, &log, 3, &mut io, &mut bytes)
                .await
                .unwrap();
            assert_eq!(SegmentHeader::verify(&bytes, &log, 3), Ok(()));
            assert!(bytes[SEGMENT_HEADER..].iter().all(|&b| b == 0));
        });
    }

    /// Wherever a creation is cut short, there is a whole segment or none.
    #[test]
    fn an_interrupted_creation_leaves_no_damaged_segment() {
        let mut outcomes = [0; 2];
        for seed in 0..200 {
            let env = env(seed, DiskFaults::default());
            env.sim_disk().set_faults(DiskFaults {
                crash_after_io: Some(env.sim_disk().io_count() + 1 + seed % 7),
                torn_ppm: 500_000,
                ..DiskFaults::default()
            });
            let created = run(&env, |e| async move {
                create_segment(e.disk(), &LOG, 1).await.is_ok()
            });
            if seed % 2 == 0 {
                env.crash();
            } else {
                env.kill();
            }
            env.sim_disk().set_faults(DiskFaults::default());
            let found = run(&env, |e| async move {
                let found = clean(e.disk()).await.unwrap();
                assert_eq!(clean(e.disk()).await.as_ref(), Ok(&found));
                let names = e.disk().list(DIR).await.unwrap();
                assert_eq!(names.len(), found.len(), "a .tmp file is left");
                if !found.is_empty() {
                    assert_eq!(read(&e, 1).await.unwrap(), fresh(1));
                }
                found.len()
            });
            assert!(!created || found == 1);
            outcomes[found] += 1;
        }
        assert!(outcomes.iter().all(|&n| n > 0), "{outcomes:?}");
    }

    #[test]
    fn a_full_disk_leaves_nothing_behind() {
        let size = SMALL.segment_size() as u64;
        let faults = DiskFaults {
            capacity: Some(size + 4096),
            ..DiskFaults::default()
        };
        run(&env(1, faults), |e| async move {
            let d = e.disk();
            let first = create_segment(d, &LOG, 1).await.unwrap();
            assert_eq!(create_segment(d, &LOG, 2).await, Err(WalError::DiskFull));
            assert_eq!(d.list(DIR).await.unwrap(), [file_name(1)]);
            d.close(first).await.unwrap();
            remove_segments(d, &[1]).await.unwrap();
            assert!(create_segment(d, &LOG, 2).await.is_ok());
            // There is no such segment.
            let last = create_segment(d, &LOG, u64::MAX).await;
            assert_eq!(last, Err(WalError::DiskFull));
        });
    }

    #[test]
    fn errors_name_the_operation_and_the_file() {
        let faults = DiskFaults {
            fsync_error_ppm: 1_000_000,
            ..DiskFaults::default()
        };
        let sync_fails = SimEnv::new(
            1,
            SimConfig {
                disk_faults: faults,
                ..SimConfig::default()
            },
        );
        run(&sync_fails, |e| async move {
            let missing = clean(e.disk()).await.unwrap_err();
            assert_eq!(missing, failed("list", "wal")(SysError::NotFound));
            let missing = remove_segments(e.disk(), &[9]).await.unwrap_err();
            assert_eq!(missing, failed("remove", &path(9))(SysError::NotFound));
            e.disk().create_dir(DIR).await.unwrap();
            let error = create_segment(e.disk(), &LOG, 1).await.unwrap_err();
            assert_eq!(error, failed("fsync", &tmp_path(1))(SysError::Io));
            let error = create_segment(e.disk(), &LOG, 1).await.unwrap_err();
            let exists = SysError::AlreadyExists;
            assert_eq!(error, failed("create", &tmp_path(1))(exists));
            assert_eq!(remove_segments(e.disk(), &[]).await, Ok(()));
        });
    }

    #[test]
    fn other_lengths_are_corruption_unless_the_format_is_newer() {
        run(&env(1, DiskFaults::default()), |e| async move {
            let d = e.disk();
            let corrupt = |error| Err(WalError::Corrupt(LogError::Segment { number: 1, error }));
            let file = d.create(&path(1)).await.unwrap();
            assert_eq!(read(&e, 1).await, corrupt(SegmentError::WrongLength(0)));
            d.set_len(file, 100).await.unwrap();
            assert_eq!(read(&e, 1).await, corrupt(SegmentError::WrongLength(100)));
            d.set_len(file, 8192).await.unwrap();
            assert_eq!(read(&e, 1).await, corrupt(SegmentError::BadMagic));
            let mut header = fresh(1)[..BLOCK].to_vec();
            let (r, _) = write_all(
                d,
                &|| Ok(file),
                &failed("write", "f"),
                0,
                AlignedBuf::from_slice(&header),
            )
            .await;
            r.unwrap();
            assert_eq!(read(&e, 1).await, corrupt(SegmentError::WrongLength(8192)));
            header[8] = 2;
            let crc = columnite_base::crc32c::crc32c(&header[..56]);
            header[56..60].copy_from_slice(&crc.to_le_bytes());
            let (r, _) = write_all(
                d,
                &|| Ok(file),
                &failed("write", "f"),
                0,
                AlignedBuf::from_slice(&header),
            )
            .await;
            r.unwrap();
            assert_eq!(read(&e, 1).await, corrupt(SegmentError::UnknownFormat(2)));
        });
    }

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
    fn other_files_are_ignored() {
        run(&env(1, DiskFaults::default()), |e| async move {
            for name in [
                "1.wal",
                "note",
                "0000000000000002.wal",
                "0000000000000003.tmp",
                "x.tmp",
            ] {
                e.disk().create(&format!("{DIR}/{name}")).await.unwrap();
            }
            assert_eq!(clean(e.disk()).await, Ok(vec![2]));
            let left = e.disk().list(DIR).await.unwrap();
            assert_eq!(left, ["0000000000000002.wal", "1.wal", "note", "x.tmp"]);
        });
    }
}
