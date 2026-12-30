//! Public value types, error definitions, internal constants, and cached `cmap` tables
//! for [`super::FontAtlas`].

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};

use skrifa::instance::NormalizedCoord;
use skrifa::raw::ReadError;
use skrifa::{FontRef, MetadataProvider};

use crate::encode::CompositePart;
use crate::families::Variation;
use crate::metrics::FontExtents;

/// Vertical gap between a base glyph's ink and a mark placed above or below it, in ems
/// (matches `MARK_GAP = 1 / 16` in `FontChain.js` and HarfBuzz's fallback mark positioning).
pub(super) const MARK_GAP_EM: f64 = 1.0 / 16.0;

/// Dense per-slot kind tag stored in [`super::slots::SlotTable::modes`] for O(1) bitmap/sprite/ink
/// checks.
pub(super) const SLOT_MODE_OTHER: u8 = 0;
pub(super) const SLOT_MODE_BITMAP: u8 = 1;
pub(super) const SLOT_MODE_SPRITE: u8 = 2;
pub(super) const SLOT_MODE_INK: u8 = 3;

/// First codepoint of the direct-indexed box-drawing + block-elements sprite LUT
/// (`U+2500..=U+259F`).
pub(super) const SPRITE_LUT_BASE: u32 = 0x2500;
/// Number of codepoints covered by [`super::resolve::LookupCaches::sprite_lut`]
/// (`U+2500..=U+259F`, 160 entries).
pub(super) const SPRITE_LUT_LEN: usize = 160;

/// Process-wide monotonic counter for [`super::FontAtlas::routing_epoch`], advancing on every
/// atlas load and emoji-source swap so external shaping caches invalidate automatically.
static NEXT_ROUTING_EPOCH: AtomicU64 = AtomicU64::new(1);

#[inline]
pub(super) fn next_routing_epoch() -> u64 {
    NEXT_ROUTING_EPOCH.fetch_add(1, Ordering::Relaxed)
}

/// Dense atlas slot id. Slot `0` ([`crate::constants::BLANK_SLOT`]) is reserved for the blank/missing cell.
pub type Slot = u32;

/// Handle identifying a font family within a [`super::FontAtlas`].
/// `FamilyId(0)` is always the default family.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct FamilyId(pub usize);

/// Which of a family's four faces draws a glyph.
///
/// Bit layout matches `term_cells::Face` (bit 0 = bold, bit 1 = italic).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum Face {
    #[default]
    Regular = 0,
    Bold = 1,
    Italic = 2,
    BoldItalic = 3,
}

impl Face {
    /// Convert the 2-bit face index (`0..=3`: bit 0 bold, bit 1 italic) into a [`Face`].
    pub const fn from_bits(bits: u8) -> Self {
        match bits & 3 {
            0 => Self::Regular,
            1 => Self::Bold,
            2 => Self::Italic,
            _ => Self::BoldItalic,
        }
    }

    /// Array index `0..4`.
    #[inline]
    pub const fn as_index(self) -> usize {
        self as usize
    }
}

/// Result of resolving a [`term_cells::Cell`] for the cell renderer
/// ([`super::FontAtlas::resolve_cell`]).
#[cfg(feature = "term-cells")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedCell {
    /// Atlas slot id (`BLANK_SLOT` / `0` for blank, space, uncovered, or trailing wide cells).
    pub slot: Slot,
    /// Terminal columns spanned by this cell (`0` = trailing half of a wide character,
    /// `1` = normal cell, `2` = wide character / wide emoji).
    pub span_cols: u8,
}

/// How [`super::FontAtlas`] handles a genuinely uncovered printable codepoint (after sprites,
/// primary family, bundled fallbacks, attached [`crate::emoji::EmojiSource`], and optional OS
/// script fallback).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum MissingGlyphPolicy {
    /// Return [`crate::constants::BLANK_SLOT`] (`0`) for uncovered codepoints (default on raw
    /// [`super::FontAtlas::load`]).
    #[default]
    Blank,
    /// Return the `U+FFFD` replacement glyph slot so missing printable glyphs render visibly
    /// as tofu instead of invisible holes. Whitespace, control characters, zero-width
    /// joiners/format chars, variation selectors, and combining marks still resolve to
    /// [`crate::constants::BLANK_SLOT`].
    ReplacementChar,
}

