// SPDX-License-Identifier: AGPL-3.0-only

//! Deterministic pseudo-random numbers.
//!
//! The algorithm is fixed and versioned ([`RNG_VERSION`]): simulation seeds
//! recorded in regression lists must replay identically, so changing the
//! generator is a format change (decision D4).

use std::cell::Cell;

/// Version of the generator algorithm. Bump when the output for a given seed
/// changes, and invalidate stored regression seeds.
pub const RNG_VERSION: u32 = 1;

/// Source of random numbers. All derived helpers are defined in terms of
/// [`Rng::next_u64`], so every backend produces the same derived values.
pub trait Rng {
    /// Next 64 random bits.
    fn next_u64(&self) -> u64;

    /// Uniform value in `0..n` (Lemire's multiply-shift with rejection, so
    /// there is no modulo bias). Returns 0 when `n == 0`.
    ///
    /// # Complexity
    /// O(1) expected.
    fn below(&self, n: u64) -> u64 {
        if n == 0 {
            return 0;
        }
        let threshold = n.wrapping_neg() % n;
        loop {
            let m = u128::from(self.next_u64()) * u128::from(n);
            #[allow(clippy::cast_possible_truncation)] // low 64 bits by design
            if (m as u64) >= threshold {
                return (m >> 64) as u64;
            }
        }
    }

    /// `true` with probability `ppm / 1_000_000`.
    fn chance_ppm(&self, ppm: u32) -> bool {
        self.below(1_000_000) < u64::from(ppm)
    }

    /// Fills `buf` with random bytes.
    fn fill(&self, buf: &mut [u8]) {
        let (chunks, rest) = buf.as_chunks_mut::<8>();
        for c in chunks {
            *c = self.next_u64().to_le_bytes();
        }
        let tail = self.next_u64().to_le_bytes();
        let n = rest.len();
        rest.copy_from_slice(&tail[..n]);
    }
}

/// `SplitMix64`: used to expand one seed into independent streams.
#[derive(Clone, Debug)]
pub struct SplitMix64(u64);

impl SplitMix64 {
    /// Creates a generator from `seed`.
    pub const fn new(seed: u64) -> Self {
        Self(seed)
    }

    /// Next value.
    pub const fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

/// xoshiro256\*\*: fast, small-state, statistically strong generator.
/// Interior mutability lets it implement [`Rng`] through `&self`; it is not
/// `Sync` and belongs to one thread.
#[derive(Clone, Debug)]
pub struct Xoshiro256 {
    s: Cell<[u64; 4]>,
}

impl Xoshiro256 {
    /// Seeds the state through [`SplitMix64`], so any seed (including 0)
    /// gives a valid non-zero state.
    pub fn seed(seed: u64) -> Self {
        let mut sm = SplitMix64::new(seed);
        Self {
            s: Cell::new([sm.next(), sm.next(), sm.next(), sm.next()]),
        }
    }

    /// Uses `bytes` as the whole state, so that 256 random bits stay 256.
    /// They must be random: a regular pattern gives regular numbers at first.
    /// The all-zero state, which the generator can never leave, is replaced
    /// by that of seed 0.
    ///
    /// # Examples
    /// ```
    /// use columnite_sys::rng::{Rng, Xoshiro256};
    /// let (a, b) = ([7; 32], [8; 32]);
    /// let first = |seed| Xoshiro256::from_bytes(seed).next_u64();
    /// assert_eq!(first(&a), first(&a));
    /// assert_ne!(first(&a), first(&b));
    /// ```
    pub fn from_bytes(bytes: &[u8; 32]) -> Self {
        let mut s = [0; 4];
        for (word, b) in s.iter_mut().zip(bytes.as_chunks::<8>().0) {
            *word = u64::from_le_bytes(*b);
        }
        if s == [0; 4] {
            return Self::seed(0);
        }
        Self { s: Cell::new(s) }
    }

