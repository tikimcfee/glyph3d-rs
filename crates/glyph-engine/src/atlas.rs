//! Host-side (CPU-only, `wgpu`-free) font & lazy sparse-emoji atlas loader for
//! `glyph-engine` scenes.
//!
//! Bridges [`glyph_font::FontAtlas`] + [`glyph_text::SparseEmojiSource`] +
//! [`glyph_text::TrieSnapshot`] for both:
//! - Standalone / `--no-default-features` / test callers (owns an [`EngineAtlas`],
//!   which [`crate::glyph_scene::GlyphRenderer::new`] lazily promotes into a shared
//!   `Arc<Mutex<glyph_text::SharedGlyphAtlas>>`), and
//! - Shared GPU hosts (`StageApp`, `WorldFieldHost`, `Scene3DProvider`, and
//!   `glyph3d-native`'s windowed `relayout` / `poll_live` loop), which keep ONE
//!   `Arc<Mutex<glyph_text::SharedGlyphAtlas>>` and lay scenes directly into its
//!   `FontAtlas` via [`repo_family_id`].

use std::path::Path;
use std::sync::Arc;

use glyph_font::{
    EmojiSheetIndex, EmojiSource, Face, FamilyId, FontAtlas, FontChainBuilder, DEFAULT_FONT_FAMILY,
};
use glyph_text::{slot_ink_table, SparseEmojiSource, TrieSnapshot};

/// Resolve the preferred 3D-scene primary family inside `font_atlas`: `"cousine"`
/// whenever registered (including as a lazy bundled sibling inside Stage's shared
/// `FontAtlas`), falling back to `font_atlas.default_family()`.
#[inline]
pub fn repo_family_id(font_atlas: &FontAtlas) -> FamilyId {
    font_atlas
        .family_id(DEFAULT_FONT_FAMILY)
        .unwrap_or_else(|| font_atlas.default_family())
}

/// Host-side (CPU-only, `wgpu`-free) glyph + lazy sparse-emoji atlas owner.
pub struct EngineAtlas {
    pub font_atlas: FontAtlas,
    pub family: FamilyId,
    pub emoji_source: Option<Arc<SparseEmojiSource>>,
}

impl EngineAtlas {
    /// Build a live [`EngineAtlas`] with `"cousine"` primary family and optional
    /// `emoji_sheet`.
    ///
    /// - When `emoji_sheet` is `Some(path)`, opening `path` is fallible and returns
    ///   `Err` if the explicit file is missing or malformed (honoring
    ///   `try_build_scene_with_options`'s explicit-asset validation contract).
    /// - When `emoji_sheet` is `None`, opens `SparseEmojiSource::open_default()` and
    ///   falls back gracefully to `emoji_source: None` if `emoji-sheet.bin` is absent
    ///   (e.g. in minimal or synthetic test environments).
    pub fn open(emoji_sheet: Option<&Path>) -> Result<Self, String> {
        let emoji_source = match emoji_sheet {
            Some(path) => {
                let meta = std::fs::metadata(path).map_err(|e| {
                    format!("missing or unreadable emoji sheet {}: {e}", path.display())
                })?;
                if !meta.is_file() {
                    return Err(format!(
                        "emoji sheet is not a regular file: {}",
                        path.display()
                    ));
                }
                let src = SparseEmojiSource::load(path)
                    .map_err(|e| format!("failed to load emoji sheet {}: {e}", path.display()))?;
                Some(Arc::new(src))
            }
            None => match SparseEmojiSource::open_default() {
                Ok(src) => Some(Arc::new(src)),
                Err(e) => {
                    log::warn!(
                        "default emoji sheet unavailable ({e}); continuing without color emoji"
                    );
                    None
                }
            },
        };
        Self::build_with_emoji(emoji_source)
    }

    /// Build a live [`EngineAtlas`] attempting `emoji_sheet` first and falling back
    /// gracefully to no colour emoji if the sheet is absent in synthetic environments.
    pub fn open_with_emoji_or_fallback(emoji_sheet: &Path) -> Self {
        let emoji_source = match SparseEmojiSource::load(emoji_sheet) {
            Ok(src) => Some(Arc::new(src)),
            Err(e) => {
                log::warn!(
                    "emoji sheet {} unavailable ({e}); continuing without color emoji",
                    emoji_sheet.display()
                );
                None
            }
        };
        Self::build_with_emoji(emoji_source)
            .unwrap_or_else(|e| panic!("failed to load runtime FontAtlas chain: {e}"))
    }

    /// Open the default `"cousine"` [`EngineAtlas`] with `SparseEmojiSource::open_default()`,
    /// falling back gracefully if `emoji-sheet.bin` is unavailable.
    #[must_use]
    pub fn open_default() -> Self {
        Self::open(None).unwrap_or_else(|e| panic!("failed to load default FontAtlas chain: {e}"))
    }

    fn build_with_emoji(emoji_source: Option<Arc<SparseEmojiSource>>) -> Result<Self, String> {
        let fonts_dir = glyph_text::resolve_runtime_asset(None, "fonts");
        let mut builder = FontChainBuilder::new()
            .optional_fonts_dir(fonts_dir.is_dir().then_some(fonts_dir.as_path()))
            .primary_family(DEFAULT_FONT_FAMILY);
        if let Some(ref src) = emoji_source {
            builder = builder.emoji_source(Arc::clone(src) as Arc<dyn EmojiSource>);
        }
        let (font_atlas, family) = builder
            .build()
            .map_err(|e| format!("failed to build FontAtlas chain: {e}"))?;
        Ok(Self {
            font_atlas,
            family,
            emoji_source,
        })
    }

    /// Canonical `G3ES` emoji sheet index, if a sparse emoji source is attached.
    #[inline]
    pub fn emoji_index(&self) -> Option<&EmojiSheetIndex> {
        self.emoji_source.as_deref().map(SparseEmojiSource::index)
    }

    /// Dense per-slot far-LOD ink table for `SegTintAccum`.
    pub fn slot_ink_table(&self) -> Vec<Option<[f32; 4]>> {
        slot_ink_table(&self.font_atlas, self.emoji_source.as_deref())
    }

    /// Create a fresh lock-free [`TrieSnapshot`] over this atlas's active family.
    pub fn new_trie_snapshot(&mut self) -> TrieSnapshot {
        let emoji_idx = self.emoji_source.as_deref().map(SparseEmojiSource::index);
        TrieSnapshot::new(&mut self.font_atlas, self.family, Face::Regular, emoji_idx)
    }

    /// Promote this host-only atlas into a GPU [`glyph_text::SharedGlyphAtlas`].
    #[cfg(feature = "wgpu")]
    pub fn into_shared(
        self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        layouts: &glyph_field::FieldLayouts,
    ) -> glyph_text::SharedGlyphAtlas {
        glyph_text::SharedGlyphAtlas::new(
            device,
            queue,
            layouts,
            self.font_atlas,
            self.emoji_source,
        )
    }
}
