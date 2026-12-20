//! Runtime font chain and growable Slug atlas.
//!
//! Combines `FontChain` routing (families, bold/italic/bold-italic faces, variable-font
//! instances, shared fallback fonts, cell-generated terminal sprites, combining-mark composite
//! clusters, and optional colour-emoji bitmaps) with on-demand Slug curve encoding into a
//! growable [`SlugBuffer`].
//!
//! A [`Slot`] is a plain `u32` (slot 0 = blank). Cell sprites route before any font into
//! glyph-map mode `3` (`GLYPH_MODE_SPRITE`). Colour emoji routed through an attached
//! [`EmojiSource`] write `[0, 0, GLYPH_MODE_BITMAP (1), emoji_cell]` — the exact format
//! `assets/atlas/glyphmap.bin` and `glyph-compose`'s `stage_cells.wgsl` expect.

use std::collections::HashSet;
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use icu_normalizer::{ComposingNormalizer, DecomposingNormalizer};
#[cfg(feature = "term-cells")]
use term_cells::{attrs, Cell, Screen, CLUSTER_BASE};
use ttf_parser::{cmap::Format as CmapFormat, Face as TtfFace, GlyphId, PlatformId, Rect, Tag};

use crate::buffer::{DirtyUpdate, SlugBuffer, TextureBacking};
use crate::constants::{BLANK_SLOT, GLYPH_MODE_BITMAP, GLYPH_MODE_OUTLINE, GLYPH_MODE_SPRITE};
use crate::emoji::EmojiSource;
use crate::encode::{
    encode_composite_part_curves, encode_glyph, extract_raw_curves, CompositePart, Curve,
    PackedCurve,
};
use crate::families::{FaceSpec, FontSource, FontSpec, Variation};
use crate::fast_hash::{FxHashMap, FxHashSet};
use crate::metrics::{FamilyMetrics, FontExtents};
use crate::sprites::{encode_sprite, is_sprite_codepoint, SpriteMetrics};
use crate::text_run::{
    cluster_display_width, grapheme_clusters, is_blank_cluster, is_bmp_emoji_presentation,
    is_non_printing_or_zero_width,
};

/// Vertical gap between a base glyph's ink and a mark placed above or below it, in ems
/// (matches `MARK_GAP = 1 / 16` in `FontChain.js` and HarfBuzz's fallback mark positioning).
const MARK_GAP_EM: f64 = 1.0 / 16.0;

/// Dense per-slot kind tag stored in [`FontAtlas::slot_modes`] for O(1) bitmap/sprite checks.
const SLOT_MODE_OTHER: u8 = 0;
const SLOT_MODE_BITMAP: u8 = 1;
const SLOT_MODE_SPRITE: u8 = 2;

/// First codepoint of the direct-indexed box-drawing + block-elements sprite LUT (`U+2500..=U+259F`).
const SPRITE_LUT_BASE: u32 = 0x2500;
/// Number of codepoints covered by [`FontAtlas::sprite_lut`] (`U+2500..=U+259F`, 160 entries).
const SPRITE_LUT_LEN: usize = 160;

/// Process-wide monotonic counter for [`FontAtlas::routing_epoch`], advancing on every
/// atlas load and emoji-source swap so external shaping caches invalidate automatically.
static NEXT_ROUTING_EPOCH: AtomicU64 = AtomicU64::new(1);

#[inline]
fn next_routing_epoch() -> u64 {
    NEXT_ROUTING_EPOCH.fetch_add(1, Ordering::Relaxed)
}

/// Dense atlas slot id. Slot `0` ([`BLANK_SLOT`]) is reserved for the blank/missing cell.
pub type Slot = u32;

/// Handle identifying a font family within a [`FontAtlas`].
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

/// Result of resolving a [`term_cells::Cell`] for the cell renderer ([`FontAtlas::resolve_cell`]).
#[cfg(feature = "term-cells")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedCell {
    /// Atlas slot id (`BLANK_SLOT` / `0` for blank, space, uncovered, or trailing wide cells).
    pub slot: Slot,
    /// Terminal columns spanned by this cell (`0` = trailing half of a wide character,
    /// `1` = normal cell, `2` = wide character / wide emoji).
    pub span_cols: u8,
}

/// How [`FontAtlas`] handles a genuinely uncovered printable codepoint (after sprites,
/// primary family, bundled fallbacks, attached [`EmojiSource`], and optional OS script fallback).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum MissingGlyphPolicy {
    /// Return [`BLANK_SLOT`] (`0`) for uncovered codepoints (default on raw [`FontAtlas::load`]).
    #[default]
    Blank,
    /// Return the `U+FFFD` replacement glyph slot so missing printable glyphs render visibly
    /// as tofu instead of invisible holes. Whitespace, control characters, zero-width
    /// joiners/format chars, variation selectors, and combining marks still resolve to
    /// [`BLANK_SLOT`].
    ReplacementChar,
}

/// One shaped grapheme cluster produced by [`FontAtlas::resolve_text`].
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

/// Errors produced when loading or configuring a [`FontAtlas`].
#[derive(Debug)]
pub enum FontError {
    /// No fonts were provided to [`FontAtlas::load`].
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
    /// Failed to parse font bytes with `ttf-parser`.
    Parse {
        name: String,
        error: ttf_parser::FaceParsingError,
    },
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

/// Classification of any allocated [`Slot`] in a [`FontAtlas`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SlotKind<'a> {
    /// Slot 0 (blank / missing cell).
    Blank,
    /// Single font glyph outline (mode 0).
    Font(SlotInfo),
    /// Colour-emoji bitmap slot (mode 1) referencing a cell in the host's emoji sheet.
    Bitmap { cell: u32 },
    /// Generated cell sprite (mode 3), owned by `family`.
    Sprite { family: FamilyId, codepoint: u32 },
    /// Composite cluster outline (mode 0) built from a base and placed combining marks.
    Composite { parts: &'a [CompositePart] },
    /// Slot allocated by an external source via [`FontAtlas::allocate_slot`].
    External,
}

/// Compact, immutable codepoint → glyph-id table extracted once from a font's Unicode `cmap`
/// subtables so fallback probes and cache misses never re-parse `ttf_parser::Face`.
#[derive(Clone, Debug)]
struct CmapRange {
    start: u32,
    end: u32,
    start_gid: u16,
}

/// Select the single highest-priority Unicode `cmap` subtable of `face`
/// (preferring Format 12/13 full-repertoire over Format 4 BMP, and Windows over Unicode)
/// so large multi-platform fonts (especially CJK `.ttc` collections) are scanned once rather
/// than iterating duplicate Platform 0 + Platform 3 subtables.
fn best_unicode_cmap_subtable<'a>(face: &TtfFace<'a>) -> Option<ttf_parser::cmap::Subtable<'a>> {
    let cmap = face.tables().cmap?;
    cmap.subtables
        .into_iter()
        .filter(|st| {
            st.is_unicode()
                && !matches!(
                    st.format,
                    CmapFormat::UnicodeVariationSequences(_) | CmapFormat::MixedCoverage
                )
        })
        .max_by_key(|st| {
            let format_rank: u8 = match st.format {
                CmapFormat::SegmentedCoverage(_) => 4,
                CmapFormat::ManyToOneRangeMappings(_) => 3,
                CmapFormat::SegmentMappingToDeltaValues(_) => 2,
                _ => 1,
            };
            let platform_rank: u8 = match st.platform_id {
                PlatformId::Windows => 2,
                PlatformId::Unicode => 1,
                _ => 0,
            };
            (format_rank, platform_rank)
        })
}

#[derive(Clone, Debug)]
pub(crate) struct CmapCache {
    /// Direct LUT for ASCII `0..128` (`0` = unmapped).
    ascii: [u16; 128],
    /// Sorted, non-overlapping contiguous `(codepoint, gid)` runs for `cp >= 128`.
    ranges: Vec<CmapRange>,
}

