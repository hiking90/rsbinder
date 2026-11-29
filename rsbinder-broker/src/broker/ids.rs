// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Maps keyed by numbers the broker made itself.
//!
//! Every key the broker inserts under is one it counted up from its own
//! counter: no peer chooses one, so no peer can make keys collide, and the
//! keyed hash `HashMap` defaults to defends against nothing here. A call
//! looks up a dozen such keys; the keyed hash was a quarter of the time the
//! broker's thread spent outside system calls.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

/// A `HashMap` under a key the broker made, hashed by [`IdHasher`].
pub(crate) type IdMap<K, V> = HashMap<K, V, BuildHasherDefault<IdHasher>>;

/// One rotation and one multiplication a word: high bits that differ for keys that count up.
#[derive(Default)]
pub(crate) struct IdHasher(u64);

impl IdHasher {
    /// An odd constant with no pattern in its bits (the one `rustc`'s `FxHasher` multiplies by).
    const MIX: u64 = 0x517c_c1b7_2722_0a95;
}

impl Hasher for IdHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.write_u64(u64::from(*byte));
        }
    }

    fn write_u64(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(Self::MIX);
    }

    fn write_u32(&mut self, word: u32) {
        self.write_u64(u64::from(word));
    }

    fn write_usize(&mut self, word: usize) {
        self.write_u64(word as u64);
    }

    fn write_isize(&mut self, word: isize) {
        self.write_u64(word as u64);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::hash::BuildHasher;

    #[test]
    fn keys_that_count_up_differ_in_the_bits_a_table_uses() {
        let hasher = BuildHasherDefault::<IdHasher>::default();
        let hashes: Vec<u64> = (1..=4096u64).map(|id| hasher.hash_one(id)).collect();
        // The low bits pick the bucket and the top seven tell entries of a group apart.
        let low: std::collections::BTreeSet<u64> = hashes.iter().map(|hash| hash & 4095).collect();
        assert_eq!(low.len(), 4096);
        let mut top = [0u32; 128];
        for hash in &hashes {
            top[(hash >> 57) as usize] += 1;
        }
        let (least, most) = (top.iter().min(), top.iter().max());
        assert!(least >= Some(&16) && most <= Some(&64), "{top:?}");
    }
}
