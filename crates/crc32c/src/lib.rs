// SPDX-License-Identifier: AGPL-3.0-only

//! CRC32C (Castagnoli) checksums.
//!
//! Every persistent format (pages, WAL records, cold blocks, manifest) carries
//! a CRC32C (rule M5). Two implementations compute the same function:
//!
//! - the CPU's CRC32C instructions (SSE4.2 on x86-64, the CRC extension on
//!   `AArch64`), used when the CPU has them; the only `unsafe` in this crate is
//!   the one call that enters them after the feature check (ADR 0012, ADR 0019);
//! - a portable slicing-by-8 with lookup tables built at compile time (8 KiB of
//!   static data), used on other CPUs and under Miri, and kept as the oracle the
//!   hardware path is tested against.
//!
//! # Examples
//! ```
//! use columnite_crc32c::{crc32c, crc32c_append};
//! // RFC 3720 test vector: 32 bytes of zeros.
//! assert_eq!(crc32c(&[0u8; 32]), 0x8A91_36AA);
//! // Incremental computation equals one-shot computation.
//! let whole = crc32c(b"hello world");
//! assert_eq!(crc32c_append(crc32c(b"hello "), b"world"), whole);
//! ```

// Only `hw` lifts this. Every other crate is kept free of `unsafe` by
// `#![forbid(unsafe_code)]`, which `cargo xtask check-unsafe` requires.
#![deny(unsafe_code)]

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

/// Updates the raw (pre-inverted) CRC register, with the CPU's instructions
/// when it has them.
#[inline]
fn update(reg: u32, data: &[u8]) -> u32 {
    match hw::update(reg, data) {
        Some(reg) => reg,
        None => update_soft(reg, data),
    }
}