impl CmapCache {
    pub(crate) fn from_face(face: &TtfFace<'_>) -> Self {
        let mut ascii = [0u16; 128];
        let mut non_ascii: Vec<(u32, u16)> = Vec::new();
        if let Some(subtable) = best_unicode_cmap_subtable(face) {
            subtable.codepoints(|cp| {
                if char::from_u32(cp).is_none() {
                    return;
                }
                let Some(gid) = subtable.glyph_index(cp) else {
                    return;
                };
                if gid.0 == 0 {
                    return;
                }
                if cp < 128 {
                    ascii[cp as usize] = gid.0;
                } else {
                    non_ascii.push((cp, gid.0));
                }
            });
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

struct LoadedFont {
    name: String,
    bytes: Arc<[u8]>,
    face_index: u32,
    /// Pre-validated `(Tag, value)` variation coordinates (applied without reallocating `Vec`/`String`).
    variation_tags: Vec<(Tag, f32)>,
    /// Cached Unicode `cmap` lookup table (shared via `Arc` across variable instances of one file).
    cmap: Arc<CmapCache>,
    upem: u16,
    extents: FontExtents,
    /// Index of the font whose bytes this one shares (`None` if it owns its own file).
    instance_of: Option<usize>,
    #[cfg(test)]
    parse_calls: std::sync::atomic::AtomicUsize,
}

impl LoadedFont {
    #[inline]
    fn glyph_id(&self, cp: u32) -> Option<u16> {
        self.cmap.get(cp)
    }

    /// Re-parse `self.bytes` and apply the already-validated variation coordinates with zero heap
    /// allocations (used only when encoding a new outline glyph or reading family metrics).
    #[inline]
    fn parse_face(&self) -> Option<TtfFace<'_>> {
        #[cfg(test)]
        self.parse_calls.fetch_add(1, Ordering::Relaxed);
        let mut face = TtfFace::parse(&self.bytes, self.face_index).ok()?;
        for &(tag, value) in &self.variation_tags {
            face.set_variation(tag, value);
        }
        Some(face)
    }
}

enum PendingFont {
    Upright(Box<FontSpec>),
    Face {
        face_spec: FaceSpec,
        include_line_gap: bool,
        line_height_scale: f64,
        upright_idx: usize,
    },
}

struct FontEntry {
    name: String,
    /// Face font indices `[regular, bold, italic, bold_italic]` (`None` when absent).
    faces: [Option<usize>; 4],
    pending: Option<PendingFont>,
    loaded: OnceLock<Option<LoadedFont>>,
}

impl FontEntry {
    fn eager(loaded: LoadedFont, idx: usize) -> Self {
        let name = loaded.name.clone();
        let cell = OnceLock::new();
        let _ = cell.set(Some(loaded));
        Self {
            name,
            faces: [Some(idx), None, None, None],
            pending: None,
            loaded: cell,
        }
    }

    fn lazy(name: String, idx: usize, pending: PendingFont) -> Self {
        Self {
            name,
            faces: [Some(idx), None, None, None],
            pending: Some(pending),
            loaded: OnceLock::new(),
        }
    }
}

struct Family {
    id: Option<String>,
    primary: usize,
    include_line_gap: bool,
    line_height_scale: f64,
    /// Ordered indices into `FontAtlas::fonts`: primary first, then shared fallbacks.
    route: Vec<usize>,
    metrics: OnceLock<FamilyMetrics>,
}

/// Runtime font chain and growable Slug atlas.
pub struct FontAtlas {
    fonts: Vec<FontEntry>,
    families: Vec<Family>,
    /// Ordered shared fallback font indices (bundled fallbacks + dynamically discovered OS
    /// script fallbacks), inherited automatically by every family including those added via
    /// [`Self::register_family`].
    shared_fallbacks: Vec<usize>,
    buffer: SlugBuffer,
    next_slot: Slot,
    /// Optional colour-emoji bitmap sheet index / callback.
    emoji_source: Option<Arc<dyn EmojiSource>>,
    /// When `true`, probe the host OS once on miss for an outline font covering a printable
    /// codepoint and append any found font to every family's fallback route.
    os_script_fallback: bool,
    /// Codepoints already probed via OS script fallback (including misses so uncovered chars
    /// never re-spawn a subprocess).
    os_fallback_probed: FxHashSet<u32>,
    /// `(path, face_index)` keys of fonts already loaded into `self.fonts` to avoid duplicate loads.
    os_fallback_loaded_keys: HashSet<(PathBuf, u32)>,
    /// Policy for genuinely uncovered printable codepoints.
    missing_glyph_policy: MissingGlyphPolicy,
    /// `(font_index, gid) -> Slot` for font-backed outline slots.
    slot_by_glyph: FxHashMap<(usize, u16), Slot>,
    /// `(family_idx, codepoint) -> Slot` for generated cell sprite slots (mode 3).
    sprite_by_key: FxHashMap<(usize, u32), Slot>,
    /// `emoji_cell -> Slot` deduplication for colour-emoji bitmap slots (mode 1).
    bitmap_by_cell: FxHashMap<u32, Slot>,
    /// `parts -> Slot` deduplication for composite clusters.
    composite_by_parts: FxHashMap<Vec<CompositePart>, Slot>,
    /// `(family_idx, face_bits, codepoint) -> Slot` fast cache (including `BLANK_SLOT` misses).
    lookup_cache: FxHashMap<(usize, u8, u32), Slot>,
    /// Direct-indexed ASCII LUT per `(family_idx * 4 + face_idx)` (`u32::MAX` = uncached).
    ascii_cache: Vec<[Slot; 128]>,
    /// Direct-indexed box-drawing & block-elements sprite LUT (`U+2500..=U+259F`) per `family_idx`
    /// (`u32::MAX` = uncached). Sprites ignore `Face`, so one 160-entry LUT serves all 4 faces.
    sprite_lut: Vec<[Slot; SPRITE_LUT_LEN]>,
    /// Flat per-`(family_idx * 4 + face_idx)` cluster cache (`cluster_text -> Slot`); avoids an
    /// outer hash lookup and enables zero-allocation `&str` lookups on cache hits.
    cluster_cache: Vec<FxHashMap<String, Slot>>,
    /// No slot at or above this is handed out any more ([`Self::freeze`]).
    frozen_from: Option<Slot>,
    /// Monotonic token incremented on every atlas construction and routing configuration change.
    routing_epoch: u64,
    /// Per-slot advance in em units (`advance_fu / em_height`), indexed by [`Slot`].
    /// Slot 0 (`BLANK_SLOT`) is `0.0`.
    slot_advances: Vec<f32>,
    /// Dense per-slot kind tag (`SLOT_MODE_OTHER / BITMAP / SPRITE`), indexed by [`Slot`].
    slot_modes: Vec<u8>,
    /// Per-slot provenance tables.
    slot_sources: FxHashMap<Slot, (usize, u16)>,
    sprite_sources: FxHashMap<Slot, (usize, u32)>,
    bitmap_sources: FxHashMap<Slot, u32>,
    composite_sources: FxHashMap<Slot, Vec<CompositePart>>,
}

impl FontAtlas {
    /// Load a font chain with default texture capacities (`CURVE_INITIAL_ROWS`, `MAP_INITIAL_ROWS`).
    pub fn load(specs: &[FontSpec]) -> Result<Self, FontError> {
        Self::load_with_initial_rows(
            specs,
            crate::constants::CURVE_INITIAL_ROWS,
            crate::constants::MAP_INITIAL_ROWS,
        )
    }

    /// Load a font chain with explicit initial curve/glyphmap row capacities.
    pub fn load_with_initial_rows(
        specs: &[FontSpec],
        curve_rows: u32,
        map_rows: u32,
    ) -> Result<Self, FontError> {
        if specs.is_empty() {
            return Err(FontError::EmptyChain);
        }

        let mut fonts: Vec<FontEntry> = Vec::with_capacity(specs.len() * 2);

        // Pass 1: register every listed font so its index equals its position in `specs`.
        // Eager specs load and validate immediately; lazy specs defer I/O + parsing until first use.
        for spec in specs {
            let idx = fonts.len();
            if spec.lazy {
                fonts.push(FontEntry::lazy(
                    spec.name.clone(),
                    idx,
                    PendingFont::Upright(Box::new(spec.clone())),
                ));
            } else {
                let bytes = load_source(&spec.name, &spec.source)?;
                let loaded = build_loaded_font(
                    spec.name.clone(),
                    bytes,
                    spec.face_index,
                    &spec.variations,
                    spec.include_line_gap,
                    spec.line_height_scale,
                    None,
                    None,
                )?;
                fonts.push(FontEntry::eager(loaded, idx));
            }
        }

        // Pass 2: register each listed font's bold / italic / bold-italic faces after all listed fonts.
        const FACE_SUFFIXES: [(Face, &str); 3] = [
            (Face::Bold, " Bold"),
            (Face::Italic, " Italic"),
            (Face::BoldItalic, " Bold Italic"),
        ];
        for (upright_idx, spec) in specs.iter().enumerate() {
            let face_specs = [&spec.bold, &spec.italic, &spec.bold_italic];
            for ((face_kind, suffix), maybe_face) in FACE_SUFFIXES.iter().zip(face_specs) {
                let Some(face_spec) = maybe_face else {
                    continue;
                };
                let face_name = format!("{}{}", spec.name, suffix);
                let idx = fonts.len();
                if spec.lazy {
                    fonts.push(FontEntry::lazy(
                        face_name,
                        idx,
                        PendingFont::Face {
                            face_spec: face_spec.clone(),
                            include_line_gap: spec.include_line_gap,
                            line_height_scale: spec.line_height_scale,
                            upright_idx,
                        },
                    ));
                } else {
                    let upright = fonts[upright_idx]
                        .loaded
                        .get()
                        .and_then(|o| o.as_ref())
                        .expect("eager upright font must be loaded");
                    let loaded = load_face_spec(
                        &face_name,
                        face_spec,
                        spec.include_line_gap,
                        spec.line_height_scale,
                        upright_idx,
                        upright,
                    )?;
                    fonts.push(FontEntry::eager(loaded, idx));
                }
                fonts[upright_idx].faces[face_kind.as_index()] = Some(idx);
            }
        }

        // Build families: default (listed font 0), then every other listed font that names a family.
        let fallbacks: Vec<usize> = specs
            .iter()
            .enumerate()
            .filter_map(|(i, s)| s.family.is_none().then_some(i))
            .collect();

        let make_family = |primary: usize,
                           id: Option<String>,
                           fonts: &[FontEntry]|
         -> Result<Family, FontError> {
            let mut route = Vec::with_capacity(1 + fallbacks.len());
            route.push(primary);
            for &fb in &fallbacks {
                if fb != primary {
                    route.push(fb);
                }
            }
            let include_gap = specs[primary].include_line_gap;
            let line_height_scale = specs[primary].line_height_scale;
            let metrics_cell = OnceLock::new();
            if let Some(Some(font)) = fonts[primary].loaded.get() {
                let face = font
                    .parse_face()
                    .expect("already-validated font bytes must re-parse");
                let m = FamilyMetrics::from_face_scaled(&face, include_gap, line_height_scale);
                let _ = metrics_cell.set(m);
            }
            Ok(Family {
                id,
                primary,
                include_line_gap: include_gap,
                line_height_scale,
                route,
                metrics: metrics_cell,
            })
        };

        let mut families = Vec::new();
        families.push(make_family(0, specs[0].family.clone(), &fonts)?);
        for (i, spec) in specs.iter().enumerate().skip(1) {
            let Some(ref id) = spec.family else {
                continue;
            };
            if families
                .iter()
                .any(|f| f.id.as_deref() == Some(id.as_str()))
            {
                return Err(FontError::DuplicateFamily(id.clone()));
            }
            families.push(make_family(i, Some(id.clone()), &fonts)?);
        }

        let mut os_fallback_loaded_keys = HashSet::new();
        for spec in specs {
            if let FontSource::Path(ref p) = spec.source {
                os_fallback_loaded_keys.insert((p.clone(), spec.face_index));
            }
        }

        let face_slots = families.len().saturating_mul(4);
        let ascii_cache = vec![[u32::MAX; 128]; face_slots];
        let sprite_lut = vec![[u32::MAX; SPRITE_LUT_LEN]; families.len()];
        let cluster_cache = (0..face_slots).map(|_| FxHashMap::default()).collect();
        Ok(Self {
            fonts,
            families,
            shared_fallbacks: fallbacks,
            buffer: SlugBuffer::with_initial_rows(curve_rows, map_rows),
            next_slot: 1,
            emoji_source: None,
            os_script_fallback: false,
            os_fallback_probed: FxHashSet::default(),
            os_fallback_loaded_keys,
            missing_glyph_policy: MissingGlyphPolicy::Blank,
            slot_by_glyph: FxHashMap::default(),
            sprite_by_key: FxHashMap::default(),
            bitmap_by_cell: FxHashMap::default(),
            composite_by_parts: FxHashMap::default(),
            lookup_cache: FxHashMap::default(),
            ascii_cache,
            sprite_lut,
            cluster_cache,
            frozen_from: None,
            routing_epoch: next_routing_epoch(),
            slot_advances: vec![0.0],
            slot_modes: vec![SLOT_MODE_OTHER],
            slot_sources: FxHashMap::default(),
            sprite_sources: FxHashMap::default(),
            bitmap_sources: FxHashMap::default(),
            composite_sources: FxHashMap::default(),
        })
    }

    /// Attach a colour-emoji bitmap source (builder style).
    pub fn with_emoji_source(mut self, source: impl EmojiSource + 'static) -> Self {
        self.set_emoji_source(Some(Arc::new(source)));
        self
    }

    /// Attach a shared colour-emoji bitmap source (builder style; accepts `Arc<T>` via coercion).
    pub fn with_shared_emoji_source(mut self, source: Arc<dyn EmojiSource>) -> Self {
        self.set_emoji_source(Some(source));
        self
    }

    /// Enable or disable zero-boot on-miss OS script fallback discovery (builder style).
    pub fn with_os_script_fallback(mut self, enabled: bool) -> Self {
        self.set_os_script_fallback(enabled);
        self
    }

    /// Enable or disable zero-boot on-miss OS script fallback discovery.
    ///
    /// Invalidates lookup caches and advances [`Self::routing_epoch`] when the flag changes.
    pub fn set_os_script_fallback(&mut self, enabled: bool) {
        if self.os_script_fallback != enabled {
            self.os_script_fallback = enabled;
            self.invalidate_routing_caches();
        }
    }

    /// Whether on-miss OS script fallback discovery is enabled.
    #[inline]
    pub const fn os_script_fallback(&self) -> bool {
        self.os_script_fallback
    }

    /// Number of unique codepoints probed through the OS script fallback so far.
    #[inline]
    pub fn os_fallback_probe_count(&self) -> usize {
        self.os_fallback_probed.len()
    }

    /// Set the missing-glyph policy for genuinely uncovered printable codepoints (builder style).
    pub fn with_missing_glyph_policy(mut self, policy: MissingGlyphPolicy) -> Self {
        self.set_missing_glyph_policy(policy);
        self
    }

    /// Set the missing-glyph policy for genuinely uncovered printable codepoints.
    ///
    /// Invalidates lookup caches and advances [`Self::routing_epoch`] when the policy changes.
    pub fn set_missing_glyph_policy(&mut self, policy: MissingGlyphPolicy) {
        if self.missing_glyph_policy != policy {
            self.missing_glyph_policy = policy;
            self.invalidate_routing_caches();
        }
    }

    /// Active missing-glyph policy.
    #[inline]
    pub const fn missing_glyph_policy(&self) -> MissingGlyphPolicy {
        self.missing_glyph_policy
    }

    /// Whether a colour-emoji source is currently attached.
    #[inline]
    pub fn has_emoji_source(&self) -> bool {
        self.emoji_source.is_some()
    }

    /// Hint the attached [`EmojiSource`] to pre-decode unseen emoji cells for `keys` (for
    /// example in parallel via Rayon in `SparseEmojiSource`) before serial layout miss patching.
    pub fn predecode_emoji_keys(&self, keys: &[&str]) {
        if !keys.is_empty() {
            if let Some(ref source) = self.emoji_source {
                source.predecode_keys(keys);
            }
        }
    }

    /// Return `true` iff [`Self::glyph_u32`] for `codepoint` unconditionally prefers the attached
    /// [`EmojiSource`] ahead of outline fonts (matching the exact sprite and
    /// `cp >= 0x1F000 || is_bmp_emoji_presentation(cp)` precedence without allocating slots or
    /// speculating across lazy OS fallback discovery).
    pub fn would_route_scalar_to_emoji(&self, _family: FamilyId, codepoint: u32) -> bool {
        self.emoji_source.is_some()
            && !is_sprite_codepoint(codepoint)
            && (codepoint >= 0x1F000 || is_bmp_emoji_presentation(codepoint))
    }

    /// Replace or clear the attached colour-emoji bitmap source.
    ///
    /// Clears the per-codepoint/cluster routing caches so subsequent lookups reflect the new
    /// source; already-allocated slots stay valid.
    pub fn set_emoji_source(&mut self, source: Option<Arc<dyn EmojiSource>>) {
        self.emoji_source = source;
        self.invalidate_routing_caches();
    }

    fn invalidate_routing_caches(&mut self) {
        self.lookup_cache.clear();
        for table in &mut self.ascii_cache {
            table.fill(u32::MAX);
        }
        for table in &mut self.sprite_lut {
            table.fill(u32::MAX);
        }
        for map in &mut self.cluster_cache {
            map.clear();
        }
        self.routing_epoch = next_routing_epoch();
    }

    /// Registered family string identifiers in `FamilyId` order.
    pub fn family_ids(&self) -> Vec<&str> {
        self.families
            .iter()
            .filter_map(|f| f.id.as_deref())
            .collect()
    }

    /// Dynamically register an additional primary font family (e.g. for a runtime font swap or
    /// optical weight variant) while preserving all existing slots, attached [`EmojiSource`],
    /// bundled fallbacks, and already-discovered OS script fallbacks.
    pub fn register_family(&mut self, spec: FontSpec) -> Result<FamilyId, FontError> {
        if let Some(ref id) = spec.family {
            if self
                .families
                .iter()
                .any(|f| f.id.as_deref() == Some(id.as_str()))
            {
                return Err(FontError::DuplicateFamily(id.clone()));
            }
        }

        let upright_idx = self.fonts.len();
        let upright_entry = if spec.lazy {
            FontEntry::lazy(
                spec.name.clone(),
                upright_idx,
                PendingFont::Upright(Box::new(spec.clone())),
            )
        } else {
            let bytes = load_source(&spec.name, &spec.source)?;
            let loaded = build_loaded_font(
                spec.name.clone(),
                bytes,
                spec.face_index,
                &spec.variations,
                spec.include_line_gap,
                spec.line_height_scale,
                None,
                None,
            )?;
            FontEntry::eager(loaded, upright_idx)
        };

        const FACE_SUFFIXES: [(Face, &str); 3] = [
            (Face::Bold, " Bold"),
            (Face::Italic, " Italic"),
            (Face::BoldItalic, " Bold Italic"),
        ];
        let mut face_entries: Vec<(Face, FontEntry)> = Vec::new();
        let face_specs = [&spec.bold, &spec.italic, &spec.bold_italic];
        for ((face_kind, suffix), maybe_face) in FACE_SUFFIXES.iter().zip(face_specs) {
            let Some(face_spec) = maybe_face else {
                continue;
            };
            let face_name = format!("{}{}", spec.name, suffix);
            let idx = upright_idx + 1 + face_entries.len();
            let entry = if spec.lazy {
                FontEntry::lazy(
                    face_name,
                    idx,
                    PendingFont::Face {
                        face_spec: face_spec.clone(),
                        include_line_gap: spec.include_line_gap,
                        line_height_scale: spec.line_height_scale,
                        upright_idx,
                    },
                )
            } else {
                let upright = upright_entry
                    .loaded
                    .get()
                    .and_then(|o| o.as_ref())
                    .expect("eager upright font must be loaded");
                let loaded = load_face_spec(
                    &face_name,
                    face_spec,
                    spec.include_line_gap,
                    spec.line_height_scale,
                    upright_idx,
                    upright,
                )?;
                FontEntry::eager(loaded, idx)
            };
            face_entries.push((*face_kind, entry));
        }

        let metrics_cell = OnceLock::new();
        if let Some(Some(font)) = upright_entry.loaded.get() {
            let face = font
                .parse_face()
                .expect("already-validated font bytes must re-parse");
            let m = FamilyMetrics::from_face_scaled(
                &face,
                spec.include_line_gap,
                spec.line_height_scale,
            );
            let _ = metrics_cell.set(m);
        }

        if let FontSource::Path(ref p) = spec.source {
            self.os_fallback_loaded_keys
                .insert((p.clone(), spec.face_index));
        }

        self.fonts.push(upright_entry);
        for (face_kind, entry) in face_entries {
            let idx = self.fonts.len();
            self.fonts.push(entry);
            self.fonts[upright_idx].faces[face_kind.as_index()] = Some(idx);
        }

        let mut route = Vec::with_capacity(1 + self.shared_fallbacks.len());
        route.push(upright_idx);
        for &fb in &self.shared_fallbacks {
            if fb != upright_idx {
                route.push(fb);
            }
        }

        let family_id = FamilyId(self.families.len());
        self.families.push(Family {
            id: spec.family,
            primary: upright_idx,
            include_line_gap: spec.include_line_gap,
            line_height_scale: spec.line_height_scale,
            route,
            metrics: metrics_cell,
        });
        for _ in 0..4 {
            self.ascii_cache.push([u32::MAX; 128]);
            self.cluster_cache.push(FxHashMap::default());
        }
        self.sprite_lut.push([u32::MAX; SPRITE_LUT_LEN]);
        Ok(family_id)
    }

    /// Monotonic routing token unique to this atlas instance and its current emoji source.
    ///
    /// Already-allocated glyph slots are append-only and stable for a given `(FamilyId, Face)`
    /// while `routing_epoch` is unchanged; external text-shaping caches validate against this
    /// token to invalidate automatically across font reloads and emoji-source swaps.
    #[inline]
    pub const fn routing_epoch(&self) -> u64 {
        self.routing_epoch
    }

    /// Look up a family handle by its string id (e.g. `"cousine"`, `"monaspace-neon"`, `"monaspace-argon"`).
    pub fn family_id(&self, id: &str) -> Option<FamilyId> {
        self.families
            .iter()
            .position(|f| f.id.as_deref() == Some(id))
            .map(FamilyId)
    }

    /// Number of registered font families.
    #[inline]
    pub fn family_count(&self) -> usize {
        self.families.len()
    }

    /// The default family handle (`FamilyId(0)`).
    #[inline]
    pub const fn default_family(&self) -> FamilyId {
        FamilyId(0)
    }

    /// Number of registered fonts (listed fonts plus their faces, loaded or deferred).
    #[inline]
    pub fn font_count(&self) -> usize {
        self.fonts.len()
    }

    /// Number of font entries whose bytes have actually been read and parsed so far.
    pub fn loaded_font_count(&self) -> usize {
        self.fonts
            .iter()
            .filter(|f| f.loaded.get().is_some_and(Option::is_some))
            .count()
    }

    /// Ensure font entry `idx` is loaded from disk/bytes (no-op once initialized).
    fn ensure_font(&self, idx: usize) -> Option<&LoadedFont> {
        let entry = self.fonts.get(idx)?;
        if let Some(opt) = entry.loaded.get() {
            return opt.as_ref();
        }
        entry
            .loaded
            .get_or_init(|| match entry.pending.as_ref()? {
                PendingFont::Upright(spec) => {
                    let bytes = load_source(&spec.name, &spec.source).ok()?;
                    build_loaded_font(
                        spec.name.clone(),
                        bytes,
                        spec.face_index,
                        &spec.variations,
                        spec.include_line_gap,
                        spec.line_height_scale,
                        None,
                        None,
                    )
                    .ok()
                }
                PendingFont::Face {
                    face_spec,
                    include_line_gap,
                    line_height_scale,
                    upright_idx,
                } => {
                    let upright = self.ensure_font(*upright_idx)?;
                    load_face_spec(
                        &entry.name,
                        face_spec,
                        *include_line_gap,
                        *line_height_scale,
                        *upright_idx,
                        upright,
                    )
                    .ok()
                }
            })
            .as_ref()
    }

    /// Cell, line, and sprite metrics for `family`. Panics if `family` is out of range.
    pub fn family_metrics(&self, family: FamilyId) -> FamilyMetrics {
        let fam = &self.families[family.0];
        *fam.metrics.get_or_init(|| {
            let font = self
                .ensure_font(fam.primary)
                .expect("family primary font must load when queried for metrics");
            let face = font
                .parse_face()
                .expect("already-validated font bytes must re-parse");
            FamilyMetrics::from_face_scaled(&face, fam.include_line_gap, fam.line_height_scale)
        })
    }

    /// Sprite geometry (cell aspect and light/heavy box-drawing weights) for `family`.
    pub fn sprite_metrics(&self, family: FamilyId) -> SpriteMetrics {
        self.family_metrics(family).sprites
    }

    /// Single entry point for a terminal cell renderer (replaces `native/src/wall/cell.rs::resolve_cell_glyph`).
    ///
    /// Given `family`, `screen`, and `cell`:
    /// - Trailing halves of wide characters (`cell.width == 0`) return `(BLANK_SLOT, 0)`.
    /// - Empty cells (`content == 0`) and ASCII spaces (`0x20`) return `(BLANK_SLOT, span_cols)`
    ///   so the shader skips the glyph-map texture load while still drawing style lines.
    /// - Extracts bold/italic [`Face`] from `cell.attrs` (`term_cells::attrs::face`).
    /// - Resolves scalars through [`Self::glyph_u32`] and clusters (`>= CLUSTER_BASE`) through
    ///   [`Self::cluster`], covering sprites, outline glyphs, composites, and colour emoji.
    #[cfg(feature = "term-cells")]
    pub fn resolve_cell(&mut self, family: FamilyId, screen: &Screen, cell: &Cell) -> ResolvedCell {
        let span_cols = cell.width.min(2);
        if span_cols == 0 || cell.content == 0 || cell.content == 0x20 {
            return ResolvedCell {
                slot: BLANK_SLOT,
                span_cols,
            };
        }

        let face = Face::from_bits(attrs::face(cell.attrs));
        let slot = if cell.content < CLUSTER_BASE {
            self.glyph_u32(family, face, cell.content)
        } else {
            let idx = (cell.content - CLUSTER_BASE) as usize;
            let text = screen.clusters.get(idx).map(String::as_str).unwrap_or("");
            if text.is_empty() || text == " " {
                BLANK_SLOT
            } else {
                // Fast-path cache probe without allocating a String on hit.
                let fam_idx = family.0;
                if fam_idx < self.families.len() {
                    self.cluster(family, face, text)
                } else {
                    BLANK_SLOT
                }
            }
        };

        ResolvedCell { slot, span_cols }
    }

    /// Shape a UTF-8 string into grapheme-cluster-aware [`ResolvedTextGlyph`] runs.
    ///
    /// Uses the same grapheme segmentation, ZWJ / VS16 / VS15 / skin-tone / flag / keycap /
    /// combining-mark / East Asian Wide width rules as terminals (and [`crate::text_display_cols`])
    /// so UI labels, titles, and docks render emoji, CJK, and clusters identically to terminals.
    pub fn resolve_text(
        &mut self,
        family: FamilyId,
        face: Face,
        text: &str,
    ) -> Vec<ResolvedTextGlyph> {
        let mut out = Vec::with_capacity(text.len().min(64));
        let _ = self.resolve_text_into(family, face, text, &mut out);
        out
    }

    /// Like [`Self::resolve_text`], appending into `out` and returning the total display columns
    /// consumed by `text`.
    pub fn resolve_text_into(
        &mut self,
        family: FamilyId,
        face: Face,
        text: &str,
        out: &mut Vec<ResolvedTextGlyph>,
    ) -> u32 {
        let mut col_offset = 0u32;
        if family.0 >= self.families.len() || text.is_empty() {
            return 0;
        }
        if text.is_ascii() {
            let table_idx = family.0 * 4 + (face as usize);
            let bytes = text.as_bytes();
            out.reserve(bytes.len());
            // A slot at or above this is not taken from the table: `u32::MAX` there means
            // never asked for, and a freeze withdraws the slots from its mark up. Both go the
            // long way round, through `glyph_u32`.
            let first_withheld = self.frozen_from.unwrap_or(u32::MAX);
            let mut i = 0usize;
            while i < bytes.len() {
                let table = &self.ascii_cache[table_idx];
                let modes = &self.slot_modes;
                let mut miss_byte = None;
                while i < bytes.len() {
                    let b = bytes[i];
                    i += 1;
                    if b > 0x20 && b < 0x7F {
                        let slot = table[usize::from(b)];
                        if slot >= first_withheld {
                            miss_byte = Some(b);
                            break;
                        }
                        if slot != BLANK_SLOT {
                            let mode = modes.get(slot as usize).copied().unwrap_or(SLOT_MODE_OTHER);
                            out.push(ResolvedTextGlyph {
                                slot,
                                col_offset,
                                span_cols: 1,
                                is_bitmap: mode == SLOT_MODE_BITMAP,
                                is_sprite: mode == SLOT_MODE_SPRITE,
                            });
                        }
                        col_offset = col_offset.saturating_add(1);
                    } else if b == 0x20 {
                        col_offset = col_offset.saturating_add(1);
                    }
                }
                if let Some(b) = miss_byte {
                    let slot = self.glyph_u32(family, face, u32::from(b));
                    if slot != BLANK_SLOT {
                        let mode = self
                            .slot_modes
                            .get(slot as usize)
                            .copied()
                            .unwrap_or(SLOT_MODE_OTHER);
                        out.push(ResolvedTextGlyph {
                            slot,
                            col_offset,
                            span_cols: 1,
                            is_bitmap: mode == SLOT_MODE_BITMAP,
                            is_sprite: mode == SLOT_MODE_SPRITE,
                        });
                    }
                    col_offset = col_offset.saturating_add(1);
                }
            }
            return col_offset;
        }
        for cluster in grapheme_clusters(text) {
            let span_cols = cluster_display_width(cluster);
            if span_cols > 0 && !is_blank_cluster(cluster) {
                let slot = self.cluster(family, face, cluster);
                if slot != BLANK_SLOT {
                    out.push(ResolvedTextGlyph {
                        slot,
                        col_offset,
                        span_cols,
                        is_bitmap: self.is_bitmap_slot(slot),
                        is_sprite: self.is_sprite_slot(slot),
                    });
                }
            }
            col_offset = col_offset.saturating_add(u32::from(span_cols));
        }
        col_offset
    }

    /// Look up (and encode on first use) the atlas [`Slot`] for `(family, face, codepoint)`.
    ///
    /// Precedence (matching `FontChain.js` and the baked atlas's BMP text-vs-emoji split):
    /// 1. **Cell sprites** (`is_sprite_codepoint`) route to a per-family mode-3 sprite slot
    ///    BEFORE any font or emoji source (ignoring `face`).
    /// 2. **Astral emoji planes (`cp >= 0x1F000`)** prefer colour emoji when an [`EmojiSource`]
    ///    is attached and has a cell (mode-1 bitmap slot `[0, 0, 1, cell]`), falling back to
    ///    outline fonts if the sheet has no cell.
    /// 3. **BMP codepoints (`cp < 0x1F000`)** prefer outline fonts first (so digits, `#`, `*`,
    ///    `©`, `®`, `❤`, `✓`, `★`, `☃` draw as crisp monochrome outlines in the terminal's fg
    ///    colour), routing to a mode-1 colour-emoji bitmap slot only when no outline font in
    ///    `family`'s route covers `cp`.
    /// 4. Returns [`BLANK_SLOT`] (`0`) when nothing covers `cp`.
    pub fn glyph(&mut self, family: FamilyId, face: Face, codepoint: char) -> Slot {
        self.glyph_u32(family, face, codepoint as u32)
    }

    /// Whether `slot` may still be handed out: no freeze has withdrawn it ([`Self::freeze`]).
    #[inline]
    fn handed_out(&self, slot: Slot) -> bool {
        self.frozen_from.is_none_or(|from| slot < from)
    }

    /// The slot [`Self::glyph_u32`] has already given `codepoint`, if it was asked before:
    /// a lookup that makes nothing.
    fn cached_glyph(&self, family: FamilyId, face: Face, codepoint: u32) -> Option<Slot> {
        let fam_idx = family.0;
        let face_bits = face as u8;
        if codepoint < 128 {
            let table_idx = fam_idx
                .saturating_mul(4)
                .saturating_add(usize::from(face_bits));
            let cached = self.ascii_cache.get(table_idx)?[codepoint as usize];
            return (cached != u32::MAX).then_some(cached);
        }
        if (SPRITE_LUT_BASE..SPRITE_LUT_BASE + SPRITE_LUT_LEN as u32).contains(&codepoint) {
            if let Some(table) = self.sprite_lut.get(fam_idx) {
                let cached = table[(codepoint - SPRITE_LUT_BASE) as usize];
                if cached != u32::MAX {
                    return Some(cached);
                }
            }
        }
        self.lookup_cache
            .get(&(fam_idx, face_bits, codepoint))
            .copied()
    }

    /// Same as [`Self::glyph`], taking a Unicode scalar value as `u32`.
    pub fn glyph_u32(&mut self, family: FamilyId, face: Face, codepoint: u32) -> Slot {
        if self.frozen_from.is_some() {
            // Frozen: what was asked for before, or nothing.
            return self
                .cached_glyph(family, face, codepoint)
                .filter(|&slot| self.handed_out(slot))
                .unwrap_or(BLANK_SLOT);
        }
        let fam_idx = family.0;
        let face_bits = face as u8;
        if codepoint < 128 {
            let table_idx = fam_idx
                .saturating_mul(4)
                .saturating_add(usize::from(face_bits));
            if let Some(table) = self.ascii_cache.get(table_idx) {
                let cached = table[codepoint as usize];
                if cached != u32::MAX {
                    return cached;
                }
            }
        } else if (SPRITE_LUT_BASE..SPRITE_LUT_BASE + SPRITE_LUT_LEN as u32).contains(&codepoint) {
            if let Some(table) = self.sprite_lut.get(fam_idx) {
                let cached = table[(codepoint - SPRITE_LUT_BASE) as usize];
                if cached != u32::MAX {
                    return cached;
                }
            }
        }
        let key = (fam_idx, face_bits, codepoint);
        if let Some(&slot) = self.lookup_cache.get(&key) {
            return slot;
        }

        let slot = if is_sprite_codepoint(codepoint) {
            self.ensure_sprite(fam_idx, codepoint)
        } else {
            let prefer_color = self.emoji_source.is_some()
                && (codepoint >= 0x1F000 || is_bmp_emoji_presentation(codepoint));
            let mut resolved = BLANK_SLOT;
            if prefer_color {
                if let Some(cell) = self.emoji_cell_for_cp(codepoint) {
                    resolved = self.ensure_bitmap_slot(cell);
                }
            }
            if resolved == BLANK_SLOT {
                if let Some((font_idx, gid)) = self.resolve_font_glyph(fam_idx, face, codepoint) {
                    resolved = self.ensure_font_glyph(font_idx, gid);
                }
            }
            if resolved == BLANK_SLOT && !prefer_color {
                if let Some(cell) = self.emoji_cell_for_cp(codepoint) {
                    resolved = self.ensure_bitmap_slot(cell);
                }
            }
            if resolved == BLANK_SLOT {
                if let Some(new_font_idx) = self.try_discover_os_fallback(codepoint) {
                    if let Some(gid) = self
                        .ensure_font(new_font_idx)
                        .and_then(|f| f.glyph_id(codepoint))
                    {
                        resolved = self.ensure_font_glyph(new_font_idx, gid);
                    }
                }
            }
            if resolved == BLANK_SLOT
                && self.missing_glyph_policy == MissingGlyphPolicy::ReplacementChar
                && codepoint != 0xFFFD
                && !is_non_printing_or_zero_width(codepoint)
            {
                resolved = self.ensure_replacement_slot(fam_idx, face);
            }
            resolved
        };
        self.lookup_cache.insert(key, slot);
        if codepoint < 128 {
            let table_idx = fam_idx
                .saturating_mul(4)
                .saturating_add(usize::from(face_bits));
            if let Some(table) = self.ascii_cache.get_mut(table_idx) {
                table[codepoint as usize] = slot;
            }
        } else if (SPRITE_LUT_BASE..SPRITE_LUT_BASE + SPRITE_LUT_LEN as u32).contains(&codepoint) {
            if let Some(table) = self.sprite_lut.get_mut(fam_idx) {
                table[(codepoint - SPRITE_LUT_BASE) as usize] = slot;
            }
        }
        slot
    }

    /// Look up (and encode on first use) a grapheme cluster — a base and its combining marks
    /// (e.g. `"e\u{0301}"`, `"x\u{0301}"`, `"q\u{0308}\u{0304}"`) or an emoji / variation sequence
    /// (e.g. `"👨‍👩‍👧"`, `"🇺🇸"`, `"👍🏽"`, `"1️⃣"`, `"❤️"`, `"❤\u{FE0E}"`).
    ///
    /// Precedence:
    /// 1. If `text` has a single scalar (no selectors/marks), delegates directly to [`Self::glyph`].
    /// 2. If `text` does NOT request explicit text presentation (`U+FE0E`) and an [`EmojiSource`]
    ///    is attached, queries the emoji source first — so emoji presentation sequences (`U+FE0F`,
    ///    ZWJ families, flags, skin-tone modifiers, keycaps) route to a mode-1 bitmap slot
    ///    `[0, 0, 1, cell]`.
    /// 3. Otherwise strips variation selectors (`U+FE00..=FE0F`, `U+E0100..=E01EF`) and joiners
    ///    (`U+200C`, `U+200D`), NFC-normalises via `icu_normalizer`, and returns the precomposed
    ///    glyph in `face` when covered (or decomposes via NFD and builds an ink-placed composite
    ///    slot matching `FontChain.lookupCluster` and `slugData.encodeComposite`).
    pub fn cluster(&mut self, family: FamilyId, face: Face, text: &str) -> Slot {
        let fam_idx = family.0;
        if fam_idx >= self.families.len() || text.is_empty() {
            return BLANK_SLOT;
        }
        // Single-scalar fast path without allocating a String key for cluster_cache.
        let bytes = text.as_bytes();
        if bytes.len() == 1 {
            return self.glyph_u32(family, face, u32::from(bytes[0]));
        }
        let mut iter = text.chars();
        if let Some(first) = iter.next() {
            if iter.next().is_none() {
                return self.glyph(family, face, first);
            }
        }

        let table_idx = fam_idx * 4 + (face as usize);
        if let Some(&slot) = self.cluster_cache[table_idx].get(text) {
            if self.handed_out(slot) {
                return slot;
            }
        }
        if self.frozen_from.is_some() {
            // Frozen: nothing is composed, cached or made. The cluster's first letter as
            // written stands for it, if that was asked for before (`glyph` sees to that).
            return match text.chars().find(|&ch| !is_ignorable_cluster_char(ch)) {
                Some(first) => self.glyph(family, face, first),
                None => BLANK_SLOT,
            };
        }

        let slot = self.resolve_cluster_uncached(family, face, text);
        self.cluster_cache[table_idx].insert(text.to_owned(), slot);
        slot
    }

    fn resolve_cluster_uncached(&mut self, family: FamilyId, face: Face, text: &str) -> Slot {
        let fam_idx = family.0;

        // Explicit text presentation selector (VS15 U+FE0E) forces monochrome outline rendering.
        let force_text = text.contains('\u{FE0E}');
        if !force_text {
            if let Some(cell) = self.emoji_cell_for_str(text) {
                return self.ensure_bitmap_slot(cell);
            }
        }

        let stripped: String = text
            .chars()
            .filter(|&ch| !is_ignorable_cluster_char(ch))
            .collect();
        if stripped.is_empty() {
            return BLANK_SLOT;
        }

        let nfc = ComposingNormalizer::new_nfc().normalize(&stripped);
        let mut working = nfc.into_owned();
        let mut chars = working.chars();
        let Some(mut base) = chars.next() else {
            return BLANK_SLOT;
        };

        if chars.next().is_none() {
            let cp = base as u32;
            if force_text {
                return self.glyph_outline_or_sprite(fam_idx, face, cp);
            }
            if is_sprite_codepoint(cp) || self.route_upright(fam_idx, cp).is_some() {
                return self.glyph(family, face, base);
            }
            // No font has the precomposed scalar; try NFD so it can still compose from parts.
            let nfd = DecomposingNormalizer::new_nfd().normalize(&working);
            if nfd.as_ref() == working.as_str() {
                return self.glyph(family, face, base);
            }
            working = nfd.into_owned();
            let Some(new_base) = working.chars().next() else {
                return BLANK_SLOT;
            };
            base = new_base;
        }

        let base_cp = base as u32;
        if is_sprite_codepoint(base_cp)
            || (!force_text && (base_cp >= 0x1F000 || is_bmp_emoji_presentation(base_cp)))
        {
            return self.glyph(family, face, base);
        }
        let upright_idx = match self.route_upright(fam_idx, base_cp) {
            Some(idx) => idx,
            None => match self.try_discover_os_fallback(base_cp) {
                Some(idx) => idx,
                None => {
                    return if force_text {
                        self.glyph_outline_or_sprite(fam_idx, face, base_cp)
                    } else {
                        self.glyph(family, face, base)
                    };
                }
            },
        };

        // Choose the face font for the base if available and covering `base`.
        let base_font_idx = if face != Face::Regular {
            self.face_font(upright_idx, face)
                .filter(|&fi| {
                    self.ensure_font(fi)
                        .and_then(|f| f.glyph_id(base_cp))
                        .is_some()
                })
                .unwrap_or(upright_idx)
        } else {
            upright_idx
        };
        let Some(base_font) = self.ensure_font(base_font_idx) else {
            return self.glyph(family, face, base);
        };
        let Some(base_gid) = base_font.glyph_id(base_cp) else {
            return self.glyph(family, face, base);
        };

        let base_face_parsed = base_font
            .parse_face()
            .expect("already-validated font bytes must re-parse");
        let base_adv = base_face_parsed
            .glyph_hor_advance(GlyphId(base_gid))
            .map(|a| a as i32)
            .filter(|&a| a > 0)
            .unwrap_or_else(|| self.family_metrics(family).advance_fu);
        let base_upem = base_font.upem as f64;
        let base_extents = base_font.extents;

        struct DraftPart {
            font_index: usize,
            glyph_id: u16,
            offset_x_fu: i32,
            offset_y_fu: i32,
            units_per_cell: i32,
            raw_curves: Vec<Curve>,
            ink_rect: Option<Rect>,
        }

        let (base_curves, base_rect, _) =
            extract_raw_curves(&base_face_parsed, GlyphId(base_gid), base_extents);
        let mut drafts = vec![DraftPart {
            font_index: base_font_idx,
            glyph_id: base_gid,
            offset_x_fu: 0,
            offset_y_fu: 0,
            units_per_cell: base_adv,
            raw_curves: base_curves,
            ink_rect: base_rect,
        }];

        for mark_ch in working.chars().skip(1) {
            let mark_cp = mark_ch as u32;
            let resolved_mark = if let Some(gid) = base_font.glyph_id(mark_cp) {
                Some((base_font_idx, gid, base_adv))
            } else if let Some(other_idx) = self.route_upright(fam_idx, mark_cp) {
                if other_idx != upright_idx {
                    self.ensure_font(other_idx).and_then(|other| {
                        other.glyph_id(mark_cp).map(|gid| {
                            let other_upem = other.upem as f64;
                            let units = ((base_adv as f64) * other_upem / base_upem).round() as i32;
                            (other_idx, gid, units.max(1))
                        })
                    })
                } else {
                    None
                }
            } else {
                None
            };

            let Some((m_font_idx, m_gid, m_units)) = resolved_mark else {
                continue; // uncovered mark is dropped; base still draws
            };

            let (m_curves, m_rect, _) = if m_font_idx == base_font_idx {
                extract_raw_curves(&base_face_parsed, GlyphId(m_gid), base_extents)
            } else {
                let m_font = self
                    .ensure_font(m_font_idx)
                    .expect("mark font must be loaded");
                let mf = m_font
                    .parse_face()
                    .expect("already-validated font bytes must re-parse");
                extract_raw_curves(&mf, GlyphId(m_gid), m_font.extents)
            };

            drafts.push(DraftPart {
                font_index: m_font_idx,
                glyph_id: m_gid,
                offset_x_fu: 0,
                offset_y_fu: 0,
                units_per_cell: m_units,
                raw_curves: m_curves,
                ink_rect: m_rect,
            });
        }

        // Only the base survived: share the lone base glyph's slot.
        if drafts.len() == 1 {
            return self.ensure_font_glyph(base_font_idx, base_gid);
        }

        // Place marks relative to the base's ink (FontChain._placeMarks).
        #[derive(Clone, Copy)]
        struct CellInk {
            x0: f64,
            x1: f64,
            y0: f64,
            y1: f64,
            em: f64,
            baseline: f64,
            gap: f64,
        }

        let to_cell_ink = |d: &DraftPart| -> Option<CellInk> {
            let rect = d.ink_rect?;
            if rect.x_max <= rect.x_min || rect.y_max <= rect.y_min || d.units_per_cell <= 0 {
                return None;
            }
            let font = self.ensure_font(d.font_index)?;
            let ext = font.extents;
            let em = ext.em_height();
            if em <= 0.0 {
                return None;
            }
            let units = d.units_per_cell as f64;
            Some(CellInk {
                x0: (d.offset_x_fu as f64 + rect.x_min as f64) / units,
                x1: (d.offset_x_fu as f64 + rect.x_max as f64) / units,
                y0: (d.offset_y_fu as f64 + rect.y_min as f64 - ext.descender) / em,
                y1: (d.offset_y_fu as f64 + rect.y_max as f64 - ext.descender) / em,
                em,
                baseline: -ext.descender / em,
                gap: MARK_GAP_EM * (font.upem as f64) / em,
            })
        };

        let mut acc_box = to_cell_ink(&drafts[0]);
        let mid = acc_box.map_or(0.0, |b| (b.y0 + b.y1) * 0.5);

        for d in drafts.iter_mut().skip(1) {
            let Some(mut m) = to_cell_ink(d) else {
                continue;
            };
            let base_center = acc_box.map_or(0.5, |b| (b.x0 + b.x1) * 0.5);
            let dx = base_center - (m.x0 + m.x1) * 0.5;
            let mut dy = 0.0_f64;
            if let Some(b) = acc_box {
                if m.y0 >= mid && m.y0 > m.baseline {
                    // Mark above: foot sits `gap` clear of what's under it (lower halfway if floating higher).
                    dy = b.y1 + m.gap - m.y0;
                    if dy < 0.0 {
                        dy *= 0.5;
                    }
                } else if m.y1 <= m.baseline + m.gap * 0.25 {
                    // Mark below: cedilla/ogonek touches; detached mark hangs `gap` below. Never raised.
                    let attached = m.y1 >= m.baseline - m.gap * 0.25;
                    dy = (b.y0 - if attached { 0.0 } else { m.gap } - m.y1).min(0.0);
                }
            }
            d.offset_x_fu += (dx * d.units_per_cell as f64).round() as i32;
            d.offset_y_fu += (dy * m.em).round() as i32;
            m.y0 += dy;
            m.y1 += dy;
            if let Some(ref mut b) = acc_box {
                b.y0 = b.y0.min(m.y0);
                b.y1 = b.y1.max(m.y1);
            }
        }

        let parts: Vec<CompositePart> = drafts
            .iter()
            .map(|d| CompositePart {
                font_index: d.font_index,
                glyph_id: d.glyph_id,
                offset_x_fu: d.offset_x_fu,
                offset_y_fu: d.offset_y_fu,
                units_per_cell: d.units_per_cell,
            })
            .collect();

        if let Some(&existing) = self.composite_by_parts.get(&parts) {
            return existing;
        }
        let mut packed = Vec::new();
        for d in &drafts {
            let ext = self
                .ensure_font(d.font_index)
                .expect("composite part font must be loaded")
                .extents;
            encode_composite_part_curves(
                &d.raw_curves,
                d.offset_x_fu,
                d.offset_y_fu,
                d.units_per_cell,
                ext,
                &mut packed,
            );
        }

        let slot = self.allocate_slot();
        let base_em = base_extents.em_height();
        let composite_adv = if base_adv > 0 && base_em > 0.0 {
            (base_adv as f64 / base_em) as f32
        } else {
            0.0
        };
        self.set_slot_advance(slot, composite_adv);
        self.buffer
            .write_outline_slot(slot, &packed, GLYPH_MODE_OUTLINE, 0);
        self.composite_by_parts.insert(parts.clone(), slot);
        self.composite_sources.insert(slot, parts);
        slot
    }

    fn glyph_outline_or_sprite(&mut self, fam_idx: usize, face: Face, codepoint: u32) -> Slot {
        if is_sprite_codepoint(codepoint) {
            return self.ensure_sprite(fam_idx, codepoint);
        }
        if let Some((font_idx, gid)) = self.resolve_font_glyph(fam_idx, face, codepoint) {
            return self.ensure_font_glyph(font_idx, gid);
        }
        if let Some(new_font_idx) = self.try_discover_os_fallback(codepoint) {
            if let Some(gid) = self
                .ensure_font(new_font_idx)
                .and_then(|f| f.glyph_id(codepoint))
            {
                return self.ensure_font_glyph(new_font_idx, gid);
            }
        }
        if self.missing_glyph_policy == MissingGlyphPolicy::ReplacementChar
            && codepoint != 0xFFFD
            && !is_non_printing_or_zero_width(codepoint)
        {
            return self.ensure_replacement_slot(fam_idx, face);
        }
        BLANK_SLOT
    }

    fn try_discover_os_fallback(&mut self, codepoint: u32) -> Option<usize> {
        if !self.os_script_fallback || is_non_printing_or_zero_width(codepoint) {
            return None;
        }
        if !self.os_fallback_probed.insert(codepoint) {
            return None;
        }
        let os_font = crate::system::find_os_fallback_font_for_codepoint(
            codepoint,
            &self.os_fallback_loaded_keys,
        )?;
        let line_height_scale = self.families.first().map_or(1.0, |f| f.line_height_scale);
        let loaded = build_loaded_font(
            os_font.name,
            os_font.bytes,
            os_font.face_index,
            &[],
            false,
            line_height_scale,
            None,
            os_font.cmap,
        )
        .ok()?;
        self.os_fallback_loaded_keys
            .insert((os_font.path, os_font.face_index));
        let new_idx = self.fonts.len();
        self.fonts.push(FontEntry::eager(loaded, new_idx));
        self.shared_fallbacks.push(new_idx);
        for fam in &mut self.families {
            fam.route.push(new_idx);
        }
        Some(new_idx)
    }

    fn ensure_replacement_slot(&mut self, fam_idx: usize, face: Face) -> Slot {
        if let Some((font_idx, gid)) = self
            .resolve_font_glyph(fam_idx, face, 0xFFFD)
            .or_else(|| self.resolve_font_glyph(fam_idx, Face::Regular, 0xFFFD))
        {
            self.ensure_font_glyph(font_idx, gid)
        } else {
            BLANK_SLOT
        }
    }

    fn emoji_cell_for_cp(&self, codepoint: u32) -> Option<u32> {
        let source = self.emoji_source.as_ref()?;
        let ch = char::from_u32(codepoint)?;
        let mut buf = [0u8; 4];
        source.cell_for(ch.encode_utf8(&mut buf))
    }

    fn emoji_cell_for_str(&self, text: &str) -> Option<u32> {
        self.emoji_source.as_ref()?.cell_for(text)
    }

    fn ensure_bitmap_slot(&mut self, cell: u32) -> Slot {
        if let Some(&slot) = self.bitmap_by_cell.get(&cell) {
            return slot;
        }
        let slot = self.allocate_slot();
        // Bitmap emoji advance is 2× the primary monospace cell advance in em units,
        // matching `slot_advances` and `TrieSnapshot::bitmap_advance_fu`.
        let fm = self.family_metrics(self.default_family());
        let em = fm.extents.em_height();
        let bitmap_adv = if em > 0.0 {
            ((2 * fm.advance_fu) as f64 / em) as f32
        } else {
            2.0 * fm.aspect
        };
        self.set_slot_advance(slot, bitmap_adv);
        // Exact layout of assets/atlas/glyphmap.bin: [curveStart=0, curveCount=0, mode=1, emojiCell].
        self.buffer
            .write_map_entry(slot, [0, 0, GLYPH_MODE_BITMAP, cell]);
        self.bitmap_by_cell.insert(cell, slot);
        self.bitmap_sources.insert(slot, cell);
        self.slot_modes[slot as usize] = SLOT_MODE_BITMAP;
        slot
    }

    fn route_upright(&self, fam_idx: usize, codepoint: u32) -> Option<usize> {
        let family = self.families.get(fam_idx)?;
        family.route.iter().copied().find(|&fi| {
            self.ensure_font(fi)
                .and_then(|f| f.glyph_id(codepoint))
                .is_some()
        })
    }

    /// Resolve `(family, face, codepoint)` to `(font_index, gid)` without encoding or allocating.
    fn resolve_font_glyph(
        &self,
        fam_idx: usize,
        face: Face,
        codepoint: u32,
    ) -> Option<(usize, u16)> {
        let upright_idx = self.route_upright(fam_idx, codepoint)?;
        let upright_gid = self.ensure_font(upright_idx)?.glyph_id(codepoint)?;

        if face != Face::Regular {
            if let Some(face_idx) = self.face_font(upright_idx, face) {
                if let Some(face_gid) = self
                    .ensure_font(face_idx)
                    .and_then(|f| f.glyph_id(codepoint))
                {
                    return Some((face_idx, face_gid));
                }
            }
        }
        Some((upright_idx, upright_gid))
    }

    fn face_font(&self, upright_idx: usize, face: Face) -> Option<usize> {
        let faces = self.fonts[upright_idx].faces;
        if let Some(idx) = faces[face.as_index()] {
            return Some(idx);
        }
        if face == Face::BoldItalic {
            return faces[Face::Italic.as_index()].or(faces[Face::Bold.as_index()]);
        }
        None
    }

    fn ensure_sprite(&mut self, fam_idx: usize, codepoint: u32) -> Slot {
        if let Some(&slot) = self.sprite_by_key.get(&(fam_idx, codepoint)) {
            return slot;
        }
        let metrics = self.sprite_metrics(FamilyId(fam_idx));
        let Some((curves, alpha)) = encode_sprite(codepoint, metrics) else {
            return BLANK_SLOT;
        };
        let slot = self.allocate_slot();
        // Sprites are generated in their family's unit cell normalized by `metrics.aspect`,
        // so `advance_em = metrics.aspect` makes `quad_w = advance * glyph_h` match one cell
        // in both repos and UiText (terminals snap to `span_cols * cell_w`).
        self.set_slot_advance(slot, metrics.aspect as f32);
        self.buffer
            .write_outline_slot(slot, &curves, GLYPH_MODE_SPRITE, alpha as u32);
        self.sprite_by_key.insert((fam_idx, codepoint), slot);
        self.sprite_sources.insert(slot, (fam_idx, codepoint));
        self.slot_modes[slot as usize] = SLOT_MODE_SPRITE;
        slot
    }

    fn ensure_font_glyph(&mut self, font_idx: usize, gid: u16) -> Slot {
        if let Some(&slot) = self.slot_by_glyph.get(&(font_idx, gid)) {
            return slot;
        }
        let slot = self.allocate_slot();
        let font = self
            .ensure_font(font_idx)
            .expect("resolved font index must be loaded");
        let face = font
            .parse_face()
            .expect("already-validated font bytes must re-parse");
        let encoded = encode_glyph(&face, GlyphId(gid), font.extents);
        let em = font.extents.em_height();
        let adv = if encoded.advance_fu > 0 && em > 0.0 {
            (encoded.advance_fu as f64 / em) as f32
        } else {
            0.0
        };
        self.set_slot_advance(slot, adv);
        self.buffer
            .write_outline_slot(slot, &encoded.curves, GLYPH_MODE_OUTLINE, 0);
        self.slot_by_glyph.insert((font_idx, gid), slot);
        self.slot_sources.insert(slot, (font_idx, gid));
        slot
    }

    // ── Extensibility for external glyph sources ────────────────────────────

    /// Allocate the next unused [`Slot`] id (`>= 1`).
    pub fn allocate_slot(&mut self) -> Slot {
        let slot = self.next_slot;
        self.next_slot += 1;
        if self.slot_advances.len() <= slot as usize {
            self.slot_advances.resize(slot as usize + 1, 0.0);
        }
        if self.slot_modes.len() <= slot as usize {
            self.slot_modes.resize(slot as usize + 1, SLOT_MODE_OTHER);
        }
        slot
    }

    /// Record the em-space advance (`advance_fu / em_height`) for `slot`.
    pub fn set_slot_advance(&mut self, slot: Slot, advance_em: f32) {
        if slot == BLANK_SLOT {
            return;
        }
        if self.slot_advances.len() <= slot as usize {
            self.slot_advances.resize(slot as usize + 1, 0.0);
        }
        self.slot_advances[slot as usize] = advance_em;
    }

    /// Em-space horizontal advance (`advance_fu / em_height`) recorded for `slot` (`0.0` for
    /// [`BLANK_SLOT`] or out-of-range slots).
    #[inline]
    pub fn slot_advance_em(&self, slot: Slot) -> f32 {
        self.slot_advances
            .get(slot as usize)
            .copied()
            .unwrap_or(0.0)
    }

    /// Slice of all per-slot em-space advances indexed by [`Slot`].
    #[inline]
    pub fn slot_advances(&self) -> &[f32] {
        &self.slot_advances
    }

    /// Write packed curves and a glyph-map entry `[curve_start, curves.len(), mode, arg]` for a
    /// slot previously obtained from [`Self::allocate_slot`].
    pub fn insert_outline_slot(&mut self, slot: Slot, curves: &[PackedCurve], mode: u32, arg: u32) {
        self.buffer.write_outline_slot(slot, curves, mode, arg);
    }

    /// Write a map-only entry `[curve_start, curve_count, mode, arg]` for a slot previously
    /// obtained from [`Self::allocate_slot`].
    pub fn insert_map_entry(&mut self, slot: Slot, entry: [u32; 4]) {
        self.buffer.write_map_entry(slot, entry);
    }

    // ── GPU texture backing & dirty ranges ──────────────────────────────────

    /// Backing RGBA32Uint array and dimensions for the Slug `curves` texture.
    pub fn curve_texture(&self) -> TextureBacking<'_> {
        self.buffer.curve_texture()
    }

    /// Backing RGBA32Uint array and dimensions for the Slug `glyphmap` texture.
    pub fn glyphmap_texture(&self) -> TextureBacking<'_> {
        self.buffer.glyphmap_texture()
    }

