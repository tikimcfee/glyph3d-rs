//! Unified layout backend dispatch container (`LayoutEngine`).

use glyph_scene_data::layout_types::{
    BackendPhases, GlyphArena, GlyphRecord, ItemPlacement, LayoutError, LayoutGlyphs, LayoutItem,
    VerifyLayout,
};

/// A unified container for layout engines (today one: the pure-Rust HyperLayout).
/// Allows versioned or alternative layout engines to be integrated cleanly behind a common interface.
pub enum LayoutEngine {
    Hyper(crate::layout_hyper::HyperLayout),
}

impl Default for LayoutEngine {
    fn default() -> Self {
        Self::hyper()
    }
}

impl LayoutEngine {
    /// Constructs a HyperLayout engine (parallel Rayon CPU layout).
    pub fn hyper() -> Self {
        Self::Hyper(crate::layout_hyper::HyperLayout::new())
    }

    /// A HyperLayout engine laying out for a field: it emits `field_mode`'s
    /// own slot format directly (20 B `DerivedSlot`s in host blocks), which
    /// the field then keeps with no transcode, checked against `home`.
    pub fn hyper_for_field(
        home: crate::budget::SlotHome,
        field_mode: glyph_field::GlyphFieldMode,
    ) -> Self {
        Self::Hyper(crate::layout_hyper::HyperLayout::for_field(
            home, field_mode,
        ))
    }

    /// Sets prefetched inputs from the background prefetch thread for HyperLayout.
    pub fn set_hyper_prefetched(&mut self, data: crate::layout_hyper::PrefetchedHyperData) {
        let Self::Hyper(h) = self;
        h.set_prefetched(data);
    }

    /// Configure whether Pass 2 builds per-item `(glyph_id, color)` emoji tint pairs
    /// (`true` by default).
    pub fn with_emoji_tints(mut self, collect: bool) -> Self {
        let Self::Hyper(ref mut h) = self;
        h.set_emoji_tints(collect);
        self
    }

    /// Toggle whether Pass 2 builds per-item emoji tint pairs.
    pub fn set_emoji_tints(&mut self, collect: bool) {
        let Self::Hyper(h) = self;
        h.set_emoji_tints(collect);
    }

    /// Run `HyperLayout` with 2-phase Pass-1 miss collection against a live
    /// [`glyph_font::FontAtlas`] and [`glyph_text::TrieSnapshot`].
    pub fn run_with_atlas(
        &mut self,
        items: &[LayoutItem<'_>],
        arena: &mut GlyphArena,
        font_atlas: &mut glyph_font::FontAtlas,
        snapshot: &mut glyph_text::TrieSnapshot,
    ) -> Result<(Vec<ItemPlacement>, crate::layout_hyper::Pass1MissStats), LayoutError> {
        let Self::Hyper(h) = self;
        h.run_with_atlas(items, arena, font_atlas, snapshot)
    }

    /// Run `HyperLayout` against an already-warm [`glyph_text::LayoutTrie`] (such as
    /// `&TrieSnapshot` or `&TrieTable`) without mutating a `FontAtlas`.
    pub fn layout_with_trie<T: glyph_text::LayoutTrie + ?Sized>(
        &mut self,
        items: &[LayoutItem<'_>],
        arena: &mut GlyphArena,
        trie: &T,
    ) -> Result<Vec<ItemPlacement>, LayoutError> {
        let Self::Hyper(h) = self;
        h.layout_with_trie(items, arena, trie)
    }

    /// Retrieve generic backend execution phases.
    pub fn phases(&self) -> BackendPhases {
        BackendPhases::default()
    }
}

impl LayoutGlyphs for LayoutEngine {
    fn name(&self) -> &'static str {
        match self {
            Self::Hyper(b) => b.name(),
        }
    }

    fn layout_validated_items(
        &mut self,
        items: &[LayoutItem<'_>],
        arena: &mut GlyphArena,
    ) -> Result<Vec<ItemPlacement>, LayoutError> {
        match self {
            Self::Hyper(b) => b.layout_validated_items(items, arena),
        }
    }
}

impl VerifyLayout for LayoutEngine {
    fn layout_validated_items_recording(
        &mut self,
        items: &[LayoutItem<'_>],
        arena: &mut GlyphArena,
    ) -> Result<(Vec<ItemPlacement>, Vec<GlyphRecord>), LayoutError> {
        match self {
            Self::Hyper(b) => b.layout_validated_items_recording(items, arena),
        }
    }
}
