//! Allocation-lean Markdown and plain-text parser + UTF-8 line wrapper shared across Stage's
//! Guide/File Viewer and TinyTab's Modal Viewer & chat transcripts (zero `Vec<char>`, zero GPU).
//!
//! Preserves clickable inline `[label](url)` links and bare autolinks (via [`crate::links`])
//! across word/character wrapping, and supports numbered [`DocumentMode::PlainText`] views with
//! 1-based `source_line` tracking for `:line` jumps and highlighting.

mod blocks;
mod inline;
mod layout;
mod types;
mod wrap;

#[cfg(test)]
mod tests;

pub use blocks::{
    has_unescaped_pipe, is_streaming_gfm_separator, parse_gfm_separator_row, scan_markdown_blocks,
    split_gfm_table_row, MarkdownBlockScanner,
};
pub use inline::{autolinks_char_spans, clean_inline_markdown, parse_rich_inline, slice_chars};
pub use layout::{
    content_font_sizes, content_source_gutter_width, layout_document, layout_guide_section,
    layout_guide_section_with_aspect, layout_markdown_snippet, layout_plain_text,
    layout_plain_text_with_aspect, parse_guide_markdown, slugify_heading, CONTENT_MAX_FONT_PX,
    CONTENT_MIN_FONT_PX,
};
pub use types::{
    DocumentMode, GuideBlock, GuideDisplayLine, GuideLineKind, GuideSection, MarkdownBlock,
    MarkdownBlockEvent, MarkdownListMarker, StyledLine, StyledRunKind, TableAlign, WrappedLinkSpan,
    WrappedStyleSpan,
};
pub use wrap::{
    expand_tabs, wrap_chars, wrap_literal_line_cols, wrap_rich_text, wrap_text_with_links,
};