    /// Take the texel spans written since the last call (and whether either texture grew),
    /// resetting the dirty markers.
    pub fn take_dirty(&mut self) -> DirtyUpdate {
        self.buffer.take_dirty()
    }

    /// Stops this atlas handing out any slot at or above `from`. Its holder calls this when
    /// there is no room left for more where the glyphs are drawn from, with the first slot that
    /// never got there (slots are numbered in the order they are made).
    ///
    /// From then on a glyph or cluster answered below `from` before is answered as ever. A
    /// glyph that was not is answered with the blank slot, and a cluster that was not with its
    /// first letter's slot, if that letter was. Nothing is composed, cached or made, so a
    /// frozen atlas does not grow whatever it is asked for. It stays frozen: its holder gets
    /// room back by replacing it with a new one.
    pub fn freeze(&mut self, from: Slot) {
        self.frozen_from = Some(self.frozen_from.map_or(from, |earlier| earlier.min(from)));
    }

    /// The slot [`Self::freeze`] was called with, if it was.
    #[inline]
    pub fn frozen_from(&self) -> Option<Slot> {
        self.frozen_from
    }

    /// Total number of slots allocated so far (including slot 0, the blank slot).
    #[inline]
    pub fn slot_count(&self) -> u32 {
        self.next_slot
    }

