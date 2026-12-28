// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! A hasher for the tables of the search. No outside party chooses their keys.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

pub(crate) type FastMap<K, V> = HashMap<K, V, BuildHasherDefault<FastHasher>>;

const SEED: u64 = 0x9E37_79B9_7F4A_7C15;
const MIX: u64 = 0xD6E8_FEB8_6659_FD93;

/// Multiplies the state with each input and folds the product.
pub(crate) struct FastHasher(u64);

impl Default for FastHasher {
    fn default() -> Self {
        Self(SEED)
    }
}

impl FastHasher {
    #[inline]
    fn add(&mut self, first: u64, second: u64) {
        let (low, high) = (self.0 ^ first).carrying_mul(MIX ^ second, 0);
        self.0 = low ^ high;
    }
}

impl Hasher for FastHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let (words, rest) = bytes.as_chunks::<8>();
        let (pairs, last) = words.as_chunks::<2>();
        for &[first, second] in pairs {
            self.add(u64::from_le_bytes(first), u64::from_le_bytes(second));
        }
        for &word in last {
            self.write_u64(u64::from_le_bytes(word));
        }
        let (halves, rest) = rest.as_chunks::<4>();
        for &half in halves {
            self.write_u32(u32::from_le_bytes(half));
        }
        for &byte in rest {
            self.write_u8(byte);
        }
    }

    #[inline]
    fn write_u8(&mut self, value: u8) {
        self.add(value.into(), 0);
    }

    #[inline]
    fn write_u32(&mut self, value: u32) {
        self.add(value.into(), 0);
    }

    #[inline]
    fn write_u64(&mut self, value: u64) {
        self.add(value, 0);
    }

    #[inline]
    fn write_usize(&mut self, value: usize) {
        self.add(value as u64, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::hash::Hash;

    #[test]
    fn keys_that_differ_little_have_other_hashes_and_buckets() {
        let hash = |key: &dyn Fn(&mut FastHasher)| {
            let mut state = FastHasher::default();
            key(&mut state);
            state.finish()
        };
        let mut hashes = Vec::new();
        for (x, y) in (0..64usize).flat_map(|x| (0..64usize).map(move |y| (x, y))) {
            hashes.push(hash(&|state| (x * 4, y * 4, 3usize).hash(state)));
        }
        for len in [4, 6, 8, 12, 16, 31, 64] {
            for bit in 0..len * 8 {
                let mut block = vec![128u8; len];
                block[bit / 8] ^= 1 << (bit % 8);
                hashes.push(hash(&|state| state.write(&block)));
            }
        }
        assert_eq!(hashes.iter().collect::<HashSet<_>>().len(), hashes.len());
        for buckets in [|hash: u64| hash % 128, |hash: u64| hash >> 57] {
            let mut counts = [0usize; 128];
            for &hash in &hashes {
                counts[buckets(hash) as usize] += 1;
            }
            let mean = hashes.len() / counts.len();
            assert!(counts.iter().all(|&count| count < 2 * mean), "{counts:?}");
        }
    }
}
