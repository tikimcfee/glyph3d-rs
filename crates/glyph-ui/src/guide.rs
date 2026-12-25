//! Native floating two-pane (or auto-single-pane) Stage User Guide & File/Markdown Viewer.
//!
//! Renders documents parsed by [`crate::markdown`] into a deterministic
//! [`UiDrawList`](crate::draw::UiDrawList) matching Stage's opaque floating window aesthetic
//! (zero `egui`, zero extra crate dependencies), with optional left-pane section rail, custom
//! header title/subtitle, `< Back` navigation, `:line` focus highlighting, and clickable
//! `"guide:link:<idx>"` hit boxes.

mod chrome;
mod layout;
mod lines;
mod model;
mod painter;

#[cfg(test)]
mod tests;

pub use crate::markdown::{
    clean_inline_markdown, content_font_sizes, content_source_gutter_width, layout_document,
    layout_guide_section, layout_guide_section_with_aspect, layout_markdown_snippet,
    layout_plain_text, layout_plain_text_with_aspect, parse_guide_markdown, slugify_heading,
    wrap_chars, wrap_text_with_links, DocumentMode, GuideBlock, GuideDisplayLine, GuideLineKind,
    GuideSection, WrappedLinkSpan, CONTENT_MAX_FONT_PX, CONTENT_MIN_FONT_PX,
};
pub use chrome::build_guide;
pub use layout::{
    guide_content_width_px, guide_content_width_px_for, guide_layout_metrics, guide_line_height,
    guide_link_at, guide_rendered_links, guide_source_gutter_width, guide_visible_lines,
    guide_visible_lines_for, parse_guide_link_hit,
};
pub use model::{
    GuideLayoutMetrics, GuideModel, GuideTabItem, RenderedGuideLink, DEFAULT_CHAR_ASPECT,
    GUIDE_DEFAULT_SIZE,
};
