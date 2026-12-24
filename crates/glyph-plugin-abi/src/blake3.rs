//! Pure-Rust, zero-dependency, `const fn`-capable BLAKE3 implementation
//! (standard hash, `derive_key` mode, and 128-bit keyed tags).
//!
//! Implemented directly from the public BLAKE3 specification so `glyph-plugin-abi`
//! stays strictly zero-dependency and computes 128-bit/256-bit ABI digests at
//! compile time (`const fn`).

const IV: [u32; 8] = [
    0x6A09_E667,
    0xBB67_AE85,
    0x3C6E_F372,
    0xA54F_F53A,
    0x510E_527F,
    0x9B05_688C,
    0x1F83_D9AB,
    0x5BE0_CD19,
];

const MSG_PERMUTATION: [usize; 16] = [2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8];

const BLOCK_LEN: usize = 64;
const CHUNK_LEN: usize = 1024;

const CHUNK_START: u32 = 1 << 0;
const CHUNK_END: u32 = 1 << 1;
const PARENT: u32 = 1 << 2;
const ROOT: u32 = 1 << 3;
const DERIVE_KEY_CONTEXT: u32 = 1 << 5;
const DERIVE_KEY_MATERIAL: u32 = 1 << 6;

const fn g(state: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize, mx: u32, my: u32) {
    state[a] = state[a].wrapping_add(state[b]).wrapping_add(mx);
    state[d] = (state[d] ^ state[a]).rotate_right(16);
    state[c] = state[c].wrapping_add(state[d]);
    state[b] = (state[b] ^ state[c]).rotate_right(12);
    state[a] = state[a].wrapping_add(state[b]).wrapping_add(my);
    state[d] = (state[d] ^ state[a]).rotate_right(8);
    state[c] = state[c].wrapping_add(state[d]);
    state[b] = (state[b] ^ state[c]).rotate_right(7);
}

const fn round(state: &mut [u32; 16], m: &[u32; 16]) {
    // Columns
    g(state, 0, 4, 8, 12, m[0], m[1]);
    g(state, 1, 5, 9, 13, m[2], m[3]);
    g(state, 2, 6, 10, 14, m[4], m[5]);
    g(state, 3, 7, 11, 15, m[6], m[7]);
    // Diagonals
    g(state, 0, 5, 10, 15, m[8], m[9]);
    g(state, 1, 6, 11, 12, m[10], m[11]);
    g(state, 2, 7, 8, 13, m[12], m[13]);
    g(state, 3, 4, 9, 14, m[14], m[15]);
}

const fn permute(m: [u32; 16]) -> [u32; 16] {
    let mut out = [0u32; 16];
    let mut i = 0;
    while i < 16 {
        out[i] = m[MSG_PERMUTATION[i]];
        i += 1;
    }
    out
}

const fn compress(
    cv: &[u32; 8],
    block_words: &[u32; 16],
    counter: u64,
    block_len: u32,
    flags: u32,
) -> [u32; 16] {
    let mut state = [
        cv[0],
        cv[1],
        cv[2],
        cv[3],
        cv[4],
        cv[5],
        cv[6],
        cv[7],
        IV[0],
        IV[1],
        IV[2],
        IV[3],
        counter as u32,
        (counter >> 32) as u32,
        block_len,
        flags,
    ];
    let mut m = *block_words;
    let mut r = 0;
    while r < 7 {
        round(&mut state, &m);
        if r < 6 {
            m = permute(m);
        }
        r += 1;
    }
    let mut i = 0;
    while i < 8 {
        state[i] ^= state[i + 8];
        state[i + 8] ^= cv[i];
        i += 1;
    }
    state
}

const fn first_8_words(state: [u32; 16]) -> [u32; 8] {
    [
        state[0], state[1], state[2], state[3], state[4], state[5], state[6], state[7],
    ]
}

