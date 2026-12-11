// SPDX-License-Identifier: AGPL-3.0-only

//! CRC32C (Castagnoli) checksums.
//!
//! Every persistent format (pages, WAL records, cold blocks, manifest) carries
//! a CRC32C (rule M5). This module is the portable, safe implementation:
//! slicing-by-8 with lookup tables built at compile time (8 KiB of static
//! data, no runtime initialisation).
//!
//! A hardware-accelerated path (SSE4.2 / `ARMv8` CRC instructions) is
//! deliberately deferred to Phase 1, where the WAL and buffer pool are its
//! first users and the choice is made by measurement; see
//! `docs/design/04-phase-0-decisions.md`, D1. This implementation stays as the
//! reference oracle for it.
//!
//! # Examples
//! ```
//! use columnite_base::crc32c::{crc32c, crc32c_append};
//! // RFC 3720 test vector: 32 bytes of zeros.
//! assert_eq!(crc32c(&[0u8; 32]), 0x8A91_36AA);
//! // Incremental computation equals one-shot computation.
//! let whole = crc32c(b"hello world");
//! assert_eq!(crc32c_append(crc32c(b"hello "), b"world"), whole);
//! ```

/// Reflected Castagnoli polynomial.
const POLY: u32 = 0x82F6_3B78;

/// `TABLES[k][b]` is the CRC contribution of byte `b` followed by `k` zero bytes.
static TABLES: [[u32; 256]; 8] = build_tables();

const fn build_tables() -> [[u32; 256]; 8] {
    let mut t = [[0u32; 256]; 8];
    let mut i = 0;
    while i < 256 {
        #[allow(clippy::cast_possible_truncation)] // i < 256
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ POLY
            } else {
                crc >> 1
            };
            bit += 1;
        }
        t[0][i] = crc;
        i += 1;
    }
    let mut k = 1;
    while k < 8 {
        let mut i = 0;
        while i < 256 {
            let prev = t[k - 1][i];
            t[k][i] = (prev >> 8) ^ t[0][(prev & 0xFF) as usize];
            i += 1;
        }
        k += 1;
    }
    t
}

/// Computes the CRC32C of `data`.
///
/// # Complexity
/// O(n) time, O(1) extra space; processes 8 bytes per step.
#[inline]
pub fn crc32c(data: &[u8]) -> u32 {
    crc32c_append(0, data)
}

/// Extends a previously computed CRC32C with more data, so that
/// `crc32c_append(crc32c(a), b) == crc32c(a ++ b)`.
///
/// # Arguments
/// * `crc` - CRC32C of the preceding bytes (`0` for none).
/// * `data` - bytes that follow.
///
/// # Complexity
/// O(n) time, O(1) extra space.
pub fn crc32c_append(crc: u32, data: &[u8]) -> u32 {
    !update(!crc, data)
}

/// Updates the raw (pre-inverted) CRC register.
#[inline]
fn update(mut reg: u32, data: &[u8]) -> u32 {
    let (chunks, rest) = data.as_chunks::<8>();
    for c in chunks {
        let lo = u32::from_le_bytes([c[0], c[1], c[2], c[3]]) ^ reg;
        let hi = u32::from_le_bytes([c[4], c[5], c[6], c[7]]);
        reg = TABLES[7][(lo & 0xFF) as usize]
            ^ TABLES[6][((lo >> 8) & 0xFF) as usize]
            ^ TABLES[5][((lo >> 16) & 0xFF) as usize]
            ^ TABLES[4][(lo >> 24) as usize]
            ^ TABLES[3][(hi & 0xFF) as usize]
            ^ TABLES[2][((hi >> 8) & 0xFF) as usize]
            ^ TABLES[1][((hi >> 16) & 0xFF) as usize]
            ^ TABLES[0][(hi >> 24) as usize];
    }
    for &b in rest {
        reg = (reg >> 8) ^ TABLES[0][((reg ^ u32::from(b)) & 0xFF) as usize];
    }
    reg
}

/// Streaming CRC32C hasher for data that arrives in pieces.
///
/// # Examples
/// ```
/// use columnite_base::crc32c::{crc32c, Crc32c};
/// let mut h = Crc32c::new();
/// h.update(b"page ");
/// h.update(b"body");
/// assert_eq!(h.finish(), crc32c(b"page body"));
/// ```
#[derive(Clone, Copy, Debug, Default)]
pub struct Crc32c {
    crc: u32,
}

impl Crc32c {
    /// Creates a hasher with no input.
    pub const fn new() -> Self {
        Self { crc: 0 }
    }

    /// Feeds more bytes.
    pub fn update(&mut self, data: &[u8]) {
        self.crc = crc32c_append(self.crc, data);
    }

    /// The CRC32C of everything fed so far.
    pub const fn finish(&self) -> u32 {
        self.crc
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// Bit-at-a-time definition, the oracle for the table-driven code.
    fn reference(data: &[u8]) -> u32 {
        let mut crc = !0u32;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = if crc & 1 == 1 {
                    (crc >> 1) ^ POLY
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    #[test]
    fn tables_match_runtime_construction() {
        // `TABLES` is built at compile time; rebuild at runtime so the
        // builder itself is exercised and checked.
        assert_eq!(build_tables(), TABLES);
        assert_eq!(TABLES[0][128], POLY);
    }

    #[test]
    fn rfc3720_vectors() {
        assert_eq!(crc32c(&[0u8; 32]), 0x8A91_36AA);
        assert_eq!(crc32c(&[0xFFu8; 32]), 0x62A8_AB43);
        let inc: Vec<u8> = (0u8..32).collect();
        assert_eq!(crc32c(&inc), 0x46DD_794E);
        let dec: Vec<u8> = (0u8..32).rev().collect();
        assert_eq!(crc32c(&dec), 0x113F_DB5C);
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
        assert_eq!(crc32c(b""), 0);
    }

    #[test]
    fn streaming_matches() {
        let mut h = Crc32c::new();
        assert_eq!(h.finish(), 0);
        h.update(b"12345");
        h.update(b"6789");
        assert_eq!(h.finish(), 0xE306_9283);
        assert_eq!(Crc32c::default().finish(), 0);
    }

    proptest! {
        #[test]
        fn matches_reference(data in proptest::collection::vec(any::<u8>(), 0..300)) {
            prop_assert_eq!(crc32c(&data), reference(&data));
        }

        #[test]
        fn append_is_concatenation(
            a in proptest::collection::vec(any::<u8>(), 0..100),
            b in proptest::collection::vec(any::<u8>(), 0..100),
        ) {
            let mut ab = a.clone();
            ab.extend_from_slice(&b);
            prop_assert_eq!(crc32c_append(crc32c(&a), &b), crc32c(&ab));
        }

        #[test]
        fn detects_every_single_bit_flip(
            data in proptest::collection::vec(any::<u8>(), 1..64),
            bit in any::<usize>(),
        ) {
            let mut flipped = data.clone();
            let bit = bit % (data.len() * 8);
            flipped[bit / 8] ^= 1 << (bit % 8);
            prop_assert_ne!(crc32c(&data), crc32c(&flipped));
        }
    }
}