    /// Derives an independent stream identified by `stream` from `seed`.
    pub fn stream(seed: u64, stream: u64) -> Self {
        let mut sm = SplitMix64::new(seed ^ stream.wrapping_mul(0xD1B5_4A32_D192_ED03));
        Self::seed(sm.next())
    }
}

impl Rng for Xoshiro256 {
    fn next_u64(&self) -> u64 {
        let mut s = self.s.get();
        let result = s[1].wrapping_mul(5).rotate_left(7).wrapping_mul(9);
        let t = s[1] << 17;
        s[2] ^= s[0];
        s[3] ^= s[1];
        s[1] ^= s[2];
        s[0] ^= s[3];
        s[2] ^= t;
        s[3] = s[3].rotate_left(45);
        self.s.set(s);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_are_the_whole_state() {
        let mut bytes = [0; 32];
        bytes[8] = 1;
        assert_eq!(Xoshiro256::from_bytes(&bytes).s.get(), [0, 1, 0, 0]);
        // All zeros would give zeros for ever.
        let zero = Xoshiro256::from_bytes(&[0; 32]);
        assert_eq!(zero.s.get(), Xoshiro256::seed(0).s.get());
    }

    #[test]
    fn every_bit_is_in_the_state() {
        for bit in 0..256 {
            let mut bytes = [0; 32];
            bytes[bit / 8] = 1 << (bit % 8);
            let mut want = [0; 4];
            want[bit / 64] = 1 << (bit % 64);
            assert_eq!(Xoshiro256::from_bytes(&bytes).s.get(), want, "bit {bit}");
        }
    }

    #[test]
    fn splitmix_reference_values() {
        // Reference output of SplitMix64 for seed 1234567 (from the
        // published C implementation).
        let mut sm = SplitMix64::new(1_234_567);
        assert_eq!(sm.next(), 6_457_827_717_110_365_317);
        assert_eq!(sm.next(), 3_203_168_211_198_807_973);
    }

    #[test]
    fn deterministic_and_stream_separated() {
        let a = Xoshiro256::seed(42);
        let b = Xoshiro256::seed(42);
        let va: Vec<u64> = (0..16).map(|_| a.next_u64()).collect();
        let vb: Vec<u64> = (0..16).map(|_| b.next_u64()).collect();
        assert_eq!(va, vb);
        let s1 = Xoshiro256::stream(42, 1);
        let s2 = Xoshiro256::stream(42, 2);
        assert_ne!(s1.next_u64(), s2.next_u64());
        assert_ne!(Xoshiro256::seed(0).next_u64(), 0);
        let c = a.clone();
        assert_eq!(c.next_u64(), a.next_u64());
    }

    #[test]
    fn below_is_in_range_and_roughly_uniform() {
        let r = Xoshiro256::seed(7);
        assert_eq!(r.below(0), 0);
        assert_eq!(r.below(1), 0);
        let mut counts = [0u32; 10];
        for _ in 0..100_000 {
            counts[usize::try_from(r.below(10)).unwrap()] += 1;
        }
        assert!(
            counts.iter().all(|&c| (9_000..11_000).contains(&c)),
            "{counts:?}"
        );
        // Exercise the rejection path with a large non-power-of-two bound.
        for _ in 0..1000 {
            assert!(r.below(u64::MAX / 3 * 2) < u64::MAX / 3 * 2);
        }
    }

    #[test]
    fn chance_and_fill() {
        let r = Xoshiro256::seed(9);
        assert!(!r.chance_ppm(0));
        assert!(r.chance_ppm(1_000_000));
        let hits = (0..100_000).filter(|_| r.chance_ppm(250_000)).count();
        assert!((23_000..27_000).contains(&hits), "{hits}");
        let mut buf = [0u8; 13];
        r.fill(&mut buf);
        assert!(buf.iter().any(|&b| b != 0));
        let mut empty = [0u8; 0];
        r.fill(&mut empty);
    }
}
