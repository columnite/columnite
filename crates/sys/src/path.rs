// SPDX-License-Identifier: AGPL-3.0-only

//! Argument rules shared by every [`crate::Disk`] backend, so the simulator
//! and the kernel reject exactly the same inputs.

use crate::buf::ALIGN;
use crate::error::{Result, SysError};

/// The parent directory of a checked path (`""` is the data directory).
pub(crate) fn parent(path: &str) -> &str {
    path.rfind('/').map_or("", |i| &path[..i])
}

/// Accepts relative paths without empty, `.` or `..` components, so a path
/// can never leave the data directory.
///
/// # Errors
/// [`SysError::InvalidInput`] otherwise.
pub(crate) fn check_path(path: &str) -> Result<()> {
    let ok = !path.is_empty()
        && !path.starts_with('/')
        && !path.ends_with('/')
        && path
            .split('/')
            .all(|c| !c.is_empty() && c != "." && c != "..");
    if ok {
        Ok(())
    } else {
        Err(SysError::InvalidInput(
            "path must be relative, without empty, `.` or `..` parts",
        ))
    }
}

/// Like [`check_path`], but `""` names the data directory itself.
///
/// # Errors
/// [`SysError::InvalidInput`] for a malformed non-empty path.
pub(crate) fn check_dir(dir: &str) -> Result<()> {
    if dir.is_empty() {
        Ok(())
    } else {
        check_path(dir)
    }
}

/// Direct I/O needs 4 KiB aligned offsets and lengths (buffers are aligned
/// by [`crate::buf::AlignedBuf`]), and the range must fit `off_t`.
///
/// # Errors
/// [`SysError::InvalidInput`] otherwise.
pub(crate) fn check_aligned(offset: u64, len: usize) -> Result<()> {
    if !offset.is_multiple_of(ALIGN as u64) || !len.is_multiple_of(ALIGN) {
        return Err(SysError::InvalidInput(
            "direct I/O offset and length must be 4 KiB aligned",
        ));
    }
    check_range(offset, len as u64).map(drop)
}

/// Largest file size: what `off_t` can address.
pub(crate) const MAX_FILE_LEN: u64 = i64::MAX as u64;

/// A file length must fit `off_t`.
///
/// # Errors
/// [`SysError::InvalidInput`] otherwise.
pub(crate) fn check_len(len: u64) -> Result<()> {
    if len > MAX_FILE_LEN {
        Err(SysError::InvalidInput(
            "length exceeds the maximum file size",
        ))
    } else {
        Ok(())
    }
}

/// `offset..offset + len` must fit `off_t`.
///
/// # Returns
/// The end of the range.
///
/// # Errors
/// [`SysError::InvalidInput`] otherwise.
pub(crate) fn check_range(offset: u64, len: u64) -> Result<u64> {
    let end = offset.checked_add(len).ok_or(SysError::InvalidInput(
        "range exceeds the maximum file size",
    ))?;
    check_len(end).map(|()| end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules() {
        assert_eq!(parent("a/b/c"), "a/b");
        assert_eq!(parent("a"), "");
        for ok in ["a", "a/b", "a.b/c..d"] {
            assert!(check_path(ok).is_ok(), "{ok}");
        }
        for bad in ["", "/a", "a/", "a//b", ".", "a/../b", "./a"] {
            assert!(check_path(bad).is_err(), "{bad}");
        }
        assert!(check_dir("").is_ok());
        assert!(check_dir("/").is_err());
        assert!(check_aligned(4096, 8192).is_ok());
        assert!(check_aligned(1, 4096).is_err());
        assert!(check_aligned(0, 100).is_err());
        // Aligned, but past what `off_t` can address (or past u64).
        assert!(check_aligned(0x7FFF_FFFF_FFFF_F000, 4096).is_err());
        assert!(check_aligned(0xFFFF_FFFF_FFFF_F000, 4096).is_err());
        assert!(check_aligned(0x7FFF_FFFF_FFFF_E000, 4096).is_ok());
        assert!(check_len(MAX_FILE_LEN).is_ok());
        assert!(check_len(MAX_FILE_LEN + 1).is_err());
        assert_eq!(check_range(4, 6), Ok(10));
        assert!(check_range(u64::MAX, 2).is_err());
        assert!(check_range(MAX_FILE_LEN, 1).is_err());
    }
}