    /// Total number of quadratic curves currently stored in the curve texture.
    #[inline]
    pub fn curve_count(&self) -> u32 {
        self.buffer.curve_count()
    }

    /// Read back a slot's glyph-map texel `[curve_start, curve_count, mode, arg]`.
    pub fn map_entry(&self, slot: Slot) -> [u32; 4] {
        self.buffer.map_entry(slot)
    }

    /// Read back a slot's packed curves from the curve texture.
    pub fn slot_curves(&self, slot: Slot) -> Vec<PackedCurve> {
        self.buffer.slot_curves(slot)
    }

    /// Returns true if `slot` is a generated cell sprite (mode 3).
    #[inline]
    pub fn is_sprite_slot(&self, slot: Slot) -> bool {
        self.slot_modes.get(slot as usize).copied() == Some(SLOT_MODE_SPRITE)
    }

    /// Returns `(family, codepoint)` if `slot` is a generated cell sprite.
    pub fn sprite_info(&self, slot: Slot) -> Option<(FamilyId, u32)> {
        self.sprite_sources
            .get(&slot)
            .map(|&(fam, cp)| (FamilyId(fam), cp))
    }

    /// Returns true if `slot` is a colour-emoji bitmap slot (mode 1).
    #[inline]
    pub fn is_bitmap_slot(&self, slot: Slot) -> bool {
        self.slot_modes.get(slot as usize).copied() == Some(SLOT_MODE_BITMAP)
    }