/// One shaped grapheme cluster produced by [`super::FontAtlas::resolve_text`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedTextGlyph {
    /// Atlas slot id (always non-zero; blank/whitespace clusters advance `col_offset` without
    /// emitting an entry).
    pub slot: Slot,
    /// Starting display column offset from the start of the text run (0-based).
    pub col_offset: u32,
    /// Monospace display columns spanned by this cluster (`1` for narrow, `2` for wide CJK/emoji).
    pub span_cols: u8,
    /// True when `slot` is a colour-emoji bitmap slot (`GLYPH_MODE_BITMAP`).
    pub is_bitmap: bool,
    /// True when `slot` is a generated terminal cell sprite (`GLYPH_MODE_SPRITE`).
    pub is_sprite: bool,
}

/// Errors produced when loading or configuring a [`super::FontAtlas`].
#[derive(Debug)]
pub enum FontError {
    /// No fonts were provided to [`super::FontAtlas::load`].
    EmptyChain,
    /// Duplicate family identifier in the chain.
    DuplicateFamily(String),
    /// Requested font family is neither bundled nor installed on the system.
    FamilyNotFound(String),
    /// Failed to read a font file from disk.
    Io {
        name: String,
        source: std::io::Error,
    },
    /// Failed to parse font bytes with `skrifa`.
    Parse { name: String, error: ReadError },
    /// A face specified neither a file/bytes source nor variation axes.
    EmptyFaceSpec { name: String },
    /// Requested variation axis does not exist on the font (or the font is not variable).
    UnknownAxis {
        name: String,
        tag: String,
        available: Vec<String>,
    },
    /// Requested variation value lies outside the axis's `[min, max]` range or is not finite.
    AxisOutOfRange {
        name: String,
        tag: String,
        value: f32,
        min: f32,
        max: f32,
    },
}

impl fmt::Display for FontError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyChain => write!(f, "font chain has no fonts"),
            Self::DuplicateFamily(id) => {
                write!(
                    f,
                    "duplicate font family '{id}' (a family has one primary font)"
                )
            }
            Self::FamilyNotFound(name) => {
                write!(f, "font family '{name}' is not installed")
            }
            Self::Io { name, source } => write!(f, "failed to read font '{name}': {source}"),
            Self::Parse { name, error } => write!(f, "failed to parse font '{name}': {error}"),
            Self::EmptyFaceSpec { name } => {
                write!(
                    f,
                    "face '{name}' must provide a font source or variation axes"
                )
            }
            Self::UnknownAxis {
                name,
                tag,
                available,
            } => {
                if available.is_empty() {
                    write!(f, "font '{name}' has no '{tag}' axis (not a variable font)")
                } else {
                    write!(
                        f,
                        "font '{name}' has no '{tag}' axis (available: {})",
                        available.join(", ")
                    )
                }
            }
            Self::AxisOutOfRange {
                name,
                tag,
                value,
                min,
                max,
            } => {
                write!(
                    f,
                    "font '{name}': {tag} = {value} is outside axis range [{min}, {max}]"
                )
            }
        }
    }
}

impl std::error::Error for FontError {}

/// Provenance of a font-encoded slot (for diagnostics and tests).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlotInfo {
    /// Index into the loaded font list (listed fonts first, then face fonts).
    pub font_index: usize,
    /// Human-readable font name (e.g. `"Monaspace Neon Bold"`).
    pub font_name: String,
    /// Per-font glyph index (`gid`).
    pub glyph_id: u16,
    /// Glyph name from the font's `post`/CFF table, if present.
    pub glyph_name: Option<String>,
}

