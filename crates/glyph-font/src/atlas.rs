//! Runtime font chain and growable Slug atlas.
//!
//! Combines `FontChain` routing (families, bold/italic/bold-italic faces, variable-font
//! instances, shared fallback fonts, cell-generated terminal sprites, combining-mark composite
//! clusters, and optional colour-emoji bitmaps) with on-demand Slug curve encoding into a
//! growable [`crate::buffer::SlugBuffer`].
//!
//! A [`Slot`] is a plain `u32` (slot 0 = blank). Cell sprites route before any font into
//! glyph-map mode `3` (`GLYPH_MODE_SPRITE`). Colour emoji routed through an attached
//! [`crate::emoji::EmojiSource`] write `[0, 0, GLYPH_MODE_BITMAP (1), emoji_cell]` — the exact
//! format `assets/atlas/glyphmap.bin` and `glyph-compose`'s `stage_cells.wgsl` expect.

mod cluster;
mod loader;
mod resolve;
mod slots;
mod types;

#[cfg(test)]
mod tests;

pub use resolve::FontAtlas;
pub(crate) use types::CmapCache;
#[cfg(feature = "term-cells")]
pub use types::ResolvedCell;
pub use types::{
    Face, FamilyId, FontError, FontFaceData, MissingGlyphPolicy, ResolvedTextGlyph, Slot, SlotInfo,
    SlotKind,
};