    /// Iterate already-cached non-ASCII scalar resolutions `(codepoint, slot)` for `(family, face)`,
    /// including direct-indexed box-drawing and block-element sprites (`U+2500..=U+259F`).
    /// Without the slots a freeze has withdrawn.
    pub fn cached_scalars_for(
        &self,
        family: FamilyId,
        face: Face,
    ) -> impl Iterator<Item = (u32, Slot)> + '_ {
        let fam_idx = family.0;
        let face_bits = face as u8;
        let map_iter = self
            .lookup_cache
            .iter()
            .filter_map(move |(&(f, fb, cp), &slot)| {
                (f == fam_idx
                    && fb == face_bits
                    && cp >= 128
                    && !(SPRITE_LUT_BASE..SPRITE_LUT_BASE + SPRITE_LUT_LEN as u32).contains(&cp))
                .then_some((cp, slot))
            });
        let sprite_iter = self.sprite_lut.get(fam_idx).into_iter().flat_map(|table| {
            table.iter().enumerate().filter_map(|(offset, &slot)| {
                (slot != u32::MAX).then_some((SPRITE_LUT_BASE + offset as u32, slot))
            })
        });
        map_iter
            .chain(sprite_iter)
            .filter(|&(_, slot)| self.handed_out(slot))
    }

    /// Iterate already-cached multi-scalar cluster resolutions `(text, slot)` for `(family, face)`.
    /// Without the slots a freeze has withdrawn.
    pub fn cached_clusters_for(
        &self,
        family: FamilyId,
        face: Face,
    ) -> impl Iterator<Item = (&str, Slot)> + '_ {
        let table_idx = family.0.saturating_mul(4).saturating_add(face as usize);
        self.cluster_cache
            .get(table_idx)
            .into_iter()
            .flat_map(|map| map.iter().map(|(k, &v)| (k.as_str(), v)))
            .filter(|&(_, slot)| self.handed_out(slot))
    }

    /// Returns the emoji-sheet cell index if `slot` is a colour-emoji bitmap slot.
    pub fn bitmap_cell(&self, slot: Slot) -> Option<u32> {
        self.bitmap_sources.get(&slot).copied()
    }

    /// Returns true if `slot` is a composite cluster slot (base + combining marks).
    pub fn is_composite_slot(&self, slot: Slot) -> bool {
        self.composite_sources.contains_key(&slot)
    }

    /// Returns the placed parts of a composite cluster slot, or `None` for other slots.
    pub fn composite_parts(&self, slot: Slot) -> Option<&[CompositePart]> {
        self.composite_sources.get(&slot).map(Vec::as_slice)
    }

    /// Classify any allocated slot (blank, font glyph, colour emoji bitmap, cell sprite,
    /// composite cluster, or external).
    pub fn slot_kind(&self, slot: Slot) -> SlotKind<'_> {
        if slot == BLANK_SLOT {
            return SlotKind::Blank;
        }
        if let Some(info) = self.describe_slot(slot) {
            return SlotKind::Font(info);
        }
        if let Some(&cell) = self.bitmap_sources.get(&slot) {
            return SlotKind::Bitmap { cell };
        }
        if let Some(&(fam, cp)) = self.sprite_sources.get(&slot) {
            return SlotKind::Sprite {
                family: FamilyId(fam),
                codepoint: cp,
            };
        }
        if let Some(parts) = self.composite_sources.get(&slot) {
            return SlotKind::Composite { parts };
        }
        SlotKind::External
    }

    /// Inspect which font and per-font glyph id produced `slot` (`None` for blank, bitmap,
    /// sprite, composite, or external slots).
    pub fn describe_slot(&self, slot: Slot) -> Option<SlotInfo> {
        let &(font_idx, gid) = self.slot_sources.get(&slot)?;
        let font = self.ensure_font(font_idx)?;
        let glyph_name = TtfFace::parse(&font.bytes, font.face_index)
            .ok()
            .and_then(|f| f.glyph_name(GlyphId(gid)).map(str::to_owned));
        Some(SlotInfo {
            font_index: font_idx,
            font_name: font.name.clone(),
            glyph_id: gid,
            glyph_name,
        })
    }

    /// Human-readable name of a registered font index (e.g. for describing composite parts).
    pub fn font_name(&self, font_index: usize) -> Option<&str> {
        self.fonts.get(font_index).map(|f| f.name.as_str())
    }

    /// Check whether two font indices share the same underlying font byte buffer
    /// (true for variable-font instances of one file).
    pub fn shares_font_bytes(&self, a: usize, b: usize) -> bool {
        match (self.ensure_font(a), self.ensure_font(b)) {
            (Some(fa), Some(fb)) => Arc::ptr_eq(&fa.bytes, &fb.bytes),
            _ => false,
        }
    }

    /// For a font index, return the font index whose file it is a variable instance of,
    /// or `None` if it owns its own file.
    pub fn instance_of(&self, font_index: usize) -> Option<usize> {
        self.ensure_font(font_index).and_then(|f| f.instance_of)
    }
}

