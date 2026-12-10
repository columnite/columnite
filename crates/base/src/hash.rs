// SPDX-License-Identifier: AGPL-3.0-only

//! Fast, deterministic hashing for internal hash tables.
//!
//! `std`'s default `RandomState` seeds `SipHash` randomly per process, which
//! breaks deterministic simulation (the same seed must give the same
//! iteration order) and is slower than needed for trusted keys. Internal
//! tables use [`FxBuildHasher`] instead: a multiply-rotate hash in the style
//! of rustc's `FxHasher`.
//!
//! Not `DoS` resistant: never use it for keys an untrusted client controls
//! without bounding the table size.

use core::hash::{BuildHasher, Hasher};

const SEED: u64 = 0x51_7c_c1_b7_27_22_0a_95;

/// Multiply-rotate hasher. One multiplication per 8 input bytes.
#[derive(Clone, Copy, Default)]
pub struct FxHasher {
    hash: u64,
}

impl FxHasher {
    #[inline]
    fn add(&mut self, word: u64) {
        self.hash = (self.hash.rotate_left(5) ^ word).wrapping_mul(SEED);
    }
}

impl Hasher for FxHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let (chunks, rest) = bytes.as_chunks::<8>();
        for c in chunks {
            self.add(u64::from_le_bytes(*c));
        }
        if !rest.is_empty() {
            let mut w = [0u8; 8];
            w[..rest.len()].copy_from_slice(rest);
            self.add(u64::from_le_bytes(w) ^ (rest.len() as u64) << 56);
        }
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.add(u64::from(i));
    }

    #[inline]
    fn write_u16(&mut self, i: u16) {
        self.add(u64::from(i));
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.add(u64::from(i));
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add(i);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add(i as u64);
    }

    #[inline]
    fn finish(&self) -> u64 {
        // Final avalanche so the low bits used for bucket selection depend on
        // every input bit (fmix64 from MurmurHash3).
        let mut h = self.hash;
        h ^= h >> 33;
        h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
        h ^= h >> 33;
        h
    }
}

/// [`BuildHasher`] for [`FxHasher`]. Zero-sized and deterministic.
#[derive(Clone, Copy, Default, Debug)]
pub struct FxBuildHasher;

impl BuildHasher for FxBuildHasher {
    type Hasher = FxHasher;

    #[inline]
    fn build_hasher(&self) -> FxHasher {
        FxHasher::default()
    }
}

/// `HashMap` with the deterministic [`FxBuildHasher`].
pub type FxHashMap<K, V> = std::collections::HashMap<K, V, FxBuildHasher>;
/// `HashSet` with the deterministic [`FxBuildHasher`].
pub type FxHashSet<K> = std::collections::HashSet<K, FxBuildHasher>;

/// Mixes `value` into a running 64-bit fingerprint. Used for simulation
/// traces: order sensitive, so `mix(mix(h, a), b) != mix(mix(h, b), a)` in
/// general.
///
/// # Complexity
/// O(1), two multiplications.
#[inline]
pub const fn mix(state: u64, value: u64) -> u64 {
    let x = (state ^ value).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    (x ^ (x >> 29)).wrapping_mul(0xbf58_476d_1ce4_e5b9) ^ state.rotate_left(17)
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::hash::Hash;

    fn h<T: Hash + ?Sized>(v: &T) -> u64 {
        FxBuildHasher.hash_one(v)
    }

    #[test]
    fn deterministic_and_discriminating() {
        assert_eq!(h("hello"), h("hello"));
        assert_ne!(h("hello"), h("hellp"));
        assert_ne!(h(&[0u8; 3][..]), h(&[0u8; 4][..]), "length must matter");
        assert_ne!(h(&1u8), h(&2u8));
        assert_ne!(h(&1u16), h(&2u16));
        assert_ne!(h(&1u32), h(&2u32));
        assert_ne!(h(&1u64), h(&2u64));
        assert_ne!(h(&1usize), h(&2usize));
        assert_eq!(
            h(&[1u8, 2, 3, 4, 5, 6, 7, 8, 9][..]),
            h(&[1u8, 2, 3, 4, 5, 6, 7, 8, 9][..])
        );
    }

    #[test]
    fn map_works() {
        let mut m: FxHashMap<u64, u64> = FxHashMap::default();
        for i in 0..1000 {
            m.insert(i, i * 2);
        }
        assert_eq!(m.get(&500), Some(&1000));
        let s: FxHashSet<u32> = (0..10).collect();
        assert_eq!(s.len(), 10);
    }

    #[test]
    fn low_bits_are_spread() {
        // Sequential keys must not collide in the low bits used for buckets.
        let mut buckets = [0u32; 64];
        for i in 0..6400u64 {
            buckets[(h(&i) & 63) as usize] += 1;
        }
        assert!(
            buckets.iter().all(|&c| (50..150).contains(&c)),
            "{buckets:?}"
        );
    }

    #[test]
    fn mix_is_order_sensitive() {
        assert_ne!(mix(mix(0, 1), 2), mix(mix(0, 2), 1));
        assert_eq!(mix(7, 9), mix(7, 9));
    }
}
