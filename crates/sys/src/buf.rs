// SPDX-License-Identifier: AGPL-3.0-only

//! Page-aligned I/O buffers.
//!
//! Direct I/O (`O_DIRECT`) requires the buffer address, file offset and
//! length to be multiples of the logical block size. [`AlignedBuf`] provides
//! zero-initialised memory aligned to [`ALIGN`] bytes with a capacity rounded
//! up to a multiple of [`ALIGN`].
//!
//! Buffers are passed *by value* into I/O calls and handed back with the
//! result, because an `io_uring` operation may still use the memory after the
//! future that issued it has been dropped (decision D3).

use std::alloc::{self, Layout};
use std::fmt;
use std::num::NonZeroUsize;
use std::ops::{Deref, DerefMut};
use std::ptr::NonNull;

/// Alignment and size granularity of direct I/O: 4 KiB.
pub const ALIGN: usize = 4096;

/// [`ALIGN`] as a non-zero value: the address of the empty buffer.
const ALIGN_NZ: NonZeroUsize = match NonZeroUsize::new(ALIGN) {
    Some(n) => n,
    None => panic!("ALIGN is not zero"),
};

/// Heap buffer aligned to [`ALIGN`] bytes.
///
/// It has a fixed capacity (a multiple of [`ALIGN`]) and a length `len <= capacity`
/// that marks the bytes an operation reads or writes.
pub struct AlignedBuf {
    ptr: NonNull<u8>,
    cap: usize,
    len: usize,
}

// SAFETY: `AlignedBuf` uniquely owns its allocation, like `Vec<u8>`, so moving
// it to another thread or sharing `&AlignedBuf` is sound.
unsafe impl Send for AlignedBuf {}
// SAFETY: see above; `&AlignedBuf` only permits reads.
unsafe impl Sync for AlignedBuf {}

impl AlignedBuf {
    /// Allocates a zeroed buffer of at least `size` bytes; `len()` is set to
    /// the rounded-up capacity.
    ///
    /// # Panics
    /// Panics if the size rounded up to [`ALIGN`] overflows `usize` or
    /// `isize`; aborts via
    /// [`alloc::handle_alloc_error`] if the allocator fails.
    ///
    /// # Complexity
    /// O(capacity) for zeroing.
    ///
    /// # Examples
    /// ```
    /// use columnite_sys::buf::{AlignedBuf, ALIGN};
    /// let b = AlignedBuf::zeroed(100);
    /// assert_eq!(b.capacity(), ALIGN);
    /// assert_eq!(b.as_ptr() as usize % ALIGN, 0);
    /// assert!(b.iter().all(|&x| x == 0));
    /// ```
    pub fn zeroed(size: usize) -> Self {
        // Checked here rather than left to `overflow-checks`: a workspace
        // that depends on this crate chooses its own profiles.
        let Some(cap) = size.checked_next_multiple_of(ALIGN) else {
            panic!("aligned buffer of {size} bytes is too large")
        };
        if cap == 0 {
            // A dangling but aligned pointer: never dereferenced for zero bytes.
            let ptr = NonNull::without_provenance(ALIGN_NZ);
            return Self {
                ptr,
                cap: 0,
                len: 0,
            };
        }
        let layout = Self::layout(cap);
        // SAFETY: `layout` has non-zero size (cap > 0).
        let raw = unsafe { alloc::alloc_zeroed(layout) };
        let Some(ptr) = NonNull::new(raw) else {
            alloc::handle_alloc_error(layout)
        };
        Self { ptr, cap, len: cap }
    }

    /// Copies `data` into a new buffer with `len() == data.len()`.
    pub fn from_slice(data: &[u8]) -> Self {
        let mut b = Self::zeroed(data.len());
        b.set_len(data.len());
        b.copy_from_slice(data);
        b
    }

    fn layout(cap: usize) -> Layout {
        let Ok(l) = Layout::from_size_align(cap, ALIGN) else {
            panic!("aligned buffer of {cap} bytes is too large")
        };
        l
    }

    /// Total bytes available.
    pub fn capacity(&self) -> usize {
        self.cap
    }

    /// Sets the number of meaningful bytes.
    ///
    /// # Panics
    /// Panics if `len > capacity()`.
    pub fn set_len(&mut self, len: usize) {
        assert!(
            len <= self.cap,
            "length {len} exceeds capacity {}",
            self.cap
        );
        self.len = len;
    }
}

