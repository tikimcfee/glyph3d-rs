//! Core data model types for Markdown block scanning, inline styling, guide sections, and
//! wrapped visual display lines.

use serde::{Deserialize, Serialize};

use crate::links::LinkKind;

/// Parsing mode for a document rendered in Stage or TinyTab viewers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum DocumentMode {
    #[default]
    Markdown,
    PlainText,
}

/// Marker on a Markdown list item emitted by [`MarkdownBlockScanner`](super::MarkdownBlockScanner).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MarkdownListMarker {
    Bullet,
    Checkbox(bool),
    Ordered(String),
}

/// One Markdown block emitted by [`MarkdownBlockScanner`](super::MarkdownBlockScanner) for our
/// shared guide + agent-output dialect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MarkdownBlock {
    Blank,
    Heading {
        level: u8,
        text: String,
    },
    Rule,
    CodeBlock {
        lang: String,
        lines: Vec<String>,
    },
    Table {
        headers: Vec<String>,
        aligns: Vec<TableAlign>,
        rows: Vec<Vec<String>>,
    },
    Quote {
        lines: Vec<String>,
    },
    ListItem {
        marker: MarkdownListMarker,
        indent: u8,
        text: String,
    },
    ParagraphLine(String),
}

/// One block event from [`MarkdownBlockScanner`](super::MarkdownBlockScanner) with its 0-based
/// source line range (`line_start..line_end`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MarkdownBlockEvent {
    pub line_start: usize,
    pub line_end: usize,
    pub block: MarkdownBlock,
}

/// One clickable link range mapped to character indices inside a display line's `text`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WrappedLinkSpan {
    /// Starting Unicode scalar (char) index in the line's `text`.
    pub char_start: usize,
    /// Exclusive ending Unicode scalar (char) index in the line's `text`.
    pub char_end: usize,
    /// Classified destination (web URL, file ref, or mailto).
    pub target: LinkKind,
    /// Original raw target or matched token text.
    pub raw: String,
}

/// One parsed top-level (`## `) section of a Markdown document.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuideSection {
    /// Stable lowercase slug derived from `title` (e.g. `"overview-groups"`).
    pub id: String,
    /// Human-readable heading text (without leading `## `).
    pub title: String,
    /// Ordered Markdown blocks inside this section.
    pub blocks: Vec<GuideBlock>,
    /// Per-block clickable links indexed parallel to [`Self::blocks`], preserving inline
    /// `[label](url)` destinations and autolinks extracted before inline syntax stripping.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub block_links: Vec<Vec<WrappedLinkSpan>>,
}

/// One parsed Markdown block element inside a [`GuideSection`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GuideBlock {
    /// `### ` or deeper subheading.
    Subheading(String),
    /// Flowing prose paragraph.
    Paragraph(String),
    /// Unordered (`- `, `* `) or ordered (`1. `) list item.
    Bullet {
        marker: String,
        indent: u8,
        text: String,
    },
    /// Fenced code block (```` ```lang ... ``` ````).
    CodeBlock { lang: String, lines: Vec<String> },
    /// Pipe table (`| a | b |`), skipping `|---|---|` alignment separator rows.
    Table {
        headers: Vec<String>,
        rows: Vec<Vec<String>>,
    },
    /// Horizontal rule (`---`, `***`, `___`).
    Rule,
}

/// Visual styling variant for a single wrapped line inside a document/guide viewport.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GuideLineKind {
    Subheading,
    Paragraph,
    Bullet {
        marker: String,
        indent: u8,
        continuation: bool,
    },
    Code {
        first: bool,
        last: bool,
    },
    /// Numbered plain-text / source-code line (`1`-based `line_no`).
    SourceLine {
        line_no: u32,
        continuation: bool,
    },
    TableHeader,
    TableRow {
        alt: bool,
        lead: bool,
    },
    Rule,
    SearchSectionHeader {
        section_id: String,
    },
    EmptyNotice,
    Blank,
}

/// One pre-wrapped visual line inside a scrollable document/guide viewport.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuideDisplayLine {
    pub kind: GuideLineKind,
    pub text: String,
    /// Clickable inline links and autolinks overlapping this visual line.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<WrappedLinkSpan>,
    /// Optional 1-based source file line number (used for `:line` jumps & highlight).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_line: Option<u32>,
}

impl GuideDisplayLine {
    /// Construct a plain visual line with no links or source-line metadata.
    #[must_use]
    pub fn new(kind: GuideLineKind, text: impl Into<String>) -> Self {
        Self {
            kind,
            text: text.into(),
            links: Vec::new(),
            source_line: None,
        }
    }
}

/// Column alignment parsed from a GFM pipe-table separator row (`:---`, `:---:`, `---:`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TableAlign {
    Left,
    Center,
    Right,
}

/// Inline visual emphasis kind for one run inside a [`StyledLine`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum StyledRunKind {
    Bold,
    Italic,
    Code,
    Strike,
}

/// Character-indexed style span inside a [`StyledLine`]'s `text`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WrappedStyleSpan {
    pub char_start: usize,
    pub char_end: usize,
    pub kind: StyledRunKind,
}

/// One wrapped visual line carrying both [`WrappedStyleSpan`]s and clickable [`WrappedLinkSpan`]s.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StyledLine {
    pub text: String,
    pub styles: Vec<WrappedStyleSpan>,
    pub links: Vec<WrappedLinkSpan>,
}
