//! 128-bit BLAKE3 nominal + structural ABI digests ([`AbiDigest`]) and 256-bit
//! location-independent export tokens ([`FnToken`]).
//!
//! Adapted from the hot-reload ABI binding model in `anomalyco/blood` (`std/hot.blood`, MIT):
//! a reload can keep the same nominal declaration while changing its fields, and distinct
//! declarations can share identical field layouts. Binding both nominal and structural
//! identities under domain-separated BLAKE3 keys rejects both failure modes with 128-bit
//! collision resistance.

use core::fmt;

use crate::blake3::{blake3_tag_128, derive_key_256_from_cv, derive_key_cv, Blake3Hasher};

const NOMINAL_DOMAIN_CV: [u32; 8] = derive_key_cv("glyph3d.abi.nominal.v1");
const STRUCTURAL_DOMAIN_CV: [u32; 8] = derive_key_cv("glyph3d.abi.structural.v1");
const BIND_DOMAIN_CV: [u32; 8] = derive_key_cv("glyph3d.abi.tag.v1");
const FN_TOKEN_DOMAIN_CV: [u32; 8] = derive_key_cv("glyph3d.abi.fn_token.v1");

const fn le_u64(bytes: &[u8; 32], offset: usize) -> u64 {
    u64::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
        bytes[offset + 4],
        bytes[offset + 5],
        bytes[offset + 6],
        bytes[offset + 7],
    ])
}

/// 128-bit C-ABI-safe BLAKE3 digest binding nominal type/contract identity to structural layout.
#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct AbiDigest {
    pub lo: u64,
    pub hi: u64,
}

impl AbiDigest {
    /// All-zero sentinel digest (never equal to any valid domain-separated contract digest).
    pub const ZERO: Self = Self { lo: 0, hi: 0 };

    /// Construct directly from little-endian 64-bit halves.
    #[must_use]
    pub const fn from_words(lo: u64, hi: u64) -> Self {
        Self { lo, hi }
    }

    /// Construct from 16 little-endian bytes.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        let lo = u64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]);
        let hi = u64::from_le_bytes([
            bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
        ]);
        Self { lo, hi }
    }

    /// Convert to 16 little-endian bytes.
    #[must_use]
    pub const fn to_bytes(self) -> [u8; 16] {
        let lo = self.lo.to_le_bytes();
        let hi = self.hi.to_le_bytes();
        [
            lo[0], lo[1], lo[2], lo[3], lo[4], lo[5], lo[6], lo[7], hi[0], hi[1], hi[2], hi[3],
            hi[4], hi[5], hi[6], hi[7],
        ]
    }

    /// True if all 128 bits are zero.
    #[must_use]
    pub const fn is_zero(self) -> bool {
        self.lo == 0 && self.hi == 0
    }

    /// Derive a 128-bit nominal identity digest from a qualified declaration/contract name.
    #[must_use]
    pub const fn nominal(qualified_name: &str) -> Self {
        let d = derive_key_256_from_cv(NOMINAL_DOMAIN_CV, qualified_name.as_bytes());
        Self {
            lo: le_u64(&d, 0),
            hi: le_u64(&d, 8),
        }
    }

    /// Derive a 128-bit structural identity digest from a canonical schema description.
    #[must_use]
    pub const fn structural(schema: &str) -> Self {
        let d = derive_key_256_from_cv(STRUCTURAL_DOMAIN_CV, schema.as_bytes());
        Self {
            lo: le_u64(&d, 0),
            hi: le_u64(&d, 8),
        }
    }

    /// Bind a nominal identity and a structural identity into one 128-bit ABI tag using
    /// domain-separated BLAKE3 (`glyph3d.abi.tag.v1`).
    #[must_use]
    pub const fn bind(nominal: Self, structural: Self) -> Self {
        let (lo, hi) = blake3_tag_128(
            BIND_DOMAIN_CV,
            nominal.lo,
            nominal.hi,
            structural.lo,
            structural.hi,
        );
        Self { lo, hi }
    }

    /// Compile-time helper binding `nominal_name` and `structural_schema` into one 128-bit digest.
    #[must_use]
    pub const fn for_contract(nominal_name: &str, structural_schema: &str) -> Self {
        Self::bind(
            Self::nominal(nominal_name),
            Self::structural(structural_schema),
        )
    }

    /// Runtime helper binding `nominal_name` to `(size, align, fields_schema)` so layout shifts
    /// or field edits flip the resulting 128-bit digest.
    #[must_use]
    pub fn for_struct_layout(
        nominal_name: &str,
        size: usize,
        align: usize,
        fields_schema: &str,
    ) -> Self {
        let mut h = AbiSchemaHasher::new();
        h.layout(nominal_name, size, align);
        h.tag(fields_schema);
        h.finish_bound(nominal_name)
    }

    /// Format as 32 lowercase hexadecimal characters.
    #[must_use]
    pub fn to_hex(self) -> String {
        let mut out = String::with_capacity(32);
        for b in self.to_bytes() {
            use core::fmt::Write as _;
            let _ = write!(&mut out, "{b:02x}");
        }
        out
    }
}

impl fmt::Display for AbiDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for b in self.to_bytes() {
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for AbiDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AbiDigest({self})")
    }
}

/// Zero-allocation incremental builder for structural ABI digests.
///
/// Every token is length-delimited so adjacent fields or concatenated strings can never collide.
#[derive(Clone, Debug)]
pub struct AbiSchemaHasher {
    hasher: Blake3Hasher,
}