impl Deref for AlignedBuf {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        // SAFETY: `ptr` is valid for `cap >= len` initialised bytes (zeroed at
        // allocation) or dangling-but-aligned with `len == 0`.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}

impl DerefMut for AlignedBuf {
    fn deref_mut(&mut self) -> &mut [u8] {
        // SAFETY: as in `deref`, and `&mut self` guarantees unique access.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        if self.cap > 0 {
            // SAFETY: allocated in `zeroed` with exactly this layout.
            unsafe { alloc::dealloc(self.ptr.as_ptr(), Self::layout(self.cap)) };
        }
    }
}

impl Clone for AlignedBuf {
    fn clone(&self) -> Self {
        let mut b = Self::zeroed(self.cap);
        b.set_len(self.len);
        b.copy_from_slice(self);
        b
    }
}

impl fmt::Debug for AlignedBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AlignedBuf")
            .field("len", &self.len)
            .field("capacity", &self.cap)
            .finish_non_exhaustive()
    }
}

impl PartialEq for AlignedBuf {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

impl Eq for AlignedBuf {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alignment_capacity_and_len() {
        for size in [1, ALIGN - 1, ALIGN, ALIGN + 1, 5 * ALIGN] {
            let mut b = AlignedBuf::zeroed(size);
            assert_eq!(b.as_ptr() as usize % ALIGN, 0);
            assert_eq!(b.capacity() % ALIGN, 0);
            assert!(b.capacity() >= size);
            assert_eq!(b.len(), b.capacity());
            b[0] = 7;
            b.set_len(1);
            assert_eq!(&*b, &[7]);
        }
    }

    #[test]
    fn empty_buffer() {
        let b = AlignedBuf::zeroed(0);
        assert_eq!((b.len(), b.capacity()), (0, 0));
        assert_eq!(b.clone(), b);
        assert!(b.is_empty());
    }

    #[test]
    fn clone_eq_debug() {
        let a = AlignedBuf::from_slice(b"hello");
        assert_eq!(a.len(), 5);
        let c = a.clone();
        assert_eq!(a, c);
        assert_eq!(&*c, b"hello");
        assert_eq!(
            format!("{a:?}"),
            "AlignedBuf { len: 5, capacity: 4096, .. }"
        );
        let b = std::thread::spawn(move || c.len()).join().unwrap();
        assert_eq!(b, 5);
    }

    /// Mimics the kernel: a raw pointer taken before the buffer moves into
    /// an owner (as `Owned::Buf` in a slot) is written after several moves,
    /// including a reallocation of the containing vector, then read back
    /// through the buffer and freed. Run under Miri (Stacked Borrows).
    #[test]
    fn raw_pointer_survives_moves_and_shrunk_len() {
        let mut b = AlignedBuf::zeroed(ALIGN + 1);
        b.set_len(100);
        let p = b.as_mut_ptr();
        let mut slots: Vec<Option<AlignedBuf>> = Vec::with_capacity(1);
        slots.push(Some(b));
        for _ in 0..8 {
            slots.push(None); // reallocates: the AlignedBuf itself moves
        }
        // SAFETY: test: `p` points into the live allocation, 100 bytes long.
        unsafe { p.wrapping_add(99).write(0xAB) };
        let b = slots.swap_remove(0).unwrap();
        assert_eq!(b[99], 0xAB);
        assert_eq!(b.len(), 100);
        let c = b.clone();
        assert_eq!((c.len(), c.capacity()), (100, 2 * ALIGN));
        let mut z = AlignedBuf::zeroed(0);
        let zp = z.as_mut_ptr();
        assert_eq!(zp as usize % ALIGN, 0);
        let z2 = z.clone();
        drop((b, c, z, z2));
    }

    #[test]
    #[should_panic(expected = "exceeds capacity")]
    fn set_len_beyond_capacity() {
        AlignedBuf::zeroed(1).set_len(ALIGN + 1);
    }

    #[test]
    #[should_panic(expected = "too large")]
    fn huge_layout_panics() {
        let _ = AlignedBuf::layout(usize::MAX - ALIGN + 1);
    }

    /// A size whose rounding overflows must never yield a buffer
    /// shorter than requested (it would wrap to capacity 0).
    #[test]
    fn rounding_overflow_never_yields_a_short_buffer() {
        for size in [usize::MAX, usize::MAX - ALIGN + 2] {
            let r = std::panic::catch_unwind(|| AlignedBuf::zeroed(size).capacity());
            if let Ok(cap) = r {
                assert!(cap >= size, "zeroed({size}) gave capacity {cap}");
            }
        }
        // Clone and from_slice keep len <= capacity and the same capacity.
        let mut a = AlignedBuf::zeroed(3 * ALIGN);
        a.set_len(5);
        let c = a.clone();
        assert_eq!((c.len(), c.capacity()), (5, 3 * ALIGN));
        let e = AlignedBuf::from_slice(&[]);
        assert_eq!((e.len(), e.capacity()), (0, 0));
        assert_eq!(e.clone().capacity(), 0);
    }