/// Variation selectors and joiners ignored when normalizing a cluster (matches `IGNORABLE` in
/// `FontChain.js`).
#[inline]
fn is_ignorable_cluster_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x200C | 0x200D | 0xFE00..=0xFE0F | 0xE0100..=0xE01EF
    )
}

fn load_source(name: &str, source: &FontSource) -> Result<Arc<[u8]>, FontError> {
    match source {
        FontSource::Path(path) => {
            let bytes = std::fs::read(path).map_err(|source| FontError::Io {
                name: format!("{name} ({})", path.display()),
                source,
            })?;
            Ok(Arc::from(bytes))
        }
        FontSource::Bytes(bytes) => Ok(Arc::clone(bytes)),
    }
}

fn load_face_spec(
    name: &str,
    face_spec: &FaceSpec,
    include_line_gap: bool,
    line_height_scale: f64,
    upright_idx: usize,
    upright: &LoadedFont,
) -> Result<LoadedFont, FontError> {
    if let Some(ref source) = face_spec.source {
        let bytes = load_source(name, source)?;
        build_loaded_font(
            name.to_owned(),
            bytes,
            face_spec.face_index,
            &face_spec.variations,
            include_line_gap,
            line_height_scale,
            None,
            None,
        )
    } else if !face_spec.variations.is_empty() {
        let base_idx = upright.instance_of.unwrap_or(upright_idx);
        build_loaded_font(
            name.to_owned(),
            Arc::clone(&upright.bytes),
            upright.face_index,
            &face_spec.variations,
            include_line_gap,
            line_height_scale,
            Some(base_idx),
            Some(Arc::clone(&upright.cmap)),
        )
    } else {
        Err(FontError::EmptyFaceSpec {
            name: name.to_owned(),
        })
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal constructor forwarding parsed font metadata and optional shared cmap"
)]
fn build_loaded_font(
    name: String,
    bytes: Arc<[u8]>,
    face_index: u32,
    variations: &[Variation],
    include_line_gap: bool,
    line_height_scale: f64,
    instance_of: Option<usize>,
    shared_cmap: Option<Arc<CmapCache>>,
) -> Result<LoadedFont, FontError> {
    let (face, variation_tags) = parse_and_vary(&name, &bytes, face_index, variations)?;
    let upem = face.units_per_em();
    let extents =
        FontExtents::from_face(&face, include_line_gap).with_line_height(line_height_scale);
    let cmap = shared_cmap.unwrap_or_else(|| Arc::new(CmapCache::from_face(&face)));
    Ok(LoadedFont {
        name,
        bytes,
        face_index,
        variation_tags,
        cmap,
        upem,
        extents,
        instance_of,
        #[cfg(test)]
        parse_calls: std::sync::atomic::AtomicUsize::new(0),
    })
}

