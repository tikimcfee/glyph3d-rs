//! Unicode grapheme-cluster segmentation and monospace display-column width for
//! [`crate::FontAtlas::resolve_text`] and [`crate::MissingGlyphPolicy`].
//!
//! Delegates to `glyph-unicode` so `glyph-vt`, `glyph-font`, and `glyph-ui` share one
//! embedded UCD 15.1.0 implementation.

pub use glyph_unicode::{
    char_width as char_display_width, cluster_display_width, is_blank_cluster,
    is_bmp_emoji_presentation, is_non_printing_or_zero_width, text_display_cols,
    text_grapheme_clusters as grapheme_clusters, TextGraphemeClusters as GraphemeClusters,
};