/// The portable implementation of [`update`].
fn update_soft(mut reg: u32, data: &[u8]) -> u32 {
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

/// The hardware path. Each function processes 8 bytes per instruction and the
/// tail byte by byte; the instructions compute exactly the reflected Castagnoli
/// CRC register update that [`update_soft`] computes with tables.
#[allow(unsafe_code)] // ADR 0019: one call per architecture, after the CPU check
mod hw {
    /// Updates `reg` with the CPU's CRC32C instructions, or returns `None` if
    /// the CPU lacks them. Under Miri the path is compiled out, so Miri
    /// checks the software path; see the differential test for this one.
    #[inline]
    pub(super) fn update(reg: u32, data: &[u8]) -> Option<u32> {
        #[cfg(all(target_arch = "aarch64", not(miri)))]
        if std::arch::is_aarch64_feature_detected!("crc") {
            // SAFETY: `update_aarch64` only requires the `crc` target feature,
            // which the CPU was just reported to support.
            return Some(unsafe { update_aarch64(reg, data) });
        }
        #[cfg(all(target_arch = "x86_64", not(miri)))]
        if std::arch::is_x86_feature_detected!("sse4.2") {
            // SAFETY: `update_x86_64` only requires the `sse4.2` target
            // feature, which the CPU was just reported to support.
            return Some(unsafe { update_x86_64(reg, data) });
        }
        let _ = (reg, data);
        None
    }

    #[cfg(all(target_arch = "aarch64", not(miri)))]
    #[target_feature(enable = "crc")]
    fn update_aarch64(mut reg: u32, data: &[u8]) -> u32 {
        use std::arch::aarch64::{__crc32cb, __crc32cd};
        let (chunks, rest) = data.as_chunks::<8>();
        for c in chunks {
            reg = __crc32cd(reg, u64::from_le_bytes(*c));
        }
        for &b in rest {
            reg = __crc32cb(reg, b);
        }
        reg
    }

    #[cfg(all(target_arch = "x86_64", not(miri)))]
    #[target_feature(enable = "sse4.2")]
    fn update_x86_64(reg: u32, data: &[u8]) -> u32 {
        use std::arch::x86_64::{_mm_crc32_u8, _mm_crc32_u64};
        let (chunks, rest) = data.as_chunks::<8>();
        let mut wide = u64::from(reg);
        for c in chunks {
            wide = _mm_crc32_u64(wide, u64::from_le_bytes(*c));
        }
        #[allow(clippy::cast_possible_truncation)] // the instruction yields 32 bits
        let mut reg = wide as u32;
        for &b in rest {
            reg = _mm_crc32_u8(reg, b);
        }
        reg
    }
}

/// Streaming CRC32C hasher for data that arrives in pieces.
///
/// # Examples
/// ```
/// use columnite_crc32c::{crc32c, Crc32c};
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

    /// ADR 0012's substitute for Miri: the hardware path equals the software
    /// path for every length up to 3×4096+64 at every start alignment up to 64,
    /// with a non-trivial starting register.
    #[test]
    #[cfg_attr(miri, ignore)] // the hardware path is compiled out under Miri
    fn hardware_equals_software_for_every_length_and_alignment() {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let data: Vec<u8> = (0..3 * 4096 + 64 + 64)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x.to_le_bytes()[0]
            })
            .collect();
        // Every CPU CI runs on (AArch64 with CRC, x86-64 with SSE4.2) has
        // the instructions: fail rather than pass vacuously if detection
        // breaks.
        let hw_expected = cfg!(any(target_arch = "aarch64", target_arch = "x86_64"));
        let Some(_) = hw::update(0, &[]) else {
            assert!(!hw_expected, "the hardware path was not taken");
            return; // another architecture: nothing to compare
        };
        for start in 0..64 {
            for len in 0..=3 * 4096 + 64 {
                let s = &data[start..start + len];
                let reg = 0xDEAD_BEEF ^ u32::try_from(len).unwrap();
                assert_eq!(
                    hw::update(reg, s),
                    Some(update_soft(reg, s)),
                    "start {start} len {len}"
                );
            }
        }
    }

    /// Bit-at-a-time `crc32c_append`, for any starting CRC.
    fn reference_append(crc: u32, data: &[u8]) -> u32 {
        let mut reg = !crc;
        for &b in data {
            reg ^= u32::from(b);
            for _ in 0..8 {
                reg = if reg & 1 == 1 {
                    (reg >> 1) ^ POLY
                } else {
                    reg >> 1
                };
            }
        }
        !reg
    }

    /// Review (lens A): edge registers, lengths around multiples of 8,
    /// unaligned starts and many `append` splits, against the bit-at-a-time
    /// definition, through the public API (whichever path `update` picks)
    /// and directly through `hw::update`.
    #[test]
    fn edge_registers_lengths_and_splits() {
        let data: Vec<u8> = (0u32..4200)
            .map(|i| {
                let b = i.wrapping_mul(0x9E37_79B9).rotate_left(7).to_le_bytes();
                b[0] ^ b[3]
            })
            .collect();
        let regs = [0u32, 1, u32::MAX, u32::MAX - 1, 0x8000_0000, 0x7FFF_FFFF];
        // Miri interprets every step, so it samples the short lengths only.
        let (lens, starts, pieces): (Vec<usize>, usize, usize) = if cfg!(miri) {
            ((0..=41).step_by(9).collect(), 7, 4)
        } else {
            ((0..=41).chain(4087..=4105).collect(), 1, 1)
        };
        for len in lens {
            for start in (0..17).step_by(starts) {
                let s = &data[start..start + len];
                for &crc in &regs {
                    let want = reference_append(crc, s);
                    assert_eq!(
                        crc32c_append(crc, s),
                        want,
                        "crc {crc:#x} start {start} len {len}"
                    );
                    if let Some(reg) = hw::update(!crc, s) {
                        assert_eq!(!reg, want, "hw crc {crc:#x} start {start} len {len}");
                    }
                    // Split into pieces of every size 1..=9 and append.
                    for piece in (1..=9).step_by(pieces) {
                        let mut acc = crc;
                        let mut h = Crc32c { crc };
                        for p in s.chunks(piece) {
                            acc = crc32c_append(acc, p);
                            h.update(p);
                        }
                        assert_eq!(acc, want, "split {piece} crc {crc:#x} len {len}");
                        assert_eq!(h.finish(), want, "hasher split {piece} len {len}");
                    }
                }
            }
        }
    }

    #[test]
    fn software_path_matches_vectors() {
        assert_eq!(!update_soft(!0, b"123456789"), 0xE306_9283);
    }

    // ---- From the S4 lens B review (Gemini) ----

    /// Raw reflected Castagnoli register update (bit-at-a-time, no pre/post
    /// inversion), an independent oracle for `hw::update` and `update_soft`
    /// with arbitrary starting registers.
    fn reference_update(mut reg: u32, data: &[u8]) -> u32 {
        for &b in data {
            reg ^= u32::from(b);
            for _ in 0..8 {
                reg = if reg & 1 == 1 {
                    (reg >> 1) ^ POLY
                } else {
                    reg >> 1
                };
            }
        }
        reg
    }

    #[test]
    #[cfg(not(miri))]
    fn hw_dispatches_whenever_cpu_reports_feature() {
        let cpu_has_crc32c = {
            #[cfg(target_arch = "aarch64")]
            {
                std::arch::is_aarch64_feature_detected!("crc")
            }
            #[cfg(target_arch = "x86_64")]
            {
                std::arch::is_x86_feature_detected!("sse4.2")
            }
            #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
            {
                false
            }
        };
        if cpu_has_crc32c {
            for reg in [0, 1, 0x7FFF_FFFF, 0x8000_0000, u32::MAX] {
                assert_eq!(hw::update(reg, &[]), Some(reg), "empty slice reg {reg:#x}");
                assert_eq!(
                    hw::update(reg, &[0xA5]),
                    Some(reference_update(reg, &[0xA5])),
                    "1-byte slice reg {reg:#x}"
                );
            }
        } else {
            assert_eq!(hw::update(0, &[]), None);
        }
    }

    #[test]
    fn hw_and_soft_match_bit_oracle_at_extremes() {
        // Non-repeating, non-palindromic bytes, so byte-order reversals, half
        // swaps, wrong polynomials and dropped tail bytes diverge.
        let mut state = 0xD1B5_4A32_D192_ED03u64;
        let buf: Vec<u8> = (0..128)
            .map(|i| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1 + i);
                (state >> 32).to_le_bytes()[0]
            })
            .collect();
        let regs = [
            0u32,
            1,
            0x7FFF_FFFF,
            0x8000_0000,
            u32::MAX,
            0x0102_0304,
            0x8040_2010,
        ];
        // 0..=33: up to four chunks with every tail length; 55..=73: across
        // the 64-byte boundary with every tail.
        let lengths: Vec<usize> = (0..=33).chain(55..=73).collect();
        // Miri interprets every step, so it samples the starts and lengths.
        let (start_step, len_step) = if cfg!(miri) { (5, 3) } else { (1, 1) };
        for start in (0..16).step_by(start_step) {
            for &len in lengths.iter().step_by(len_step) {
                let slice = &buf[start..start + len];
                for reg in regs {
                    let want = reference_update(reg, slice);
                    assert_eq!(
                        update_soft(reg, slice),
                        want,
                        "soft mismatch: start={start} len={len} reg={reg:#010x}"
                    );
                    #[cfg(not(miri))]
                    if let Some(got_hw) = hw::update(reg, slice) {
                        assert_eq!(
                            got_hw, want,
                            "hw mismatch: start={start} len={len} reg={reg:#010x}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn append_and_streaming_across_every_split_and_max_register() {
        // Four 0xFF bytes drive the register to 0, so crc32c(&[0xFF; 4]) is
        // u32::MAX; appending past it exercises `!crc == 0`.
        let prefix = [0xFFu8; 4];
        assert_eq!(crc32c(&prefix), u32::MAX);
        let mut full = Vec::from(prefix);
        for i in 0u8..71 {
            full.push(i.wrapping_mul(37).wrapping_add(0x5D));
        }
        // Miri interprets every step, so it samples the splits.
        let (two, outer, inner) = if cfg!(miri) { (7, 19, 23) } else { (1, 3, 5) };
        for msg in [full.as_slice(), &full[3..74]] {
            let want = reference(msg);
            assert_eq!(crc32c(msg), want);
            for i in (0..=msg.len()).step_by(two) {
                assert_eq!(
                    crc32c_append(crc32c(&msg[..i]), &msg[i..]),
                    want,
                    "2-way split at {i} of {}",
                    msg.len()
                );
            }
            for i in (0..=msg.len()).step_by(outer) {
                for j in (i..=msg.len()).step_by(inner) {
                    let mut h = Crc32c::new();
                    h.update(&msg[..i]);
                    assert_eq!(h.finish(), reference(&msg[..i]));
                    h.update(&msg[i..j]);
                    assert_eq!(h.finish(), reference(&msg[..j]));
                    h.update(&msg[j..]);
                    assert_eq!(h.finish(), want, "3-way split ({i}, {j})");
                }
            }
        }
    }

    /// Review (lens A follow-up): the register update is linear over GF(2) in (register, data),
    /// so agreement on every single-bit basis vector, plus zero, is agreement
    /// on all 2^(32 + 8·len) inputs of that length. Every tail length is
    /// covered after zero to four 8-byte chunks, through `hw::update` only.
    #[test]
    #[cfg(not(miri))]
    fn hardware_agrees_on_the_whole_linear_basis() {
        let mut compared = 0u32;
        for len in 0..40usize {
            let mut data = vec![0u8; len];
            let mut check = |reg: u32, data: &[u8]| {
                let got = hw::update(reg, data).expect("hardware path not taken");
                assert_eq!(got, reference_update(reg, data), "reg {reg:#x} {data:?}");
                compared += 1;
            };
            check(0, &data);
            for bit in 0..32 {
                check(1 << bit, &data);
            }
            for bit in 0..8 * len {
                data[bit / 8] = 1 << (bit % 8);
                check(0, &data);
                data[bit / 8] = 0;
            }
        }
        assert_eq!(compared, 40 * 33 + 8 * (39 * 40 / 2));
    }

    proptest! {
        // No failure file: under Miri, reading the working directory needs
        // isolation off. Fewer cases under Miri, which is slow.
        #![proptest_config(ProptestConfig {
            ..if cfg!(miri) {
                ProptestConfig { failure_persistence: None, cases: 16, ..ProptestConfig::default() }
            } else {
                ProptestConfig::default()
            }
        })]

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