fn parse_and_vary<'a>(
    name: &str,
    bytes: &'a [u8],
    face_index: u32,
    variations: &[Variation],
) -> Result<(TtfFace<'a>, Vec<(Tag, f32)>), FontError> {
    let mut face = TtfFace::parse(bytes, face_index).map_err(|error| FontError::Parse {
        name: name.to_owned(),
        error,
    })?;
    let mut validated = Vec::with_capacity(variations.len());
    if !variations.is_empty() {
        let axes: Vec<_> = face.variation_axes().into_iter().collect();
        for var in variations {
            let tag = Tag::from_bytes(&var.tag);
            let tag_str = String::from_utf8_lossy(&var.tag).into_owned();
            let axis =
                axes.iter()
                    .find(|a| a.tag == tag)
                    .ok_or_else(|| FontError::UnknownAxis {
                        name: name.to_owned(),
                        tag: tag_str.clone(),
                        available: axes
                            .iter()
                            .map(|a| String::from_utf8_lossy(&a.tag.to_bytes()).into_owned())
                            .collect(),
                    })?;
            if !var.value.is_finite() || var.value < axis.min_value || var.value > axis.max_value {
                return Err(FontError::AxisOutOfRange {
                    name: name.to_owned(),
                    tag: tag_str,
                    value: var.value,
                    min: axis.min_value,
                    max: axis.max_value,
                });
            }
            face.set_variation(tag, var.value);
            validated.push((tag, var.value));
        }
    }
    Ok((face, validated))
}

#[cfg(test)]
mod tests {
    use std::hint::black_box;
    use std::path::Path;
    use std::time::Instant;

    use super::*;

    #[test]
    #[ignore = "baseline microbench for Bet B1; run in --release with -- --ignored --nocapture"]
    fn bench_b1_cluster_cache_hits() {
        const BATCHES: usize = 200;
        const LOOKUPS_PER_BATCH: usize = 1_000;
        const TOTAL_LOOKUPS: usize = BATCHES * LOOKUPS_PER_BATCH;

        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("crates/")
            .parent()
            .expect("workspace root");
        let specs = crate::default_font_chain(&workspace_root.join("assets/fonts"));
        let emoji =
            crate::EmojiSheetIndex::load(&workspace_root.join("assets/atlas/emoji-sheet.bin"))
                .expect("load emoji-sheet.bin");
        let mut atlas = FontAtlas::load(&specs)
            .expect("load default font chain")
            .with_emoji_source(emoji);
        let family = atlas
            .family_id(crate::MONASPACE_NEON_FAMILY)
            .unwrap_or_else(|| atlas.default_family());

        let clusters: [&str; 32] = [
            "e\u{0301}",
            "a\u{0308}",
            "o\u{0302}",
            "u\u{0300}",
            "n\u{0303}",
            "c\u{0327}",
            "A\u{030A}",
            "s\u{030C}",
            "x\u{0301}",
            "q\u{0308}\u{0304}",
            "a\u{0301}\u{0323}",
            "o\u{0304}\u{0301}",
            "i\u{0308}",
            "z\u{0307}",
            "g\u{0306}",
            "u\u{030B}",
            "\u{1F469}\u{200D}\u{1F4BB}",
            "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}",
            "\u{2705}\u{FE0F}",
            "\u{26A0}\u{FE0F}",
            "\u{2764}\u{FE0F}",
            "\u{2764}\u{FE0E}",
            "\u{2728}\u{FE0F}",
            "\u{1F44D}\u{1F3FD}",
            "\u{1F44B}\u{1F3FC}",
            "\u{1F1FA}\u{1F1F8}",
            "\u{1F1EF}\u{1F1F5}",
            "1\u{FE0F}\u{20E3}",
            "2\u{FE0F}\u{20E3}",
            "\u{1F3F3}\u{FE0F}\u{200D}\u{1F308}",
            "\u{2699}\u{FE0F}",
            "\u{270F}\u{FE0F}",
        ];
        for &c in &clusters {
            assert!(c.chars().count() >= 2, "cluster {c:?} must be multi-scalar");
            let slot = atlas.cluster(family, Face::Regular, c);
            black_box(slot);
        }
        let cached_count =
            |a: &FontAtlas| -> usize { a.cluster_cache.iter().map(FxHashMap::len).sum() };
        assert_eq!(cached_count(&atlas), clusters.len());

        let mut batch_ns = Vec::with_capacity(BATCHES);
        let mut slot_acc = 0u32;
        let total_start = Instant::now();
        for batch in 0..BATCHES {
            let t0 = Instant::now();
            let base = batch * LOOKUPS_PER_BATCH;
            for j in 0..LOOKUPS_PER_BATCH {
                let cluster = black_box(clusters[(base + j) & 31]);
                let slot = atlas.cluster(family, Face::Regular, cluster);
                slot_acc = slot_acc.wrapping_add(slot);
            }
            batch_ns.push(t0.elapsed().as_nanos());
        }
        let total_ms = total_start.elapsed().as_secs_f64() * 1e3;
        black_box(slot_acc);
        assert_eq!(
            cached_count(&atlas),
            clusters.len(),
            "all timed lookups must hit cluster_cache"
        );

        batch_ns.sort_unstable();
        let p50_ns = batch_ns[BATCHES / 2] as f64 / LOOKUPS_PER_BATCH as f64;
        let p95_ns = batch_ns[((BATCHES - 1) * 95) / 100] as f64 / LOOKUPS_PER_BATCH as f64;
        let mean_ns = batch_ns.iter().sum::<u128>() as f64 / TOTAL_LOOKUPS as f64;
        println!(
            "bench_b1_cluster_cache_hits clusters={} lookups={TOTAL_LOOKUPS}: \
             p50={p50_ns:.1} ns/lookup p95={p95_ns:.1} ns/lookup mean={mean_ns:.1} ns/lookup \
             total={total_ms:.2} ms",
            clusters.len(),
        );
    }

    #[test]
    fn a_frozen_atlas_hands_out_nothing_new_and_nothing_at_or_above_its_mark() {
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("crates/")
            .parent()
            .expect("workspace root");
        let specs = crate::default_font_chain(&workspace_root.join("assets/fonts"));
        let mut atlas = FontAtlas::load(&specs).expect("load default font chain");
        let family = atlas.family_ids().into_iter().next().expect("a family");
        let family = atlas.family_id(family).expect("its id");

        // Three letters, then two stacks of marks no font has precomposed (composite slots),
        // then two more letters.
        let plain_a = atlas.glyph(family, Face::Regular, 'a');
        let plain_e = atlas.glyph(family, Face::Regular, 'e');
        let e_acute = atlas.glyph(family, Face::Regular, '\u{00e9}');
        let early_stack = "a\u{0301}\u{0302}\u{0303}";
        let late_stack = "a\u{0304}\u{0305}\u{0306}";
        let early = atlas.cluster(family, Face::Regular, early_stack);
        let late = atlas.cluster(family, Face::Regular, late_stack);
        let plain_z = atlas.glyph(family, Face::Regular, 'z');
        let n_tilde = atlas.glyph(family, Face::Regular, '\u{00f1}');
        assert!(plain_a < plain_e && plain_e < e_acute && e_acute < early && early < late);
        assert!(late < plain_z && plain_z < n_tilde);
        assert_eq!(atlas.frozen_from(), None);

        // The holder had room for everything up to the second stack, which never got there.
        atlas.freeze(late);
        assert_eq!(atlas.frozen_from(), Some(late));
        let slots = atlas.slot_count();
        let cached: usize = atlas.cluster_cache.iter().map(FxHashMap::len).sum();

        // Below the mark: as ever.
        assert_eq!(atlas.glyph(family, Face::Regular, 'a'), plain_a);
        assert_eq!(atlas.cluster(family, Face::Regular, early_stack), early);
        // At the mark, though cached: its first letter stands for it. A letter above the mark
        // is nothing, alone or under marks.
        assert_eq!(atlas.cluster(family, Face::Regular, late_stack), plain_a);
        assert_eq!(atlas.glyph(family, Face::Regular, 'z'), BLANK_SLOT);
        assert_eq!(
            atlas.cluster(family, Face::Regular, "z\u{0301}\u{0302}\u{0303}"),
            BLANK_SLOT
        );
        // Never composed: its first letter as written, if that was asked for before.
        assert_eq!(
            atlas.cluster(family, Face::Regular, "e\u{0301}\u{0302}\u{0303}"),
            plain_e
        );
        assert_eq!(
            atlas.cluster(family, Face::Regular, "o\u{0301}\u{0302}\u{0303}"),
            BLANK_SLOT,
            "a letter nobody asked for was made for a frozen atlas"
        );
        // A glyph never asked for: nothing.
        assert_eq!(atlas.glyph(family, Face::Regular, '\u{0416}'), BLANK_SLOT);
        assert_eq!(atlas.cluster(family, Face::Regular, "\u{0416}"), BLANK_SLOT);
        // However much is asked, nothing is made and nothing is kept.
        for n in 0..500u32 {
            let mark = char::from_u32(0x0300 + n % 0x60).expect("a combining mark");
            let text: String = ['e', '\u{0301}', mark, '\u{0303}', '\u{0304}']
                .iter()
                .collect();
            assert_eq!(atlas.cluster(family, Face::Regular, &text), plain_e);
            let _ = atlas.glyph_u32(family, Face::Regular, 0x4e00 + n);
        }
        assert_eq!(atlas.slot_count(), slots, "a frozen atlas made slots");
        assert_eq!(
            atlas
                .cluster_cache
                .iter()
                .map(FxHashMap::len)
                .sum::<usize>(),
            cached,
            "a frozen atlas kept the clusters it was asked for"
        );
        // A run of text takes its letters from the same tables, and the lists of what is
        // cached are for whoever copies them (a scene's glyph trie): neither hands out a
        // slot from the mark up.
        let mut run = Vec::new();
        let cols = atlas.resolve_text_into(family, Face::Regular, "a ze", &mut run);
        assert_eq!(
            cols, 4,
            "a letter that draws nothing still takes its column"
        );
        let run: Vec<(Slot, u32)> = run.iter().map(|g| (g.slot, g.col_offset)).collect();
        assert_eq!(run, [(plain_a, 0), (plain_e, 3)]);
        let clusters: Vec<(&str, Slot)> =
            atlas.cached_clusters_for(family, Face::Regular).collect();
        assert_eq!(clusters, [(early_stack, early)]);
        let scalars: Vec<(u32, Slot)> = atlas.cached_scalars_for(family, Face::Regular).collect();
        assert_eq!(scalars, [(0xe9, e_acute)]);
        // A later freeze cannot thaw what an earlier one froze.
        atlas.freeze(late + 100);
        assert_eq!(atlas.frozen_from(), Some(late));
    }

    #[test]
    fn cluster_cache_hits_preserve_slots_and_invalidate_on_emoji_source_change() {
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("crates/")
            .parent()
            .expect("workspace root");
        let specs = crate::default_font_chain(&workspace_root.join("assets/fonts"));
        let mut atlas = FontAtlas::load(&specs).expect("load default font chain");
        let epoch_initial = atlas.routing_epoch();

        let other = FontAtlas::load(&specs).expect("load second atlas");
        assert_ne!(
            other.routing_epoch(),
            epoch_initial,
            "freshly loaded atlases must carry distinct routing epochs"
        );

        let family = atlas
            .family_id(crate::MONASPACE_NEON_FAMILY)
            .unwrap_or_else(|| atlas.default_family());
        let reg_e = atlas.cluster(family, Face::Regular, "e\u{0301}");
        let bold_e = atlas.cluster(family, Face::Bold, "e\u{0301}");
        assert_ne!(reg_e, BLANK_SLOT);
        assert_eq!(atlas.cluster(family, Face::Regular, "e\u{0301}"), reg_e);
        assert_eq!(atlas.cluster(family, Face::Bold, "e\u{0301}"), bold_e);
        assert_eq!(
            atlas.cluster_cache.iter().filter(|m| !m.is_empty()).count(),
            2
        );

        let emoji =
            crate::EmojiSheetIndex::load(&workspace_root.join("assets/atlas/emoji-sheet.bin"))
                .expect("load emoji-sheet.bin");
        let heart_before = atlas.cluster(family, Face::Regular, "\u{2764}\u{FE0F}");
        atlas.set_emoji_source(Some(Arc::new(emoji)));
        assert_ne!(atlas.routing_epoch(), epoch_initial);
        assert!(atlas.cluster_cache.iter().all(FxHashMap::is_empty));

        let heart_after = atlas.cluster(family, Face::Regular, "\u{2764}\u{FE0F}");
        assert_ne!(heart_after, BLANK_SLOT);
        assert_ne!(heart_after, heart_before);
        assert!(atlas.is_bitmap_slot(heart_after));
        assert_eq!(
            atlas.cluster(family, Face::Regular, "\u{2764}\u{FE0F}"),
            heart_after
        );
    }

