//! Fast, deterministic non-cryptographic hasher for internal `glyph-font` lookup tables.
//!
//! All keys in `FontAtlas` and `GlyphCacheAtlas` are trusted internal indices, codepoints, and
//! short grapheme clusters, so SipHash DoS protection is unnecessary overhead on the hot path.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, Hasher};

#[cfg(target_pointer_width = "64")]
const SEED_K: usize = 0x517c_c1b7_2722_0a95;
#[cfg(not(target_pointer_width = "64"))]
const SEED_K: usize = 0x9e37_79b9;

/// Minimal FxHash-style multiplicative hasher with zero external crate dependencies.
#[derive(Clone, Default)]
pub(crate) struct FxHasher {
    hash: usize,
}

impl FxHasher {
    #[inline(always)]
    fn add_to_hash(&mut self, word: usize) {
        self.hash = (self.hash.rotate_left(5) ^ word).wrapping_mul(SEED_K);
    }
}

impl Hasher for FxHasher {
    #[inline]
    fn write(&mut self, mut bytes: &[u8]) {
        #[cfg(target_pointer_width = "64")]
        while bytes.len() >= 8 {
            let chunk = u64::from_le_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ]);
            self.add_to_hash(chunk as usize);
            bytes = &bytes[8..];
        }
        while bytes.len() >= 4 {
            let chunk = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            self.add_to_hash(chunk as usize);
            bytes = &bytes[4..];
        }
        if bytes.len() >= 2 {
            let chunk = u16::from_le_bytes([bytes[0], bytes[1]]);
            self.add_to_hash(chunk as usize);
            bytes = &bytes[2..];
        }
        if let Some(&b) = bytes.first() {
            self.add_to_hash(usize::from(b));
        }
    }

    #[inline(always)]
    fn write_u8(&mut self, i: u8) {
        self.add_to_hash(usize::from(i));
    }

    #[inline(always)]
    fn write_u16(&mut self, i: u16) {
        self.add_to_hash(usize::from(i));
    }

    #[inline(always)]
    fn write_u32(&mut self, i: u32) {
        self.add_to_hash(i as usize);
    }

    #[inline(always)]
    fn write_u64(&mut self, i: u64) {
        #[cfg(target_pointer_width = "64")]
        self.add_to_hash(i as usize);
        #[cfg(not(target_pointer_width = "64"))]
        {
            self.add_to_hash(i as usize);
            self.add_to_hash((i >> 32) as usize);
        }
    }

    #[inline(always)]
    fn write_usize(&mut self, i: usize) {
        self.add_to_hash(i);
    }

    #[inline(always)]
    fn finish(&self) -> u64 {
        self.hash as u64
    }
}

/// [`BuildHasher`] producing [`FxHasher`].
#[derive(Clone, Copy, Default)]
pub(crate) struct FxBuildHasher;

impl BuildHasher for FxBuildHasher {
    type Hasher = FxHasher;

    #[inline(always)]
    fn build_hasher(&self) -> Self::Hasher {
        FxHasher::default()
    }
}

pub(crate) type FxHashMap<K, V> = HashMap<K, V, FxBuildHasher>;
pub(crate) type FxHashSet<T> = HashSet<T, FxBuildHasher>;
