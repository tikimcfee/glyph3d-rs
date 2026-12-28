//! Native GPU-vector Agent Chat / Transcript surface builder for `glyph-ui`.
//!
//! Renders structured agent conversations (human prompts, Markdown assistant replies, thinking
//! blocks, collapsible categorized tool cards, filter chips, search bar, quiet `Waiting` terminal
//! cue, and inline message composer) into a pure [`UiDrawList`] using [`crate::scroll`],
//! [`crate::markdown`], and [`crate::text_input`].

use serde::{Deserialize, Serialize};

use crate::draw::UiDrawList;
use crate::theme::ThemeTokens;

mod layout;
mod paint;
#[cfg(test)]
mod tests;

/// Hit-box prefix for tool/category filter chips (`"chat:filter:<id>"`).
pub const CHAT_FILTER_HIT_PREFIX: &str = "chat:filter:";
/// Hit-box prefix for toggling a collapsible block (`"chat:toggle_block:<id>"`).
pub const CHAT_TOGGLE_BLOCK_HIT_PREFIX: &str = "chat:toggle_block:";
/// Hit-box prefix for toggling one tool call inside a tool group (`"chat:toggle_call:<block_id>:<idx>"`).
pub const CHAT_TOGGLE_CALL_HIT_PREFIX: &str = "chat:toggle_call:";
/// Hit-box ID for loading one older page of transcript history.
pub const CHAT_LOAD_OLDER_HIT_ID: &str = "chat:load_older";
/// Hit-box ID for focusing the chat search input.
pub const CHAT_SEARCH_HIT_ID: &str = "chat:search";
/// Hit-box ID for clearing/closing the chat search bar.
pub const CHAT_SEARCH_CLEAR_HIT_ID: &str = "chat:search_clear";
/// Hit-box ID for focusing the inline reply composer input.
pub const CHAT_COMPOSER_HIT_ID: &str = "chat:composer";
/// Hit-box ID for sending the composed message (`OP_SEND`).
pub const CHAT_SEND_HIT_ID: &str = "chat:send";
/// Hit-box ID on the `Waiting` banner to flip straight back to the agent's terminal (`Mod+Z`).
pub const CHAT_JUMP_TERMINAL_HIT_ID: &str = "chat:jump_terminal";
/// Hit-box ID for dragging the chat list scrollbar.
pub const CHAT_SCROLLBAR_HIT_ID: &str = "chat:scrollbar";
/// Hit-box prefix for clickable links / file paths inside chat content (`"chat:link:<url>"`).
pub const CHAT_LINK_HIT_PREFIX: &str = "chat:link:";

/// Canonical tool-call category displayed in chat filter chips and collapsible tool cards.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ChatToolCategory {
    Read,
    Edit,
    Write,
    Command,
    Search,
    Agent,
    Web,
    #[default]
    Other,
}

impl ChatToolCategory {
    pub const ALL: [Self; 8] = [
        Self::Read,
        Self::Edit,
        Self::Write,
        Self::Command,
        Self::Search,
        Self::Agent,
        Self::Web,
        Self::Other,
    ];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Read => "Reads",
            Self::Edit => "Edits",
            Self::Write => "Writes",
            Self::Command => "Commands",
            Self::Search => "Searches",
            Self::Agent => "Agents",
            Self::Web => "Web",
            Self::Other => "Tools",
        }
    }

    #[must_use]
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Read => "READ",
            Self::Edit => "EDIT",
            Self::Write => "WRITE",
            Self::Command => "CMD",
            Self::Search => "FIND",
            Self::Agent => "AGENT",
            Self::Web => "WEB",
            Self::Other => "TOOL",
        }
    }
}

/// Visual status badge of one tool call inside a chat tool group.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatToolStatus {
    #[default]
    Running,
    Ok,
    Error,
    Abandoned,
}

/// One tool invocation displayed inside a [`ChatBlockKind::ToolGroup`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChatToolItem {
    pub call_id: String,
    pub name: String,
    pub category: ChatToolCategory,
    pub target: String,
    pub detail: String,
    pub status: ChatToolStatus,
    pub output: Option<String>,
    pub expanded: bool,
}

/// Structured content of one chat card/block in [`AgentChatModel`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChatBlockKind {
    User {
        text: String,
        origin: Option<String>,
    },
    Assistant {
        text: String,
    },
    Thinking {
        text: String,
        expanded: bool,
    },
    ToolGroup {
        category: ChatToolCategory,
        calls: Vec<ChatToolItem>,
        expanded: bool,
    },
    Notice {
        text: String,
    },
}

/// One display block inside the scrollable chat timeline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatBlock {
    pub id: u64,
    pub timestamp: String,
    pub abandoned: bool,
    pub kind: ChatBlockKind,
}

/// Extract the target URL or file path from a clickable chat link hit box id
/// (`chat:link:<seq>:<target>` or legacy `chat:link:<target>`).
#[must_use]
pub fn parse_chat_link_hit(hit_id: &str) -> Option<&str> {
    let rest = hit_id.strip_prefix(CHAT_LINK_HIT_PREFIX)?;
    if let Some((prefix, target)) = rest.split_once(':') {
        if !prefix.is_empty() && prefix.bytes().all(|b| b.is_ascii_digit()) {
            let trimmed = target.trim();
            return (!trimmed.is_empty()).then_some(trimmed);
        }
    }
    let trimmed = rest.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

/// One toggleable filter chip in the chat header strip (e.g. `All`, `Talk`, `Edits`, `Commands`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatFilterChip {
    pub id: String,
    pub label: String,
    pub count: usize,
    pub active: bool,
}

/// Complete read-only view model handed to [`build_agent_chat_view`].
#[derive(Clone, Debug)]
pub struct AgentChatModel<'a> {
    pub agent_name: &'a str,
    pub host: &'a str,
    pub harness: &'a str,
    pub status_label: &'a str,
    pub status_color: [f32; 4],
    /// Quiet banner shown when the agent is `waiting` on a harness prompt (e.g. `"Waiting on
    /// prompt — press Mod+Z to answer in terminal"`).
    pub waiting_hint: Option<&'a str>,
    pub connection_label: &'a str,
    pub blocks: &'a [ChatBlock],
    pub filters: &'a [ChatFilterChip],
    pub search_open: bool,
    pub search_query: &'a str,
    pub search_cursor: usize,
    pub search_matches: usize,
    pub composer_text: &'a str,
    pub composer_cursor: usize,
    pub composer_focused: bool,
    pub composer_placeholder: &'a str,
    pub composer_error: Option<&'a str>,
    pub has_older_history: bool,
    pub loading_older: bool,
    pub scroll_offset_px: f32,
    pub hovered_hit: Option<&'a str>,
    pub font_px: f32,
}

/// Built draw list and scroll/input geometry produced by [`build_agent_chat_view`].
#[derive(Clone, Debug)]
pub struct AgentChatOutput {
    pub draw_list: UiDrawList,
    pub content_height: f32,
    pub viewport_height: f32,
    pub list_rect: [f32; 4],
    pub composer_rect: [f32; 4],
    pub search_rect: Option<[f32; 4]>,
}

/// Render [`AgentChatModel`] into a GPU-ready [`UiDrawList`] sized `(width, height)`.
#[must_use]
pub fn build_agent_chat_view(
    model: &AgentChatModel<'_>,
    width: f32,
    height: f32,
    theme: &ThemeTokens,
) -> AgentChatOutput {
    paint::paint_agent_chat_view(model, width, height, theme)
}
