//! Staged scene payload handed from text, repo, and agent producers to
//! `GlyphScene::new`.

use glyph_scene_data::{GroupRow, PickContext, SegCull};

/// The staged result: instances + group rows + world bounds (for camera fit).
pub struct StagedText {
    pub instances: glyph_layout::layout::GlyphArena,
    pub groups: Vec<GroupRow>,
    /// (min, max) of the laid-out text block(s) in world units, including
    /// DEPTH — WrapBack spends wraps in z, so a block's extent is not planar.
    pub bounds_min: [f32; 3],
    pub bounds_max: [f32; 3],
    pub codepoints_decoded: usize,
    pub glyphs_emitted: usize,
    /// Codepoints dropped from the instance stream: MISSING in the trie (the
    /// CPU path) or blank/missing records (the engine paths). Bitmap slots
    /// stopped being counted here on 2026-09-10; the name predates that.
    pub missing_or_bitmap: usize,
    /// Stage E2: optional camera override — (center.xy, half-extents) of one
    /// file's page, so an offscreen shot can frame a single file instead of
    /// the whole field. `None` = fit the whole field.
    pub focus_bounds: Option<([f32; 2], [f32; 2])>,
    /// Stage F: cull segments — one per file in repo mode, a single cover
    /// segment here. World-space bounds + arena slot range + backdrop tint.
    pub segments: Vec<SegCull>,
    /// Stage G: picking context — repo mode fills this (one PickFileInfo per
    /// file + repo root/trie for deterministic per-file engine re-runs);
    /// text/engine scenes leave it None (picking unsupported there).
    pub pick: Option<PickContext>,
    /// Hierarchical layout controller and spatial scene graph (repo mode).
    pub controller: Option<crate::layout_stack::LayoutController>,
    /// The views the producer staged, one per item (`glyph_scene_data::views`): each
    /// one's buffer and bytes, recipe, group row, segment, slots and local
    /// extent. The item table is written from it (`Views::item_table`).
    pub views: glyph_scene_data::views::Views,
    /// The lock-free `TrieSnapshot` produced while staging this scene (`None`
    /// only in headless agent-staging tests built without a `FontAtlas`).
    pub trie: Option<std::sync::Arc<glyph_text::TrieSnapshot>>,
}