    /// the documented contract says `zeroed` panics when the
    /// rounded size overflows. It must not depend on the build's
    /// `overflow-checks` setting (a dependent crate may turn them off).
    #[test]
    fn zeroed_panics_on_rounding_overflow_in_every_profile() {
        let r = std::panic::catch_unwind(|| AlignedBuf::zeroed(usize::MAX).capacity());
        assert!(
            r.is_err(),
            "zeroed(usize::MAX) returned capacity {:?}",
            r.ok()
        );
    }

    /// a zero-capacity buffer's provenance-free pointer goes
    /// through every safe path (`deref`, `deref_mut`, `clone`, `from_slice`,
    /// moves, drop). Run under Miri with `-Zmiri-strict-provenance`.
    #[test]
    fn zero_capacity_buffer_on_every_path() {
        let mut z = AlignedBuf::from_slice(&[]);
        z.copy_from_slice(&[]);
        let p = z.as_mut_ptr();
        assert_eq!(p as usize % ALIGN, 0);
        let boxed = Box::new(z.clone());
        let v = vec![z, *boxed];
        for mut b in v {
            b.set_len(0);
            assert!(b.is_empty());
            assert_eq!(&mut *b, &mut [] as &mut [u8]);
        }
    }

    /// Exercises `Drop` layout fidelity after `set_len(0)` / unaligned `set_len`,
    /// and concurrent `Sync` reads + cross-thread `Send` deallocation under Miri.
    #[test]
    fn shrunk_len_dealloc_layout_and_send_sync_under_miri() {
        let mut b = AlignedBuf::zeroed(2 * ALIGN);
        b.fill(0x5A);
        b.set_len(3);
        let shared = &b;
        std::thread::scope(|s| {
            let h1 = s.spawn(|| assert_eq!(&**shared, &[0x5A, 0x5A, 0x5A]));
            let h2 = s.spawn(|| assert_eq!(shared.capacity(), 2 * ALIGN));
            h1.join().unwrap();
            h2.join().unwrap();
        });
        // Deallocate on another thread while `len == 0` and `cap == 2 * ALIGN`:
        // `dealloc` must use `cap`, never `len`.
        b.set_len(0);
        std::thread::spawn(move || {
            assert_eq!((b.len(), b.capacity()), (0, 2 * ALIGN));
            drop(b);
        })
        .join()
        .unwrap();
    }

    /// Exercises the `NonNull::without_provenance(ALIGN_NZ)` empty-buffer
    /// representation across threads (`Send` + `Sync`) under Miri, and checks
    /// sizes whose multiple of `ALIGN` fits `usize` (`checked_next_multiple_of`
    /// succeeds) but exceeds `isize::MAX` (`Layout::from_size_align` must reject).
    #[test]
    fn zero_cap_cross_thread_provenance_and_isize_max_boundary() {
        let z = AlignedBuf::zeroed(0);
        assert_eq!(z.as_ptr().addr(), ALIGN);
        let z_ref = &z;
        std::thread::scope(|s| {
            let h1 = s.spawn(|| {
                assert_eq!(z_ref.as_ptr().addr() % ALIGN, 0);
                assert_eq!(&**z_ref, &[] as &[u8]);
            });
            let h2 = s.spawn(|| assert_eq!(z_ref.clone(), AlignedBuf::from_slice(&[])));
            h1.join().unwrap();
            h2.join().unwrap();
        });
        let moved = std::thread::spawn(move || {
            let mut z = z;
            z.set_len(0);
            assert_eq!(&mut *z, &mut [] as &mut [u8]);
            z
        })
        .join()
        .unwrap();
        drop(moved);

        // `0x8000_..._0000` is already a multiple of `ALIGN` (4096), so
        // `checked_next_multiple_of(ALIGN)` returns `Some(...)`; `layout` must
        // still panic rather than pass an invalid size past `isize::MAX`.
        let past_isize = (isize::MAX as usize) + 1;
        let round_to_past_isize = (isize::MAX as usize) - ALIGN + 2;
        for huge in [past_isize, round_to_past_isize] {
            let r = std::panic::catch_unwind(|| AlignedBuf::zeroed(huge).capacity());
            assert!(r.is_err(), "zeroed({huge:#x}) did not panic");
        }
    }
}