/// Read-only view of a loaded font face inside [`super::FontAtlas`], borrowing directly from
/// the atlas's `OnceLock`-cached backing bytes and variation coordinates for zero-copy external
/// shaping (`ShaperFontSource`).
#[derive(Clone, Copy, Debug)]
pub struct FontFaceData<'a> {
    /// Stable font index inside the owning [`super::FontAtlas`].
    pub font_index: usize,
    /// Human-readable font name (e.g. `"Monaspace Neon Bold"`).
    pub name: &'a str,
    /// Borrowed raw TrueType / OpenType file bytes.
    pub font_bytes: &'a [u8],
    /// Face index inside a `.ttc` / `.otc` collection (`0` for standalone fonts).
    pub face_index: u32,
    /// Pre-validated normalized OpenType variation coordinates (`F2Dot14`; empty for static fonts).
    pub normalized_coords: &'a [NormalizedCoord],
    /// User-space variation settings `(tag, value)` configured on this face.
    pub variations: &'a [Variation],
    /// Font units per em (`head.unitsPerEm`).
    pub units_per_em: u16,
    /// Vertical font extents in font units (`+Y` up from baseline).
    pub extents: FontExtents,
}

/// Classification of any allocated [`Slot`] in a [`super::FontAtlas`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SlotKind<'a> {
    /// Slot 0 (blank / missing cell).
    Blank,
    /// Single cell-normalized font glyph outline (`GLYPH_MODE_OUTLINE`, mode 0).
    Font(SlotInfo),
    /// Single ink-hull-normalized font glyph outline for shaped text (`GLYPH_MODE_INK`, mode 4).
    InkOutline(SlotInfo),
    /// Colour-emoji bitmap slot (mode 1) referencing a cell in the host's emoji sheet.
    Bitmap { cell: u32 },
    /// Generated cell sprite (mode 3), owned by `family`.
    Sprite { family: FamilyId, codepoint: u32 },
    /// Composite cluster outline (mode 0) built from a base and placed combining marks.
    Composite { parts: &'a [CompositePart] },
    /// Slot allocated by an external source via [`super::FontAtlas::allocate_slot`].
    External,
}

/// Compact, immutable codepoint → glyph-id table extracted once from a font's Unicode `cmap`
/// subtable so fallback probes and cache misses never re-parse `skrifa::FontRef`.
#[derive(Clone, Debug)]
struct CmapRange {
    start: u32,
    end: u32,
    start_gid: u16,
}

#[derive(Clone, Debug)]
pub(crate) struct CmapCache {
    /// Direct LUT for ASCII `0..128` (`0` = unmapped).
    ascii: [u16; 128],
    /// Sorted, non-overlapping contiguous `(codepoint, gid)` runs for `cp >= 128`.
    ranges: Vec<CmapRange>,
}

impl CmapCache {
    pub(crate) fn from_face(face: &FontRef<'_>) -> Self {
        let mut ascii = [0u16; 128];
        let mut non_ascii: Vec<(u32, u16)> = Vec::new();
        for (cp, gid) in face.charmap().mappings() {
            if char::from_u32(cp).is_none() {
                continue;
            }
            let Ok(gid16) = u16::try_from(gid.to_u32()) else {
                continue;
            };
            if gid16 == 0 {
                continue;
            }
            if cp < 128 {
                ascii[cp as usize] = gid16;
            } else {
                non_ascii.push((cp, gid16));
            }
        }
        non_ascii.sort_unstable();
        non_ascii.dedup();

        let mut ranges: Vec<CmapRange> = Vec::new();
        for (cp, gid) in non_ascii {
            if let Some(last) = ranges.last_mut() {
                if cp == last.end + 1 {
                    let delta = cp - last.start;
                    if delta <= u32::from(u16::MAX)
                        && last.start_gid.checked_add(delta as u16) == Some(gid)
                    {
                        last.end = cp;
                        continue;
                    }
                }
            }
            ranges.push(CmapRange {
                start: cp,
                end: cp,
                start_gid: gid,
            });
        }
        Self { ascii, ranges }
    }

    #[inline]
    pub(crate) fn get(&self, cp: u32) -> Option<u16> {
        if cp < 128 {
            let gid = self.ascii[cp as usize];
            return (gid != 0).then_some(gid);
        }
        let idx = self.ranges.partition_point(|r| r.end < cp);
        let r = self.ranges.get(idx)?;
        if cp >= r.start {
            let gid = r.start_gid + (cp - r.start) as u16;
            (gid != 0).then_some(gid)
        } else {
            None
        }
    }
}