    #[test]
    fn loaded_font_cmap_cache_matches_ttf_parser_and_skips_reparse_on_fallback_misses() {
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("crates/")
            .parent()
            .expect("workspace root");
        let specs = crate::default_font_chain(&workspace_root.join("assets/fonts"));
        let mut atlas = FontAtlas::load(&specs).expect("load default font chain");

        // Exhaustive parity check across the entire BMP (0..=0xFFFF), the emoji/symbol planes
        // (0x1F000..=0x1FFFF), all mapped cmap codepoints, and out-of-range/surrogate edges:
        // cached CmapCache must match fresh TtfFace::parse().glyph_index 100%.
        for font_idx in 0..atlas.font_count() {
            let Some(loaded) = atlas.ensure_font(font_idx) else {
                continue;
            };
            let raw_face =
                TtfFace::parse(&loaded.bytes, loaded.face_index).expect("parse raw face");
            let check = |cp: u32| {
                let expected = char::from_u32(cp)
                    .and_then(|ch| raw_face.glyph_index(ch))
                    .map(|g| g.0)
                    .filter(|&g| g != 0);
                assert_eq!(
                    loaded.glyph_id(cp),
                    expected,
                    "cmap mismatch on font '{}' U+{cp:04X}",
                    loaded.name
                );
            };
            for cp in (0u32..=0xFFFF)
                .chain(0x1F000..=0x1FFFF)
                .chain(0xE0000..=0xE0200)
                .chain([0x10_FFFD, 0x10_FFFF, 0x11_0000, u32::MAX])
            {
                check(cp);
            }
            // Also verify every single codepoint present in any cmap subtable of this font.
            if let Some(cmap) = raw_face.tables().cmap {
                for subtable in cmap.subtables {
                    if subtable.is_unicode() {
                        subtable.codepoints(check);
                    }
                }
            }
        }

        // Snapshot parse_calls across all loaded fonts, then probe hundreds of uncovered
        // private-use / unassigned codepoints (fallback misses) + repeated glyph_id queries:
        // parse_calls must stay 100% unchanged (ZERO TtfFace::parse calls on miss probes).
        let parses_before: Vec<usize> = (0..atlas.font_count())
            .map(|i| {
                atlas
                    .ensure_font(i)
                    .map_or(0, |f| f.parse_calls.load(Ordering::Relaxed))
            })
            .collect();

        let fam = atlas.default_family();
        // Plane-16 high private/non-character range uncovered by all bundled fonts:
        for cp in 0x10_FF00u32..0x10_FF80u32 {
            assert_eq!(atlas.glyph_u32(fam, Face::Regular, cp), BLANK_SLOT);
        }
        // Also probe every loaded font's glyph_id directly for hits and misses.
        for font_idx in 0..atlas.font_count() {
            if let Some(loaded) = atlas.ensure_font(font_idx) {
                let _ = loaded.glyph_id('A' as u32);
                let _ = loaded.glyph_id(0x10_FFFD);
            }
        }

        let parses_after: Vec<usize> = (0..atlas.font_count())
            .map(|i| {
                atlas
                    .ensure_font(i)
                    .map_or(0, |f| f.parse_calls.load(Ordering::Relaxed))
            })
            .collect();
        assert_eq!(
            parses_before, parses_after,
            "fallback probes and cmap misses must not re-parse ttf_parser::Face"
        );
    }

    #[test]
    fn slot_advance_em_records_outlines_sprites_bitmaps_and_composites() {
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("crates/")
            .parent()
            .expect("workspace root");
        let specs = crate::default_font_chain(&workspace_root.join("assets/fonts"));
        let emoji =
            crate::EmojiSheetIndex::load(&workspace_root.join("assets/atlas/emoji-sheet.bin"))
                .expect("load emoji-sheet.bin");
        let mut atlas = FontAtlas::load(&specs)
            .expect("load default font chain")
            .with_emoji_source(emoji);
        let cousine = atlas.family_id("cousine").expect("cousine family");
        let cm = atlas.family_metrics(cousine);
        let expected_cousine_adv = (cm.advance_fu as f64 / cm.extents.em_height()) as f32;

        assert_eq!(atlas.slot_advance_em(BLANK_SLOT), 0.0);

        let a_slot = atlas.glyph(cousine, Face::Regular, 'A');
        assert_eq!(
            atlas.slot_advance_em(a_slot).to_bits(),
            expected_cousine_adv.to_bits(),
            "Cousine 'A' advance_em must match exact advance_fu / em_height"
        );

        let box_slot = atlas.glyph(cousine, Face::Regular, '─');
        assert!(atlas.is_sprite_slot(box_slot));
        assert_eq!(
            atlas.slot_advance_em(box_slot).to_bits(),
            cm.aspect.to_bits(),
            "sprite advance_em must match its family cell aspect"
        );

        let emoji_slot = atlas.glyph(cousine, Face::Regular, '😀');
        assert!(atlas.is_bitmap_slot(emoji_slot));
        let dm = atlas.family_metrics(atlas.default_family());
        let expected_bitmap_adv = ((2 * dm.advance_fu) as f64 / dm.extents.em_height()) as f32;
        assert_eq!(
            atlas.slot_advance_em(emoji_slot).to_bits(),
            expected_bitmap_adv.to_bits(),
            "bitmap emoji advance_em must match 2x primary cell advance"
        );

        let comp_slot = atlas.cluster(cousine, Face::Regular, "x\u{0301}");
        assert!(atlas.is_composite_slot(comp_slot));
        assert!(
            (atlas.slot_advance_em(comp_slot) - expected_cousine_adv).abs() < 1e-6,
            "composite cluster advance_em must match its base cell advance"
        );

        // BMP Emoji_Presentation=Yes (⚡, ⌚, ✅, ✨, ⭐) prefer colour bitmap, while explicit
        // VS15 (U+FE0E) still forces monochrome outline rendering.
        for ch in ['⚡', '⌚', '✅', '✨', '⭐'] {
            let s = atlas.glyph(cousine, Face::Regular, ch);
            assert!(
                atlas.is_bitmap_slot(s),
                "BMP Emoji_Presentation '{ch}' (U+{:04X}) must route to bitmap",
                ch as u32
            );
        }
        let bolt_text = atlas.cluster(cousine, Face::Regular, "\u{26A1}\u{FE0E}");
        assert!(
            !atlas.is_bitmap_slot(bolt_text),
            "VS15 bolt must stay monochrome outline"
        );
    }

    #[test]
    fn slot_modes_match_provenance_maps_across_all_slot_kinds() {
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("crates/")
            .parent()
            .expect("workspace root");
        let specs = crate::default_font_chain(&workspace_root.join("assets/fonts"));
        let emoji =
            crate::EmojiSheetIndex::load(&workspace_root.join("assets/atlas/emoji-sheet.bin"))
                .expect("load emoji-sheet.bin");
        let mut atlas = FontAtlas::load(&specs)
            .expect("load default font chain")
            .with_emoji_source(emoji);
        let fam = atlas.default_family();

        let outline = atlas.glyph(fam, Face::Regular, 'A');
        let sprite_box = atlas.glyph(fam, Face::Regular, '╭');
        let sprite_braille = atlas.glyph(fam, Face::Regular, '⣿');
        let bitmap = atlas.glyph(fam, Face::Regular, '😀');
        let composite = atlas.cluster(fam, Face::Regular, "x\u{0301}");
        let external = atlas.allocate_slot();

        assert!(!atlas.is_bitmap_slot(BLANK_SLOT) && !atlas.is_sprite_slot(BLANK_SLOT));
        assert!(!atlas.is_bitmap_slot(outline) && !atlas.is_sprite_slot(outline));
        assert!(!atlas.is_bitmap_slot(sprite_box) && atlas.is_sprite_slot(sprite_box));
        assert!(!atlas.is_bitmap_slot(sprite_braille) && atlas.is_sprite_slot(sprite_braille));
        assert!(atlas.is_bitmap_slot(bitmap) && !atlas.is_sprite_slot(bitmap));
        assert!(!atlas.is_bitmap_slot(composite) && !atlas.is_sprite_slot(composite));
        assert!(!atlas.is_bitmap_slot(external) && !atlas.is_sprite_slot(external));
        assert!(!atlas.is_bitmap_slot(u32::MAX) && !atlas.is_sprite_slot(u32::MAX));

        for slot in 0..atlas.slot_count() {
            assert_eq!(
                atlas.is_bitmap_slot(slot),
                atlas.bitmap_sources.contains_key(&slot),
                "bitmap mode mismatch at slot {slot}"
            );
            assert_eq!(
                atlas.is_sprite_slot(slot),
                atlas.sprite_sources.contains_key(&slot),
                "sprite mode mismatch at slot {slot}"
            );
        }
    }

    #[test]
    fn resolve_text_into_ascii_fast_path_matches_grapheme_reference() {
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("crates/")
            .parent()
            .expect("workspace root");
        let specs = crate::default_font_chain(&workspace_root.join("assets/fonts"));
        let mut atlas_fast = FontAtlas::load(&specs).expect("load fast atlas");
        let mut atlas_ref = FontAtlas::load(&specs).expect("load ref atlas");
        let fam = atlas_fast.default_family();

        let samples = [
            "",
            "   ",
            "Hello, world! 0123456789 ~!@#$%^&*()-_=+[]{}|;:',.<>/?",
            "\x00\x01\t\r\n\x1f leading and \r\n trailing \x7f",
            " \r\n\t ",
            "a b  c   d",
        ];

        // Check both cold (first pass) and warm (second pass) parity against grapheme_clusters.
        for _pass in 0..2 {
            for face in [Face::Regular, Face::Bold, Face::Italic, Face::BoldItalic] {
                for &text in &samples {
                    let mut fast_out = Vec::new();
                    let fast_cols = atlas_fast.resolve_text_into(fam, face, text, &mut fast_out);

                    let mut ref_out = Vec::new();
                    let mut ref_cols = 0u32;
                    for cluster in grapheme_clusters(text) {
                        let span_cols = cluster_display_width(cluster);
                        if span_cols > 0 && !is_blank_cluster(cluster) {
                            let slot = atlas_ref.cluster(fam, face, cluster);
                            if slot != BLANK_SLOT {
                                ref_out.push(ResolvedTextGlyph {
                                    slot,
                                    col_offset: ref_cols,
                                    span_cols,
                                    is_bitmap: atlas_ref.is_bitmap_slot(slot),
                                    is_sprite: atlas_ref.is_sprite_slot(slot),
                                });
                            }
                        }
                        ref_cols = ref_cols.saturating_add(u32::from(span_cols));
                    }

                    assert_eq!(fast_cols, ref_cols, "col mismatch for {text:?} ({face:?})");
                    assert_eq!(fast_out, ref_out, "glyph mismatch for {text:?} ({face:?})");
                }
            }
        }
    }

    #[test]
    fn sprite_lut_and_cached_iterators_match_direct_routing() {
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("crates/")
            .parent()
            .expect("workspace root");
        let specs = crate::default_font_chain(&workspace_root.join("assets/fonts"));
        let emoji =
            crate::EmojiSheetIndex::load(&workspace_root.join("assets/atlas/emoji-sheet.bin"))
                .expect("load emoji-sheet.bin");
        let mut atlas = FontAtlas::load(&specs)
            .expect("load default font chain")
            .with_emoji_source(emoji);
        let fam = atlas.default_family();

        // Warm all 160 box-drawing + block-element sprites via Regular and check Bold hits LUT.
        for cp in SPRITE_LUT_BASE..SPRITE_LUT_BASE + SPRITE_LUT_LEN as u32 {
            let reg = atlas.glyph_u32(fam, Face::Regular, cp);
            assert_ne!(reg, BLANK_SLOT);
            assert!(atlas.is_sprite_slot(reg));
            let bold = atlas.glyph_u32(fam, Face::Bold, cp);
            assert_eq!(bold, reg, "sprite U+{cp:04X} must be face-independent");
        }
        let lambda = atlas.glyph(fam, Face::Regular, 'λ');
        let rocket = atlas.glyph(fam, Face::Regular, '🚀');
        let cluster = atlas.cluster(fam, Face::Regular, "x\u{0301}");

        let scalars: FxHashMap<u32, Slot> = atlas.cached_scalars_for(fam, Face::Regular).collect();
        assert_eq!(scalars.get(&('λ' as u32)), Some(&lambda));
        assert_eq!(scalars.get(&('🚀' as u32)), Some(&rocket));
        assert_eq!(
            scalars.get(&0x2500),
            Some(&atlas.glyph_u32(fam, Face::Regular, 0x2500))
        );
        assert_eq!(
            scalars.get(&0x259F),
            Some(&atlas.glyph_u32(fam, Face::Regular, 0x259F))
        );
        // Ensure zero duplicate codepoints from cached_scalars_for.
        let scalar_vec: Vec<_> = atlas.cached_scalars_for(fam, Face::Regular).collect();
        assert_eq!(scalar_vec.len(), scalars.len());

        let clusters: FxHashMap<&str, Slot> =
            atlas.cached_clusters_for(fam, Face::Regular).collect();
        assert_eq!(clusters.get("x\u{0301}"), Some(&cluster));

        // Cache invalidation clears sprite_lut, lookup_cache, and cluster_cache.
        atlas.invalidate_routing_caches();
        assert_eq!(atlas.cached_scalars_for(fam, Face::Regular).count(), 0);
        assert_eq!(atlas.cached_clusters_for(fam, Face::Regular).count(), 0);
    }
}
