//! Run-time font loading and Slug quadratic-curve atlas (`out/WALL-PLAN-2026-11-26.md`, package C).
//!
//! Loads TrueType (`glyf`), variable TrueType (`fvar`/`gvar`), and OpenType CFF font files at
//! run time, generates terminal cell sprites (box drawing, blocks, braille, legacy computing,
//! powerline), composes combining-mark clusters, routes colour emoji through an attached
//! [`EmojiSource`], normalises glyph outlines into the engine's Slug RGBA32Uint texture layout
//! (`assets/atlas/FORMAT.md`), and grows the backing textures on demand while reporting exact
//! dirty texel spans for incremental GPU upload.
//!
//! # Quick start
//!
//! ```no_run
//! use std::path::Path;
//! use glyph_font::{default_font_chain, EmojiSheetIndex, Face, FontAtlas, MONASPACE_NEON_FAMILY};
//!
//! let specs = default_font_chain(Path::new("assets/fonts"));
//! let emoji = EmojiSheetIndex::load(Path::new("assets/atlas/emoji-sheet.bin")).expect("emoji sheet");
//! let mut atlas = FontAtlas::load(&specs)
//!     .expect("load default fonts")
//!     .with_emoji_source(emoji);
//! let neon = atlas.family_id(MONASPACE_NEON_FAMILY).expect("monaspace-neon family");
//! let slot = atlas.glyph(neon, Face::Bold, 'A');
//! let sprite = atlas.glyph(neon, Face::Regular, '╭');
//! let cluster = atlas.cluster(neon, Face::Regular, "x\u{0301}");
//! let dirty = atlas.take_dirty();
//! # let _ = (slot, sprite, cluster, dirty);
//! ```

pub mod atlas;
pub mod banded;
pub mod buffer;
pub mod cache_atlas;
pub mod constants;
pub mod emoji;
pub mod encode;
pub mod families;
pub(crate) mod fast_hash;
pub mod metrics;
pub mod raster;
pub mod sprites;
pub mod system;
pub mod text_run;

#[cfg(feature = "term-cells")]
pub use atlas::ResolvedCell;
pub use atlas::{
    Face, FamilyId, FontAtlas, FontError, FontFaceData, MissingGlyphPolicy, ResolvedTextGlyph,
    Slot, SlotInfo, SlotKind,
};
pub use banded::{
    banded_advance_em, banded_curve_count, banded_mode, encode_banded_glyph_texels,
    encode_banded_ink_glyph_texels, pack_banded_glyphmap_texel, unpack_banded_ink_header,
    BandedDirty, BandedSlugBuffer, FULL_CELL_BBOX_U32, MAX_BANDED_CURVES,
};
pub use buffer::{
    texel_range_to_rects, DirtyUpdate, SlugBuffer, TexelRect, TextureBacking, TextureDirty,
};
pub use cache_atlas::{
    GlyphCacheAtlas, GlyphCacheEntry, GlyphCacheKey, GlyphCacheSync, PendingGlyphBake,
    CACHE_GUTTER_PX, CACHE_MAX_GLYPH_H, CACHE_MAX_GLYPH_W,
};
pub use constants::{
    pack_u16, unpack_u16, BLANK_SLOT, CURVE_INITIAL_ROWS, GLYPH_MODE_BITMAP, GLYPH_MODE_INK,
    GLYPH_MODE_OUTLINE, GLYPH_MODE_SPRITE, MAP_INITIAL_ROWS, TEXELS_PER_CURVE, TEXTURE_WIDTH,
    U32S_PER_CURVE, U32S_PER_TEXEL,
};
pub use emoji::{EmojiSheetError, EmojiSheetIndex, EmojiSource, G3esCellEntry};
pub use encode::{
    compute_bbox, encode_composite_part_curves, encode_glyph, encode_ink_glyph, encode_raw_curves,
    encode_raw_ink_curves, extract_raw_curves, is_cff_face, reverse_curves, CompositePart, Curve,
    CurveBBox, EncodedGlyph, EncodedInkGlyph, InkBounds, OutlineCollector, PackedCurve,
};
pub use families::{
    bundled_family_spec, cousine_family_spec, default_font_chain, default_font_chain_lazy,
    fallback_font_chain, monaspace_family_spec, noto_sans_family_spec, FaceSpec, FontChainBuilder,
    FontSource, FontSpec, Variation, DEFAULT_FONT_FAMILY, DEFAULT_SYSTEM_MONOSPACE_FAMILIES,
    DEFAULT_SYSTEM_SANS_FAMILIES, MONASPACE_ARGON_FAMILY, MONASPACE_NEON_FAMILY, NOTO_SANS_FAMILY,
};
pub use metrics::{
    compute_cell_metrics, compute_sprite_metrics, derive_char_size, snap_cell_dimension, CharSize,
    FamilyMetrics, FontExtents, LineMetrics, RawLineMetrics, WorldCellMetrics, LETTER_SPACING,
    LINE_PITCH,
};
pub use sprites::{
    encode_sprite, is_sprite_codepoint, sprite_outline, SpriteMetrics, SpriteOutline,
    SPRITE_VERSION,
};
pub use system::{
    find_os_fallback_font_for_codepoint, find_os_fallback_fonts_for_codepoints,
    normalize_family_key, resolve_family_chain, resolve_family_spec, resolve_ui_sans_family_chain,
    resolve_ui_sans_family_spec, system_font_dirs, OsFallbackFont,
};
pub use text_run::{
    char_display_width, cluster_display_width, grapheme_clusters, is_blank_cluster,
    is_bmp_emoji_presentation, is_non_printing_or_zero_width, text_display_cols, GraphemeClusters,
};