const fn words_to_bytes_32(words: [u32; 8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    let mut i = 0;
    while i < 8 {
        let b = words[i].to_le_bytes();
        out[i * 4] = b[0];
        out[i * 4 + 1] = b[1];
        out[i * 4 + 2] = b[2];
        out[i * 4 + 3] = b[3];
        i += 1;
    }
    out
}

const fn load_block_words(bytes: &[u8], offset: usize, len: usize) -> [u32; 16] {
    let mut block = [0u8; BLOCK_LEN];
    let mut i = 0;
    while i < len {
        block[i] = bytes[offset + i];
        i += 1;
    }
    let mut words = [0u32; 16];
    let mut w = 0;
    while w < 16 {
        let j = w * 4;
        words[w] = u32::from_le_bytes([block[j], block[j + 1], block[j + 2], block[j + 3]]);
        w += 1;
    }
    words
}

const fn parent_words(left: [u32; 8], right: [u32; 8]) -> [u32; 16] {
    [
        left[0], left[1], left[2], left[3], left[4], left[5], left[6], left[7], right[0], right[1],
        right[2], right[3], right[4], right[5], right[6], right[7],
    ]
}

/// Compress a single chunk (`0..=1024` bytes) starting at `bytes[start..start + chunk_len]`.
/// When `is_root` is true, applies `ROOT` on the final block and returns the root hash words.
const fn hash_chunk(
    key: &[u32; 8],
    base_flags: u32,
    bytes: &[u8],
    start: usize,
    chunk_len: usize,
    chunk_counter: u64,
    is_root: bool,
) -> [u32; 8] {
    let mut cv = *key;
    if chunk_len == 0 {
        let words = [0u32; 16];
        let mut flags = base_flags | CHUNK_START | CHUNK_END;
        if is_root {
            flags |= ROOT;
        }
        return first_8_words(compress(&cv, &words, chunk_counter, 0, flags));
    }
    let mut offset = 0usize;
    let mut block_idx = 0usize;
    while offset < chunk_len {
        let rem = chunk_len - offset;
        let take = if rem > BLOCK_LEN { BLOCK_LEN } else { rem };
        let words = load_block_words(bytes, start + offset, take);
        let mut flags = base_flags;
        if block_idx == 0 {
            flags |= CHUNK_START;
        }
        if offset + take == chunk_len {
            flags |= CHUNK_END;
            if is_root {
                flags |= ROOT;
            }
        }
        cv = first_8_words(compress(&cv, &words, chunk_counter, take as u32, flags));
        offset += take;
        block_idx += 1;
    }
    cv
}

const fn hash_with_key(key: [u32; 8], base_flags: u32, bytes: &[u8]) -> [u32; 8] {
    if bytes.len() <= CHUNK_LEN {
        return hash_chunk(&key, base_flags, bytes, 0, bytes.len(), 0, true);
    }

    let mut stack = [[0u32; 8]; 54];
    let mut stack_len = 0usize;
    let mut chunk_counter = 0u64;
    let mut offset = 0usize;

    while offset < bytes.len() {
        let rem = bytes.len() - offset;
        let take = if rem > CHUNK_LEN { CHUNK_LEN } else { rem };
        let is_last_chunk = offset + take == bytes.len();
        let mut cv = hash_chunk(&key, base_flags, bytes, offset, take, chunk_counter, false);
        offset += take;
        chunk_counter += 1;

        if !is_last_chunk {
            let mut total = chunk_counter;
            while (total & 1) == 0 {
                stack_len -= 1;
                let left = stack[stack_len];
                let pw = parent_words(left, cv);
                cv = first_8_words(compress(
                    &key,
                    &pw,
                    0,
                    BLOCK_LEN as u32,
                    base_flags | PARENT,
                ));
                total >>= 1;
            }
            stack[stack_len] = cv;
            stack_len += 1;
        } else {
            // Final chunk: fold every remaining left subtree CV; only the very last parent carries ROOT.
            while stack_len > 0 {
                stack_len -= 1;
                let left = stack[stack_len];
                let pw = parent_words(left, cv);
                let mut flags = base_flags | PARENT;
                if stack_len == 0 {
                    flags |= ROOT;
                }
                cv = first_8_words(compress(&key, &pw, 0, BLOCK_LEN as u32, flags));
            }
            return cv;
        }
    }

    unreachable!()
}

/// Compute a 256-bit BLAKE3 digest of `bytes` (supports compile-time `const` evaluation).
#[must_use]
pub const fn blake3_256(bytes: &[u8]) -> [u8; 32] {
    words_to_bytes_32(hash_with_key(IV, 0, bytes))
}

/// Derive an 8-word BLAKE3 context chaining value for `derive_key` mode at compile time.
#[must_use]
pub const fn derive_key_cv(context: &str) -> [u32; 8] {
    hash_with_key(IV, DERIVE_KEY_CONTEXT, context.as_bytes())
}

/// Compute a 256-bit BLAKE3 `derive_key` digest from an already-derived context chaining value.
#[must_use]
pub const fn derive_key_256_from_cv(context_cv: [u32; 8], material: &[u8]) -> [u8; 32] {
    words_to_bytes_32(hash_with_key(context_cv, DERIVE_KEY_MATERIAL, material))
}

/// Compute a 256-bit BLAKE3 `derive_key` digest for `context` and `material`.
#[must_use]
pub const fn derive_key_256(context: &str, material: &[u8]) -> [u8; 32] {
    let cv = derive_key_cv(context);
    derive_key_256_from_cv(cv, material)
}

/// Compute a 128-bit domain-separated BLAKE3 tag `(lo, hi)` over four 64-bit little-endian words,
/// matching the first 16 bytes of `derive_key_256_from_cv(context_cv, &[a, b, c, d].to_le_bytes())`.
#[must_use]
pub const fn blake3_tag_128(context_cv: [u32; 8], a: u64, b: u64, c: u64, d: u64) -> (u64, u64) {
    let block = [
        a as u32,
        (a >> 32) as u32,
        b as u32,
        (b >> 32) as u32,
        c as u32,
        (c >> 32) as u32,
        d as u32,
        (d >> 32) as u32,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
    ];
    let out = compress(
        &context_cv,
        &block,
        0,
        32,
        DERIVE_KEY_MATERIAL | CHUNK_START | CHUNK_END | ROOT,
    );
    let lo = (out[0] as u64) | ((out[1] as u64) << 32);
    let hi = (out[2] as u64) | ((out[3] as u64) << 32);
    (lo, hi)
}

/// Streaming zero-allocation BLAKE3 hasher for runtime inputs composed from multiple slices
/// (e.g. hashing structural field lists or guest source contracts without concatenating).
#[derive(Clone, Debug)]
pub struct Blake3Hasher {
    key: [u32; 8],
    base_flags: u32,
    chunk_cv: [u32; 8],
    chunk_counter: u64,
    chunk_blocks: u8,
    block: [u8; BLOCK_LEN],
    block_len: usize,
    stack: [[u32; 8]; 54],
    stack_len: usize,
}

impl Blake3Hasher {
    /// Create a standard unkeyed BLAKE3 hasher.
    #[must_use]
    pub const fn new() -> Self {
        Self::new_internal(IV, 0)
    }

    /// Create a `derive_key` BLAKE3 hasher from a compile-time context chaining value.
    #[must_use]
    pub const fn new_derive_key_from_cv(context_cv: [u32; 8]) -> Self {
        Self::new_internal(context_cv, DERIVE_KEY_MATERIAL)
    }

    /// Create a `derive_key` BLAKE3 hasher for `context`.
    #[must_use]
    pub const fn new_derive_key(context: &str) -> Self {
        Self::new_derive_key_from_cv(derive_key_cv(context))
    }

    const fn new_internal(key: [u32; 8], base_flags: u32) -> Self {
        Self {
            key,
            base_flags,
            chunk_cv: key,
            chunk_counter: 0,
            chunk_blocks: 0,
            block: [0u8; BLOCK_LEN],
            block_len: 0,
            stack: [[0u32; 8]; 54],
            stack_len: 0,
        }
    }

    /// Absorb `input` bytes into the hasher.
    pub fn update(&mut self, mut input: &[u8]) {
        while !input.is_empty() {
            if self.chunk_len() == CHUNK_LEN {
                let cv = self.finalize_current_chunk(false);
                self.push_chunk_cv(cv);
                self.chunk_cv = self.key;
                self.chunk_counter += 1;
                self.chunk_blocks = 0;
                self.block_len = 0;
            }

            if self.block_len == BLOCK_LEN {
                let words = load_block_words(&self.block, 0, BLOCK_LEN);
                let mut flags = self.base_flags;
                if self.chunk_blocks == 0 {
                    flags |= CHUNK_START;
                }
                self.chunk_cv = first_8_words(compress(
                    &self.chunk_cv,
                    &words,
                    self.chunk_counter,
                    BLOCK_LEN as u32,
                    flags,
                ));
                self.chunk_blocks += 1;
                self.block_len = 0;
            }

            let want = BLOCK_LEN - self.block_len;
            let take = want.min(input.len());
            self.block[self.block_len..self.block_len + take].copy_from_slice(&input[..take]);
            self.block_len += take;
            input = &input[take..];
        }
    }

    /// Absorb a `u64` in little-endian byte order.
    pub fn update_u64(&mut self, v: u64) {
        self.update(&v.to_le_bytes());
    }

    /// Absorb a length-prefixed byte slice so adjacent fields can never collide.
    pub fn update_delimited(&mut self, bytes: &[u8]) {
        self.update_u64(bytes.len() as u64);
        self.update(bytes);
    }

    /// Finalize into a 256-bit digest without mutating the hasher state.
    #[must_use]
    pub fn finalize(&self) -> [u8; 32] {
        if self.stack_len == 0 {
            return words_to_bytes_32(self.finalize_current_chunk(true));
        }
        let mut cv = self.finalize_current_chunk(false);
        let mut idx = self.stack_len;
        while idx > 0 {
            idx -= 1;
            let left = self.stack[idx];
            let pw = parent_words(left, cv);
            let mut flags = self.base_flags | PARENT;
            if idx == 0 {
                flags |= ROOT;
            }
            cv = first_8_words(compress(&self.key, &pw, 0, BLOCK_LEN as u32, flags));
        }
        words_to_bytes_32(cv)
    }

    /// Finalize into the leading 128-bit `(lo, hi)` pair.
    #[must_use]
    pub fn finalize_128(&self) -> (u64, u64) {
        let digest = self.finalize();
        let lo = u64::from_le_bytes([
            digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
        ]);
        let hi = u64::from_le_bytes([
            digest[8], digest[9], digest[10], digest[11], digest[12], digest[13], digest[14],
            digest[15],
        ]);
        (lo, hi)
    }

    fn chunk_len(&self) -> usize {
        (self.chunk_blocks as usize) * BLOCK_LEN + self.block_len
    }

    fn finalize_current_chunk(&self, is_root: bool) -> [u32; 8] {
        let words = load_block_words(&self.block, 0, self.block_len);
        let mut flags = self.base_flags | CHUNK_END;
        if self.chunk_blocks == 0 {
            flags |= CHUNK_START;
        }
        if is_root {
            flags |= ROOT;
        }
        first_8_words(compress(
            &self.chunk_cv,
            &words,
            self.chunk_counter,
            self.block_len as u32,
            flags,
        ))
    }

    fn push_chunk_cv(&mut self, mut cv: [u32; 8]) {
        let mut total = self.chunk_counter + 1;
        while (total & 1) == 0 {
            self.stack_len -= 1;
            let left = self.stack[self.stack_len];
            let pw = parent_words(left, cv);
            cv = first_8_words(compress(
                &self.key,
                &pw,
                0,
                BLOCK_LEN as u32,
                self.base_flags | PARENT,
            ));
            total >>= 1;
        }
        self.stack[self.stack_len] = cv;
        self.stack_len += 1;
    }
}

impl Default for Blake3Hasher {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        let mut s = String::with_capacity(bytes.len() * 2);
        for &b in bytes {
            use core::fmt::Write as _;
            let _ = write!(&mut s, "{b:02x}");
        }
        s
    }

    fn seq_bytes(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    #[test]
    fn official_blake3_test_vectors_match_const_and_streaming() {
        // Official BLAKE3 test vectors (test_vectors.json: 0, 1, 63, 64, 65, 1024, 1025, 2048, 3072).
        let cases: &[(usize, &str)] = &[
            (
                0,
                "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262",
            ),
            (
                1,
                "2d3adedff11b61f14c886e35afa036736dcd87a74d27b5c1510225d0f592e213",
            ),
            (
                63,
                "e9bc37a594daad83be9470df7f7b3798297c3d834ce80ba85d6e207627b7db7b",
            ),
            (
                64,
                "4eed7141ea4a5cd4b788606bd23f46e212af9cacebacdc7d1f4c6dc7f2511b98",
            ),
            (
                65,
                "de1e5fa0be70df6d2be8fffd0e99ceaa8eb6e8c93a63f2d8d1c30ecb6b263dee",
            ),
            (
                1023,
                "10108970eeda3eb932baac1428c7a2163b0e924c9a9e25b35bba72b28f70bd11",
            ),
            (
                1024,
                "42214739f095a406f3fc83deb889744ac00df831c10daa55189b5d121c855af7",
            ),
            (
                1025,
                "d00278ae47eb27b34faecf67b4fe263f82d5412916c1ffd97c8cb7fb814b8444",
            ),
            (
                2048,
                "e776b6028c7cd22a4d0ba182a8bf62205d2ef576467e838ed6f2529b85fba24a",
            ),
            (
                3072,
                "b98cb0ff3623be03326b373de6b9095218513e64f1ee2edd2525c7ad1e5cffd2",
            ),
            (
                4096,
                "015094013f57a5277b59d8475c0501042c0b642e531b0a1c8f58d2163229e969",
            ),
            (
                65536,
                "68d647e619a930e7b1082f74f334b0c65a315725569bdc123f0ee11881717bfe",
            ),
        ];

        for &(len, expected) in cases {
            let data = seq_bytes(len);
            assert_eq!(hex(&blake3_256(&data)), expected, "oneshot len={len}");

            let mut h = Blake3Hasher::new();
            // Feed in irregular slices to exercise chunk/block boundary transitions.
            let mut pos = 0;
            let mut step = 1;
            while pos < data.len() {
                let end = (pos + step).min(data.len());
                h.update(&data[pos..end]);
                pos = end;
                step = (step * 7) % 131 + 1;
            }
            assert_eq!(hex(&h.finalize()), expected, "streaming len={len}");
        }
    }

    #[test]
    fn official_blake3_derive_key_and_tag_128_match() {
        // Official BLAKE3 test vector for derive_key("BLAKE3 2019-12-27 16:29:52 test vectors context", seq_bytes(len)).
        let ctx = "BLAKE3 2019-12-27 16:29:52 test vectors context";
        let cases: &[(usize, &str)] = &[
            (
                0,
                "2cc39783c223154fea8dfb7c1b1660f2ac2dcbd1c1de8277b0b0dd39b7e50d7d",
            ),
            (
                16384,
                "160e18b5878cd0df1c3af85eb25a0db5344d43a6fbd7a8ef4ed98d0714c3f7e1",
            ),
        ];
        for &(len, expected) in cases {
            let data = seq_bytes(len);
            assert_eq!(
                hex(&derive_key_256(ctx, &data)),
                expected,
                "derive_key oneshot len={len}"
            );
            let mut h = Blake3Hasher::new_derive_key(ctx);
            h.update(&data);
            assert_eq!(
                hex(&h.finalize()),
                expected,
                "derive_key streaming len={len}"
            );
        }

        // Cross-check blake3_tag_128 against the first 16 bytes of derive_key_256 on 4 LE u64 words.
        let (a, b, c, d): (u64, u64, u64, u64) = (
            0x0123_4567_89AB_CDEF,
            0xFEDC_BA98_7654_3210,
            0x1111_2222_3333_4444,
            0x5555_6666_7777_8888,
        );
        let mut mat = [0u8; 32];
        mat[0..8].copy_from_slice(&a.to_le_bytes());
        mat[8..16].copy_from_slice(&b.to_le_bytes());
        mat[16..24].copy_from_slice(&c.to_le_bytes());
        mat[24..32].copy_from_slice(&d.to_le_bytes());
        let full = derive_key_256(ctx, &mat);
        let cv = derive_key_cv(ctx);
        let (lo, hi) = blake3_tag_128(cv, a, b, c, d);
        let mut tag_bytes = [0u8; 16];
        tag_bytes[0..8].copy_from_slice(&lo.to_le_bytes());
        tag_bytes[8..16].copy_from_slice(&hi.to_le_bytes());
        assert_eq!(tag_bytes, full[..16]);
    }
}