impl AbiSchemaHasher {
    /// Start hashing a structural ABI description under `glyph3d.abi.structural.v1`.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            hasher: Blake3Hasher::new_derive_key_from_cv(STRUCTURAL_DOMAIN_CV),
        }
    }

    /// Record a type's compile-time or declared `(name, size, align)`.
    pub fn layout(&mut self, name: &str, size: usize, align: usize) -> &mut Self {
        self.hasher.update(b"L");
        self.hasher.update_delimited(name.as_bytes());
        self.hasher.update_u64(size as u64);
        self.hasher.update_u64(align as u64);
        self
    }

    /// Record a single struct field `(name, type_repr)`.
    pub fn field(&mut self, name: &str, type_repr: &str) -> &mut Self {
        self.hasher.update(b"F");
        self.hasher.update_delimited(name.as_bytes());
        self.hasher.update_delimited(type_repr.as_bytes());
        self
    }

    /// Record an arbitrary version/repr/opcode tag string.
    pub fn tag(&mut self, tag: &str) -> &mut Self {
        self.hasher.update(b"T");
        self.hasher.update_delimited(tag.as_bytes());
        self
    }

    /// Record a scalar `u64` constant (e.g. wire version or opcode).
    pub fn scalar(&mut self, value: u64) -> &mut Self {
        self.hasher.update(b"S");
        self.hasher.update_u64(value);
        self
    }

    /// Finalize the structural component alone.
    #[must_use]
    pub fn finish_structural(&self) -> AbiDigest {
        let (lo, hi) = self.hasher.finalize_128();
        AbiDigest { lo, hi }
    }

    /// Finalize the structural component and bind it to `nominal_name`.
    #[must_use]
    pub fn finish_bound(&self, nominal_name: &str) -> AbiDigest {
        AbiDigest::bind(AbiDigest::nominal(nominal_name), self.finish_structural())
    }
}

impl Default for AbiSchemaHasher {
    fn default() -> Self {
        Self::new()
    }
}

/// 256-bit location-independent export token derived solely from a qualified export path
/// (e.g. `"glyph_plugin_abi::ui_chrome::title_bar"`).
///
/// Contains no code pointers, symbol indices, or link order: across hot-reload generations,
/// a preserved export keeps the exact same [`FnToken`], while renamed or removed exports
/// deterministically miss lookup.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct FnToken {
    words: [u64; 4],
}

impl FnToken {
    /// Derive a stable 256-bit export token from `qualified_export` at compile time.
    #[must_use]
    pub const fn of(qualified_export: &str) -> Self {
        let d = derive_key_256_from_cv(FN_TOKEN_DOMAIN_CV, qualified_export.as_bytes());
        Self {
            words: [le_u64(&d, 0), le_u64(&d, 8), le_u64(&d, 16), le_u64(&d, 24)],
        }
    }

    /// Convert to 32 little-endian bytes.
    #[must_use]
    pub const fn to_bytes(self) -> [u8; 32] {
        let a = self.words[0].to_le_bytes();
        let b = self.words[1].to_le_bytes();
        let c = self.words[2].to_le_bytes();
        let d = self.words[3].to_le_bytes();
        [
            a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], b[0], b[1], b[2], b[3], b[4], b[5],
            b[6], b[7], c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7], d[0], d[1], d[2], d[3],
            d[4], d[5], d[6], d[7],
        ]
    }

    /// Format as 64 lowercase hexadecimal characters.
    #[must_use]
    pub fn to_hex(self) -> String {
        let mut out = String::with_capacity(64);
        for b in self.to_bytes() {
            use core::fmt::Write as _;
            let _ = write!(&mut out, "{b:02x}");
        }
        out
    }
}

impl fmt::Display for FnToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for b in self.to_bytes() {
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for FnToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FnToken({self})")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abi_digest_distinguishes_nominal_and_structural_changes() {
        const A_V1: AbiDigest = AbiDigest::for_contract("mod::Alpha", "x:u64,y:u32");
        const A_V2: AbiDigest = AbiDigest::for_contract("mod::Alpha", "x:u64,y:u64");
        const B_V1: AbiDigest = AbiDigest::for_contract("mod::Beta", "x:u64,y:u32");

        assert!(!A_V1.is_zero());
        assert_ne!(A_V1, A_V2, "same nominal + drifted fields must differ");
        assert_ne!(A_V1, B_V1, "same fields + distinct nominal must differ");
        assert_ne!(A_V2, B_V1);

        assert_eq!(AbiDigest::from_bytes(A_V1.to_bytes()), A_V1);
        assert_eq!(A_V1.to_hex().len(), 32);
        assert_eq!(format!("{A_V1}"), A_V1.to_hex());
    }

    #[test]
    fn schema_hasher_prevents_boundary_concatenation_collisions() {
        let mut h1 = AbiSchemaHasher::new();
        h1.field("ab", "cd");
        let mut h2 = AbiSchemaHasher::new();
        h2.field("a", "bcd");
        assert_ne!(h1.finish_bound("S"), h2.finish_bound("S"));

        let d1 = AbiDigest::for_struct_layout("State", 16, 8, "a:u64;b:u64");
        let d2 = AbiDigest::for_struct_layout("State", 16, 4, "a:u64;b:u64");
        assert_ne!(d1, d2, "alignment drift must flip digest");
    }

    #[test]
    fn fn_token_is_stable_and_distinct() {
        const T1: FnToken = FnToken::of("glyph_plugin_abi::ui_chrome::title_bar");
        const T2: FnToken = FnToken::of("glyph_plugin_abi::ui_chrome::title_bar");
        const T3: FnToken = FnToken::of("glyph_plugin_abi::ui_chrome::minimap");
        assert_eq!(T1, T2);
        assert_ne!(T1, T3);
        assert_eq!(T1.to_hex().len(), 64);
        assert_eq!(format!("{T1}"), T1.to_hex());
    }
}
